//! A pack clears its roots on restore. No other layer may own anything under them.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

/// Ownership-validated absolute paths a layer is authorized to restore on the target machine.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct AuthorizedPaths {
    pub(super) paths: BTreeSet<String>,
    pub(super) later: BTreeSet<String>,
    /// Expanded absolute checkout root for repository layers.
    pub(super) checkout: Option<String>,
}

impl AuthorizedPaths {
    pub(super) fn matches_pack(&self, pack: &Pack) -> bool {
        let later = pack
            .later
            .as_ref()
            .map_or(&[][..], |part| part.paths.as_slice());
        pack.paths.len() == self.paths.len()
            && later.len() == self.later.len()
            && self.paths.iter().all(|path| pack.paths.contains(path))
            && self.later.iter().all(|path| later.contains(path))
    }
}

/// Check the paths on the builder, including paths the scripts have yet to create.
pub(super) async fn validate(
    provider: &Provider<'_>,
    machine: &Machine,
    layers: &[Layer],
) -> Result<(), String> {
    resolve_paths(provider, machine, layers).await.map(|_| ())
}

/// Check the paths on the machine and return each layer's authorized absolute restore paths.
pub(super) async fn resolve_paths(
    provider: &Provider<'_>,
    machine: &Machine,
    layers: &[Layer],
) -> Result<BTreeMap<String, AuthorizedPaths>, String> {
    inspect(provider, machine, layers, None).await
}

/// `layers` must be the selected layers in the same order as their manifests.
/// Do not let the store choose what the restore may clear on this machine.
pub(super) async fn validate_selection(
    provider: &Provider<'_>,
    machine: &Machine,
    layers: &[Layer],
    packs: &[Pack],
) -> Result<BTreeMap<String, AuthorizedPaths>, String> {
    if layers.len() != packs.len() || layers.iter().any(|layer| !layer.is_packed()) {
        return Err("machine layer selection does not match its packs".into());
    }
    validate_packs(packs)?;
    inspect(provider, machine, layers, Some(packs)).await
}

async fn inspect(
    provider: &Provider<'_>,
    machine: &Machine,
    layers: &[Layer],
    packs: Option<&[Pack]>,
) -> Result<BTreeMap<String, AuthorizedPaths>, String> {
    let (script, owners) = probe(layers)?;
    if owners.is_empty() {
        return Ok(BTreeMap::new());
    }
    let output = remote(provider, machine, &login(&bash(&script)), &[]).await?;
    resolved(&owners, answer(&output)?, packs)
}

// Expand in the same login environment as plan_script. Do not follow even a dangling
// link: a subsequent restore could clear something entirely different through it.
const PROBE: &str = r#"
set -euo pipefail
case $HOME in /*) ;; *) exit 1 ;; esac
check() {
    local path=$1 part
    case $path in /*) ;; *) path=$HOME/$path ;; esac
    path=${path%/}
    case "$HOME/" in "$path"/*) echo unsafe; return ;; esac
    case "$path/" in *//* | */../* | */./* | *'--- pack ---'* | *$'\r'* | *$'\n'*) echo unsafe; return ;; esac
    part=$path
    while [ -n "$part" ]; do
        if [ -L "$part" ]; then echo symlink; return; fi
        part=${part%/*}
    done
    if [ "$2" = later ] && [ -e "$path" ] && [ ! -d "$path" ]; then
        echo not-directory; return
    fi
    printf '%s\n' "$path"
}
"#;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Checkout,
    Keep,
    Later,
    Stamp,
}

struct Owner<'a> {
    layer: &'a Layer,
    index: usize,
    role: Role,
}

fn probe(layers: &[Layer]) -> Result<(String, Vec<Owner<'_>>), String> {
    let mut script = format!("{PROBE}\necho '{MARK}'\n");
    let mut owners = Vec::new();
    for (index, layer) in layers.iter().enumerate() {
        let keeps = layer.keeps()?;
        for (kind, paths) in [("keep", keeps.as_slice()), ("later", layer.later()?)] {
            for (position, path) in paths.iter().enumerate() {
                // Only ordinary variable expansion and defaults, not shell arithmetic,
                // array subscripts or assignments that could change later expansions.
                if path.contains(['[', ']', '(', ')', '=', '\0', '\r']) {
                    return Err(format!("unsafe path in machine layer {}", layer.name));
                }
                let _ = writeln!(script, "check \"{path}\" {kind}");
                owners.push(Owner {
                    layer,
                    index,
                    role: if kind == "later" {
                        Role::Later
                    } else if position == 0 && layer.has_repository() {
                        Role::Checkout
                    } else {
                        Role::Keep
                    },
                });
            }
        }
        // The note is packed; the builder's reuse stamp is reserved but never restored.
        for (suffix, role) in [("", Role::Keep), (".build", Role::Stamp)] {
            let _ = writeln!(
                script,
                "check \"${{XDG_STATE_HOME:-$HOME/.local/state}}/bcode/machine-layers/{}{suffix}\" keep",
                layer.name
            );
            owners.push(Owner { layer, index, role });
        }
    }
    Ok((script, owners))
}

fn resolved(
    owners: &[Owner<'_>],
    output: &str,
    packs: Option<&[Pack]>,
) -> Result<BTreeMap<String, AuthorizedPaths>, String> {
    // Packing sorts and deduplicates each list independently. validate_packs has
    // already ruled out duplicate claims, so consume each stored path exactly once.
    let mut remaining: Vec<BTreeSet<_>> = packs
        .unwrap_or_default()
        .iter()
        .map(|pack| {
            pack.paths
                .iter()
                .map(|p| (false, p.as_str()))
                .chain(
                    pack.later
                        .iter()
                        .flat_map(|l| &l.paths)
                        .map(|p| (true, p.as_str())),
                )
                .collect()
        })
        .collect();
    let mut paths = output.strip_prefix('\n').unwrap_or(output).lines();
    let mut claims = Claims::default();
    let mut authorized: BTreeMap<String, AuthorizedPaths> = BTreeMap::new();
    for owner in owners {
        let path = paths.next().ok_or("missing machine layer path")?;
        let layer = owner.layer;
        match path {
            "symlink" => return Err(format!("machine layer {} uses a symlink", layer.name)),
            "not-directory" => {
                return Err(format!(
                    "machine layer {} can only defer directories",
                    layer.name
                ));
            }
            _ => (),
        }
        if path.ends_with("/.cargo") && !layer.exclude.iter().any(|p| p == ".cargo/credentials*") {
            return Err(format!(
                "machine layer {} must exclude .cargo/credentials*",
                layer.name
            ));
        }
        let deferred = owner.role == Role::Later;
        claims.add(&layer.name, path, deferred)?;
        if owner.role != Role::Stamp {
            let entry = authorized.entry(layer.name.clone()).or_default();
            if deferred {
                entry.later.insert(path.to_owned());
            } else {
                if owner.role == Role::Checkout {
                    entry.checkout = Some(path.to_owned());
                }
                entry.paths.insert(path.to_owned());
            }
        }
        if packs.is_some()
            && owner.role != Role::Stamp
            && !remaining[owner.index].remove(&(deferred, path))
        {
            return Err(format!("pack does not match machine layer {}", layer.name));
        }
    }
    if paths.next().is_some() || remaining.iter().any(|paths| !paths.is_empty()) {
        return Err("unexpected machine layer paths".into());
    }
    Ok(authorized)
}

/// Recheck the actual absolute roots selected from storage before clearing anything.
pub(super) fn validate_packs(packs: &[Pack]) -> Result<(), String> {
    let mut claims = Claims::default();
    let mut ids = BTreeSet::new();
    for pack in packs {
        if !ids.insert(&pack.parts.id) || pack.paths.is_empty() {
            return Err("duplicate or empty machine layer pack".into());
        }
        for path in &pack.paths {
            claims.add(&pack.parts.id, path, false)?;
        }
        for path in pack.later.iter().flat_map(|later| &later.paths) {
            claims.add(&pack.parts.id, path, true)?;
        }
    }
    Ok(())
}

// These are Unix paths even if the client is on Windows.
fn below(path: &str, root: &str) -> bool {
    path.strip_prefix(root)
        .is_some_and(|tail| tail.starts_with('/'))
}

fn safe(path: &str) -> bool {
    let Some(relative) = path.strip_prefix('/') else {
        return false;
    };
    if !relative.contains('/')
        || matches!(
            relative.split_once('/'),
            Some(("proc" | "sys" | "dev" | "etc" | "run", _))
        )
        || path.ends_with(' ')
        || path.chars().any(char::is_control)
        || relative.split('/').any(|part| {
            matches!(
                part,
                "" | "."
                    | ".."
                    | ".ssh"
                    | ".aws"
                    | ".gnupg"
                    | ".netrc"
                    | ".npmrc"
                    | ".git-credentials"
                    | ".codex"
                    | ".claude"
                    | ".claude.json"
                    | ".docker"
                    | ".kube"
                    | ".env"
                    | "credentials"
                    | "credentials.toml"
            )
        })
    {
        return false;
    }
    if relative
        .strip_prefix("home/")
        .is_some_and(|tail| !tail.contains('/'))
    {
        return false;
    }
    !path.ends_with("/.config")
        && !path.ends_with("/.cache")
        && !path.contains("/.cargo/credentials")
        && ![
            "/.config/bcode",
            "/.config/gh",
            "/.config/gcloud",
            "/.cache/bcode-pack",
        ]
        .iter()
        .any(|root| path.ends_with(root) || path.contains(&format!("{root}/")))
}

#[derive(Default)]
struct Claims<'a> {
    roots: Vec<(&'a str, &'a str)>,
    deferred: Vec<(&'a str, &'a str)>,
}

impl<'a> Claims<'a> {
    fn add(&mut self, owner: &'a str, path: &'a str, later: bool) -> Result<(), String> {
        if !safe(path) {
            return Err(format!(
                "unsafe or credential-bearing path in machine layer {owner}"
            ));
        }
        let claims = if later {
            if !self
                .roots
                .iter()
                .any(|&(name, root)| name == owner && below(path, root))
            {
                return Err(format!(
                    "machine layer {owner} can only defer a subdirectory of its own kept paths"
                ));
            }
            &mut self.deferred
        } else {
            &mut self.roots
        };
        for &(name, root) in claims.iter() {
            if path == root || below(path, root) || below(root, path) {
                return Err(format!(
                    "machine layers {name} and {owner} have overlapping paths"
                ));
            }
        }
        claims.push((owner, path));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_owner_can_defer_a_strict_subdirectory() {
        let a = planned(
            ["1", "2", "/root/app", "later /root/app/target"].into_iter(),
            "a".into(),
            "test",
        )
        .expect("pack");
        let mut b =
            planned(["1", "1", "/root/apple"].into_iter(), "b".into(), "test").expect("pack");
        validate_packs(&[a.clone(), b.clone()]).expect("siblings");
        b.later.clone_from(&a.later);
        assert!(validate_packs(&[a.clone(), b.clone()]).is_err());
        b.later = None;
        for path in ["/root/app", "/root/app/target/subdir", "/root/app/bin"] {
            b.paths[0] = path.into();
            assert!(validate_packs(&[b.clone(), a.clone()]).is_err());
        }
        let mut invalid = a;
        invalid.paths[0] = "/root/app/target".into();
        assert!(validate_packs(&[invalid]).is_err());
    }

    #[test]
    fn selected_packs_match_their_own_roots_notes_and_deferred_paths() {
        use crate::config::LayerConfig;
        let config = |name: &str| LayerConfig {
            run: Some("true".into()),
            keeps: vec![name.into()],
            later: vec![format!("{name}/target")],
            ..LayerConfig::default()
        };
        let layers = crate::layers::resolve(
            &[("a".into(), config("a")), ("b".into(), config("b"))].into(),
            &["a".into(), "b".into()],
        )
        .expect("layers");
        let (_, owners) = probe(&layers).expect("probe");
        let output = "/root/a\n/root/a/target\n/state/notes/a\n/state/notes/a.build\n/root/b\n/root/b/target\n/state/notes/b\n/state/notes/b.build\n";
        let packs = ["a", "b"].map(|name| {
            let plan =
                format!("1\n2\n/state/notes/{name}\n/root/{name}\nlater /root/{name}/target");
            planned(plan.lines(), name.into(), "test").expect("pack")
        });
        resolved(&owners, output, Some(&packs)).expect("exact match regardless of path order");
        let mut changed = packs.clone();
        changed.swap(0, 1);
        assert!(resolved(&owners, output, Some(&changed)).is_err());
        for other in ["/root/other", "/state/notes/a.build"] {
            let mut extra = packs.clone();
            extra[0].paths.push(other.into());
            assert!(resolved(&owners, output, Some(&extra)).is_err());
        }
        let mut missing = packs.clone();
        missing[0].paths.remove(0);
        assert!(resolved(&owners, output, Some(&missing)).is_err());
        let mut different = packs;
        different[0].later.as_mut().expect("later").paths[0] = "/root/a/other".into();
        assert!(resolved(&owners, output, Some(&different)).is_err());
        let collision = output.replace("/state/notes/b\n", "/state/notes/a.build\n");
        assert!(resolved(&owners, &collision, None).is_err());
    }

    #[test]
    fn rejects_unsafe_restore_roots() {
        for path in [
            "relative",
            "/",
            "/opt",
            "/home/user",
            "/root/../etc",
            "/root//x",
            "/root/./x",
            "/etc/shadow",
            "/root/.ssh/id",
            "/root/.cargo/credentials.toml",
            "/root/.config/bcode/machine",
        ] {
            let pack = planned(["1", "1", path].into_iter(), "a".into(), "test").expect("pack");
            assert!(validate_packs(&[pack]).is_err(), "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn checks_expanded_paths_before_they_exist() {
        use crate::config::LayerConfig;
        let temp = tempfile::tempdir().expect("home");
        let home = temp.path().canonicalize().expect("absolute home");
        let check = |other: &str, exclude: &[&str]| {
            let config = |paths: &[&str]| LayerConfig {
                run: Some("true".into()),
                keeps: paths.iter().map(|&p| p.to_owned()).collect(),
                ..LayerConfig::default()
            };
            let rust = LayerConfig {
                exclude: exclude.iter().map(|&p| p.to_owned()).collect(),
                ..config(&[".cargo", "${RUSTUP_HOME:-$HOME/.rustup}"])
            };
            let layers = crate::layers::resolve(
                &[("rust".into(), rust), ("app".into(), config(&[other]))].into(),
                &["rust".into(), "app".into()],
            )
            .expect("layers");
            let (script, owners) = probe(&layers)?;
            let output = std::process::Command::new("bash")
                .env_clear()
                .env("HOME", &home)
                .arg("-c")
                .arg(script)
                .output()
                .expect("probe");
            assert!(output.status.success());
            resolved(
                &owners,
                answer(std::str::from_utf8(&output.stdout).expect("paths"))?,
                None,
            )
        };
        let exclude = &[".cargo/credentials*"];
        check("app", exclude).expect("Rust configuration");
        assert!(check("app", &[]).is_err());
        assert!(
            check("$HOME/.rustup/tools", exclude)
                .unwrap_err()
                .contains("overlap")
        );
        std::os::unix::fs::symlink("missing", home.join("link")).expect("dangling link");
        assert!(
            check("link/tools", exclude)
                .unwrap_err()
                .contains("symlink")
        );
    }
}
