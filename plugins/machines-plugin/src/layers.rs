//! Layers: the user's own scripts, each leaving something useful on a machine.
//!
//! What a layer does is its own business. This module orders the wanted ones and runs those the
//! machine does not have. A machine notes each finished layer on its disk, so a copy of it has
//! them too. Nothing here needs more from a provider than a way to run commands.
//!
//! One that was finished before its script changed is outdated, which is not missing: a new machine is
//! used with it at once, unless the user wants to wait. The user is told, and brings it up to date.
use crate::{
    again::WHICH_ONE,
    config::{self, LayerConfig, Outdated},
    packs,
    placement::repository,
    providers::Provider,
    record,
    setup::{login, quote, remote},
    short::gigabytes,
};
use bcode_machine_models::Machine;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    time::Duration,
};

/// Ends the answer of a machine that already had the layer.
const PRESENT: &str = "--- layer present ---";
/// The same for one that was finished before its script changed, and was left as it is.
const OUTDATED: &str = "--- layer outdated ---";
/// Before how much memory there is, in KB, where that ran out.
const SHORT: &str = "--- layer out of memory ";
/// It was cut off so often that it is not begun again by itself.
const CUT_OFF: &str = "--- layer cut off ---";
/// How often in a row that is.
const MOST_CUTS: u32 = 4;
/// The layer failed by itself. Without it, something ended that from outside.
const FAILED: &str = "--- layer failed ---";
/// What a machine notes of its layers.
const SCRIPT: &str = concat!(include_str!("used.sh"), include_str!("layer.sh"));

/// One layer, ready to run.
#[derive(Debug)]
pub struct Layer {
    pub name: String,
    needs: Vec<String>,
    outdated: Option<Outdated>,
    script: Vec<u8>,
    /// Changes with the script and with every layer below it.
    key: String,
    /// The only processors that it works on.
    architecture: Option<String>,
    /// What to clone or update first, and the directory for it. The script runs there.
    repository: Option<(String, String)>,
    /// What to run on every machine, also where the layer already is.
    always: Option<String>,
    keeps: Vec<String>,
    later: Vec<String>,
    /// Paths, as endings, of what is not worth keeping.
    pub exclude: Vec<String>,
}

impl Layer {
    /// Whether a pack can hold everything the layer leaves.
    pub const fn is_packed(&self) -> bool {
        self.repository.is_some() || !self.keeps.is_empty()
    }

    /// What the layer leaves, for the machine's shell to expand between double quotes.
    pub fn keeps(&self) -> Result<Vec<String>, String> {
        let checkout = self.repository.iter().map(|(_, directory)| directory);
        Ok(checkout
            .chain(self.checked(&self.keeps)?)
            .cloned()
            .collect())
    }

    /// The directories among these whose entries a new machine can wait for.
    pub fn later(&self) -> Result<&[String], String> {
        self.checked(&self.later)
    }

    fn checked<'a>(&self, paths: &'a [String]) -> Result<&'a [String], String> {
        let odd = |path: &&String| {
            path.is_empty() || path.contains(['"', '`', '\\', '\n']) || path.contains("$(")
        };
        if let Some(path) = paths.iter().find(odd) {
            return Err(format!(
                "the machine layer {} cannot keep {path:?}",
                self.name
            ));
        }
        Ok(paths)
    }
}

/// Which layers run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Run {
    /// Those the machine does not have.
    Missing,
    /// The same, on a machine that nobody has used yet: checkouts are brought up to date as well.
    New,
    All,
}

/// Why a layer is not there.
#[derive(Debug)]
pub struct Failed {
    pub text: String,
    /// Something ended it from outside, such as a stop of the machine or the end of the connection.
    pub is_cut_off: bool,
}

impl From<Failed> for String {
    fn from(failed: Failed) -> Self {
        failed.text
    }
}

/// What a layer is to do on a machine.
#[derive(Clone, Copy)]
struct Step {
    run: Run,
    /// One that is outdated stays for now.
    leaves: bool,
    /// Something that it needs is outdated itself, so that it runs once more after that.
    on_outdated: bool,
    /// Its checkout is of another repository.
    is_other: bool,
}

/// The named layers and everything they need, each once and after what it needs.
pub fn resolve(
    config: &BTreeMap<String, LayerConfig>,
    names: &[String],
) -> Result<Vec<Layer>, String> {
    let mut layers = Vec::new();
    for name in names {
        visit(config, name, &mut BTreeSet::new(), &mut layers)?;
    }
    Ok(layers)
}

fn visit<'a>(
    config: &'a BTreeMap<String, LayerConfig>,
    name: &'a str,
    open: &mut BTreeSet<&'a str>,
    done: &mut Vec<Layer>,
) -> Result<(), String> {
    if done.iter().any(|layer| layer.name == name) {
        return Ok(());
    }
    let layer = config
        .get(name)
        .ok_or_else(|| format!("no machine layer is called {name}"))?;
    crate::cli::check_name(name).map_err(|_| format!("{name} cannot be the name of a layer"))?;
    if !open.insert(name) {
        return Err(format!("the machine layer {name} needs itself"));
    }
    for needed in &layer.needs {
        visit(config, needed, open, done)?;
    }
    open.remove(name);
    let script = script(name, layer)?;
    let mut digest = Sha256::new();
    for needed in &layer.needs {
        if let Some(below) = done.iter().find(|layer| layer.name == *needed) {
            digest.update(&below.key);
        }
    }
    digest.update(&script);
    let repository = match &layer.repository {
        Some(address) => {
            digest.update([0]);
            digest.update(address);
            Some((address.clone(), checkout(name, address)?))
        }
        None => None,
    };
    let mut key = String::new();
    for byte in digest.finalize() {
        let _ = write!(key, "{byte:02x}");
    }
    done.push(Layer {
        name: name.to_owned(),
        needs: layer.needs.clone(),
        outdated: layer.outdated,
        script,
        key,
        architecture: architecture(name, layer)?,
        repository,
        always: layer.always.clone(),
        keeps: layer.keeps.clone(),
        later: layer.later.clone(),
        exclude: layer.exclude.clone(),
    });
    Ok(())
}

/// The processors of a layer, by the name that Linux has for them.
fn architecture(name: &str, layer: &LayerConfig) -> Result<Option<String>, String> {
    let Some(told) = &layer.architecture else {
        return Ok(None);
    };
    let word = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_';
    if told.is_empty() || !told.bytes().all(word) {
        return Err(format!(
            "the machine layer {name} has an `architecture` that is none, such as `x86_64`"
        ));
    }
    Ok(Some(crate::placement::size::architecture(told).to_owned()))
}

/// The processors that these layers need together, with the first layer that does.
pub fn needed_architecture(layers: &[Layer]) -> Result<Option<(&str, &str)>, String> {
    let mut needed = None;
    for layer in layers {
        let Some(its) = layer.architecture.as_deref() else {
            continue;
        };
        match needed {
            None => needed = Some((&*layer.name, its)),
            Some((_, same)) if same == its => {}
            Some((other, others)) => {
                return Err(format!(
                    "no machine can have both layers: {other} is for {others}, and {} is for {its}",
                    layer.name
                ));
            }
        }
    }
    Ok(needed)
}

fn script(name: &str, layer: &LayerConfig) -> Result<Vec<u8>, String> {
    match (&layer.run, &layer.script) {
        (Some(run), None) => Ok(run.clone().into_bytes()),
        (None, Some(path)) => {
            let path = config::local_path(path)?;
            std::fs::read(&path)
                .map_err(|error| format!("could not read {}: {error}", path.display()))
        }
        // The checkout may be all there is to it.
        (None, None) if layer.repository.is_some() => Ok(Vec::new()),
        _ => Err(format!(
            "the machine layer {name} takes either `run` or `script`"
        )),
    }
}

/// The directory Git would choose for a repository.
pub fn checkout_name(address: &str) -> Option<String> {
    let directory = address.trim_end_matches('/');
    let directory = directory.rsplit(['/', ':']).next().unwrap_or_default();
    let directory = directory.strip_suffix(".git").unwrap_or(directory);
    let plain = !directory.starts_with(['.', '-'])
        && !directory.is_empty()
        && directory
            .chars()
            .all(|letter| letter.is_ascii_alphanumeric() || "-_.".contains(letter));
    (plain && !address.starts_with('-')).then(|| directory.to_owned())
}

fn checkout(name: &str, address: &str) -> Result<String, String> {
    checkout_name(address)
        .ok_or_else(|| format!("the machine layer {name} has no usable `repository` address"))
}

/// How often to say that a layer still runs. It may print nothing for long.
const STILL: Duration = Duration::from_mins(2);

/// Wait for something, and tell each time that so much time has passed, with the minutes until then.
async fn told_while<T>(
    what: impl Future<Output = T>,
    every: Duration,
    mut tell: impl FnMut(u64),
) -> T {
    let begun = tokio::time::Instant::now();
    let mut what = std::pin::pin!(what);
    loop {
        match tokio::time::timeout(every, &mut what).await {
            Ok(done) => return done,
            Err(_) => tell(begun.elapsed().as_secs() / 60),
        }
    }
}

/// What happens with each of these layers where it is outdated. One that has to be current needs those
/// below it current too.
fn on_outdated(layers: &[Layer], general: Outdated) -> BTreeMap<&str, Outdated> {
    let mut all = BTreeMap::new();
    let mut waits = BTreeSet::new();
    for layer in layers.iter().rev() {
        let does = if waits.contains(&*layer.name) {
            Outdated::Wait
        } else {
            layer.outdated.unwrap_or(general)
        };
        if does == Outdated::Wait {
            waits.extend(layer.needs.iter().map(String::as_str));
        }
        all.insert(&*layer.name, does);
    }
    all
}

/// Run the layers in order, also those that are outdated. What they print is shown.
pub async fn apply(
    provider: &Provider<'_>,
    machine: &Machine,
    layers: &[Layer],
    run: Run,
) -> Result<(), Failed> {
    let general = Outdated::Wait;
    let each = layers.iter().map(|layer| (&*layer.name, general)).collect();
    apply_each(provider, machine, layers, run, &each)
        .await
        .map(drop)
}

/// Run the layers that a new machine does not have, and those that are outdated where the user wants to
/// wait for them. The others that are outdated are noted, and the user is told.
pub async fn apply_new(
    provider: &Provider<'_>,
    machine: &Machine,
    layers: &[Layer],
    general: Outdated,
) -> Result<(), Failed> {
    let each = on_outdated(layers, general);
    let left = apply_each(provider, machine, layers, Run::New, &each).await?;
    note_outdated(provider, machine, |outdated| *outdated = left);
    if let Some(told) = outdated_of(provider, machine) {
        eprintln!("{}: {told}", machine.name);
    }
    Ok(())
}

/// Change which layers a machine that has a record is noted to have outdated.
fn note_outdated(
    provider: &Provider<'_>,
    machine: &Machine,
    change: impl FnOnce(&mut Vec<String>),
) {
    let Some(mut record) = record::load(&provider.info.provider_id, machine) else {
        return;
    };
    let before = record.outdated_layers.clone();
    change(&mut record.outdated_layers);
    if record.outdated_layers != before
        && let Err(error) = record::save(provider, machine, &record)
    {
        eprintln!("{}: {error}", machine.name);
    }
}

/// Which layers of a machine are outdated and what helps, in one sentence.
pub fn outdated_of(provider: &Provider<'_>, machine: &Machine) -> Option<String> {
    let layers = record::load(&provider.info.provider_id, machine)?.outdated_layers;
    let which = match &layers[..] {
        [] => return None,
        [one] => format!("the layer {one} is outdated"),
        [first @ .., last] => format!("the layers {} and {last} are outdated", first.join(", ")),
    };
    Some(format!(
        "{which}; `bcode machine apply {} --with {}` brings that up to date",
        machine.name,
        layers.join(" --with ")
    ))
}

/// Whether the checkout of a layer is of another repository than the layer by now, if there is one.
async fn is_other(
    provider: &Provider<'_>,
    machine: &Machine,
    layer: &Layer,
) -> Result<Option<bool>, String> {
    let Some((address, directory)) = &layer.repository else {
        return Ok(None);
    };
    let directory = quote(directory);
    let origin = format!(
        "[ ! -e {directory}/.git ] || git -C {directory} remote get-url origin 2>/dev/null || :"
    );
    let origin = remote(provider, machine, &login(&origin), &[]).await?;
    let origin = origin
        .lines()
        .next_back()
        .filter(|origin| !origin.is_empty());
    Ok(
        origin.map(|origin| match (repository(origin), repository(address)) {
            (Some(one), Some(other)) => one != other,
            _ => origin != address,
        }),
    )
}

async fn apply_each(
    provider: &Provider<'_>,
    machine: &Machine,
    layers: &[Layer],
    run: Run,
    each: &BTreeMap<&str, Outdated>,
) -> Result<Vec<String>, Failed> {
    let mut left = Vec::new();
    for (at, layer) in layers.iter().enumerate() {
        let name = &layer.name;
        let does = each.get(&**name).copied().unwrap_or_default();
        let failed = |why: String, is_cut_off| Failed {
            text: format!("the layer {name} did not finish: {why}"),
            is_cut_off,
        };
        let is_other = is_other(provider, machine, layer).await;
        let is_other = is_other.map_err(|error| failed(error, false))?;
        // Nobody can use one whose checkout is gone or of another repository.
        let is_there = layer.repository.is_none() || is_other == Some(false);
        let step = Step {
            run,
            leaves: does != Outdated::Wait && is_there,
            on_outdated: layer.needs.iter().any(|it| left.contains(it)),
            is_other: is_other == Some(true),
        };
        let told = format!("layer {name} ({} of {})", at + 1, layers.len());
        eprintln!("{}: {told}", machine.name);
        let command = login(&answered(&command(layer, step)));
        let ran = remote(provider, machine, &command, &layer.script);
        let output = told_while(ran, STILL, |minutes| {
            eprintln!("{}: {told} still runs, for {minutes} minutes", machine.name);
        })
        .await;
        let output = output.map_err(|error| failed(error, true))?;
        let said = output.trim_end().lines().next_back().unwrap_or_default();
        if let Some(memory) = said.strip_prefix(SHORT) {
            let memory = memory.trim().parse().unwrap_or_default();
            return Err(failed(short_of(provider, machine, memory), false));
        }
        if said.ends_with(CUT_OFF) {
            let why = "it was cut off four times in a row, by a stop of the machine, the end of the \
                       connection or something that killed all of it, which a lack of memory can do. \
                       It is not tried again by itself";
            return Err(failed(why.to_owned(), false));
        }
        if said.ends_with(FAILED) {
            let why = format!("a command failed on {}", machine.name);
            return Err(failed(why, false));
        }
        if said.ends_with(OUTDATED) || step.on_outdated && !said.ends_with(PRESENT) {
            left.push(name.clone());
            continue;
        }
        if said.ends_with(PRESENT) {
            eprintln!("{}: layer {name} is already there", machine.name);
        }
        note_outdated(provider, machine, |outdated| {
            outdated.retain(|it| it != name);
        });
    }
    Ok(left)
}

/// Says that memory ran out where there are so many KB of it, and what helps.
fn short_of(provider: &Provider<'_>, machine: &Machine, memory: u64) -> String {
    let name = &machine.name;
    #[allow(clippy::cast_precision_loss)] // It is shown with one decimal place.
    let has = match memory {
        0 => String::new(),
        _ => format!(", which has {}", gigabytes(memory as f64 * 1024.0)),
    };
    let helps = if provider.info.existing {
        String::new()
    } else {
        format!(
            " `bcode machine size {name} SIZE` gives it more, and `bcode machine size {name}` shows \
             the sizes."
        )
    };
    format!(
        "memory ran out on {name}{has}. It is not tried again until the machine has more memory.{helps}"
    )
}

/// Say how a layer ended, unless a signal of somebody else ended it.
fn answered(command: &str) -> String {
    format!(
        "(\n{command}\n)\nended=$?\ncase $ended in\n0) ;;\n129 | 130 | 143) exit \"$ended\" ;;\n\
         *) echo '{FAILED}' ;;\nesac"
    )
}

/// Clone a repository or bring its checkout up to date, and go there.
fn checked_out(address: &str, directory: &str, is_other: bool) -> String {
    let pull = if is_other {
        // Nothing has changed there when that fails.
        r#"git -C "$at" pull -q --ff-only "$from" HEAD </dev/null >&2 &&
        git -C "$at" remote set-url origin "$from" || {
        echo "~/$at there is of another repository, and what $from has does not follow on it" >&2
        exit 1; }"#
    } else {
        r#"git -C "$at" pull -q --ff-only </dev/null >&2 || exit 1"#
    };
    format!(
        r"export GIT_TERMINAL_PROMPT=0
at={directory} from={address}
if [ -e {directory}/.git ]; then {pull}
else git clone -q -- {address} {directory} </dev/null >&2 || exit 1; fi
cd {directory} || exit 1
",
        address = quote(address),
        directory = quote(directory),
    )
}

/// Run the script that is given unless its key is noted, and note it once it succeeded.
fn command(layer: &Layer, step: Step) -> String {
    let checkout = layer.repository.as_ref();
    let checkout = checkout.map_or_else(String::new, |(address, directory)| {
        checked_out(address, directory, step.is_other)
    });
    let suits = layer.architecture.as_ref().map_or_else(String::new, |its| {
        format!(
            r#"has=$(uname -m)
case $has in arm64) has=aarch64 ;; amd64) has=x86_64 ;; esac
if [ "$has" != {its} ]; then
    echo "the layer {name} is for {its}, and this machine has $has" >&2; exit 1; fi
"#,
            name = layer.name,
        )
    });
    let always = layer.always.as_ref().map_or_else(String::new, |always| {
        format!(
            "(cd && exec sh -ec {}) </dev/null >&2 || exit 1\n",
            quote(always)
        )
    });
    let update = match &layer.repository {
        // What is there still works when this fails.
        Some((_, directory)) if step.run == Run::New => format!(
            "GIT_TERMINAL_PROMPT=0 git -C {} pull -q --ff-only </dev/null >&2 ||
    echo 'the checkout stays at an earlier commit' >&2; ",
            quote(directory)
        ),
        _ => String::new(),
    };
    let leaves = if step.leaves { "" } else { "false && " };
    let again = if step.run == Run::All {
        "false && "
    } else {
        ""
    };
    // Whoever asks for it by a command has it begin once more.
    let counts = if step.run == Run::New {
        "count_cuts"
    } else {
        "cuts=0"
    };
    let key = &layer.key;
    let done = if step.on_outdated {
        format!("was {key}")
    } else {
        key.clone()
    };
    format!(
        r#"{WHICH_ONE}name={name} key={key}
{SCRIPT}
{suits}{always}while :; do
    noted=$(cat "$notes/$name" 2>/dev/null)
    if {again}[ "$noted" = {key} ]; then {update}
        echo '{PRESENT}'; exit 0; fi
    # Two of them at once would be in each other's way.
    is_running || break
    sleep 2
done
case $noted in '' | 'partial '*) ;; *)
    if {again}{leaves}:; then {update}
        echo '{OUTDATED}'; exit 0; fi ;;
esac
if {again}ran_out; then echo "{SHORT}$had"; exit 0; fi
{counts}
if [ "$cuts" -ge {MOST_CUTS} ]; then echo '{CUT_OFF}'; exit 0; fi
{arrived}
mkdir -p "$notes" && script=$(mktemp "$notes/.run.XXXXXX") || exit 1
trap 'rm -f "$script"' EXIT
cat >"$script" && chmod 700 "$script" && had=$(memory) && before=$(killed) || exit 1
note_try running || exit 1
(
cd || exit 1
{checkout}echo 'partial {key}' >"$notes/$name" || exit 1
case "$(head -n 1 "$script")" in
'#!'*) "$script" </dev/null >&2 ;;
*) sh -e "$script" </dev/null >&2 ;;
esac
)
ended=$?
case $ended in
0) ;;
# Something ended it from outside, such as a stop of the machine. It stays noted as one that runs.
129 | 130 | 143) exit "$ended" ;;
*)
    if is_more "$(killed)" "$before"; then note_try memory; echo "{SHORT}$had"; exit 0; fi
    rm -f "$try"; exit 1 ;;
esac
echo '{done}' >"$notes/$name" && rm -f "$try"
"#,
        name = quote(&layer.name),
        arrived = packs::arrived(),
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_long_step_is_told_now_and_then() {
        let mut told = 0;
        let long = tokio::time::sleep(Duration::from_millis(500));
        told_while(long, Duration::from_millis(50), |_| told += 1).await;
        assert!(told > 1, "{told}");
        told_while(async {}, Duration::from_millis(50), |_| {
            panic!("it is done")
        })
        .await;
    }

    use std::{
        io::Write as _,
        path::Path,
        process::{Command, Output, Stdio},
    };

    fn config(layers: &[(&str, &[&str], &str)]) -> BTreeMap<String, LayerConfig> {
        layers
            .iter()
            .map(|(name, needs, run)| {
                let layer = LayerConfig {
                    needs: needs.iter().map(|&need| need.to_owned()).collect(),
                    run: Some((*run).to_owned()),
                    ..LayerConfig::default()
                };
                ((*name).to_owned(), layer)
            })
            .collect()
    }

    fn resolved(
        config: &BTreeMap<String, LayerConfig>,
        names: &[&str],
    ) -> Result<Vec<Layer>, String> {
        let names: Vec<_> = names.iter().map(|&name| name.to_owned()).collect();
        resolve(config, &names)
    }

    #[test]
    fn layers_come_once_and_after_what_they_need() {
        let config = config(&[
            ("api", &["tools"], "api"),
            ("tools", &[], "tools"),
            ("web", &["tools", "api"], "web"),
        ]);
        let layers = resolved(&config, &["web", "api"]).expect("layers");
        let names: Vec<_> = layers.iter().map(|layer| &*layer.name).collect();
        assert_eq!(names, ["tools", "api", "web"]);
        assert!(resolved(&config, &[]).expect("none").is_empty());
    }

    #[test]
    fn mistakes_show_before_anything_runs() {
        let mut config = config(&[("a", &["b"], ""), ("b", &["a"], ""), ("../x", &[], "")]);
        config.insert("empty".into(), LayerConfig::default());
        let unreadable = LayerConfig {
            script: Some("/does/not/exist".into()),
            ..LayerConfig::default()
        };
        config.insert("unreadable".into(), unreadable);
        for name in ["a", "missing", "../x", "empty", "unreadable"] {
            assert!(resolved(&config, &[name]).is_err(), "{name}");
        }
    }

    #[test]
    fn a_change_below_a_layer_changes_it_too() {
        let key = |tools: &str| {
            let config = config(&[("tools", &[], tools), ("web", &["tools"], "web")]);
            let mut layers = resolved(&config, &["web"]).expect("layers");
            layers.pop().expect("web").key
        };
        assert_eq!(key("one"), key("one"));
        assert_ne!(key("one"), key("two"));
    }

    fn run(home: &Path, layer: &Layer) -> Output {
        run_as(home, layer, Run::Missing, false)
    }

    fn run_as(home: &Path, layer: &Layer, run: Run, leaves: bool) -> Output {
        use std::os::unix::process::CommandExt as _;
        let step = Step {
            run,
            leaves,
            on_outdated: false,
            is_other: false,
        };
        let mut child = Command::new("sh")
            .args(["-c", &login(&command(layer, step))])
            .env("HOME", home)
            .env("SHELL", "/bin/sh")
            .env("BCODE_PROC", home.join("proc"))
            .env("BCODE_CGROUP", home.join("proc"))
            .env_remove("XDG_STATE_HOME")
            // A layer can end all of it.
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("shell");
        let mut input = child.stdin.take().expect("input");
        // One that is already there does not read its script.
        let _ = input.write_all(&layer.script);
        drop(input);
        child.wait_with_output().expect("output")
    }

    #[test]
    fn a_finished_layer_is_skipped_until_it_changes() {
        let home = tempfile::tempdir().expect("home");
        let runs = || std::fs::read_to_string(home.path().join("runs")).unwrap_or_default();
        let layer = |script: &str| {
            resolved(&config(&[("web", &[], script)]), &["web"])
                .expect("layers")
                .remove(0)
        };
        let one = layer("echo one >>runs; echo shown");
        let output = run(home.path(), &one);
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "");
        assert!(String::from_utf8_lossy(&output.stderr).contains("shown"));
        let output = run(home.path(), &one);
        assert!(String::from_utf8_lossy(&output.stdout).contains(PRESENT));
        assert_eq!(runs(), "one\n");

        // The script may choose its interpreter.
        let two = layer("#!/usr/bin/env bash\nwords=(two); echo \"${words[0]}\" >>runs");
        assert!(run(home.path(), &two).status.success());
        assert_eq!(runs(), "one\ntwo\n");

        // One that fails, at any line, is not noted, and neither is what it replaced.
        let broken = layer("echo broken >>runs\nfalse\necho not reached >>runs");
        assert!(!run(home.path(), &broken).status.success());
        assert!(!run(home.path(), &broken).status.success());
        assert!(run(home.path(), &two).status.success());
        assert_eq!(runs(), "one\ntwo\nbroken\nbroken\ntwo\n");
        let notes = home.path().join(".local/state/bcode/machine-layers");
        assert_eq!(std::fs::read_dir(notes).expect("notes").count(), 1);
    }

    #[test]
    fn an_outdated_layer_can_stay_until_another_script_has_begun() {
        let home = tempfile::tempdir().expect("home");
        let runs = || std::fs::read_to_string(home.path().join("runs")).unwrap_or_default();
        let layer = |script: &str| {
            resolved(&config(&[("web", &[], script)]), &["web"])
                .expect("layers")
                .remove(0)
        };
        let is_left = |layer: &Layer| {
            let output = run_as(home.path(), layer, Run::New, true);
            String::from_utf8_lossy(&output.stdout).contains(OUTDATED)
        };
        // One that failed was never finished.
        for _ in 0..2 {
            assert!(!is_left(&layer("echo zero >>runs; exit 1")));
        }
        assert!(!is_left(&layer("echo one >>runs")));
        assert!(is_left(&layer("echo two >>runs")));
        assert_eq!(runs(), "zero\nzero\none\n");
        // What the older script left may be gone once the next one failed or was killed, also with `apply`.
        for end in ["exit 1", "kill -KILL $PPID; kill -KILL $$"] {
            assert!(!is_left(&layer("echo one >>runs")));
            let broken = layer(&format!("echo three >>runs; {end}"));
            assert!(!run(home.path(), &broken).status.success());
            assert!(!is_left(&layer("echo four >>runs")));
            assert!(is_left(&layer("echo five >>runs")));
            assert!(run(home.path(), &layer("echo one >>runs")).status.success());
        }
        assert_eq!(runs().matches("four").count(), 2);
        assert!(!runs().contains("five"));
    }

    #[test]
    fn memory_ran_out_only_for_a_layer_that_was_watched_to_its_end() {
        for (end, ran_out) in [
            // As a build tool does whose compiler was killed, or killed itself.
            ("exit 1", true),
            ("kill -KILL $$", true),
            // Somebody ends it, or the machine stops, with or without who watches it.
            ("kill -TERM $$", false),
            ("kill -KILL 0", false),
            ("kill -TERM 0; sleep 9", false),
        ] {
            let home = tempfile::tempdir().expect("home");
            let proc = home.path().join("proc");
            std::fs::create_dir(&proc).expect("proc");
            std::fs::write(proc.join("meminfo"), "MemTotal: 8000000 kB\n").expect("meminfo");
            std::fs::write(proc.join("vmstat"), "oom_kill 0\n").expect("vmstat");
            let script = format!("echo ran >>ran; echo \"oom_kill 1\" >proc/vmstat; {end}");
            let layer = resolved(&config(&[("web", &[], &script)]), &["web"])
                .expect("layers")
                .remove(0);
            for _ in 0..2 {
                std::fs::write(proc.join("vmstat"), "oom_kill 0\n").expect("vmstat");
                let output = run(home.path(), &layer);
                let said = String::from_utf8_lossy(&output.stdout);
                assert_eq!(said.contains(SHORT), ran_out, "{end}: {said}");
            }
            let ran = std::fs::read_to_string(home.path().join("ran")).expect("ran");
            assert_eq!(ran.lines().count(), if ran_out { 1 } else { 2 }, "{end}");
        }
    }

    #[test]
    fn a_layer_that_is_cut_off_four_times_in_a_row_waits_until_somebody_asks_for_it() {
        let home = tempfile::tempdir().expect("home");
        let runs = || std::fs::read_to_string(home.path().join("runs")).unwrap_or_default();
        let layer = |more: &str| {
            let run = format!("echo ran >>runs; . \"$HOME/end\"{more}");
            resolved(&config(&[("web", &[], &run)]), &["web"])
                .expect("layers")
                .remove(0)
        };
        let waits = |layer: &Layer, run| {
            let output = run_as(home.path(), layer, run, true);
            String::from_utf8_lossy(&output.stdout).contains(CUT_OFF)
        };
        let ends = |how: &str| std::fs::write(home.path().join("end"), how).expect("end");
        let all = "kill -KILL 0";
        // One that ends by itself, well or not, sets that back.
        for how in [all, "kill -TERM $$", all, "exit 1", all, all, all, all] {
            ends(how);
            assert!(!waits(&layer(""), Run::New), "{how}");
        }
        for _ in 0..2 {
            assert!(waits(&layer(""), Run::New));
        }
        assert_eq!(runs().lines().count(), 8);
        // It is begun for whoever asks for it, and counted anew.
        assert!(!waits(&layer(""), Run::Missing));
        for _ in 0..3 {
            assert!(!waits(&layer(""), Run::New));
        }
        assert!(waits(&layer(""), Run::New));
        // Another script has nothing to do with that.
        assert!(!waits(&layer("; :"), Run::New));
        assert_eq!(runs().lines().count(), 13);
    }

    #[test]
    fn what_has_to_be_current_needs_the_layers_below_it_current_too() {
        let mut config = config(&[
            ("base", &[], ""),
            ("tools", &["base"], ""),
            ("web", &["tools"], ""),
            ("api", &["tools"], ""),
        ]);
        let mut does = |web, general| {
            config.get_mut("web").expect("web").outdated = web;
            let layers = resolved(&config, &["web", "api"]).expect("layers");
            let all = on_outdated(&layers, general);
            ["base", "tools", "web", "api"].map(|name| all[name])
        };
        let (wait, keep) = (Outdated::Wait, Outdated::Keep);
        assert_eq!(does(None, keep), [keep; 4]);
        assert_eq!(does(Some(wait), keep), [wait, wait, wait, keep]);
        assert_eq!(does(Some(keep), wait), [wait, wait, keep, wait]);
    }

    #[test]
    fn some_of_a_layer_can_run_on_every_machine() {
        let home = tempfile::tempdir().expect("home");
        let layer = LayerConfig {
            always: Some("echo always >>runs".into()),
            run: Some("echo once >>runs".into()),
            ..LayerConfig::default()
        };
        let layer = resolved(&[("web".to_owned(), layer)].into(), &["web"])
            .expect("layers")
            .remove(0);
        for _ in 0..2 {
            assert!(run(home.path(), &layer).status.success());
        }
        let runs = std::fs::read_to_string(home.path().join("runs")).expect("runs");
        assert_eq!(runs, "always\nonce\nalways\n");
    }

    #[test]
    fn a_layer_for_another_processor_is_refused_before_it_does_anything() {
        let home = tempfile::tempdir().expect("home");
        let layer = |name: &str, architecture: &str| {
            let layer = LayerConfig {
                architecture: Some(architecture.to_owned()),
                always: Some("echo always >>runs".into()),
                run: Some("echo once >>runs".into()),
                ..LayerConfig::default()
            };
            (name.to_owned(), layer)
        };
        let config: BTreeMap<_, _> = [
            layer("here", std::env::consts::ARCH),
            layer("arm", "arm64"),
            layer("arms", "aarch64"),
            layer("intel", "amd64"),
            layer("other", "riscv64"),
            layer("odd", "$(reboot)"),
        ]
        .into();
        let other = resolved(&config, &["other"]).expect("layer").remove(0);
        let output = run(home.path(), &other);
        assert!(!output.status.success());
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(said.contains("the layer other is for riscv64, and this machine has"));
        assert!(!home.path().join("runs").exists());
        let here = resolved(&config, &["here"]).expect("layer").remove(0);
        assert!(run(home.path(), &here).status.success());

        resolved(&config, &["odd"]).expect_err("no processor");
        let arms = resolved(&config, &["arm", "arms"]).expect("layers");
        let needed = needed_architecture(&arms).expect("the same");
        assert_eq!(needed, Some(("arm", "aarch64")));
        let both = resolved(&config, &["arm", "intel"]).expect("layers");
        let error = needed_architecture(&both).expect_err("both");
        assert!(error.contains("arm is for aarch64, and intel is for x86_64"));
    }

    #[test]
    fn a_repository_is_cloned_then_updated_and_built_in_place() {
        let home = tempfile::tempdir().expect("home");
        let git = |script: &str| {
            let status = Command::new("sh")
                .args(["-ec", script])
                .env("HOME", home.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .current_dir(home.path())
                .status()
                .expect("git");
            assert!(status.success(), "{script}");
        };
        git(
            "git config --global user.name me; git config --global user.email me@example.com
            git init -q origin/web.git 2>/dev/null; cd origin/web.git; echo 1 >version
            git add version; git commit -qm one",
        );
        let address = home
            .path()
            .join("origin/web.git")
            .to_string_lossy()
            .into_owned();
        let layer = |run: Option<&str>| {
            let layer = LayerConfig {
                repository: Some(address.clone()),
                run: run.map(str::to_owned),
                ..LayerConfig::default()
            };
            resolved(&[("web".to_owned(), layer)].into(), &["web"])
                .expect("layers")
                .remove(0)
        };
        let built = || std::fs::read_to_string(home.path().join("web/built")).unwrap_or_default();
        assert!(run(home.path(), &layer(None)).status.success());
        assert!(home.path().join("web/version").exists() && built().is_empty());
        assert!(
            run(home.path(), &layer(Some("cp version built")))
                .status
                .success()
        );
        assert_eq!(built(), "1\n");
        git("cd origin/web.git; echo 2 >version; git commit -qam two");
        assert!(
            run(home.path(), &layer(Some("cp version built ")))
                .status
                .success()
        );
        assert_eq!(built(), "2\n");
    }

    #[test]
    fn a_checkout_is_named_after_its_repository() {
        for address in [
            "https://github.com/me/web",
            "https://github.com/me/web.git/",
            "git@github.com:me/web.git",
            "host:web",
        ] {
            assert_eq!(checkout("a", address).as_deref(), Ok("web"), "{address}");
        }
        for address in ["", "https://host/..", "--upload-pack=x/web", "me/a b"] {
            assert!(checkout("a", address).is_err(), "{address}");
        }
    }
}
