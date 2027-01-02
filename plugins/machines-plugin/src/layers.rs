//! Layers: the user's own scripts, each leaving something useful on a machine.
//!
//! What a layer does is its own business. This module orders the wanted ones and runs those the
//! machine does not have. A machine notes each finished layer on its disk, so a copy of it has
//! them too. Nothing here needs more from a provider than a way to run commands.
use crate::{
    config::{self, LayerConfig, Outdated},
    packs,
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
/// Ends the answer of a machine whose restored layer is outdated but verified usable.
const STALE_USABLE: &str = "--- layer stale usable ---";

/// Before how much memory there is, in KB, where that ran out.
const SHORT: &str = "--- layer out of memory ";
/// Ends the answer when the layer failed, and nobody ended it from outside.
const FAILED: &str = "--- layer failed ---";
const SCRIPT: &str = concat!(include_str!("used.sh"), include_str!("layer.sh"));

/// One layer, ready to run.
#[derive(Clone, Debug)]
pub struct Layer {
    needs: Vec<String>,
    /// Current keys of `needs` in order, used to derive actual keys when a dependency stays stale.
    dep_keys: Vec<String>,
    build_input: Option<String>,
    outdated: Option<Outdated>,
    pub name: String,
    script: Vec<u8>,
    /// Changes with the script and with every layer below it.
    key: String,
    /// The only processors that it works on.
    architecture: Option<String>,
    /// What to clone or update first, and the directory for it. The script runs there.
    repository: Option<(String, String)>,
    rebuild_revision: Option<String>,
    /// What to run on every machine, also where the layer already is.
    always: Option<String>,
    verify: Option<String>,
    keeps: Vec<String>,
    later: Vec<String>,
    /// Paths, as endings, of what is not worth keeping.
    pub exclude: Vec<String>,
}

impl Layer {
    pub(crate) fn key(&self) -> &str {
        &self.key
    }
    pub(crate) fn needs(&self) -> &[String] {
        &self.needs
    }
    pub(crate) fn revision(&self) -> Option<&str> {
        self.rebuild_revision.as_deref()
    }
    pub(crate) fn build_input(&self) -> Option<&str> {
        self.build_input.as_deref()
    }
    pub(crate) fn architecture(&self) -> Option<&str> {
        self.architecture.as_deref()
    }
    pub(crate) const fn has_repository(&self) -> bool {
        self.repository.is_some()
    }
    pub(crate) fn repository(&self) -> Option<(&str, &str)> {
        self.repository
            .as_ref()
            .map(|(address, directory)| (address.as_str(), directory.as_str()))
    }

    /// Completion key to write after a build. Uses the actual dependency keys present
    /// on the machine so building against a stale dependency never marks this layer current.
    fn note_key(&self, actual_keys: &BTreeMap<&str, String>) -> String {
        if self.needs.is_empty() {
            return self.key.clone();
        }
        let mut any_stale = false;
        let keys: Vec<&str> = self
            .needs
            .iter()
            .zip(&self.dep_keys)
            .map(|(need, expected)| match actual_keys.get(need.as_str()) {
                Some(actual) if actual != expected => {
                    any_stale = true;
                    actual.as_str()
                }
                _ => expected.as_str(),
            })
            .collect();
        if !any_stale {
            return self.key.clone();
        }
        compute_key(
            keys,
            &self.script,
            self.repository
                .as_ref()
                .map(|(address, _)| address.as_str()),
        )
    }

    /// Archive rules matter even when the script and its completion note are unchanged.
    pub(crate) fn recipe(&self) -> String {
        let data = serde_json::to_vec(&(
            self.key(),
            &self.needs,
            &self.architecture,
            &self.always,
            &self.keeps,
            &self.later,
            &self.exclude,
        ))
        .expect("strings serialize");
        let mut fingerprint = String::with_capacity(64);
        for byte in Sha256::digest(data) {
            let _ = write!(fingerprint, "{byte:02x}");
        }
        fingerprint
    }

    pub(crate) fn reuse_check(&self, id: &str) -> String {
        let mut check = format!(
            r#"set -e
cd
notes="${{XDG_STATE_HOME:-$HOME/.local/state}}/bcode/machine-layers"
test "$(cat "$notes"/{name})" = {key}
test "$(cat "$notes"/{name}.build)" = {id}
"#,
            name = quote(&self.name),
            key = self.key,
            id = quote(id)
        );
        if let Some(value) = &self.build_input {
            let _ = writeln!(check, "export BCODE_LAYER_INPUT={}", quote(value));
        }
        if let Some(always) = &self.always {
            let _ = writeln!(check, "sh -ec {} </dev/null >&2", quote(always));
        }
        if let Some((_, dir)) = &self.repository {
            let _ = writeln!(check, "cd {}", quote(dir));
            if let Some(pin) = self.revision() {
                let _ = writeln!(
                    check,
                    "git diff --quiet HEAD -- && test \"$(git rev-parse HEAD)\" = {} || exit 1",
                    quote(&pin.to_ascii_lowercase())
                );
            }
        }
        if let Some(test) = &self.verify {
            let _ = writeln!(check, "sh -ec {} </dev/null >&2", quote(test));
        }
        check.push_str("echo 'verified layer'");
        login(&check)
    }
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
    let dep_keys: Vec<String> = layer
        .needs
        .iter()
        .filter_map(|needed| {
            done.iter()
                .find(|layer| layer.name == *needed)
                .map(|below| below.key.clone())
        })
        .collect();
    let repository = match &layer.repository {
        Some(address) => Some((address.clone(), checkout(name, address)?)),
        None => None,
    };
    if let Some(pin) = &layer.rebuild_revision
        && (repository.is_none() || pin.len() != 40 || !pin.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(format!(
            "layer {name}: rebuild_revision needs a repository and full commit SHA"
        ));
    }
    let key = compute_key(
        dep_keys.iter().map(String::as_str),
        &script,
        repository.as_ref().map(|(address, _)| address.as_str()),
    );
    done.push(Layer {
        needs: layer.needs.clone(),
        dep_keys,
        build_input: layer.build_input.clone(),
        outdated: layer.outdated,
        name: name.to_owned(),
        script,
        key,
        architecture: architecture(name, layer)?,
        repository,
        always: layer.always.clone(),
        rebuild_revision: layer.rebuild_revision.clone(),
        verify: layer.verify.clone(),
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

/// Which of these layers are not used where they are outdated, but run. What such a layer needs has to be
/// current too, as has all of `current`.
fn to_be_current<'l>(
    layers: &'l [Layer],
    general: Outdated,
    current: &'l BTreeSet<String>,
) -> BTreeSet<&'l str> {
    let mut all: BTreeSet<_> = current.iter().map(String::as_str).collect();
    for layer in layers.iter().rev() {
        if all.contains(&*layer.name) || layer.outdated.unwrap_or(general) == Outdated::Wait {
            all.insert(&layer.name);
            all.extend(layer.needs.iter().map(String::as_str));
        }
    }
    all
}

/// Run the layers in order. What they print is shown.
pub async fn apply(
    provider: &Provider<'_>,
    machine: &Machine,
    layers: &[Layer],
    run: Run,
) -> Result<(), String> {
    apply_with(provider, machine, layers, run, Outdated::default()).await
}

/// The same, with what happens with outdated ones on a new machine. Where one fails on them, they are
/// brought up to date after all, and it runs once more.
pub async fn apply_with(
    provider: &Provider<'_>,
    machine: &Machine,
    layers: &[Layer],
    run: Run,
    general: Outdated,
) -> Result<(), String> {
    let mut current = BTreeSet::new();
    let outdated = loop {
        let runs = to_be_current(layers, general, &current);
        match apply_each(provider, machine, layers, run, &runs).await {
            Ok(outdated) => break outdated,
            Err(Failed { text, needs }) if run == Run::New && !needs.is_empty() => {
                eprintln!(
                    "{}: {text}. What it needs is outdated, and is brought up to date first: {}",
                    machine.name,
                    needs.join(", ")
                );
                current.extend(needs);
            }
            Err(failed) => return Err(failed.text),
        }
    };
    note_outdated(provider, machine, layers, outdated);
    Ok(())
}

/// Why a layer is not there.
struct Failed {
    text: String,
    /// What it needs and is outdated, when it failed by itself.
    needs: Vec<String>,
}

/// Run the layers, and return which are outdated after that.
async fn apply_each(
    provider: &Provider<'_>,
    machine: &Machine,
    layers: &[Layer],
    run: Run,
    to_be_current: &BTreeSet<&str>,
) -> Result<Vec<String>, Failed> {
    let mut rebuilt = BTreeSet::new();
    let mut actual_keys: BTreeMap<&str, String> = BTreeMap::new();
    let mut outdated = Vec::new();
    for (at, layer) in layers.iter().enumerate() {
        let name = &layer.name;
        let step = format!("layer {name} ({} of {})", at + 1, layers.len());
        eprintln!("{}: {step}", machine.name);
        let allow_stale = run == Run::New
            && !to_be_current.contains(name.as_str())
            && !layer
                .needs
                .iter()
                .any(|need| rebuilt.contains(need.as_str()));
        let note_key = layer.note_key(&actual_keys);
        let failed = |why: String| Failed {
            text: format!("the layer {name} did not finish: {why}"),
            needs: Vec::new(),
        };
        let command = command_with(layer, run, allow_stale, &note_key);
        let command = login(&answered(&command));
        let ran = remote(provider, machine, &command, &layer.script);
        let output = told_while(ran, STILL, |minutes| {
            eprintln!("{}: {step} still runs, for {minutes} minutes", machine.name);
        })
        .await
        .map_err(failed)?;
        // A login shell may print something before it, without a line break.
        let last = output.trim_end().lines().next_back().unwrap_or_default();
        if last.ends_with(FAILED) {
            let is_outdated = |need: &&String| outdated.contains(*need);
            return Err(Failed {
                needs: layer.needs.iter().filter(is_outdated).cloned().collect(),
                ..failed(format!("a command failed on {}", machine.name))
            });
        } else if let Some((_, memory)) = last.split_once(SHORT) {
            let memory = memory.parse().unwrap_or_default();
            return Err(failed(short_of(provider, machine, name, memory)));
        } else if last.ends_with(PRESENT) {
            eprintln!("{}: layer {name} is already there", machine.name);
            actual_keys.insert(name.as_str(), layer.key.clone());
        } else if let Some(existing_key) = stale_usable_key(last) {
            eprintln!(
                "{}: layer {name} is outdated but usable; keeping restored build (run `bcode machine apply {} --with {name}` to rebuild)",
                machine.name, machine.name
            );
            actual_keys.insert(name.as_str(), existing_key.to_owned());
        } else {
            if note_key != layer.key {
                eprintln!(
                    "{}: layer {name} was built against outdated dependencies; run `bcode machine apply {} --with {name}` after updating them",
                    machine.name, machine.name
                );
            }
            rebuilt.insert(name.as_str());
            actual_keys.insert(name.as_str(), note_key);
        }
        if actual_keys[&**name] != layer.key {
            outdated.push(name.clone());
        }
    }
    Ok(outdated)
}

/// Note which of these layers a machine that has a record has outdated.
fn note_outdated(provider: &Provider<'_>, machine: &Machine, layers: &[Layer], now: Vec<String>) {
    let Some(mut record) = record::load(&provider.info.provider_id, machine) else {
        return;
    };
    let before = record.outdated_layers.clone();
    let is_here = |name: &String| layers.iter().any(|layer| layer.name == *name);
    record.outdated_layers.retain(|name| !is_here(name));
    record.outdated_layers.extend(now);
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

/// Says that memory ran out for a layer where there are so many KB of it, and what helps.
fn short_of(provider: &Provider<'_>, machine: &Machine, layer: &str, memory: u64) -> String {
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
        "memory ran out on {name}{has}. It is not tried again until the machine has more memory.\
         {helps} `bcode machine apply {name} --with {layer} --again` tries it with what it has"
    )
}

/// Say when a layer failed, unless a signal of somebody else ended it.
fn answered(command: &str) -> String {
    format!(
        "(\n{command}\n)\nended=$?\ncase $ended in\n0) ;;\n129 | 130 | 143) exit \"$ended\" ;;\n\
         *) echo '{FAILED}' ;;\nesac"
    )
}

fn compute_key<'a>(
    dep_keys: impl IntoIterator<Item = &'a str>,
    script: &[u8],
    repository: Option<&str>,
) -> String {
    let mut digest = Sha256::new();
    for dep in dep_keys {
        digest.update(dep);
    }
    digest.update(script);
    if let Some(address) = repository {
        digest.update([0]);
        digest.update(address);
    }
    let mut key = String::with_capacity(64);
    for byte in digest.finalize() {
        let _ = write!(key, "{byte:02x}");
    }
    key
}

fn stale_usable_key(last: &str) -> Option<&str> {
    let (_, key) = last.split_once(STALE_USABLE)?;
    let key = key.strip_prefix(' ')?;
    (key.len() == 64 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then_some(key)
}

/// Normalize a Git repository address for remote comparison (strip trailing `/` and `.git`).
#[must_use]
pub fn normalized_repository(address: &str) -> &str {
    let trimmed = address.trim_end_matches('/');
    trimmed
        .strip_suffix(".git")
        .unwrap_or(trimmed)
        .trim_end_matches('/')
}

const GIT_CFG_ONE: &str = r#"git_cfg_one() {
    _rc=0
    _raw=$( _e=0; "$@" 2>/dev/null || _e=$?; printf x; exit "$_e" ) || _rc=$?
    if [ "$_rc" -ne 0 ]; then return "$_rc"; fi
    _raw=${_raw%x}
    case $_raw in
    *'
') _raw=${_raw%'
'} ;;
    *) return 2 ;;
    esac
    case $_raw in
    *'
'*) return 2 ;;
    esac
    _val=$_raw
}
"#;

fn origin_matches_shell(directory: &str, address: &str, report_error: bool) -> String {
    let dir = quote(directory);
    let expected = quote(normalized_repository(address));
    let err = |msg: String| {
        if report_error {
            format!("echo {} >&2; ", quote(&msg))
        } else {
            String::new()
        }
    };
    let missing_err = err(format!("the checkout {directory} has no origin remote"));
    let mismatch_err = err(format!(
        "the checkout {directory} has a different origin than configured"
    ));
    let remote_err = err(format!(
        "the checkout {directory} tracks a remote other than origin"
    ));
    format!(
        r#"{GIT_CFG_ONE}[ -d {dir} ] && [ ! -L {dir} ] && [ -d {dir}/.git ] && [ ! -L {dir}/.git ] || {{ {missing_err}exit 1; }}
[ -f {dir}/.git/config ] && [ ! -L {dir}/.git/config ] || {{ {mismatch_err}exit 1; }}
[ -f {dir}/.git/HEAD ] && [ ! -L {dir}/.git/HEAD ] || {{ {mismatch_err}exit 1; }}
[ ! -e {dir}/.git/config.worktree ] && [ ! -L {dir}/.git/config.worktree ] || {{ {mismatch_err}exit 1; }}
[ ! -e {dir}/.git/commondir ] && [ ! -L {dir}/.git/commondir ] || {{ {mismatch_err}exit 1; }}
[ ! -e {dir}/.git/gitdir ] && [ ! -L {dir}/.git/gitdir ] || {{ {mismatch_err}exit 1; }}
case {dir} in /*) cfg={dir}/.git/config ;; *) cfg=$PWD/{dir}/.git/config ;; esac
local_keys=$(GIT_DIR=/dev/null GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -C / config --file "$cfg" --no-includes --name-only --list 2>/dev/null) || {{ {mismatch_err}exit 1; }}
if ! printf '%s\n' "$local_keys" | {{ bad=0; while IFS= read -r key; do
    case $key in
    include.*|includeif.*|extensions.worktreeconfig|core.worktree|url.*.insteadof|url.*.pushinsteadof) bad=1 ;;
    esac
done; exit "$bad"; }}; then {mismatch_err}exit 1; fi
rc=0
git_cfg_one env GIT_DIR=/dev/null GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -C / config --file "$cfg" --no-includes --get-all remote.origin.url || rc=$?
if [ "$rc" -eq 1 ]; then {missing_err}exit 1; fi
if [ "$rc" -ne 0 ]; then {mismatch_err}exit 1; fi
actual_origin=$_val
norm_origin=$actual_origin
while :; do
    case $norm_origin in
    */) norm_origin=${{norm_origin%/}} ;;
    *) break ;;
    esac
done
norm_origin=${{norm_origin%.git}}
while :; do
    case $norm_origin in
    */) norm_origin=${{norm_origin%/}} ;;
    *) break ;;
    esac
done
if [ "$norm_origin" != {expected} ]; then {mismatch_err}exit 1; fi
[ "$(git -C {dir} rev-parse --is-inside-work-tree 2>/dev/null)" = true ] || {{ {mismatch_err}exit 1; }}
[ "$(git -C {dir} rev-parse --git-dir 2>/dev/null)" = .git ] || {{ {mismatch_err}exit 1; }}
git_cfg_one git -C {dir} config --get-all remote.origin.url || {{ {mismatch_err}exit 1; }}
if [ "$_val" != "$actual_origin" ]; then {mismatch_err}exit 1; fi
upstream_merge=
rc=0
head_ref=$(git -C {dir} symbolic-ref --quiet HEAD 2>/dev/null) || rc=$?
if [ "$rc" -eq 0 ]; then
    case $head_ref in
    refs/heads/?*) current_branch=${{head_ref#refs/heads/}} ;;
    *) {remote_err}exit 1 ;;
    esac
    rc=0
    git_cfg_one git -C {dir} config --get-all "branch.$current_branch.remote" || rc=$?
    if [ "$rc" -eq 0 ]; then
        if [ "$_val" != origin ]; then {remote_err}exit 1; fi
    elif [ "$rc" -ne 1 ]; then
        {mismatch_err}exit 1
    fi
    merge_rc=0
    git_cfg_one git -C {dir} config --get-all "branch.$current_branch.merge" || merge_rc=$?
    if [ "$merge_rc" -eq 0 ]; then
        if [ "$rc" -ne 0 ]; then {remote_err}exit 1; fi
        upstream_merge=$_val
        case $upstream_merge in
        refs/heads/?*) ;;
        *) {remote_err}exit 1 ;;
        esac
    elif [ "$merge_rc" -ne 1 ]; then
        {mismatch_err}exit 1
    fi
elif [ "$rc" -eq 1 ]; then
    git -C {dir} rev-parse --verify -q HEAD >/dev/null 2>&1 || {{ {mismatch_err}exit 1; }}
else
    {mismatch_err}exit 1
fi
"#
    )
}

/// Clone a repository. One that is cut off is not taken for the checkout.
fn clone_shell(address: &str, directory: &str) -> String {
    let (address, new) = (quote(address), quote(&format!("{directory}.bcode-new")));
    let directory = quote(directory);
    format!(
        "{{ [ ! -d {directory} ] || rmdir {directory}; }} && rm -rf {new} &&
    git clone -q -- {address} {new} </dev/null >&2 && mv {new} {directory} || exit 1"
    )
}

fn checkout_shell(layer: &Layer, run: Run) -> String {
    layer
        .repository
        .as_ref()
        .map_or_else(String::new, |(address, directory)| {
            let origin_check = origin_matches_shell(directory, address, true);
            let no_upstream_err = quote(&format!(
                "the checkout {directory} has no tracking branch on origin"
            ));
            if let (Run::All, Some(pin)) = (run, &layer.rebuild_revision) {
                // Keep the tracking branch for machines restored from this pack. Only move
                // a clean branch whose commits are all present upstream.
                return format!(
                    r#"export GIT_TERMINAL_PROMPT=0
if [ ! -e {directory}/.git ] && [ ! -L {directory}/.git ] && [ ! -L {directory} ]; then {clone}
else
{origin_check}[ -n "$upstream_merge" ] || {{ echo {no_upstream_err} >&2; exit 1; }}
fi
cd {directory} && git diff --quiet HEAD -- && git fetch -q origin </dev/null >&2 &&
    git merge-base --is-ancestor HEAD '@{{upstream}}' &&
    git merge-base --is-ancestor {pin} '@{{upstream}}' &&
    git reset -q --keep {pin} && test "$(git rev-parse HEAD)" = {pin} || exit 1
"#,
                    clone = clone_shell(address, directory),
                    directory = quote(directory),
                    pin = pin.to_ascii_lowercase(),
                );
            }
            format!(
                r#"export GIT_TERMINAL_PROMPT=0
if [ -e {directory}/.git ] || [ -L {directory}/.git ] || [ -L {directory} ]; then
{origin_check}[ -n "$upstream_merge" ] || {{ echo {no_upstream_err} >&2; exit 1; }}
git -C {directory} pull -q --ff-only origin "$upstream_merge" </dev/null >&2 || exit 1
else {clone}; fi
cd {directory} || exit 1
"#,
                clone = clone_shell(address, directory),
                directory = quote(directory),
            )
        })
}

/// Build a usability check for a layer that finished earlier with a different script or
/// dependency key. Leaves the stale completion note untouched when usable; fails closed
/// whenever any kept output, repository origin, or `verify` check is missing or broken.
fn stale_usable_check(layer: &Layer, update: &str) -> Option<String> {
    if layer.verify.is_none() && !layer.is_packed() {
        return None;
    }
    let keeps = layer.keeps().ok()?;
    if keeps
        .iter()
        .any(|path| path.contains(['[', ']', '(', ')', '=', '\0', '\r']))
    {
        return None;
    }
    let mut check = String::from(
        r#"if (
    [ -f "$note" ] && [ ! -L "$note" ] || exit 1
    existing=$(cat "$note" 2>/dev/null) || exit 1
    case $existing in *[!0-9a-f]*) exit 1 ;; esac
    [ "${#existing}" -eq 64 ] || exit 1
"#,
    );
    if let Some((address, directory)) = &layer.repository {
        let origin = origin_matches_shell(directory, address, false);
        let _ = write!(check, "    cd || exit 1\n{origin}");
        if !update.is_empty() {
            let _ = writeln!(check, "    (cd && {update}true)");
        }
    }
    check.push_str(
        r#"    check_keep() {
        p=$1
        [ -n "$p" ] || return 1
        case $p in /*) ;; *) p=$HOME/$p ;; esac
        [ -e "$p" ] && [ -r "$p" ]
    }
"#,
    );
    for path in &keeps {
        let _ = writeln!(check, "    check_keep \"{path}\" || exit 1");
    }
    if let Some(verify) = &layer.verify {
        if let Some(value) = &layer.build_input {
            let _ = writeln!(check, "    export BCODE_LAYER_INPUT={}", quote(value));
        }
        if let Some((_, directory)) = &layer.repository {
            let _ = writeln!(check, "    cd && cd {} || exit 1", quote(directory));
        } else {
            check.push_str("    cd || exit 1\n");
        }
        let _ = writeln!(
            check,
            "    sh -ec {} </dev/null >&2 || exit 1",
            quote(verify)
        );
    }
    let _ = write!(
        check,
        r#"); then
    existing=$(cat "$note" 2>/dev/null)
    echo '{STALE_USABLE}'" $existing"; exit 0
fi
"#
    );
    Some(check)
}

#[cfg(test)]
fn command(layer: &Layer, run: Run) -> String {
    command_with(layer, run, run == Run::New, &layer.key)
}

/// Run the script on standard input unless its key is noted, and note it once it succeeded.
fn command_with(layer: &Layer, run: Run, allow_stale: bool, note_key: &str) -> String {
    let checkout = checkout_shell(layer, run);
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
    let verify = layer.verify.as_ref().map_or_else(String::new, |check| {
        format!("sh -ec {} </dev/null >&2 || exit 1\n", quote(check))
    });
    let update = match &layer.repository {
        // What is there still works when this fails.
        Some((_, directory)) if run == Run::New => format!(
            "if [ -n \"$upstream_merge\" ]; then GIT_TERMINAL_PROMPT=0 git -C {} pull -q --ff-only origin \"$upstream_merge\" </dev/null >&2 ||
    echo 'the checkout stays at an earlier commit' >&2; else echo 'the checkout stays at an earlier commit' >&2; fi; ",
            quote(directory)
        ),
        _ => String::new(),
    };
    let present_update = match &layer.repository {
        Some((address, directory)) if run == Run::New => {
            let origin = origin_matches_shell(directory, address, false);
            format!(
                "if (cd && {origin}{update}true); then :; else echo 'the checkout stays at an earlier commit' >&2; fi; "
            )
        }
        _ => String::new(),
    };
    let stale_usable = if allow_stale && run == Run::New {
        stale_usable_check(layer, &update).unwrap_or_default()
    } else {
        String::new()
    };
    // Nobody can use a layer without its checkout.
    let is_there = layer.repository.as_ref().map_or_else(String::new, |it| {
        format!("[ -e \"$HOME\"/{}/.git ] && ", quote(&it.1))
    });
    let again = if run == Run::All { "false && " } else { "" };
    // What the layer starts does not hold the lock, as it may stay.
    format!(
        r#"{suits}{identity}name={name} key={key}
{SCRIPT}
alone
(
notes="${{XDG_STATE_HOME:-$HOME/.local/state}}/bcode/machine-layers"
mkdir -p "$notes" && active=$(mktemp "$notes/.active-$$.XXXXXX") || exit 1
script=
trap 'rm -f "$active"; if [ -n "$script" ]; then rm -f "$script"; fi' EXIT
printf '%s\n%s\n' "$name" "$(which_one $$)" >"$active" || exit 1
{always}note="$notes/$name"
if {again}{is_there}[ "$(cat "$note" 2>/dev/null)" = {key} ]; then {present_update}
    echo '{PRESENT}'; exit 0; fi
{stale_usable}if {again}is_short; then echo "{SHORT}$had"; exit 0; fi
{arrived}
before=$(killed)
rm -f "$note" "$note.build" && script=$(mktemp "$notes/.run.XXXXXX") || exit 1
cat >"$script" && chmod 700 "$script" && cd || exit 1
{checkout}{input}case "$(head -n 1 "$script")" in
'#!'*) "$script" </dev/null >&2 ;;
*) sh -e "$script" </dev/null >&2 ;;
esac
ended=$?
if ran_short "$ended" "$before"; then echo "{SHORT}$had"; exit 0; fi
[ "$ended" = 0 ] || exit "$ended"
{verify}echo {note_key} >"$note" && rm -f "$short"
) 9>&-
"#,
        name = quote(&layer.name),
        input = layer
            .build_input
            .as_deref()
            .map_or_else(String::new, |value| format!(
                "export BCODE_LAYER_INPUT={}\n",
                quote(value)
            )),
        identity = crate::again::WHICH_ONE,
        arrived = packs::arrived(),
        key = layer.key,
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
        run_mode(home, layer, Run::Missing)
    }

    fn run_mode(home: &Path, layer: &Layer, mode: Run) -> Output {
        use std::os::unix::process::CommandExt as _;
        let mut child = Command::new("sh")
            .args(["-c", &login(&command(layer, mode))])
            .env("BCODE_PROC", home.join("proc"))
            .env("BCODE_CGROUP", home.join("proc"))
            // A layer can end all of it.
            .process_group(0)
            .env("HOME", home)
            .env("SHELL", "/bin/sh")
            .env_remove("XDG_STATE_HOME")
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
    fn verification_gates_the_completion_marker_without_changing_the_build_key() {
        let home = tempfile::tempdir().unwrap();
        let mut layers = config(&[("app", &[], "echo built >result")]);
        let plain = resolved(&layers, &["app"]).unwrap().remove(0);
        layers.get_mut("app").unwrap().verify = Some("test -e ready".into());
        let checked = resolved(&layers, &["app"]).unwrap().remove(0);
        assert_eq!(plain.key, checked.key);
        assert!(!run(home.path(), &checked).status.success());
        std::fs::write(home.path().join("ready"), "").unwrap();
        let retry = run(home.path(), &checked);
        assert!(retry.status.success());
        assert!(!String::from_utf8_lossy(&retry.stdout).contains(PRESENT));
        assert!(String::from_utf8_lossy(&run(home.path(), &plain).stdout).contains(PRESENT));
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

    #[cfg(target_os = "linux")]
    #[test]
    fn commands_at_the_same_time_run_a_layer_once() {
        let home = tempfile::tempdir().expect("home");
        // What it leaves running is in nobody's way.
        let config = config(&[("web", &[], "echo ran >>ran; sleep 1; sleep 60 >&- 2>&- &")]);
        let layer = resolved(&config, &["web"]).expect("layers").remove(0);
        let begun = std::time::Instant::now();
        let present = std::thread::scope(|scope| {
            [(); 3]
                .map(|()| scope.spawn(|| run(home.path(), &layer).stdout))
                .map(|one| String::from_utf8(one.join().expect("run")).expect("text"))
                .iter()
                .filter(|said| said.contains(PRESENT))
                .count()
        });
        let ran = std::fs::read_to_string(home.path().join("ran")).expect("ran");
        assert_eq!((&*ran, present), ("ran\n", 2));
        assert!(begun.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn memory_ran_out_only_for_a_script_that_failed_by_itself() {
        for (end, ran_out) in [
            // As a build tool does whose compiler was killed, or killed itself.
            ("exit 1", true),
            ("kill -KILL $$", true),
            // Somebody ends it, or the machine stops.
            ("kill -TERM $$", false),
            ("kill -KILL 0", false),
        ] {
            let home = tempfile::tempdir().expect("home");
            let proc = home.path().join("proc");
            std::fs::create_dir(&proc).expect("proc");
            std::fs::write(proc.join("meminfo"), "MemTotal: 8000000 kB\n").expect("meminfo");
            let script = format!("echo ran >>ran; echo \"oom_kill 1\" >proc/vmstat; {end}");
            let layer = resolved(&config(&[("web", &[], &script)]), &["web"])
                .expect("layers")
                .remove(0);
            let is_short = |mode| {
                std::fs::write(proc.join("vmstat"), "oom_kill 0\n").expect("vmstat");
                let output = run_mode(home.path(), &layer, mode);
                String::from_utf8_lossy(&output.stdout).contains(&format!("{SHORT}8000000"))
            };
            assert_eq!([(); 2].map(|()| is_short(Run::New)), [ran_out; 2], "{end}");
            let ran = || std::fs::read_to_string(home.path().join("ran")).expect("ran");
            assert_eq!(ran().lines().count(), if ran_out { 1 } else { 2 }, "{end}");
            // The user may want it all the same.
            assert_eq!(is_short(Run::All), ran_out, "{end}");
            assert_eq!(ran().lines().count(), if ran_out { 2 } else { 3 }, "{end}");
        }
    }

    #[test]
    fn a_layer_without_its_whole_checkout_runs() {
        let home = tempfile::tempdir().expect("home");
        let address = init_origin_repo(home.path(), "origin/app.git");
        let layer = LayerConfig {
            repository: Some(address),
            run: Some("echo ran >>../ran".into()),
            ..LayerConfig::default()
        };
        let layer = tool_layer(layer);
        // The machine stops in the middle of the first clone.
        let shim =
            "mkdir bin; printf '#!/bin/sh\ncase \" $* \" in *\" clone \"*) [ -e cloned ] || {
            touch cloned; for to; do :; done; %s init -q \"$to\"; kill -KILL 0; } ;; esac
            exec %s \"$@\"\n' \"$(command -v git)\" \"$(command -v git)\" >bin/git
            chmod +x bin/git; echo 'PATH=$HOME/bin:$PATH' >.profile";
        let status = Command::new("sh")
            .args(["-ec", shim])
            .current_dir(home.path())
            .status();
        assert!(status.expect("sh").success());
        assert!(!run(home.path(), &layer).status.success());
        let ran = || std::fs::read_to_string(home.path().join("ran")).unwrap_or_default();
        assert_eq!(ran(), "");
        assert!(run(home.path(), &layer).status.success());
        assert_eq!(ran(), "ran\n");

        // It is of no use without, though it was finished.
        std::fs::remove_dir_all(home.path().join("app")).expect("checkout");
        assert!(run(home.path(), &layer).status.success());
        assert_eq!(ran(), "ran\nran\n");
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
        let mut pinned = layer(Some("cp version built "));
        let first = Command::new("git")
            .args(["rev-parse", "HEAD~1"])
            .current_dir(home.path().join("web"))
            .output()
            .unwrap();
        pinned.rebuild_revision = Some(String::from_utf8(first.stdout).unwrap().trim().to_owned());
        for _ in 0..2 {
            assert!(run_mode(home.path(), &pinned, Run::All).status.success());
            assert_eq!(built(), "1\n");
        }
        git(
            "cd web; test -n \"$(git branch --show-current)\"; git pull --ff-only -q; grep -q 2 version; echo dirty >version",
        );
        assert!(!run_mode(home.path(), &pinned, Run::All).status.success());
        git("grep -q dirty web/version");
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

    fn init_origin_repo_with_content(home: &Path, relative: &str, content: &str) -> String {
        let status = Command::new("sh")
            .args([
                "-ec",
                &format!(
                    "git config --global user.name me; git config --global user.email me@example.com
                    git init -q {relative} 2>/dev/null; cd {relative}; printf '%s\\n' {content} >version
                    git add version; git commit -qm one",
                    content = quote(content)
                ),
            ])
            .env("HOME", home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home)
            .status()
            .expect("git");
        assert!(status.success(), "{relative}");
        home.join(relative).to_string_lossy().into_owned()
    }

    fn init_origin_repo(home: &Path, relative: &str) -> String {
        init_origin_repo_with_content(home, relative, "1")
    }

    fn pair_layers(address: &str, base_script: &str, app_script: &str) -> Vec<Layer> {
        let mut map = BTreeMap::new();
        map.insert(
            "base".to_owned(),
            LayerConfig {
                run: Some(base_script.to_owned()),
                always: Some("echo base-always >>always.log".into()),
                verify: Some("test -x \"$HOME/.local/bin/base-tool\"".into()),
                keeps: vec![".local/bin/base-tool".into()],
                ..LayerConfig::default()
            },
        );
        map.insert(
            "app".to_owned(),
            LayerConfig {
                needs: vec!["base".into()],
                repository: Some(address.to_owned()),
                run: Some(app_script.to_owned()),
                always: Some("echo app-always >>always.log".into()),
                verify: Some("\"$HOME/.local/bin/app\" | grep -q '^v1$'".into()),
                keeps: vec![".local/bin/app".into()],
                ..LayerConfig::default()
            },
        );
        resolved(&map, &["app"]).expect("layers")
    }

    #[test]
    fn stale_verified_layer_is_used_on_new_machine_without_marking_it_current() {
        let home = tempfile::tempdir().expect("home");
        let address = init_origin_repo(home.path(), "origin/app.git");
        let v1 = pair_layers(
            &address,
            "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho base\\n' >\"$HOME/.local/bin/base-tool\"; chmod +x \"$HOME/.local/bin/base-tool\"; echo base-v1 >>builds",
            "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho v1\\n' >\"$HOME/.local/bin/app\"; chmod +x \"$HOME/.local/bin/app\"; echo app-v1 >>\"$HOME/builds\"",
        );
        assert!(run(home.path(), &v1[0]).status.success());
        assert!(run(home.path(), &v1[1]).status.success());
        let notes = home.path().join(".local/state/bcode/machine-layers");
        let base_v1_key = std::fs::read_to_string(notes.join("base")).unwrap();
        let app_v1_key = std::fs::read_to_string(notes.join("app")).unwrap();

        // Upstream advances and BOTH base and app scripts change (stale script and dependency keys).
        let advance = Command::new("sh")
            .args([
                "-ec",
                "cd origin/app.git; echo 2 >version; git commit -qam two",
            ])
            .env("HOME", home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home.path())
            .status()
            .expect("git");
        assert!(advance.success());
        let v2 = pair_layers(
            &address,
            "echo base-v2 >>builds; exit 1",
            "echo app-v2 >>\"$HOME/builds\"; exit 1",
        );
        assert_ne!(v1[0].key, v2[0].key);
        assert_ne!(v1[1].key, v2[1].key);

        for layer in &v2 {
            let out = run_mode(home.path(), layer, Run::New);
            assert!(out.status.success());
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains(STALE_USABLE) && !stdout.contains(PRESENT));
        }

        // Neither v2 build script ran, checkout fast-forwarded, always ran, and notes stayed stale.
        assert_eq!(
            std::fs::read_to_string(home.path().join("builds")).unwrap(),
            "base-v1\napp-v1\n"
        );
        assert_eq!(
            std::fs::read_to_string(home.path().join("app/version")).unwrap(),
            "2\n"
        );
        assert_eq!(
            std::fs::read_to_string(notes.join("base")).unwrap(),
            base_v1_key
        );
        assert_eq!(
            std::fs::read_to_string(notes.join("app")).unwrap(),
            app_v1_key
        );
        assert_eq!(
            std::fs::read_to_string(home.path().join("always.log")).unwrap(),
            "base-always\napp-always\nbase-always\napp-always\n"
        );

        // Explicit `apply` (`Run::Missing`) and `--again` (`Run::All`) still rebuild because
        // stale notes were never marked current.
        let v2_ok = pair_layers(
            &address,
            "echo base-v2 >>builds",
            "echo app-v2 >>\"$HOME/builds\"",
        );
        assert!(
            run_mode(home.path(), &v2_ok[0], Run::Missing)
                .status
                .success()
        );
        assert!(
            run_mode(home.path(), &v2_ok[1], Run::Missing)
                .status
                .success()
        );
        assert_eq!(
            std::fs::read_to_string(notes.join("app")).unwrap().trim(),
            v2_ok[1].key
        );
        assert!(run_mode(home.path(), &v2_ok[1], Run::All).status.success());
        assert_eq!(
            std::fs::read_to_string(home.path().join("builds")).unwrap(),
            "base-v1\napp-v1\nbase-v2\napp-v2\napp-v2\n"
        );
    }

    fn tool_layer(cfg: LayerConfig) -> Layer {
        resolved(&BTreeMap::from([("tool".into(), cfg)]), &["tool"])
            .expect("layer")
            .remove(0)
    }

    fn tool_pair() -> (Layer, Layer) {
        let base = LayerConfig {
            run: Some(
                "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho ok\\n' >\"$HOME/.local/bin/tool\"; chmod +x \"$HOME/.local/bin/tool\""
                    .into(),
            ),
            keeps: vec![".local/bin/tool".into()],
            verify: Some("\"$HOME/.local/bin/tool\" | grep -q '^ok$'".into()),
            ..LayerConfig::default()
        };
        let v1 = tool_layer(base.clone());
        let v2 = tool_layer(LayerConfig {
            run: Some(
                "mkdir -p \"$HOME/.local/bin\"; printf '#!/bin/sh\\necho ok\\n' >\"$HOME/.local/bin/tool\"; chmod +x \"$HOME/.local/bin/tool\"; echo rebuilt >>\"$HOME/builds\""
                    .into(),
            ),
            ..base
        });
        (v1, v2)
    }

    #[test]
    fn missing_or_broken_stale_layer_rebuilds_on_new_machine() {
        let (v1, v2) = tool_pair();
        for kind in [
            "missing",
            "dangling",
            "broken-verify",
            "corrupt-note",
            "symlink-note",
        ] {
            let home = tempfile::tempdir().unwrap();
            assert!(run(home.path(), &v1).status.success());
            let tool = home.path().join(".local/bin/tool");
            let note = home.path().join(".local/state/bcode/machine-layers/tool");
            match kind {
                "missing" => std::fs::remove_file(&tool).unwrap(),
                "dangling" => {
                    std::fs::remove_file(&tool).unwrap();
                    std::os::unix::fs::symlink("missing", &tool).unwrap();
                }
                "broken-verify" => {
                    std::fs::write(&tool, "#!/bin/sh\necho broken\n").unwrap();
                }
                "corrupt-note" => std::fs::write(&note, "not-a-valid-key\n").unwrap(),
                "symlink-note" => {
                    let target = home.path().join("real-note");
                    std::fs::write(&target, format!("{}\n", v1.key)).unwrap();
                    std::fs::remove_file(&note).unwrap();
                    std::os::unix::fs::symlink(&target, &note).unwrap();
                }
                _ => unreachable!(),
            }
            let out = run_mode(home.path(), &v2, Run::New);
            assert!(out.status.success(), "{kind}");
            assert!(
                !String::from_utf8_lossy(&out.stdout).contains(STALE_USABLE),
                "{kind}"
            );
            assert_eq!(
                std::fs::read_to_string(home.path().join("builds")).unwrap(),
                "rebuilt\n",
                "{kind}"
            );
        }
    }

    #[test]
    fn unverifiable_wrong_origin_wrong_arch_and_failed_always_preserve_guards() {
        // 1. Unverifiable layer (no keeps, no repository, no verify) rebuilds.
        let home = tempfile::tempdir().unwrap();
        let bare_v1 = tool_layer(LayerConfig {
            run: Some("echo bare-v1 >>builds".into()),
            ..LayerConfig::default()
        });
        let bare_v2 = tool_layer(LayerConfig {
            run: Some("echo bare-v2 >>builds".into()),
            ..LayerConfig::default()
        });
        assert!(run(home.path(), &bare_v1).status.success());
        assert!(run_mode(home.path(), &bare_v2, Run::New).status.success());
        assert_eq!(
            std::fs::read_to_string(home.path().join("builds")).unwrap(),
            "bare-v1\nbare-v2\n"
        );

        // 2. Wrong repository origin fails closed without pulling old source, leaking credentials,
        //    or writing a note.
        let home = tempfile::tempdir().unwrap();
        let org1 = init_origin_repo_with_content(home.path(), "org1/app.git", "from-org1");
        let secret = "synthetic-origin-token-do-not-leak";
        let secret_url = format!("https://user:{secret}@example.invalid/org2/app.git");
        let repo_v1 = tool_layer(LayerConfig {
            repository: Some(org1.clone()),
            run: Some("cat version >>\"$HOME/builds\"".into()),
            ..LayerConfig::default()
        });
        let repo_v2 = tool_layer(LayerConfig {
            repository: Some(secret_url.clone()),
            run: Some("cat version >>\"$HOME/builds\"".into()),
            ..LayerConfig::default()
        });
        assert!(run(home.path(), &repo_v1).status.success());
        let note = home.path().join(".local/state/bcode/machine-layers/tool");
        for mode in [Run::New, Run::Missing, Run::All] {
            let out = run_mode(home.path(), &repo_v2, mode);
            assert!(!out.status.success(), "{mode:?}");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!stdout.contains(STALE_USABLE));
            assert!(!stdout.contains(secret) && !stderr.contains(secret));
            assert!(!stdout.contains(&secret_url) && !stderr.contains(&secret_url));
            assert!(stderr.contains("the checkout app has a different origin than configured"));
            assert!(
                !note.exists(),
                "{mode:?}: failure must leave no current note"
            );
        }
        assert_eq!(
            std::fs::read_to_string(home.path().join("builds")).unwrap(),
            "from-org1\n"
        );
        let origin_out = Command::new("git")
            .args(["-C", "app", "remote", "get-url", "origin"])
            .current_dir(home.path())
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&origin_out.stdout).trim(),
            org1.as_str()
        );

        // 3. Wrong architecture and failing always hook fail closed before skipping.
        let (v1, v2) = tool_pair();
        let home = tempfile::tempdir().unwrap();
        assert!(run(home.path(), &v1).status.success());
        let wrong_arch = tool_layer(LayerConfig {
            architecture: Some("riscv64".into()),
            ..v2.clone_config_for_test("echo rebuilt >>\"$HOME/builds\"")
        });
        assert!(
            !run_mode(home.path(), &wrong_arch, Run::New)
                .status
                .success()
        );
        let failing_always = tool_layer(LayerConfig {
            always: Some("exit 1".into()),
            ..v2.clone_config_for_test("echo rebuilt >>\"$HOME/builds\"")
        });
        assert!(
            !run_mode(home.path(), &failing_always, Run::New)
                .status
                .success()
        );
        assert!(!home.path().join("builds").exists());
    }

    impl Layer {
        fn clone_config_for_test(&self, run: &str) -> LayerConfig {
            LayerConfig {
                needs: self.needs.clone(),
                architecture: self.architecture.clone(),
                repository: self.repository.as_ref().map(|(a, _)| a.clone()),
                rebuild_revision: self.rebuild_revision.clone(),
                build_input: self.build_input.clone(),
                outdated: self.outdated,
                run: Some(run.to_owned()),
                script: None,
                always: self.always.clone(),
                verify: self.verify.clone(),
                keeps: self.keeps.clone(),
                later: self.later.clone(),
                exclude: self.exclude.clone(),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rebuilt_dependency_forces_stale_dependent_to_rebuild_during_apply() {
        let fleet = crate::fleet::Fleet::new(["box"]);
        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let provider = providers.named("one").await.expect("provider");
        let machine = provider.get("box").await.expect("machine");
        let home = fleet.home("box");
        let make = |base_run: &str, app_run: &str| {
            let mut map = BTreeMap::new();
            map.insert(
                "base".to_owned(),
                LayerConfig {
                    run: Some(base_run.to_owned()),
                    keeps: vec![".local/bin/base".into()],
                    ..LayerConfig::default()
                },
            );
            map.insert(
                "app".to_owned(),
                LayerConfig {
                    needs: vec!["base".into()],
                    run: Some(app_run.to_owned()),
                    keeps: vec![".local/bin/app".into()],
                    ..LayerConfig::default()
                },
            );
            resolved(&map, &["app"]).expect("layers")
        };
        let v1 = make(
            "mkdir -p \"$HOME/.local/bin\"; echo base1 >\"$HOME/.local/bin/base\"; echo base-v1 >>\"$HOME/builds\"",
            "mkdir -p \"$HOME/.local/bin\"; echo app1 >\"$HOME/.local/bin/app\"; echo app-v1 >>\"$HOME/builds\"",
        );
        apply(provider, &machine, &v1, Run::Missing)
            .await
            .expect("v1");
        // Break `base`'s kept file while leaving `app`'s kept file and stale note intact.
        std::fs::remove_file(home.join(".local/bin/base")).unwrap();
        let v2 = make(
            "mkdir -p \"$HOME/.local/bin\"; echo base2 >\"$HOME/.local/bin/base\"; echo base-v2 >>\"$HOME/builds\"",
            "mkdir -p \"$HOME/.local/bin\"; echo app2 >\"$HOME/.local/bin/app\"; echo app-v2 >>\"$HOME/builds\"",
        );
        apply(provider, &machine, &v2, Run::New).await.expect("v2");
        assert_eq!(
            std::fs::read_to_string(home.join("builds")).unwrap(),
            "base-v1\napp-v1\nbase-v2\napp-v2\n"
        );
    }

    #[test]
    fn stale_check_verifies_final_checkout_after_fast_forward() {
        let home = tempfile::tempdir().unwrap();
        let status = Command::new("sh")
            .args([
                "-ec",
                "git config --global user.name me; git config --global user.email me@example.com
                git init -q origin/app.git 2>/dev/null; cd origin/app.git
                printf '#!/bin/sh\\necho ok\\n' >tool; chmod +x tool
                git add tool; git commit -qm one",
            ])
            .env("HOME", home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home.path())
            .status()
            .expect("git");
        assert!(status.success());
        let origin = home
            .path()
            .join("origin/app.git")
            .to_string_lossy()
            .into_owned();
        let make = |script: &str| {
            tool_layer(LayerConfig {
                repository: Some(origin.clone()),
                run: Some(script.to_owned()),
                verify: Some("test -x ./tool".into()),
                ..LayerConfig::default()
            })
        };
        let v1 = make("echo v1 >>\"$HOME/builds\"");
        assert!(run(home.path(), &v1).status.success());

        // Upstream commit removes the tracked executable checked by `verify`.
        let remove = Command::new("sh")
            .args([
                "-ec",
                "cd origin/app.git; git rm -q tool; git commit -qm remove-tool",
            ])
            .env("HOME", home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home.path())
            .status()
            .expect("git");
        assert!(remove.success());

        // 1. If the v2 build does not repair `./tool`, `Run::New` fails without reporting
        //    stale success or leaving a current note.
        let v2_unrepaired = make("echo v2-fail >>\"$HOME/builds\"");
        let failed = run_mode(home.path(), &v2_unrepaired, Run::New);
        assert!(!failed.status.success());
        assert!(!String::from_utf8_lossy(&failed.stdout).contains(STALE_USABLE));
        let note = home.path().join(".local/state/bcode/machine-layers/tool");
        assert!(!note.exists());

        // 2. Re-seed at commit 1, then run a repairing v2 build: fast-forward invalidates
        //    the tool, stale verification rejects it, and `Run::New` repairs it via rebuild.
        let reset = Command::new("sh")
            .args(["-ec", "cd app; git reset -q --hard HEAD~1"])
            .env("HOME", home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home.path())
            .status()
            .expect("git");
        assert!(reset.success());
        std::fs::write(&note, format!("{}\n", v1.key)).unwrap();
        let v2_repair = make(
            "printf '#!/bin/sh\\necho repaired\\n' >tool; chmod +x tool; echo v2-repaired >>\"$HOME/builds\"",
        );
        let repaired = run_mode(home.path(), &v2_repair, Run::New);
        assert!(repaired.status.success());
        assert!(!String::from_utf8_lossy(&repaired.stdout).contains(STALE_USABLE));
        assert_eq!(
            std::fs::read_to_string(home.path().join("builds")).unwrap(),
            "v1\nv2-fail\nv2-repaired\n"
        );
        assert_eq!(
            std::fs::read_to_string(&note).unwrap().trim(),
            v2_repair.key
        );
    }

    // Holds the lock with `flock`, which macOS does not have.
    #[cfg(target_os = "linux")]
    #[test]
    fn stale_usable_layer_does_not_block_on_arriving_deferred_lock() {
        let (v1, v2) = tool_pair();
        let home = tempfile::tempdir().unwrap();
        assert!(run(home.path(), &v1).status.success());
        let arriving = home.path().join(".local/state/bcode/arriving");
        let ready = home.path().join("arriving.ready");
        let release = home.path().join("arriving.release");
        std::fs::write(&arriving, "").unwrap();
        // Acquire exclusive flock and signal via `ready`; hold until `release` (bounded safety cap).
        let mut locker = Command::new("flock")
            .args([
                "-x",
                arriving.to_str().unwrap(),
                "sh",
                "-c",
                "touch \"$1\"; i=0; while [ ! -e \"$2\" ] && [ \"$i\" -lt 600 ]; do sleep 0.05; i=$((i+1)); done",
                "_",
                ready.to_str().unwrap(),
                release.to_str().unwrap(),
            ])
            .spawn()
            .expect("flock");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ready.exists() {
            assert!(
                std::time::Instant::now() < deadline && locker.try_wait().unwrap().is_none(),
                "flock helper failed to acquire lock"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let out = run_mode(home.path(), &v2, Run::New);
        let still_held = locker.try_wait().unwrap().is_none();
        let _ = std::fs::write(&release, "");
        if still_held {
            let _ = locker.kill();
        }
        let _ = locker.wait();
        assert!(
            still_held,
            "stale-usable check must finish while the arriving lock is still held"
        );
        assert!(out.status.success());
        assert_eq!(
            stale_usable_key(String::from_utf8_lossy(&out.stdout).trim_end()),
            Some(v1.key.as_str())
        );
        assert!(!home.path().join("builds").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn building_against_stale_dependency_tracks_staleness_transitively() {
        let fleet = crate::fleet::Fleet::new(["box"]);
        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let provider = providers.named("one").await.expect("provider");
        let machine = provider.get("box").await.expect("machine");
        let home = fleet.home("box");
        let chain = |base_ver: &str| {
            let mut map = BTreeMap::new();
            map.insert(
                "base".to_owned(),
                LayerConfig {
                    run: Some(format!(
                        "mkdir -p \"$HOME/.local/bin\"; echo {base_ver} >\"$HOME/.local/bin/base\""
                    )),
                    keeps: vec![".local/bin/base".into()],
                    ..LayerConfig::default()
                },
            );
            map.insert(
                "mid".to_owned(),
                LayerConfig {
                    needs: vec!["base".into()],
                    run: Some("cat \"$HOME/.local/bin/base\" >\"$HOME/.local/bin/mid\"".into()),
                    keeps: vec![".local/bin/mid".into()],
                    ..LayerConfig::default()
                },
            );
            map.insert(
                "top".to_owned(),
                LayerConfig {
                    needs: vec!["mid".into()],
                    run: Some("cat \"$HOME/.local/bin/mid\" >\"$HOME/.local/bin/top\"".into()),
                    keeps: vec![".local/bin/top".into()],
                    ..LayerConfig::default()
                },
            );
            resolved(&map, &["top"]).expect("chain")
        };
        let v1 = chain("base-v1");
        let v2 = chain("base-v2");
        // Seed only `base` at v1, leaving `mid` and `top` missing.
        apply(provider, &machine, &v1[..1], Run::Missing)
            .await
            .expect("base v1");
        apply(provider, &machine, &v2, Run::New)
            .await
            .expect("build mid/top on stale base");
        assert_eq!(
            std::fs::read_to_string(home.join(".local/bin/top")).unwrap(),
            "base-v1\n"
        );
        let notes = home.join(".local/state/bcode/machine-layers");
        for layer in &v2 {
            assert_ne!(
                std::fs::read_to_string(notes.join(&layer.name))
                    .unwrap()
                    .trim(),
                layer.key,
                "{} must not be marked current while built against stale base",
                layer.name
            );
        }
        // Explicit `apply` (`Run::Missing`) upgrades `base` to v2 and rebuilds `mid` and `top`.
        apply(provider, &machine, &v2, Run::Missing)
            .await
            .expect("explicit apply");
        assert_eq!(
            std::fs::read_to_string(home.join(".local/bin/top")).unwrap(),
            "base-v2\n"
        );
        for layer in &v2 {
            assert_eq!(
                std::fs::read_to_string(notes.join(&layer.name))
                    .unwrap()
                    .trim(),
                layer.key
            );
        }
    }

    #[test]
    fn ssh_insteadof_rewrite_allows_stale_reuse_and_rebuilds_while_rejecting_mismatch() {
        let home = tempfile::tempdir().unwrap();
        let _ = init_origin_repo_with_content(home.path(), "origin/org/app.git", "v1");
        let _ = init_origin_repo_with_content(home.path(), "origin/other/app.git", "other");
        let rewrite_base = format!("file://{}/origin/", home.path().display());
        let set_rewrite = Command::new("git")
            .args([
                "config",
                "--global",
                &format!("url.{rewrite_base}.insteadOf"),
                "git@example.invalid:",
            ])
            .env("HOME", home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .expect("git");
        assert!(set_rewrite.success());

        let make = |address: &str, script: &str| {
            tool_layer(LayerConfig {
                repository: Some(address.to_owned()),
                run: Some(script.to_owned()),
                verify: Some("test -f version".into()),
                ..LayerConfig::default()
            })
        };
        let v1 = make(
            "git@example.invalid:org/app.git",
            "cat version >>\"$HOME/builds\"",
        );
        assert!(run(home.path(), &v1).status.success());

        // Advance upstream and change the script; `insteadOf` stays active.
        let advance = Command::new("sh")
            .args([
                "-ec",
                "cd origin/org/app.git; echo v2 >version; git commit -qam two",
            ])
            .env("HOME", home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home.path())
            .status()
            .expect("git");
        assert!(advance.success());

        let v2 = make(
            "git@example.invalid:org/app.git",
            "cat version >>\"$HOME/builds\"; echo rebuilt >>\"$HOME/builds\"",
        );
        let stale = run_mode(home.path(), &v2, Run::New);
        assert!(stale.status.success());
        assert_eq!(
            stale_usable_key(String::from_utf8_lossy(&stale.stdout).trim_end()),
            Some(v1.key.as_str())
        );
        assert_eq!(
            std::fs::read_to_string(home.path().join("app/version")).unwrap(),
            "v2\n"
        );
        assert_eq!(
            std::fs::read_to_string(home.path().join("builds")).unwrap(),
            "v1\n"
        );

        // Explicit `Run::Missing` and `Run::All` on the existing rewritten checkout succeed.
        assert!(run_mode(home.path(), &v2, Run::Missing).status.success());
        assert!(run_mode(home.path(), &v2, Run::All).status.success());
        assert_eq!(
            std::fs::read_to_string(home.path().join("builds")).unwrap(),
            "v1\nv2\nrebuilt\nv2\nrebuilt\n"
        );

        // Genuine mismatch (`other/app.git`) is still rejected even under the same rewrite rule.
        let mismatched = make(
            "git@example.invalid:other/app.git",
            "echo wrong >>\"$HOME/builds\"",
        );
        let note = home.path().join(".local/state/bcode/machine-layers/tool");
        for mode in [Run::New, Run::Missing, Run::All] {
            let out = run_mode(home.path(), &mismatched, mode);
            assert!(!out.status.success(), "{mode:?}");
            assert!(!note.exists(), "{mode:?}");
        }
    }

    #[test]
    fn branch_tracking_fork_remote_is_rejected_for_stale_reuse_and_rebuild() {
        let home = tempfile::tempdir().unwrap();
        let origin = init_origin_repo_with_content(home.path(), "origin/app.git", "origin-v1");
        let setup_fork = Command::new("sh")
            .args([
                "-ec",
                "git clone -q origin/app.git fork/app.git && cd fork/app.git && \
                 echo fork-only >version && git commit -qam fork-commit",
            ])
            .env("HOME", home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home.path())
            .status()
            .expect("fork");
        assert!(setup_fork.success());
        let fork = home
            .path()
            .join("fork/app.git")
            .to_string_lossy()
            .into_owned();

        let make = |script: &str| {
            tool_layer(LayerConfig {
                repository: Some(origin.clone()),
                run: Some(script.to_owned()),
                verify: Some("test -f version".into()),
                ..LayerConfig::default()
            })
        };
        let v1 = make("cat version >>\"$HOME/builds\"");
        assert!(run(home.path(), &v1).status.success());

        // Keep `origin` intact, but repoint the checked-out branch's upstream to `fork`.
        let repoint = Command::new("sh")
            .args([
                "-ec",
                &format!(
                    "cd app && branch=$(git symbolic-ref --short HEAD) && \
                     git remote add fork {} && git fetch -q fork && \
                     git branch --set-upstream-to=\"fork/$branch\" \"$branch\"",
                    quote(&fork)
                ),
            ])
            .env("HOME", home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home.path())
            .status()
            .expect("repoint");
        assert!(repoint.success());

        // Exact-match `Run::New` does not pull the fork commit.
        let exact = run_mode(home.path(), &v1, Run::New);
        assert!(exact.status.success());
        assert_eq!(
            std::fs::read_to_string(home.path().join("app/version")).unwrap(),
            "origin-v1\n"
        );

        // Changed script: `Run::New`, `Run::Missing`, and `Run::All` all fail closed without
        // pulling `fork-only`, running the script on fork content, or writing a completion note.
        let v2 = make("cat version >>\"$HOME/builds\"; echo rebuilt >>\"$HOME/builds\"");
        assert_ne!(v1.key, v2.key);
        let note = home.path().join(".local/state/bcode/machine-layers/tool");
        for mode in [Run::New, Run::Missing, Run::All] {
            let out = run_mode(home.path(), &v2, mode);
            assert!(!out.status.success(), "{mode:?}");
            assert!(!String::from_utf8_lossy(&out.stdout).contains(STALE_USABLE));
            assert!(
                String::from_utf8_lossy(&out.stderr)
                    .contains("the checkout app tracks a remote other than origin")
            );
            assert!(!note.exists(), "{mode:?}");
        }
        assert_eq!(
            std::fs::read_to_string(home.path().join("app/version")).unwrap(),
            "origin-v1\n"
        );
        assert_eq!(
            std::fs::read_to_string(home.path().join("builds")).unwrap(),
            "origin-v1\n"
        );
    }

    fn assert_rejected_without_leak(
        home: &Path,
        v1: &Layer,
        v2: &Layer,
        expected_version: &str,
        forbidden_markers: &[&str],
    ) {
        let note = home.join(".local/state/bcode/machine-layers/tool");
        std::fs::write(&note, format!("{}\n", v1.key)).unwrap();
        let exact = run_mode(home, v1, Run::New);
        assert!(exact.status.success());
        assert_eq!(
            std::fs::read_to_string(home.join("app/version")).unwrap(),
            expected_version
        );
        for mode in [Run::New, Run::Missing, Run::All] {
            std::fs::write(&note, format!("{}\n", v1.key)).unwrap();
            let out = run_mode(home, v2, mode);
            assert!(!out.status.success(), "{mode:?}");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!stdout.contains(STALE_USABLE), "{mode:?}");
            assert!(!note.exists(), "{mode:?}");
            for marker in forbidden_markers {
                assert!(!stdout.contains(marker), "stdout leaked {marker}");
                assert!(!stderr.contains(marker), "stderr leaked {marker}");
            }
            assert_eq!(
                std::fs::read_to_string(home.join("app/version")).unwrap(),
                expected_version
            );
        }
    }

    #[test]
    fn local_config_includes_multi_origin_and_malformed_config_are_rejected() {
        let home = tempfile::tempdir().unwrap();
        let origin_a =
            init_origin_repo_with_content(home.path(), "origin-marker-a/app.git", "from-A");
        let setup_b = Command::new("sh")
            .args([
                "-ec",
                "git clone -q origin-marker-a/app.git redirect-marker-b/app.git && \
                 cd redirect-marker-b/app.git && echo from-B >version && git commit -qam B",
            ])
            .env("HOME", home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home.path())
            .status()
            .expect("origin B");
        assert!(setup_b.success());
        let origin_b = home
            .path()
            .join("redirect-marker-b/app.git")
            .to_string_lossy()
            .into_owned();
        let url_a = format!("file://{origin_a}");
        let url_b = format!("file://{origin_b}");
        let make = |script: &str| {
            tool_layer(LayerConfig {
                repository: Some(url_a.clone()),
                run: Some(script.to_owned()),
                verify: Some("test -f version".into()),
                ..LayerConfig::default()
            })
        };
        let v1 = make("cat version >>\"$HOME/builds\"");
        let v2 = make("cat version >>\"$HOME/builds\"; echo rebuilt >>\"$HOME/builds\"");
        assert!(run(home.path(), &v1).status.success());

        let config_path = home.path().join("app/.git/config");
        let clean_config = std::fs::read_to_string(&config_path).unwrap();
        let branch = String::from_utf8(
            Command::new("git")
                .args(["-C", "app", "symbolic-ref", "--quiet", "HEAD"])
                .current_dir(home.path())
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let branch = branch.trim().strip_prefix("refs/heads/").unwrap();
        std::fs::write(
            home.path().join("app/extra.cfg"),
            format!("[url \"{url_b}\"]\n\tinsteadOf = {url_a}\n"),
        )
        .unwrap();
        std::fs::write(
            home.path().join("app/track.cfg"),
            format!(
                "[remote \"second\"]\n\turl = {url_b}\n[branch \"{branch}\"]\n\tremote = second\n"
            ),
        )
        .unwrap();
        let markers = ["origin-marker-a", "redirect-marker-b", "file://"];

        let cases = [
            format!("{clean_config}\n[include]\n\tpath = ../extra.cfg\n"),
            format!("{clean_config}\n[includeIf \"gitdir:./\"]\n\tpath = ../extra.cfg\n"),
            format!("{clean_config}\n[include]\n\tpath = ../track.cfg\n"),
            format!("{clean_config}\n[remote \"origin\"]\n\turl = {url_b}\n"),
            format!("{clean_config}\n[broken\n"),
        ];
        for mutated in cases {
            std::fs::write(&config_path, mutated).unwrap();
            assert_rejected_without_leak(home.path(), &v1, &v2, "from-A\n", &markers);
        }

        // Global branch tracking override (outside `.git/config`) is also rejected.
        let without_branch_remote: String = clean_config
            .lines()
            .filter(|line| !line.trim_start().starts_with("remote ="))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(
            &config_path,
            format!("{without_branch_remote}\n[remote \"second\"]\n\turl = {url_b}\n"),
        )
        .unwrap();
        let global_cfg = home.path().join(".gitconfig");
        let prev_global = std::fs::read_to_string(&global_cfg).unwrap();
        std::fs::write(
            &global_cfg,
            format!("{prev_global}\n[branch \"{branch}\"]\n\tremote = second\n"),
        )
        .unwrap();
        assert_rejected_without_leak(home.path(), &v1, &v2, "from-A\n", &markers);
        assert_eq!(
            std::fs::read_to_string(home.path().join("builds")).unwrap(),
            "from-A\n"
        );
    }

    fn setup_ambiguous_branch_fixture(home: &Path) -> (String, String, String, String, String) {
        let origin = init_origin_repo_with_content(home, "origin/app.git", "origin-v1");
        let setup = Command::new("sh")
            .args([
                "-ec",
                "git -C origin/app.git checkout -qb release && \
                 git clone -q origin/app.git second/app.git && \
                 (cd second/app.git && echo second-only >version && git commit -qam second) && \
                 (cd origin/app.git && git branch feat/sub && echo origin-v2 >version && git commit -qam v2) && \
                 (cd origin/app.git && git checkout -q feat/sub && echo slash-v2 >version && git commit -qam slash && git checkout -q release)",
            ])
            .env("HOME", home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home)
            .status()
            .expect("setup");
        assert!(setup.success());
        let rev = |repo: &str, spec: &str| {
            String::from_utf8(
                Command::new("git")
                    .args(["-C", repo, "rev-parse", spec])
                    .current_dir(home)
                    .output()
                    .unwrap()
                    .stdout,
            )
            .unwrap()
            .trim()
            .to_owned()
        };
        let v1_sha = rev("origin/app.git", "HEAD~1");
        let v2_sha = rev("origin/app.git", "HEAD");
        let fork_sha = rev("second/app.git", "HEAD");
        let second = home.join("second/app.git").to_string_lossy().into_owned();
        (origin, second, v1_sha, v2_sha, fork_sha)
    }

    #[test]
    fn ambiguous_branch_and_tag_name_rejects_fork_tracking_across_modes() {
        let home = tempfile::tempdir().unwrap();
        let (origin, second, v1_sha, _v2_sha, fork_sha) =
            setup_ambiguous_branch_fixture(home.path());
        let make = |script: &str, pin: Option<&str>| {
            tool_layer(LayerConfig {
                repository: Some(origin.clone()),
                rebuild_revision: pin.map(str::to_owned),
                run: Some(script.to_owned()),
                verify: Some("test -f version".into()),
                ..LayerConfig::default()
            })
        };
        let v1 = make("cat version >>\"$HOME/builds\"", None);
        let v2 = make(
            "cat version >>\"$HOME/builds\"; echo rebuilt >>\"$HOME/builds\"",
            None,
        );
        assert!(run(home.path(), &v1).status.success());

        // Reset checkout to v1 on branch `release`, add same-name tag `release`, track `second`.
        let set_ambiguous = Command::new("sh")
            .args([
                "-ec",
                &format!(
                    "cd app && git reset -q --hard {v1_sha} && git tag release && \
                     git remote add second {} && git fetch -q second && \
                     git branch --set-upstream-to=second/release release",
                    quote(&second)
                ),
            ])
            .env("HOME", home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home.path())
            .status()
            .expect("ambiguous");
        assert!(set_ambiguous.success());
        let short_ref = Command::new("git")
            .args(["-C", "app", "symbolic-ref", "--quiet", "--short", "HEAD"])
            .current_dir(home.path())
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&short_ref.stdout).trim(),
            "heads/release"
        );

        assert_rejected_without_leak(home.path(), &v1, &v2, "origin-v1\n", &[]);
        for pin in [&v1_sha, &fork_sha] {
            let pinned = make("echo pinned-wrong >>\"$HOME/builds\"", Some(pin));
            let out = run_mode(home.path(), &pinned, Run::All);
            assert!(!out.status.success());
            let head = Command::new("git")
                .args(["-C", "app", "rev-parse", "HEAD"])
                .current_dir(home.path())
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), v1_sha);
            assert_eq!(
                std::fs::read_to_string(home.path().join("app/version")).unwrap(),
                "origin-v1\n"
            );
        }
        assert_eq!(
            std::fs::read_to_string(home.path().join("builds")).unwrap(),
            "origin-v2\n"
        );
    }

    #[test]
    fn same_name_tag_slash_branch_and_detached_head_preserve_expected_behavior() {
        let home = tempfile::tempdir().unwrap();
        let (origin, _second, v1_sha, v2_sha, _fork_sha) =
            setup_ambiguous_branch_fixture(home.path());
        let make = |script: &str, pin: Option<&str>| {
            tool_layer(LayerConfig {
                repository: Some(origin.clone()),
                rebuild_revision: pin.map(str::to_owned),
                run: Some(script.to_owned()),
                verify: Some("test -f version".into()),
                ..LayerConfig::default()
            })
        };
        let v1 = make("cat version >>\"$HOME/builds\"", None);
        let v2 = make(
            "cat version >>\"$HOME/builds\"; echo rebuilt >>\"$HOME/builds\"",
            None,
        );
        assert!(run(home.path(), &v1).status.success());
        let note = home.path().join(".local/state/bcode/machine-layers/tool");

        // 1. Same-name tag `release` with legitimate `origin/release` tracking fast-forwards.
        let reset_and_tag = Command::new("sh")
            .args([
                "-ec",
                &format!("cd app && git reset -q --hard {v1_sha} && git tag release"),
            ])
            .env("HOME", home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home.path())
            .status()
            .unwrap();
        assert!(reset_and_tag.success());
        let stale = run_mode(home.path(), &v2, Run::New);
        assert!(stale.status.success());
        assert_eq!(
            stale_usable_key(String::from_utf8_lossy(&stale.stdout).trim_end()),
            Some(v1.key.as_str())
        );
        let head = Command::new("git")
            .args(["-C", "app", "rev-parse", "HEAD"])
            .current_dir(home.path())
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), v2_sha);
        assert_eq!(
            std::fs::read_to_string(home.path().join("app/version")).unwrap(),
            "origin-v2\n"
        );
        assert_eq!(std::fs::read_to_string(&note).unwrap().trim(), v1.key);

        // 2. Pinned rebuild under same-name tag succeeds cleanly against `origin`.
        let pinned = make("cat version >>\"$HOME/builds\"", Some(&v1_sha));
        assert!(run_mode(home.path(), &pinned, Run::All).status.success());
        assert_eq!(std::fs::read_to_string(&note).unwrap().trim(), pinned.key);

        // 3. Slash-containing branch `feat/sub` tracking `origin/feat/sub` fast-forwards.
        std::fs::write(&note, format!("{}\n", v1.key)).unwrap();
        let checkout_slash = Command::new("sh")
            .args([
                "-ec",
                &format!(
                    "cd app && git fetch -q origin && git checkout -qb feat/sub {v1_sha} && \
                     git branch --set-upstream-to=origin/feat/sub feat/sub"
                ),
            ])
            .env("HOME", home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home.path())
            .status()
            .unwrap();
        assert!(checkout_slash.success());
        assert!(run_mode(home.path(), &v2, Run::New).status.success());
        assert_eq!(
            std::fs::read_to_string(home.path().join("app/version")).unwrap(),
            "slash-v2\n"
        );

        // 4. Detached HEAD stays usable on `Run::New` without pulling, and fails closed on rebuild.
        let detach = Command::new("git")
            .args(["-C", "app", "checkout", "-q", "--detach", &v1_sha])
            .current_dir(home.path())
            .status()
            .unwrap();
        assert!(detach.success());
        let detached_new = run_mode(home.path(), &v2, Run::New);
        assert!(detached_new.status.success());
        assert_eq!(
            stale_usable_key(String::from_utf8_lossy(&detached_new.stdout).trim_end()),
            Some(v1.key.as_str())
        );
        for mode in [Run::Missing, Run::All] {
            let out = run_mode(home.path(), &v2, mode);
            assert!(!out.status.success(), "{mode:?}");
            assert!(!note.exists(), "{mode:?}");
        }
    }

    fn run_mode_bounded(home: &Path, layer: &Layer, run: Run, limit: Duration) -> Output {
        let mut child = Command::new("sh")
            .args(["-ec", &command(layer, run)])
            .env("HOME", home)
            .env_remove("XDG_STATE_HOME")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("sh");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&layer.script)
            .unwrap();
        let deadline = std::time::Instant::now() + limit;
        loop {
            if child.try_wait().unwrap().is_some() {
                return child.wait_with_output().unwrap();
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("layer command blocked past {limit:?} (opened FIFO include target)");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn fifo_include_symlink_config_and_commondir_reject_without_opening_target() {
        let home = tempfile::tempdir().unwrap();
        let origin = init_origin_repo_with_content(home.path(), "origin-fifo/app.git", "from-A");
        let url = format!("file://{origin}");
        let make = |script: &str| {
            tool_layer(LayerConfig {
                repository: Some(url.clone()),
                run: Some(script.to_owned()),
                verify: Some("test -f version".into()),
                ..LayerConfig::default()
            })
        };
        let v1 = make("cat version >>\"$HOME/builds\"");
        let v2 = make("cat version >>\"$HOME/builds\"; echo rebuilt >>\"$HOME/builds\"");
        assert!(run(home.path(), &v1).status.success());

        // Create a FIFO with no writer: any open() for reading blocks indefinitely.
        let fifo = home.path().join("trap.fifo");
        let mk = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
        assert!(mk.success());
        let cfg_path = home.path().join("app/.git/config");
        let clean = std::fs::read_to_string(&cfg_path).unwrap();
        let note = home.path().join(".local/state/bcode/machine-layers/tool");
        let bound = Duration::from_secs(5);

        // 1. Relative FIFO include target must be rejected before Git repository discovery.
        std::fs::write(
            &cfg_path,
            format!("{clean}\n[include]\n\tpath = ../../trap.fifo\n"),
        )
        .unwrap();
        let exact = run_mode_bounded(home.path(), &v1, Run::New, bound);
        assert!(exact.status.success());
        for mode in [Run::New, Run::Missing, Run::All] {
            std::fs::write(&note, format!("{}\n", v1.key)).unwrap();
            let out = run_mode_bounded(home.path(), &v2, mode, bound);
            assert!(!out.status.success(), "{mode:?}");
            assert!(!String::from_utf8_lossy(&out.stdout).contains(STALE_USABLE));
            assert!(!note.exists(), "{mode:?}");
        }

        // 2. Symlinked `.git/config` pointing at a FIFO is rejected without opening.
        std::fs::remove_file(&cfg_path).unwrap();
        std::os::unix::fs::symlink(&fifo, &cfg_path).unwrap();
        std::fs::write(&note, format!("{}\n", v1.key)).unwrap();
        let sym_out = run_mode_bounded(home.path(), &v2, Run::New, bound);
        assert!(!sym_out.status.success());
        assert!(!note.exists());

        // 3. Alternate config location via `.git/commondir` is rejected before repository setup.
        std::fs::remove_file(&cfg_path).unwrap();
        std::fs::write(&cfg_path, &clean).unwrap();
        std::fs::write(home.path().join("app/.git/commondir"), "../../other\n").unwrap();
        std::fs::write(&note, format!("{}\n", v1.key)).unwrap();
        let common_out = run_mode_bounded(home.path(), &v2, Run::New, bound);
        assert!(!common_out.status.success());
        assert!(!note.exists());
        assert_eq!(
            std::fs::read_to_string(home.path().join("builds")).unwrap(),
            "from-A\n"
        );
    }

    #[test]
    fn trailing_newline_and_empty_second_origin_url_are_rejected() {
        let home = tempfile::tempdir().unwrap();
        let origin = init_origin_repo_with_content(home.path(), "origin-lf/app.git", "from-A");
        let url = format!("file://{origin}");
        let make = |script: &str| {
            tool_layer(LayerConfig {
                repository: Some(url.clone()),
                run: Some(script.to_owned()),
                verify: Some("test -f version".into()),
                ..LayerConfig::default()
            })
        };
        let v1 = make("cat version >>\"$HOME/builds\"");
        let v2 = make("cat version >>\"$HOME/builds\"; echo rebuilt >>\"$HOME/builds\"");
        assert!(run(home.path(), &v1).status.success());

        // Advance upstream so any unintended fast-forward update would be observable.
        let advance = Command::new("sh")
            .args([
                "-ec",
                "cd origin-lf/app.git && echo from-A2 >version && git commit -qam two",
            ])
            .env("HOME", home.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home.path())
            .status()
            .expect("advance");
        assert!(advance.success());

        let cfg_path = home.path().join("app/.git/config");
        let clean = std::fs::read_to_string(&cfg_path).unwrap();
        let escaped_newline =
            clean.replace(&format!("url = {url}"), &format!("url = \"{url}\\n\""));
        assert_ne!(escaped_newline, clean);

        let cases = [
            // 1. Expected URL followed by an empty second `url =` entry.
            format!("{clean}\n[remote \"origin\"]\n\turl =\n"),
            // 2. Single URL ending in an escaped newline (`\n`).
            escaped_newline,
            // 3. Expected `branch.<name>.remote` followed by an empty second `remote =`.
            format!(
                "{clean}\n[branch \"{}\"]\n\tremote =\n",
                String::from_utf8(
                    Command::new("git")
                        .args(["-C", "app", "symbolic-ref", "--quiet", "HEAD"])
                        .current_dir(home.path())
                        .output()
                        .unwrap()
                        .stdout
                )
                .unwrap()
                .trim()
                .strip_prefix("refs/heads/")
                .unwrap()
            ),
        ];
        for mutated in cases {
            std::fs::write(&cfg_path, mutated).unwrap();
            assert_rejected_without_leak(home.path(), &v1, &v2, "from-A\n", &["origin-lf"]);
        }
        assert_eq!(
            std::fs::read_to_string(home.path().join("builds")).unwrap(),
            "from-A\n"
        );
    }
}
