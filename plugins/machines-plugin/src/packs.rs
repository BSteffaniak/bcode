//! Independent machine layer archives. A catalog snapshot selects compatible builds;
//! machines transfer the parts using expiring links, without direct store access.
mod archive;
mod catalog;
mod composition;
mod ownership;

use crate::{
    layers::Layer,
    providers::Provider,
    setup::{login, quote, remote},
    stores::Store,
};
use bcode_machine_models::Machine;
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

/// Separates an answer from what a login shell prints first.
const MARK: &str = "--- pack ---";
/// How long a machine may take to load or store all parts.
const LINKS_LAST: u64 = 2 * 60 * 60;
/// More would make requests too large. A part has at least 512 MB, or many files.
const MOST_PARTS: usize = 2000;

/// One packed layer.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Pack {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    checksums: Vec<String>,
    parts: Parts,
    /// Provider of the machine it was made on.
    provider: String,
    bytes: u64,
    /// Files and directories in it.
    paths: Vec<String>,
    #[serde(default)]
    later: Option<Later>,
}

impl Pack {
    /// Number of the parts that a machine needs before it is ready.
    fn first(&self) -> usize {
        self.parts.count - self.later.as_ref().map_or(0, |later| later.count)
    }
}

/// The last parts of a pack, which arrive while the machine is used.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Later {
    /// The last one completes the others.
    count: usize,
    bytes: u64,
    /// Directories whose entries arrive one by one.
    paths: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Parts {
    id: String,
    /// With those that come later. The last of those needed first completes them, and the last of
    /// all completes the later ones.
    count: usize,
}

/// Independent builds for the requested layers.
pub struct Packs<'a> {
    store: Store<'a>,
    composition: composition::Composition,
}

impl<'a> Packs<'a> {
    /// Prepare to read a catalog with `enable_composition` or publish with `begin_layers`.
    #[must_use]
    pub fn load(store: Store<'a>, layers: &[Layer]) -> Self {
        Self {
            store,
            composition: composition::Composition::pending(layers),
        }
    }

    /// Whether the snapshot has no builds for any requested layer.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.composition.available(None)
    }

    /// Whether any requested layer was built on this provider.
    #[must_use]
    pub fn made_on(&self, provider: &str) -> bool {
        self.composition.available(Some(provider))
    }

    /// Restore compatible layers on a fresh machine, returning whether any matched.
    ///
    /// # Errors
    /// Returns an error if probing, ownership checks or archive restoration fails.
    pub async fn unpack(&self, provider: &Provider<'_>, machine: &Machine) -> Result<bool, String> {
        self.composition
            .restore(&self.store, provider, machine)
            .await
    }
}

/// Read the plan after its first line: the numbers of parts to begin with and in all, the paths, and
/// marked as such those for later.
fn planned<'a>(
    mut plan: impl Iterator<Item = &'a str>,
    id: String,
    provider: &str,
) -> Option<Pack> {
    let first: usize = plan.next()?.parse().ok()?;
    let count = plan.next()?.parse().ok()?;
    if !(1..=MOST_PARTS).contains(&count) || !(1..=count).contains(&first) {
        return None;
    }
    let mut paths = Vec::new();
    let mut later = Vec::new();
    for path in plan {
        match path.strip_prefix("later ") {
            Some(path) => later.push(path.to_owned()),
            None => paths.push(path.to_owned()),
        }
    }
    Some(Pack {
        checksums: Vec::new(),
        parts: Parts { id, count },
        provider: provider.to_owned(),
        bytes: 0,
        paths,
        later: (count > first).then_some(Later {
            count: count - first,
            bytes: 0,
            paths: later,
        }),
    })
}

fn lines(links: &[String]) -> String {
    links
        .iter()
        .fold(String::new(), |all, link| all + link + "\n")
}

fn answer(output: &str) -> Result<&str, String> {
    output
        .rsplit_once(MARK)
        .map(|(_, answer)| answer)
        .ok_or_else(|| "unexpected output from the machine".to_owned())
}

fn bash(script: &str) -> String {
    format!("exec bash -c {}", quote(script))
}

/// Describe the machine: builds only serve the same system, and hold the paths they were made at.
const SYSTEM: &str = r#"
set -euo pipefail
export LC_ALL=C
system() {
    for tool in curl flock zstd xargs; do command -v "$tool" >/dev/null || return 0; done
    case "$(tar --version 2>/dev/null)" in *'GNU tar'*) ;; *) return 0 ;; esac
    (. /etc/os-release && echo "$(uname -s) $(uname -m) ${ID:-} ${VERSION_ID:-} $HOME")
}
"#;

#[cfg(all(test, target_os = "linux"))]
fn system_script() -> String {
    format!("{SYSTEM}\necho '{MARK}'; system")
}

/// List what to pack, in parts, and answer with what `planned` reads.
fn plan_script(layer: &Layer, id: &str) -> Result<String, String> {
    let mut keep = String::new();
    let mut skip = String::new();
    for path in layer.keeps()? {
        let _ = writeln!(keep, "keep \"{path}\"");
    }
    for path in layer.later()? {
        let _ = writeln!(keep, "keep \"{path}\" later");
    }
    for pattern in &layer.exclude {
        let _ = write!(skip, " -o -path {}", quote(&format!("*/{pattern}")));
    }
    if !layer.is_packed() || keep.is_empty() {
        return Err(format!("{} has nothing to pack", layer.name));
    }
    let _ = writeln!(
        keep,
        "keep \"${{XDG_STATE_HOME:-$HOME/.local/state}}/bcode/machine-layers/{}\"",
        layer.name
    );
    Ok(format!(
        r#"{SYSTEM}
{arrived}
umask 077
work="$HOME/.bcode-pack-{id}"
rm -rf "$work"; mkdir -p "$work/lists"; chmod 700 "$work"; cd "$work"
system=$(system)
[ -n "$system" ] || {{ echo "packing needs bash, curl, flock, zstd and GNU tar" >&2; exit 1; }}
keep() {{
    local path=$1
    case $path in /*) ;; *) path=$HOME/$path ;; esac
    path=${{path%/}}
    case "$path/" in *//* | */../* | */./*) echo "cannot pack $1" >&2; exit 1 ;; esac
    case "$HOME/" in "$path"/*) echo "cannot pack $path as a whole" >&2; exit 1 ;; esac
    case "$path" in /*/*) ;; *) echo "cannot pack $path as a whole" >&2; exit 1 ;; esac
    if [ -e "$path" ]; then echo "$path" >>"${{2:-paths}}"; else echo "$path does not exist" >&2; fi
}}
touch paths later
{keep}
sort -u paths -o paths; sort -u later -o later
skip=(-false{skip})
number=0
# Add lists for these paths. Their directories come last: unpacking files into them changes their
# times.
list() {{
rm -rf files.new directories.new order unordered; mkdir unordered; touch order
while read -r path; do
    odd=$(find "$path" -name $'*\n*' -print -quit)
    [ -z "$odd" ] || {{ echo "cannot pack $odd" >&2; exit 1; }}
    find "$path" \( "${{skip[@]}}" \) -prune -o -type s -o \
        -type d -fprintf directories '%p\n' -o -printf '%n %i %s %p\n' >>files.new
    cat directories >>directories.new
done
# Names of one file stay together, so that it is packed once. Others keep their order.
sort -u -k4 files.new | awk '{{ print ($1 > 1 ? $2 : 0), $0 }}' | sort -s -k1,1n | awk '
    BEGIN {{ number = 0 }}
    {{
        same = $1 != 0 && $1 == last; last = $1
        if (number == 0 || (!same && (size > 512e6 || count > 20000))) {{
            if (number) {{ close(list); print size, list >"order" }}
            number++; list = "unordered/" number; size = 0; count = 0
        }}
        if (!same) size += $4
        count++
        sub(/^[^ ]+ [^ ]+ [^ ]+ [^ ]+ \//, "")
        print >list
    }}
    END {{ if (number) print size, list >"order" }}'
# The largest first, so that none is still under way when the others are done.
while read -r _ list; do
    number=$((number + 1)); mv "$list" "lists/$(printf %04d "$number")"
done < <(sort -s -rn order)
number=$((number + 1)); sort -u directories.new | cut -c2- >"lists/$(printf %04d "$number")"
}}
while read -r path; do skip+=(-o -path "$(sed 's/[][*?\\]/\\&/g' <<<"$path")"); done <later
list <paths; first=$number
skip=(-false{skip})
if [ -s later ]; then list <later; fi
echo '{MARK}'; echo "$system"; echo "$first"; echo "$number"; cat paths; sed 's/^/later /' later
"#,
        arrived = arrived(),
    ))
}

/// Locked on the machine while parts of its pack still arrive.
pub const ARRIVING: &str = "${XDG_STATE_HOME:-$HOME/.local/state}/bcode/arriving";

/// Shell command that waits until all of a pack is there.
pub fn arrived() -> String {
    format!("if [ -e \"{ARRIVING}\" ]; then flock -s \"{ARRIVING}\" true || true; fi")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LayerConfig;
    use std::collections::BTreeMap;

    fn plan(config: LayerConfig) -> Result<String, String> {
        let config = BTreeMap::from([("a".to_owned(), config)]);
        let layers = crate::layers::resolve(&config, &["a".to_owned()]).expect("layer");
        plan_script(&layers[0], "test")
    }

    fn keeps(paths: &[&str]) -> LayerConfig {
        LayerConfig {
            run: Some("true".into()),
            keeps: paths.iter().map(|&path| path.to_owned()).collect(),
            ..LayerConfig::default()
        }
    }

    #[test]
    fn only_packed_layers_with_safe_paths_can_be_planned() {
        assert!(plan(keeps(&[])).is_err());
        assert!(plan(keeps(&["x"])).is_ok());
        for path in ["", "$(id)", "a`b", "a\"b", "a\\b", "a\nb"] {
            let later = LayerConfig {
                later: vec![path.to_owned()],
                ..keeps(&["x"])
            };
            for layer in [keeps(&[path]), later] {
                assert!(plan(layer).is_err(), "{path}");
            }
        }
    }
}
