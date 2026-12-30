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
    /// Parts that no pack holds: those whose upload began and may not have ended, and those of
    /// replaced packs that are still to be deleted.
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
            return Err("unpacking needs bash, curl, flock, zstd and GNU tar there".to_owned());
        }
        let Some(pack) = self.index.systems.get(system) else {
            eprintln!("{}: nothing is packed for {system}", machine.name);
            return Ok(false);
        };
        eprintln!("{}: unpacking {} MB", machine.name, pack.bytes / 1_000_000);
        if let Some(later) = &pack.later {
            let megabytes = later.bytes / 1_000_000;
            eprintln!(
                "{}: {megabytes} MB more arrive when it is ready",
                machine.name
            );
        }
        let names = pack.parts.names(&self.set);
        let links = self.store.links(names, false, LINKS_LAST).await?;
        let command = login(&bash(&unpack_script(pack)));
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
        let mut pack = planned(plan, new_id()?, &provider.info.provider_id)
            .ok_or("the machine's layers cannot be packed")?;
        let parts = &pack.parts;
        eprintln!("{}: packing {}", machine.name, pack.paths.join(", "));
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
            &login(&bash(&upload_script(pack.first()))),
            lines(&links).as_bytes(),
        )
        .await?;
        let sizes: Vec<u64> = answer(&output)?
            .split_whitespace()
            .filter_map(|bytes| bytes.parse().ok())
            .collect();
        let &[bytes, later] = &sizes[..] else {
            return Err("unexpected output from the machine".to_owned());
        };
        pack.bytes = bytes;
        if let Some(part) = &mut pack.later {
            part.bytes = later;
        }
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
        eprintln!(
            "{}: packed {} MB",
            machine.name,
            (bytes + later) / 1_000_000
        );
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
    for tool in curl flock zstd xargs; do command -v "$tool" >/dev/null || return 0; done
    case "$(tar --version 2>/dev/null)" in *'GNU tar'*) ;; *) return 0 ;; esac
    (. /etc/os-release && echo "$(uname -s) $(uname -m) ${ID:-} ${VERSION_ID:-} $HOME")
}
"#;

fn system_script() -> String {
    format!("{SYSTEM}\necho '{MARK}'; system")
}

/// List what to pack, in parts, and answer with what `planned` reads.
fn plan_script(layers: &[Layer]) -> Result<String, String> {
    let mut keep = String::new();
    let mut skip = String::new();
    for layer in layers {
        for path in layer.keeps()? {
            let _ = writeln!(keep, "keep \"{path}\"");
        }
        for path in layer.later()? {
            let _ = writeln!(keep, "keep \"{path}\" later");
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
{arrived}
work="$HOME/.cache/bcode-pack"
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
const ARRIVING: &str = "${XDG_STATE_HOME:-$HOME/.local/state}/bcode/arriving";

/// Shell command that waits until all of a pack is there.
pub fn arrived() -> String {
    format!("if [ -e \"{ARRIVING}\" ]; then flock -s \"{ARRIVING}\" true || true; fi")
}

const PACK_PART: &str = r#"
part() {
    set -euo pipefail
    file=$1.tar.zst
    tar --format=posix --pax-option=delete=atime,delete=ctime --no-recursion -C / -cf - \
        --verbatim-files-from --no-unquote -T "lists/$1" | zstd -q -3 --long=27 -f -o "$file"
    for wait in 1 5 20 0; do
        if sed -n "$((10#$1))s/.*/url = \"&\"/p" links | curl -q -fsS -K - -T "$file" -o /dev/null; then
            stat -c "$1 %s" "$file" >>sizes; rm "$file"; return
        fi
        sleep "$wait"
    done
    exit 255
}
"#;

/// Pack and send each part to its link, which are the lines of standard input. Answer with the size
/// of the first ones and that of those after them.
fn upload_script(first: usize) -> String {
    format!(
        r#"set -euo pipefail
cd "$HOME/.cache/bcode-pack"; cat >links; rm -f sizes
{PACK_PART}
export -f part
ls lists | xargs -P "$(nproc)" -I{{}} bash -c 'part "$1"' _ {{}}
echo '{MARK}'; awk '{{ all[$1 > {first}] += $2 }} END {{ printf "%.0f %.0f\n", all[0], all[1] }}' sizes
cd; rm -rf "$HOME/.cache/bcode-pack"
"#
    )
}

const UNPACK_PART: &str = r#"
part() {
    set -euo pipefail
    for wait in 1 5 20 0; do
        if sed -n "$((10#$1))s/.*/url = \"&\"/p" links | curl -q -fsS -K - |
            zstd -q -dc | tar --no-same-owner -xpf - -C "$root" \
            --transform 's,\(/bcode/machine-layers/\)\([^/]*\)$,\1.arrives.\2,rSH'; then return; fi
        sleep "$wait"
    done
    exit 255
}
"#;

/// Where the notes of finished layers are. Until all of a pack is there they have another name, as a layer
/// that is noted is used.
const NOTES: &str = "/bcode/machine-layers/";

/// Put the pack in place of what the machine has at its paths. The links are standard input.
fn unpack_script(pack: &Pack) -> String {
    let mut clear = String::new();
    for path in &pack.paths {
        let _ = writeln!(clear, "clear {}", quote(path));
    }
    let mut arrive = String::new();
    for path in pack.later.iter().flat_map(|later| &later.paths) {
        let _ = writeln!(arrive, "    arrive {}", quote(path));
    }
    let mut note = String::new();
    for (directory, name) in pack.paths.iter().filter_map(|path| path.split_once(NOTES)) {
        let at = |name: &str| quote(&format!("{directory}{NOTES}{name}"));
        let _ = writeln!(
            note,
            "mv -f {} {}",
            at(&format!(".arrives.{name}")),
            at(name)
        );
    }
    let first = pack.first();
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
export root=/
# The last of these parts completes the others.
parts() {{
    seq -f %04g "$1" $(($2 - 1)) | xargs -P $((2 * $(nproc))) -I{{}} bash -c 'part "$1"' _ {{}}
    part "$(printf %04d "$2")"
}}
export -f parts
parts 1 {first}
{note}# An entry appears as a whole, and never in place of one that was made here in the meantime.
arrive() {{
    [ -d "${{1%/*}}" ] && [ -d "$root$1" ] || return 0
    mkdir -p "$1"
    find "$root$1" -mindepth 1 -maxdepth 1 -print0 | while IFS= read -r -d '' entry; do
        mv -nT -- "$entry" "$1/${{entry##*/}}" || true
    done
}}
later() {{
    set -euo pipefail
    trap 'cd; rm -rf "$work" "$arriving"' EXIT
    export root=$work/later
    mkdir "$root"
    parts {next} "$(wc -l <links)"
{arrive}}}
export work
export -f arrive later
if [ "$(wc -l <links)" -gt {first} ]; then
    export arriving="{ARRIVING}"
    mkdir -p "${{arriving%/*}}"
    # Held until that process ends, however it does.
    exec {{lock}}>"$arriving"; flock "$lock"
    nohup nice bash -c later </dev/null >/dev/null 2>&1 &
    exec {{lock}}>&-
else
    cd; rm -rf "$work"
fi
echo '{MARK}'
"#,
        next = first + 1,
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
            let later = LayerConfig {
                later: vec![path.to_owned()],
                ..keeps(&["x"])
            };
            for layer in [keeps(&[path]), later] {
                assert!(plan_script(&layers(&[("a", layer)])).is_err(), "{path}");
            }
        }
    }

    /// What a script prints there, which has to succeed.
    #[cfg(target_os = "linux")]
    fn bash_in(home: &std::path::Path, script: &str, input: &str) -> String {
        use std::{
            io::Write as _,
            process::{Command, Stdio},
        };
        let mut child = Command::new("bash")
            .args(["-c", script])
            .env("HOME", home)
            .env_remove("XDG_STATE_HOME")
            .current_dir(home)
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
    }

    /// Packs one home directory and unpacks it into the same place, through files in place of links.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pack_brings_everything_back_as_it_was() {
        let directory = tempfile::tempdir().expect("directory");
        let home = directory.path().join("ho me");
        std::fs::create_dir(&home).expect("home");
        let run = |script: &str, input: &str| bash_in(&home, script, input);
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
            "mkdir -p web/target/tmp web/empty tools 'web/state [1]'/{one,two,three} .local/state/bcode/machine-layers
            echo text >'web/a b'; ln 'web/a b' web/hard; ln -s 'a b' web/link; echo x >web/-n
            chmod 640 'web/a b'; chmod 700 web/empty; echo big >web/target/tmp/left
            head -c 3000000 /dev/urandom >web/target/big; echo tool >tools/run; chmod +x tools/run
            for state in one two three; do echo $state >\"web/state [1]/$state/file\"; done
            touch -d '2020-01-02 03:04:05.123456789' web/hard web/empty web/target web; echo key >.local/state/bcode/machine-layers/web",
            "",
        );
        let web = LayerConfig {
            exclude: vec!["target/tmp".into()],
            later: vec!["web/state [1]".into(), "web/nothing".into()],
            ..keeps(&["web", "$HOME/tools", "missing"])
        };
        let plan = run(&plan_script(&layers(&[("web", web)])).expect("plan"), "");
        let plan = answer(&plan).expect("answer").trim().lines().skip(1);
        let pack = planned(plan, String::new(), "").expect("pack");
        assert_eq!(
            (pack.first(), pack.parts.count, pack.paths.len()),
            (2, 4, 3)
        );
        let links: Vec<_> = (0..pack.parts.count)
            .map(|part| format!("file://{}/{part}", directory.path().display()))
            .collect();
        let bytes = run(&upload_script(pack.first()), &lines(&links));
        let bytes = answer(&bytes).expect("bytes").trim();
        let (bytes, later) = bytes.split_once(' ').expect("both");
        assert!(bytes.parse::<u64>().expect("number") > 3_000_000);
        assert!((1..100_000).contains(&later.parse::<u64>().expect("number")));

        run(
            "rm -r web/target/tmp; touch -d '2020-01-02 03:04:05.123456789' web/target web",
            "",
        );
        let before = show();
        run(
            "echo changed >'web/a b'; echo new >web/new; rm -r tools web/empty .local",
            "",
        );
        // What came with a part of the pack is no layer, also when a part never arrives.
        let mut broken = links.clone();
        broken[1] += ".missing";
        let unpack = unpack_script(&pack).replace("for wait in 1 5 20 0", "for wait in 0");
        let unpack = format!("(\n{unpack}\n) && exit 1; ls -A .local/state/bcode/machine-layers");
        assert_eq!(run(&unpack, &lines(&broken)), ".arrives.web\n");
        // As if the machine was used before the rest arrived.
        let unpack = unpack_script(&pack).replace(
            "    mkdir \"$root\"\n",
            "    sleep 1; mkdir \"$root\"; mkdir -p \"$HOME/web/state [1]/two\"; echo made >\"$HOME/web/state [1]/two/new\"\n",
        );
        run(&unpack, &lines(&links));
        run(
            &format!(
                "{}
                [ ! -e .cache/bcode-pack ] || exit 1
                for _ in $(seq 600); do [ -e web/.bcode-replaced ] || break; sleep 0.1; done
                touch -d '2020-01-02 03:04:05.123456789' web",
                arrived()
            ),
            "",
        );
        let rest = |all: &str| -> Vec<String> {
            let kept = all.lines().filter(|line| !line.contains("/state [1]"));
            kept.map(str::to_owned).collect()
        };
        assert_eq!(rest(&show()), rest(&before));
        assert_eq!(run("cat web/state*/*/*", ""), "one\nthree\nmade\n");
        assert_eq!(
            run("cat .local/state/bcode/machine-layers/web", ""),
            "key\n"
        );
    }
}
