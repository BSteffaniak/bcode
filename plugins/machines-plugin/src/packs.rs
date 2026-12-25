//! Prepared machines as packed files, which any new machine of the same system can unpack.
//!
//! Copying a machine depends on its provider, and may be slow. This needs nothing from the provider
//! but a way to run commands: the machine packs what its layers leave, in parts of similar size,
//! and gives them to a store. A new one loads and unpacks several parts at once. Machines only see
//! links to these parts, which expire.
use crate::{
    layers::Layer,
    providers::Provider,
    setup::{login, quote, remote},
    stores::Store,
};
use bcode_machine_models::Machine;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    time::{SystemTime, UNIX_EPOCH},
};

/// Of the index. Another one is left alone and not used.
const VERSION: u32 = 1;
/// Separates an answer from what a login shell prints first.
const MARK: &str = "--- pack ---";
/// How long a machine may take to load or store all parts.
const LINKS_LAST: u64 = 2 * 60 * 60;
/// More would make requests too large. A part has at least 512 MB, or many files.
const MOST_PARTS: usize = 2000;

/// What a store has for one set of layers.
#[derive(Debug, Default, Deserialize, Serialize)]
struct Index {
    version: u32,
    /// By what a machine needs to be like, as machines describe themselves.
    systems: BTreeMap<String, Pack>,
    /// Parts whose upload began and may not have ended.
    #[serde(default)]
    unfinished: Vec<Parts>,
}

/// One packed machine.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Pack {
    parts: Parts,
    /// Provider of the machine it was made on.
    provider: String,
    bytes: u64,
    /// Files and directories in it.
    paths: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Parts {
    id: String,
    /// The last one completes the others.
    count: usize,
}

impl Parts {
    fn names(&self, set: &str) -> Vec<String> {
        (1..=self.count)
            .map(|number| format!("packs/{set}/{}/{number:04}.tar.zst", self.id))
            .collect()
    }
}

/// The packs for one set of layers.
pub struct Packs<'a> {
    store: Store<'a>,
    set: String,
    index: Index,
}

impl<'a> Packs<'a> {
    /// What the store has for these layers. Changes to a layer do not matter: it then runs on top
    /// of what is there.
    pub async fn load(store: Store<'a>, layers: &[Layer]) -> Result<Self, String> {
        let set = set_name(layers);
        let index = read_index(&store, &set).await?;
        Ok(Self { store, set, index })
    }

    pub fn is_empty(&self) -> bool {
        self.index.systems.is_empty()
    }

    /// Whether one was made on a machine of this provider, so that its other machines can use it.
    pub fn made_on(&self, provider: &str) -> bool {
        self.index
            .systems
            .values()
            .any(|pack| pack.provider == provider)
    }

    /// Unpack on a machine that nobody has used yet. Returns whether there was a fitting pack.
    pub async fn unpack(&self, provider: &Provider<'_>, machine: &Machine) -> Result<bool, String> {
        let system = remote(provider, machine, &login(&bash(&system_script())), &[]).await?;
        let system = answer(&system)?.trim();
        if system.is_empty() {
            return Err("unpacking needs bash, curl, zstd and GNU tar there".to_owned());
        }
        let Some(pack) = self.index.systems.get(system) else {
            eprintln!("{}: nothing is packed for {system}", machine.name);
            return Ok(false);
        };
        eprintln!("{}: unpacking {} MB", machine.name, pack.bytes / 1_000_000);
        let names = pack.parts.names(&self.set);
        let links = self.store.links(names, false, LINKS_LAST).await?;
        let command = login(&bash(&unpack_script(&pack.paths)));
        remote(provider, machine, &command, lines(&links).as_bytes())
            .await
            .map(|_| true)
    }

    /// Pack what the layers left on this machine, in place of an earlier pack for its system.
    pub async fn pack(
        &mut self,
        provider: &Provider<'_>,
        machine: &Machine,
        layers: &[Layer],
    ) -> Result<(), String> {
        let command = login(&bash(&plan_script(layers)?));
        let plan = remote(provider, machine, &command, &[]).await?;
        let mut plan = answer(&plan)?.trim().lines();
        let system = plan.next().unwrap_or_default().to_owned();
        let count = plan.next().and_then(|count| count.parse().ok());
        let paths: Vec<_> = plan.map(str::to_owned).collect();
        let Some(count) = count.filter(|count| (1..=MOST_PARTS).contains(count)) else {
            return Err("the machine's layers cannot be packed".to_owned());
        };
        let parts = Parts {
            id: new_id()?,
            count,
        };
        eprintln!("{}: packing {}", machine.name, paths.join(", "));
        // Another machine may have been packed while the layers ran here.
        self.index = read_index(&self.store, &self.set).await?;
        // Noted first, so that a later attempt can clean up after one that ends early.
        let left = std::mem::replace(&mut self.index.unfinished, vec![parts.clone()]);
        self.index.unfinished.extend(left);
        self.save().await?;
        let links = self
            .store
            .links(parts.names(&self.set), true, LINKS_LAST)
            .await?;
        let output = remote(
            provider,
            machine,
            &login(&bash(&upload_script())),
            lines(&links).as_bytes(),
        )
        .await?;
        let bytes = answer(&output)?
            .trim()
            .parse()
            .map_err(|_| "unexpected output from the machine")?;
        let pack = Pack {
            parts,
            provider: provider.info.provider_id.clone(),
            bytes,
            paths,
        };
        let mut old = self.index.unfinished.split_off(1);
        self.index.unfinished.clear();
        old.extend(
            self.index
                .systems
                .insert(system, pack)
                .map(|pack| pack.parts),
        );
        // Kept until they are gone. Machines that are unpacking them now have to start again.
        self.index.unfinished.clone_from(&old);
        self.save().await?;
        eprintln!("{}: packed {} MB", machine.name, bytes / 1_000_000);
        let names: Vec<_> = old
            .iter()
            .flat_map(|parts| parts.names(&self.set))
            .collect();
        if !names.is_empty() {
            self.store.delete(names).await?;
            self.index.unfinished.clear();
            self.save().await?;
        }
        Ok(())
    }

    async fn save(&self) -> Result<(), String> {
        let text = serde_json::to_string(&self.index).map_err(|error| error.to_string())?;
        self.store.write(&index_name(&self.set), text).await
    }
}

async fn read_index(store: &Store<'_>, set: &str) -> Result<Index, String> {
    let Some(text) = store.read(&index_name(set)).await? else {
        return Ok(Index {
            version: VERSION,
            ..Index::default()
        });
    };
    serde_json::from_str::<Index>(&text)
        .ok()
        .filter(|index| index.version == VERSION)
        .ok_or_else(|| "the store has prepared machines of another version of Bcode".to_owned())
}

fn index_name(set: &str) -> String {
    format!("packs/{set}/index.json")
}

/// Layers are named by the user, so their names are what stays when they change.
fn set_name(layers: &[Layer]) -> String {
    let names: Vec<_> = layers.iter().map(|layer| &*layer.name).collect();
    names.join("+")
}

fn new_id() -> Result<String, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| format!("{:x}", time.as_millis()))
        .map_err(|error| error.to_string())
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
    for tool in curl zstd xargs; do command -v "$tool" >/dev/null || return 0; done
    case "$(tar --version 2>/dev/null)" in *'GNU tar'*) ;; *) return 0 ;; esac
    (. /etc/os-release && echo "$(uname -s) $(uname -m) ${ID:-} ${VERSION_ID:-} $HOME")
}
"#;

fn system_script() -> String {
    format!("{SYSTEM}\necho '{MARK}'; system")
}

/// List what to pack, in parts, and answer with the system, the number of parts and the paths.
fn plan_script(layers: &[Layer]) -> Result<String, String> {
    let mut keep = String::new();
    let mut skip = String::new();
    for layer in layers {
        for path in layer.keeps()? {
            let _ = writeln!(keep, "keep \"{path}\"");
        }
        for pattern in &layer.exclude {
            let _ = write!(skip, " -o -path {}", quote(&format!("*/{pattern}")));
        }
    }
    if keep.is_empty() {
        return Err("no layer says what it `keeps`, so there is nothing to pack".to_owned());
    }
    // Of the layers that are in the pack. The others run on each machine.
    for layer in layers.iter().filter(|layer| layer.is_packed()) {
        let _ = writeln!(
            keep,
            "keep \"${{XDG_STATE_HOME:-$HOME/.local/state}}/bcode/machine-layers/{}\"",
            layer.name
        );
    }
    Ok(format!(
        r#"{SYSTEM}
work="$HOME/.cache/bcode-pack"
rm -rf "$work"; mkdir -p "$work/lists"; chmod 700 "$work"; cd "$work"
system=$(system)
[ -n "$system" ] || {{ echo "packing needs bash, curl, zstd and GNU tar" >&2; exit 1; }}
keep() {{
    local path=$1
    case $path in /*) ;; *) path=$HOME/$path ;; esac
    path=${{path%/}}
    case "$path/" in *//* | */../* | */./*) echo "cannot pack $1" >&2; exit 1 ;; esac
    case "$HOME/" in "$path"/*) echo "cannot pack $path as a whole" >&2; exit 1 ;; esac
    case "$path" in /*/*) ;; *) echo "cannot pack $path as a whole" >&2; exit 1 ;; esac
    if [ -e "$path" ]; then echo "$path" >>paths; else echo "$path does not exist" >&2; fi
}}
{keep}
sort -u paths -o paths
while read -r path; do
    odd=$(find "$path" -name $'*\n*' -print -quit)
    [ -z "$odd" ] || {{ echo "cannot pack $odd" >&2; exit 1; }}
    find "$path" \( -false{skip} \) -prune -o -type s -o \
        -type d -fprintf directories '%p\n' -o -printf '%n %i %s %p\n' >>files.new
    cat directories >>directories.new
done <paths
sort -u directories.new | cut -c2- >directories
# Names of one file stay together, so that it is packed once. Others keep their order.
sort -u -k4 files.new | awk '{{ print ($1 > 1 ? $2 : 0), $0 }}' | sort -s -k1,1n | awk '
    BEGIN {{ number = 0 }}
    {{
        same = $1 != 0 && $1 == last; last = $1
        if (number == 0 || (!same && (size > 512e6 || count > 20000))) {{
            if (number) {{ close(list); print size, list >"order" }}
            list = sprintf("lists/%04d", ++number); size = 0; count = 0
        }}
        if (!same) size += $4
        count++
        sub(/^[^ ]+ [^ ]+ [^ ]+ [^ ]+ \//, "")
        print >list
    }}
    END {{ if (number) print size, list >"order"; print number + 1 >"count" }}'
# The largest first, so that none is still under way when the others are done.
mv lists unordered; mkdir lists; number=0
[ ! -e order ] || sort -s -rn order | while read -r _ list; do
    number=$((number + 1)); mv "unordered/${{list#lists/}}" "lists/$(printf %04d "$number")"
done
# The directories come last: unpacking files into them changes their times.
mv directories "lists/$(printf %04d "$(cat count)")"
echo '{MARK}'; echo "$system"; cat count paths
"#
    ))
}

const PACK_PART: &str = r#"
part() {
    set -euo pipefail
    file=$1.tar.zst
    tar --format=posix --pax-option=delete=atime,delete=ctime --no-recursion -C / -cf - \
        --verbatim-files-from --no-unquote -T "lists/$1" | zstd -q -3 -f -o "$file"
    for wait in 1 5 20 0; do
        if sed -n "$((10#$1))s/.*/url = \"&\"/p" links | curl -q -fsS -K - -T "$file" -o /dev/null; then
            stat -c %s "$file" >>sizes; rm "$file"; return
        fi
        sleep "$wait"
    done
    exit 255
}
"#;

/// Pack and send each part to its link, which are the lines of standard input. Answer with their
/// size in all.
fn upload_script() -> String {
    format!(
        r#"set -euo pipefail
cd "$HOME/.cache/bcode-pack"; cat >links; rm -f sizes
{PACK_PART}
export -f part
ls lists | xargs -P "$(nproc)" -I{{}} bash -c 'part "$1"' _ {{}}
echo '{MARK}'; awk '{{ all += $1 }} END {{ printf "%.0f\n", all }}' sizes
cd; rm -rf "$HOME/.cache/bcode-pack"
"#
    )
}

const UNPACK_PART: &str = r#"
part() {
    set -euo pipefail
    for wait in 1 5 20 0; do
        if sed -n "$((10#$1))s/.*/url = \"&\"/p" links | curl -q -fsS -K - |
            zstd -q -dc | tar --no-same-owner -xpf - -C /; then return; fi
        sleep "$wait"
    done
    exit 255
}
"#;

/// Put the pack in place of what the machine has at its paths. The links are standard input.
fn unpack_script(paths: &[String]) -> String {
    let mut clear = String::new();
    for path in paths {
        let _ = writeln!(clear, "clear {}", quote(path));
    }
    format!(
        r#"set -euo pipefail
work="$HOME/.cache/bcode-pack"
rm -rf "$work"; mkdir -p "$work"; chmod 700 "$work"; cd "$work"; cat >links
# Two versions of a tool in one directory would not work. Deleting the old one takes a while.
clear() {{
    [ -e "$1" ] || return 0
    [ -d "$1" ] && [ ! -L "$1" ] || {{ rm -f "$1"; return; }}
    old=$1/.bcode-replaced
    mkdir -p "$old"
    find "$1" -mindepth 1 -maxdepth 1 ! -name .bcode-replaced -exec mv -t "$old" {{}} +
    (nohup rm -rf "$old" </dev/null >/dev/null 2>&1 &)
}}
{clear}{UNPACK_PART}
export -f part
count=$(wc -l <links)
seq -f %04g 1 $((count - 1)) | xargs -P $((2 * $(nproc))) -I{{}} bash -c 'part "$1"' _ {{}}
part "$(printf %04d "$count")"
cd; rm -rf "$work"
echo '{MARK}'
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LayerConfig;

    fn layers(config: &[(&str, LayerConfig)]) -> Vec<Layer> {
        let config: BTreeMap<_, _> = config
            .iter()
            .map(|(name, layer)| ((*name).to_owned(), layer.clone()))
            .collect();
        let names: Vec<_> = config.keys().cloned().collect();
        crate::layers::resolve(&config, &names).expect("layers")
    }

    fn keeps(paths: &[&str]) -> LayerConfig {
        LayerConfig {
            run: Some("true".into()),
            keeps: paths.iter().map(|&path| path.to_owned()).collect(),
            ..LayerConfig::default()
        }
    }

    #[test]
    fn only_layers_that_say_what_they_keep_are_packed() {
        assert!(plan_script(&layers(&[("a", keeps(&[]))])).is_err());
        let script =
            plan_script(&layers(&[("a", keeps(&[])), ("b", keeps(&["x"]))])).expect("script");
        assert!(script.contains("machine-layers/b\""));
        assert!(!script.contains("machine-layers/a\""));
        for path in ["", "$(id)", "a`b", "a\"b", "a\\b", "a\nb"] {
            assert!(
                plan_script(&layers(&[("a", keeps(&[path]))])).is_err(),
                "{path}"
            );
        }
    }

    /// Packs one home directory and unpacks it into the same place, through files in place of links.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pack_brings_everything_back_as_it_was() {
        use std::{
            io::Write as _,
            process::{Command, Stdio},
        };
        let directory = tempfile::tempdir().expect("directory");
        let home = directory.path().join("ho me");
        std::fs::create_dir(&home).expect("home");
        let run = |script: &str, input: &str| {
            let mut child = Command::new("bash")
                .args(["-c", script])
                .env("HOME", &home)
                .env_remove("XDG_STATE_HOME")
                .current_dir(&home)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("bash");
            let _ = child
                .stdin
                .take()
                .expect("input")
                .write_all(input.as_bytes());
            let output = child.wait_with_output().expect("output");
            assert!(output.status.success(), "{script}");
            String::from_utf8(output.stdout).expect("text")
        };
        if answer(&run(&system_script(), ""))
            .expect("answer")
            .trim()
            .is_empty()
        {
            eprintln!("skipped: this system cannot pack");
            return;
        }
        let show = || {
            run(
                "find web tools -printf '%p %y %m %T@ %l %n %s\n' | sort; cat 'web/a b'",
                "",
            )
        };
        run(
            "mkdir -p web/target/tmp web/empty tools .local/state/bcode/machine-layers
            echo text >'web/a b'; ln 'web/a b' web/hard; ln -s 'a b' web/link; echo x >web/-n
            chmod 640 'web/a b'; chmod 700 web/empty; echo big >web/target/tmp/left
            head -c 3000000 /dev/urandom >web/target/big; echo tool >tools/run; chmod +x tools/run
            touch -d '2020-01-02 03:04:05.123456789' web/hard web/empty web/target web; echo key >.local/state/bcode/machine-layers/web",
            "",
        );
        let web = LayerConfig {
            exclude: vec!["target/tmp".into()],
            ..keeps(&["web", "$HOME/tools", "missing"])
        };
        let plan = run(&plan_script(&layers(&[("web", web)])).expect("plan"), "");
        let mut plan = answer(&plan).expect("answer").trim().lines().skip(1);
        let count: usize = plan.next().expect("count").parse().expect("number");
        let paths: Vec<_> = plan.map(str::to_owned).collect();
        assert_eq!((count, paths.len()), (2, 3));
        let links: Vec<_> = (0..count)
            .map(|part| format!("file://{}/{part}", directory.path().display()))
            .collect();
        let bytes = run(&upload_script(), &lines(&links));
        assert!(
            answer(&bytes)
                .expect("bytes")
                .trim()
                .parse::<u64>()
                .expect("number")
                > 3_000_000
        );

        run(
            "rm -r web/target/tmp; touch -d '2020-01-02 03:04:05.123456789' web/target web",
            "",
        );
        let before = show();
        run(
            "echo changed >'web/a b'; echo new >web/new; rm -r tools web/empty .local",
            "",
        );
        run(&unpack_script(&paths), &lines(&links));
        run(
            "while [ -e web/.bcode-replaced ]; do sleep 0.1; done; touch -d '2020-01-02 03:04:05.123456789' web",
            "",
        );
        assert_eq!(show(), before);
        assert_eq!(
            run("cat .local/state/bcode/machine-layers/web", ""),
            "key\n"
        );
    }
}
