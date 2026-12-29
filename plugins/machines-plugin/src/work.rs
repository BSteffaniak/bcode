//! Work on machines that run out of time. Such a machine saves what is only on it to a store, by
//! itself, so that another one can go on with it even when this computer was off meanwhile.
use crate::{
    again,
    cli::printable,
    placement::used,
    providers::Provider,
    setup::{login, quote, remote},
    stores::Store,
};
use bcode_machine_models::{AgentState, Machine};
use bcode_session_models::{SessionActivityState, SessionId};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

const START: &str = include_str!("start.sh");
const SAVE: &str = concat!(
    include_str!("checkouts.sh"),
    include_str!("in_use.sh"),
    include_str!("save.sh")
);
pub const IN_USE: &str = include_str!("in_use.sh");
const CUT_OFF: &str = include_str!("cut.sh");
const RESTORE: &str = include_str!("restore.sh");
/// Stores do not make links that last longer.
const LONGEST_LINK: u64 = 7 * 24 * 60 * 60;
/// For one that is used right away.
const SHORT_LINK: u64 = 60 * 60;
/// Assumed of a machine that does not tell when it stops, in seconds.
pub const USUAL_LIFE: u64 = 24 * 60 * 60;

pub const GO_ON: &str = "The machine you were working on reached its time limit, so this session goes on \
on a new one. Files and Git state are as they were. Programs that were running have ended, and what \
Git ignores, such as builds, is gone. Go on with what you were doing.";

/// Where a machine saves its work.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Work {
    pub provider: String,
    /// The provider's identifier of the machine.
    pub machine: String,
    pub name: String,
    /// The file in the store.
    pub file: String,
    /// Absolute UNIX-seconds time at which the machine ends.
    pub ends: u64,
}

impl Work {
    /// The file that tells which sessions were in use.
    pub fn in_use_file(&self) -> String {
        format!("{}.in-use", self.file)
    }
}

/// The sessions someone or something was busy with.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct InUse {
    /// An agent works in these.
    pub working: Vec<SessionId>,
    /// One that somebody looks at.
    pub shown: Option<SessionId>,
    /// These wait for a usage limit.
    pub limited: Vec<Limited>,
}

/// A session that waits until a usage limit is reset.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Limited {
    pub id: SessionId,
    /// UNIX-seconds time at which it goes on by itself, or 0 when nobody can tell.
    pub until: u64,
}

impl Limited {
    pub fn state(&self) -> AgentState {
        waits_for_limit((self.until != 0).then_some(self.until))
    }
}

/// The state of an agent that goes on by itself after a usage limit, at this UNIX-seconds time.
pub fn waits_for_limit(until: Option<u64>) -> AgentState {
    AgentState::UsageLimit {
        reason: None,
        until_ms: until.map(|until| until.saturating_mul(1000)),
        goes_on: true,
    }
}

impl InUse {
    pub const fn is_empty(&self) -> bool {
        self.working.is_empty() && self.shown.is_none() && self.limited.is_empty()
    }

    fn read(text: &str) -> Self {
        let mut found = Self::default();
        for line in text.lines() {
            let mut words = line.split_whitespace();
            let (Some(state), Some(terminals), Some(id), until, None) = (
                words.next(),
                words.next(),
                words.next(),
                words.next(),
                words.next(),
            ) else {
                continue;
            };
            let Ok(id) = id.parse::<SessionId>() else {
                continue;
            };
            match (state, until.map(str::parse)) {
                ("working", None) => found.working.push(id),
                ("shown", None) => {}
                ("limited", Some(Ok(until))) => found.limited.push(Limited { id, until }),
                _ => continue,
            }
            if terminals != "0" {
                found.shown.get_or_insert(id);
            }
        }
        found
    }
}

/// What the agent of a session does now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Doing {
    Working,
    /// It asked something, or needs a permission.
    Waiting,
    /// It waits for a usage limit, until this UNIX-seconds time if somebody can tell.
    Limited(Option<u64>),
}

impl Doing {
    /// Its name in JSON.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Limited(_) => "limited",
        }
    }

    /// The usage limit that it waits for, if it does.
    pub fn limit(self) -> Option<AgentState> {
        match self {
            Self::Limited(until) => Some(waits_for_limit(until)),
            Self::Working | Self::Waiting => None,
        }
    }

    /// How it is shown, without the time of a limit.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Waiting => "waits for you",
            Self::Limited(_) => "waits for a usage limit",
        }
    }
}

/// A UNIX-seconds time as this computer's user reads it, with the day when it is not today.
pub fn local_time(at: u64) -> String {
    let Some(at) = i64::try_from(at)
        .ok()
        .and_then(|at| chrono::DateTime::from_timestamp(at, 0))
    else {
        return "a later time".to_owned();
    };
    let at = at.with_timezone(&chrono::Local);
    let today = at.date_naive() == chrono::Local::now().date_naive();
    let format = if today { "%H:%M" } else { "%Y-%m-%d %H:%M" };
    at.format(format).to_string()
}

/// The command that lists a machine's sessions, and after them what the newest ones do.
pub fn list_sessions() -> String {
    format!(
        "{IN_USE}\n{LIST_SESSIONS} </dev/null || exit\n\
         newest 20 | while read -r id; do activity \"$id\"; done\n\
         limits | sed 's/^/limit /'"
    )
}

/// One session in JSON on each line.
pub const LIST_SESSIONS: &str = "bcode session list --all-directories --json";

/// What each session does that was asked about and that is understood.
pub fn activities(output: &str) -> BTreeMap<SessionId, Vec<SessionActivityState>> {
    output
        .lines()
        .filter_map(|line| {
            let (id, states) = line.split_once('\t')?;
            Some((id.parse().ok()?, serde_json::from_str(states).ok()?))
        })
        .collect()
}

/// What an agent does, if it does something.
pub fn doing_in(states: &[SessionActivityState]) -> Option<Doing> {
    let has = |wanted: &[SessionActivityState]| states.iter().any(|state| wanted.contains(state));
    if has(&[
        SessionActivityState::PermissionWait,
        SessionActivityState::InputWait,
    ]) {
        Some(Doing::Waiting)
    } else if has(&[SessionActivityState::Running, SessionActivityState::Queued]) {
        Some(Doing::Working)
    } else if has(&[SessionActivityState::LimitWait]) {
        Some(Doing::Limited(None))
    } else {
        None
    }
}

/// What the sessions do whose agents do something.
pub fn doing(output: &str) -> BTreeMap<SessionId, Doing> {
    let limits: BTreeMap<SessionId, u64> = output
        .lines()
        .filter_map(|line| {
            let (id, until) = line.strip_prefix("limit ")?.split_once(' ')?;
            Some((id.parse().ok()?, until.parse().ok()?))
        })
        .collect();
    activities(output)
        .into_iter()
        .filter_map(|(id, states)| {
            let doing = match doing_in(&states)? {
                Doing::Limited(_) => Doing::Limited(limits.get(&id).copied()),
                doing => doing,
            };
            Some((id, doing))
        })
        .collect()
}

/// The sessions in use on a running machine.
pub async fn in_use(provider: &Provider<'_>, machine: &Machine) -> Result<InUse, String> {
    let command = login(&format!("{IN_USE}\nin_use"));
    let output = remote(provider, machine, &command, &[]).await?;
    Ok(InUse::read(&output))
}

/// How many sessions of a machine a look asks about. Each takes a moment.
pub const MOST_SESSIONS: usize = 400;

/// What one look at a running machine told about its use.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LookedOver {
    pub in_use: InUse,
    /// Those of the sessions that work which only wait until somebody answers a question.
    pub waiting: Vec<SessionId>,
    /// Somebody has a terminal open there.
    pub has_terminal: bool,
    /// For how many seconds each command of `bcode machine run` has run that still does.
    pub commands: Vec<u64>,
    /// Bcode there told what every session does.
    pub is_known: bool,
    /// UNIX-seconds time by the machine's clock at which a session last changed, or 0.
    pub changed: u64,
    /// The time that its processors had worked for, in hundredths of a second, when the look began.
    pub worked_before: Option<u64>,
    /// The same when it ended. What the look needed is between them.
    pub worked_after: Option<u64>,
    /// For how long they worked while the look only waited, if it did.
    pub worked_meanwhile: Option<u64>,
}

impl LookedOver {
    pub fn read(text: &str) -> Self {
        let mut found = Self {
            in_use: InUse::read(text),
            ..Self::default()
        };
        let mut is_unsure = false;
        let mut worked = Vec::new();
        for line in text.lines() {
            let (word, number) = line
                .trim()
                .split_once(' ')
                .unwrap_or_else(|| (line.trim(), ""));
            match word {
                "terminal" => found.has_terminal = true,
                "command" => found.commands.push(number.parse().unwrap_or_default()),
                "known" => found.is_known = true,
                "unknown" => is_unsure = true,
                "waits" => found.waiting.extend(number.parse::<SessionId>()),
                "changed" => found.changed = number.parse().unwrap_or_default(),
                "worked" => worked.push(number.parse::<u64>().ok()),
                _ => {}
            }
        }
        found.is_known &= !is_unsure;
        found.worked_before = worked.first().copied().flatten();
        found.worked_after = worked.last().copied().flatten();
        if let [Some(before), Some(after), _] = worked[..] {
            found.worked_meanwhile = after.checked_sub(before);
        }
        found
    }

    /// Leave out the commands that have run for so many seconds.
    pub fn forget_commands(&mut self, limit: Option<u64>) {
        self.commands
            .retain(|ran| limit.is_none_or(|limit| *ran < limit));
    }
}

/// Look at how a running machine is used. With a pause, the look first waits there for so many seconds.
pub async fn look_over(
    provider: &Provider<'_>,
    machine: &Machine,
    pause: Option<u64>,
) -> Result<LookedOver, String> {
    let pause = pause.map_or_else(String::new, |pause| format!("worked; sleep {pause}; "));
    let command = login(&format!(
        "{IN_USE}\n{}\n{}\n{pause}worked; in_use {MOST_SESSIONS}; terminals; marks; \
         sessions {MOST_SESSIONS}; used; worked",
        used::SCRIPT,
        again::marks()
    ));
    let output = remote(provider, machine, &command, &[]).await?;
    provider.note_use(&machine.id, &output);
    Ok(LookedOver::read(&output))
}

/// Have Bcode run on a machine, so that it goes on with the sessions that wait there.
pub async fn start_bcode(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    let command = login("bcode server start </dev/null >&2");
    remote(provider, machine, &command, &[]).await.map(drop)
}

/// The sessions that were in use when an ended machine last saved its work.
pub async fn were_in_use(store: &Store<'_>, work: &Work) -> Result<InUse, String> {
    let text = store.read(&work.in_use_file()).await?;
    Ok(InUse::read(&text.unwrap_or_default()))
}

/// End what agents are doing on a machine, so that their sessions can go on elsewhere. With
/// `stops`, Bcode ends there too, so that it does not go on with one that waits for a usage limit.
pub async fn pause(provider: &Provider<'_>, machine: &Machine, stops: bool) -> Result<(), String> {
    let stop = if stops {
        "\nbcode server stop </dev/null >&2 || :"
    } else {
        ""
    };
    let command = login(&format!("{IN_USE}\npause_work{stop}"));
    remote(provider, machine, &command, &[]).await.map(drop)
}

/// Tell the agents of a machine that ended to go on here.
pub async fn resume(
    provider: &Provider<'_>,
    machine: &Machine,
    sessions: &[SessionId],
) -> Result<(), String> {
    for session in sessions {
        tell(provider, machine, *session, GO_ON, false).await?;
    }
    Ok(())
}

/// Send a message to an agent. With `now`, it gets that within what it does, at the next moment that
/// allows it.
pub async fn tell(
    provider: &Provider<'_>,
    machine: &Machine,
    session: SessionId,
    text: &str,
    now: bool,
) -> Result<(), String> {
    let steering = if now { " --steering" } else { "" };
    let command = login(&format!("bcode send {session} --stdin{steering} >&2"));
    (remote(provider, machine, &command, text.as_bytes()).await).map(drop)
}

/// Tells a session what is on the input, unless it was told this before. The connection may end at any
/// moment, also when the message is there already.
const TELL_ONCE: &str = r#"d=${XDG_STATE_HOME:-$HOME/.local/state}/bcode/told
mkdir -p "$d" && d=$d/$told || exit 1
if mkdir "$d" 2>/dev/null; then
    cat >"$d/text"
    # Without its end it never came.
    if [ "$(wc -c <"$d/text")" -eq "$size" ] && said=$(bcode send "$session" --stdin <"$d/text" 2>&1)
    then : >"$d/done"
    else rm -rf "$d"; printf '%s\n' "$said" >&2; exit 1
    fi
fi
[ -e "$d/done" ]"#;

/// The same, once for each name, however often it is tried. When nobody can tell whether it was told,
/// this fails and it is not told again.
pub async fn tell_once(
    provider: &Provider<'_>,
    machine: &Machine,
    session: SessionId,
    (name, text): (&str, &str),
) -> Result<(), String> {
    let size = text.len();
    let told = quote(&format!("{name}-{session}"));
    let command = login(&format!(
        "told={told} size={size} session={session} said=\n{TELL_ONCE}"
    ));
    (remote(provider, machine, &command, text.as_bytes()).await).map(drop)
}

/// How much of a command is told.
const MOST_TYPED: usize = 200;

/// A command that an agent runs, with its session where that is known.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Runs {
    pub session: Option<SessionId>,
    pub command: String,
}

/// What agents run on a machine now, which ends when it stops.
pub async fn runs(provider: &Provider<'_>, machine: &Machine) -> Result<Vec<Runs>, String> {
    let command = login(&format!("{IN_USE}\n{CUT_OFF}\ncut_off"));
    let output = remote(provider, machine, &command, &[]).await?;
    Ok(running(&output))
}

fn running(output: &str) -> Vec<Runs> {
    let ids = output
        .lines()
        .filter_map(|line| line.strip_prefix("session "));
    let sessions: Vec<SessionId> = ids.filter_map(|id| id.parse().ok()).collect();
    let lines = output.lines().filter_map(|line| line.strip_prefix("runs "));
    let all = lines.filter_map(|line| {
        let (session, line) = line.split_once(' ')?;
        let command = match script_of(line) {
            _ if line.starts_with("__CLAUDE_CC_COMMAND_TEXT=") => evaluated(line)?,
            Some(script) if is_wrapped(script) => evaluated(script)?,
            Some(script) => script.to_owned(),
            // A harness runs commands in a shell. Anything else it started for itself, such as a server
            // for its tools, and does so again.
            None if session == "-" => return None,
            None => line.to_owned(),
        };
        // What another session began has no user, who could tell it something.
        let session = session.parse().ok().filter(|id| sessions.contains(id));
        Some(Runs {
            session,
            command: printable(&command).chars().take(MOST_TYPED).collect(),
        })
    });
    all.collect()
}

/// What a shell was given to run, if this line starts one, itself or with what goes before `--`, such as a
/// sandbox.
fn script_of(line: &str) -> Option<&str> {
    let given = |line: &'_ str| -> Option<usize> {
        let (program, rest) = line.split_once(' ')?;
        let name = program.rsplit('/').next()?;
        if !matches!(
            name,
            "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash" | "fish"
        ) {
            return None;
        }
        let mut at = program.len() + 1;
        for word in rest.split(' ') {
            at += word.len() + 1;
            let options = word.strip_prefix('-')?;
            if !options.starts_with('-') && options.ends_with('c') {
                return (at < line.len()).then_some(at);
            }
        }
        None
    };
    let after = line
        .match_indices(" -- ")
        .map(|(at, dashes)| at + dashes.len());
    std::iter::once(0)
        .chain(after)
        .find_map(|start| Some(&line[start + given(&line[start..])?..]))
}

/// Whether Claude Code put something around the command that an agent typed: it brings its shell into the
/// state of the user's before that, from a file, and has it note its directory afterwards.
fn is_wrapped(script: &str) -> bool {
    script.contains("shell-snapshots/") || script.contains("&& pwd -P >|")
}

/// The command that an agent typed, out of what is around it. Nothing else of that is told, so there is
/// none when it looks different.
fn evaluated(script: &str) -> Option<String> {
    let (_, evaluated) = script.split_once("eval ")?;
    let mut command = String::new();
    let mut quote = None;
    let mut letters = evaluated.chars().peekable();
    while let Some(letter) = letters.next() {
        match (quote, letter) {
            (None, '\'' | '"') => quote = Some(letter),
            (Some(open), _) if letter == open => quote = None,
            (None, '\\') => command.extend(letters.next()),
            (Some('"'), '\\') => {
                let is_escape = |next: &char| matches!(next, '"' | '\\' | '$' | '`');
                command.push(letters.next_if(is_escape).unwrap_or(letter));
            }
            (None, ' ') => break,
            _ => command.push(letter),
        }
    }
    (!command.is_empty()).then_some(command)
}

/// Look only at what is in use on a machine, which is noted.
pub async fn look_at_use(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    let command = login(&format!("{}\nused", used::SCRIPT));
    let output = remote(provider, machine, &command, &[]).await?;
    provider.note_use(&machine.id, &output);
    Ok(())
}

/// Let the machine save its work from now until it ends.
pub async fn keep(
    store: &Store<'_>,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<Work, String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let id = &provider.info.provider_id;
    let work = Work {
        provider: id.clone(),
        machine: machine.id.clone(),
        name: machine.name.clone(),
        file: format!("work/{id}-{}.tar.gz", machine.id),
        ends: machine.stops_at.unwrap_or(now + USUAL_LIFE),
    };
    let lifetime = (work.ends.saturating_sub(now) + SHORT_LINK).min(LONGEST_LINK);
    let names = vec![work.file.clone(), work.in_use_file()];
    let links = store.links(names, true, lifetime).await?;
    let command = login(&start_script(work.ends));
    remote(provider, machine, &command, links.join("\n").as_bytes()).await?;
    Ok(work)
}

fn start_script(ends: u64) -> String {
    format!("ends={ends}\nscript={}\n{START}", quote(SAVE))
}

/// Have a running machine save its work now. Returns the checkouts of which not everything could be
/// saved.
pub async fn save_now(provider: &Provider<'_>, machine: &Machine) -> Result<Vec<String>, String> {
    let command =
        login("sh \"${XDG_STATE_HOME:-$HOME/.local/state}/bcode/work/save\" once </dev/null");
    let output = remote(provider, machine, &command, &[])
        .await
        .map_err(|error| format!("{} could not save its work: {error}", machine.name))?;
    Ok(unsaved(&output))
}

fn unsaved(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| {
            // As machines say it that an earlier version set up.
            let before = || line.strip_prefix("could not save ");
            line.strip_prefix("unsaved ").or_else(before)
        })
        // Text from a machine must not control this terminal.
        .map(|path| path.replace(char::is_control, " "))
        .collect()
}

/// Checkouts as the user reads them.
pub fn in_home(checkouts: &[String]) -> String {
    let checkouts: Vec<_> = checkouts.iter().map(|path| format!("~/{path}")).collect();
    checkouts.join(", ")
}

/// What came of putting work back.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Restored {
    /// Checkouts that are as they were.
    pub checkouts: Vec<String>,
    /// Checkouts that could not be put back. What was saved of them is in ~/unrestored there.
    pub failed: Vec<String>,
    /// Checkouts that lack something, since the earlier machine could not save it.
    pub unsaved: Vec<String>,
    /// The earlier home directory, when sessions will not find their directories under it.
    pub missing_home: Option<String>,
}

/// Put saved work on a new machine.
pub async fn restore(
    store: &Store<'_>,
    work: &Work,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<Restored, String> {
    let link = store
        .links(vec![work.file.clone()], false, SHORT_LINK)
        .await?;
    let input = format!("{}\n", link.concat());
    let output = remote(provider, machine, &login(RESTORE), input.as_bytes()).await?;
    Ok(restored(&output))
}

fn restored(output: &str) -> Restored {
    let mut restored = Restored::default();
    for line in output.lines() {
        // Text from a machine must not control this terminal.
        let line = line.replace(char::is_control, " ");
        if let Some(home) = line.strip_prefix("!home ") {
            restored.missing_home = Some(home.to_owned());
        } else if let Some(path) = line.strip_prefix('+') {
            restored.checkouts.push(path.to_owned());
        } else if let Some(path) = line.strip_prefix('!') {
            restored.failed.push(path.to_owned());
        } else if let Some(path) = line.strip_prefix('?') {
            restored.unsaved.push(path.to_owned());
        }
    }
    let unsaved = &restored.unsaved;
    restored.checkouts.retain(|path| !unsaved.contains(path));
    restored
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write as _,
        path::Path,
        process::{Command, Stdio},
    };

    fn sh(home: &Path, script: &str, input: &str) -> String {
        let mut child = Command::new("sh")
            .args(["-c", script])
            .env("HOME", home)
            .env_remove("XDG_STATE_HOME")
            .env_remove("BCODE_SESSION_STORE_DIR")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("shell");
        let mut stdin = child.stdin.take().expect("input");
        stdin.write_all(input.as_bytes()).expect("written");
        drop(stdin);
        let output = child.wait_with_output().expect("output");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).expect("text")
    }

    /// What a user sees of a checkout.
    const SHOW: &str = r#"for at in web side "own work"; do
        cd "$HOME/$at"
        git status --short --branch
        git log --format='%s %D' -3
        git stash list
        git diff; git diff --staged
        cat new 2>/dev/null
    done"#;

    #[test]
    fn work_goes_on_elsewhere_as_it_was_left() {
        let directory = tempfile::tempdir().expect("directory");
        let directory = directory.path().canonicalize().expect("path");
        let [old, new] = ["old", "new"].map(|name| directory.join(name));
        std::fs::create_dir(&old).expect("home");
        std::fs::create_dir(&new).expect("home");
        let set_up = r#"set -e
            git config --file "$HOME/id" user.name a; git config --file "$HOME/id" user.email a@b
            export GIT_CONFIG_GLOBAL="$HOME/id"
            git init -q --bare -b main ../origin
            git clone -q ../origin web 2>/dev/null; cd web
            for file in one two three; do echo $file >$file; done
            echo ignored >.gitignore; git add .; git commit -qm first; git push -q origin main 2>/dev/null; git remote set-head origin main
            echo a >>one; git stash -q; echo b >>two; git stash -q
            echo pushed not >four; git add four; git commit -qm second
            git branch other HEAD^
            echo staged >>one; git add one; echo more >>one; rm two; echo new >new; echo x >ignored
            git worktree add -q -b side ../side 2>/dev/null; cd ../side; echo side >new; git add new
            cd ..; git init -q -b main "own work"; cd "own work"; echo alone >new
            mkdir -p "$HOME/.local/state/bcode/sessions/s1" "$HOME/.claude/projects/p"
            echo db >"$HOME/.local/state/bcode/sessions/s1/session.db"
            mkdir "$HOME/.local/state/bcode/sessions/usage-limits"
            echo waits >"$HOME/.local/state/bcode/sessions/usage-limits/s1.json"
            mkdir "$HOME/.local/state/bcode/daemon-execution-lifetimes"
            echo ran >"$HOME/.local/state/bcode/daemon-execution-lifetimes/a.json"
            echo log >"$HOME/.claude/projects/p/log.jsonl""#;
        sh(&old, set_up, "");
        let before = sh(&old, SHOW, "");
        let link = format!("file://{}/saved", directory.display());
        // As \`start\` leaves it, without the loop.
        let start = start_script(0).replace("nohup sh", ": ");
        sh(
            &old,
            &start,
            &format!("{link}\nfile://{}/in-use", directory.display()),
        );
        // What the loop does first.
        sh(
            &old,
            "echo 'working 1 6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a10' >.local/state/bcode/work/in_use",
            "",
        );
        let once = "sh .local/state/bcode/work/save once";
        assert_eq!(sh(&old, once, ""), "");
        assert_eq!(sh(&old, SHOW, ""), before, "saving changes nothing");
        assert_eq!(sh(&old, "git -C web for-each-ref refs/bcode", ""), "");

        // A layer may have brought a checkout already, and the remote may have moved on.
        sh(
            &new,
            "git clone -q ../origin web && ! ls web/four 2>/dev/null",
            "",
        );
        let limits = ".local/state/bcode/sessions/usage-limits";
        sh(
            &new,
            &format!("mkdir -p {limits}; echo own >{limits}/s2.json"),
            "",
        );
        let output = sh(&new, RESTORE, &format!("{link}\n"));
        assert_eq!(sh(&new, &format!("cat {limits}/*"), ""), "waits\nown\n");
        let result = restored(&output);
        assert_eq!(result.failed, Vec::<String>::new());
        assert_eq!(result.checkouts.len(), 3);
        assert_eq!(result.missing_home, None);
        assert_eq!(sh(&new, SHOW, ""), before);
        assert_eq!(sh(&new, "git -C web for-each-ref refs/bcode", ""), "");
        let kept = "cat .local/state/bcode/sessions/*/session.db .local/state/bcode/daemon-*/a.json \
            .claude/projects/p/log.jsonl; ls -A .cache";
        assert_eq!(sh(&new, kept, ""), "db\nran\nlog\n");

        let in_use = std::fs::read_to_string(directory.join("in-use")).expect("sent");
        assert_eq!(InUse::read(&in_use).working.len(), 1);

        // Again, over work that is there now.
        let again = restored(&sh(&new, RESTORE, &format!("{link}\n")));
        assert_eq!(again.failed.len(), 3);
        assert_eq!(sh(&new, SHOW, ""), before, "nothing is overwritten");

        // Nothing new is not sent again.
        std::fs::remove_file(directory.join("saved")).expect("removed");
        sh(&old, once, "");
        assert!(!directory.join("saved").exists());
        sh(&old, "echo more >web/new; rm -r .claude", "");
        sh(&old, once, "");
        assert!(directory.join("saved").exists());
    }

    #[test]
    fn a_project_outside_of_the_home_directory_is_saved_and_found_again() {
        let directory = tempfile::tempdir().expect("directory");
        let directory = directory.path().canonicalize().expect("path");
        let [old, new] = ["old", "new"].map(|name| directory.join(name));
        std::fs::create_dir(&old).expect("home");
        std::fs::create_dir(&new).expect("home");
        let set_up = r#"set -e
            git config --file "$HOME/id" user.name a; git config --file "$HOME/id" user.email a@b
            export GIT_CONFIG_GLOBAL="$HOME/id"
            git init -q --bare -b main ../origin
            mkdir ../service; git clone -q ../origin ../service/web 2>/dev/null
            ln -s "$(cd ../service/web && pwd -P)" web
            mkdir -p .local/state/bcode; echo web >.local/state/bcode/linked-projects
            cd web; echo one >one; git add .; git commit -qm first; git push -q origin main 2>/dev/null
            echo new >new; git worktree add -q -b side ../side 2>/dev/null; echo side >../side/two"#;
        sh(&old, set_up, "");
        let look = concat!(include_str!("checkouts.sh"), "checkouts");
        assert_eq!(
            sh(&old, look, ""),
            "web\n../service/side\n".replace("../", &up(&old))
        );
        let link = format!("file://{}/saved", directory.display());
        let start = start_script(0).replace("nohup sh", ": ");
        let links = format!("{link}\nfile://{}/in-use", directory.display());
        sh(&old, &start, &links);
        sh(&old, "echo >.local/state/bcode/work/in_use", "");
        assert_eq!(sh(&old, "sh .local/state/bcode/work/save once", ""), "");
        // The other machine has nothing like it.
        std::fs::rename(directory.join("service"), directory.join("gone")).expect("moved");
        let result = restored(&sh(&new, RESTORE, &format!("{link}\n")));
        assert_eq!(result.failed, Vec::<String>::new());
        assert_eq!(sh(&new, "cat web/new", ""), "new\n");
        let there = directory.join("service");
        for (file, text) in [("web/new", "new\n"), ("side/two", "side\n")] {
            assert_eq!(
                std::fs::read_to_string(there.join(file)).expect("found"),
                text
            );
        }
        // Where that place cannot be made, all is in the home directory.
        std::fs::rename(&there, directory.join("gone too")).expect("moved");
        std::fs::write(&there, "in the way").expect("written");
        let other = directory.join("other");
        std::fs::create_dir(&other).expect("home");
        let result = restored(&sh(&other, RESTORE, &format!("{link}\n")));
        assert_eq!(result.failed, Vec::<String>::new());
        assert_eq!(sh(&other, "cat web/new side/two", ""), "new\nside\n");
    }

    /// The way from a home directory to the root, and to this test's directory.
    fn up(home: &Path) -> String {
        let root = "../".repeat(home.components().count() - 1);
        let parent = home.parent().expect("parent").display().to_string();
        format!("{root}{}/", parent.trim_start_matches('/'))
    }

    #[test]
    fn a_home_directory_that_is_a_checkout_is_saved_but_overwrites_nothing() {
        let directory = tempfile::tempdir().expect("directory");
        let directory = directory.path().canonicalize().expect("path");
        let [old, new] = ["old", "new"].map(|name| directory.join(name));
        std::fs::create_dir(&old).expect("home");
        std::fs::create_dir(&new).expect("home");
        let set_up = r"set -e
            git init -q -b main
            echo first >.profile; git add .profile
            git -c user.name=a -c user.email=a@b commit -qm first
            echo changed >.profile; echo staged >.vimrc; git add .vimrc; echo secret >key";
        sh(&old, set_up, "");
        let link = format!("file://{}/saved", directory.display());
        let start = start_script(0).replace("nohup sh", ": ");
        sh(
            &old,
            &start,
            &format!("{link}\nfile://{}/in-use", directory.display()),
        );
        sh(&old, "echo >.local/state/bcode/work/in_use", "");
        let once = "sh .local/state/bcode/work/save once";
        assert_eq!(sh(&old, once, ""), "");

        sh(&new, "echo own >.profile", "");
        let result = restored(&sh(&new, RESTORE, &format!("{link}\n")));
        assert_eq!(result.failed, ["."]);
        let look = r"cat .profile; git clone -q unrestored/1/bundle got 2>/dev/null
            cd got && git fetch -q origin refs/bcode/work && git ls-tree --name-only FETCH_HEAD
            git show FETCH_HEAD:.profile";
        assert_eq!(
            sh(&new, look, ""),
            "own\n.profile\n.vimrc\nchanged\n",
            "everything of the checkout, and nothing else"
        );

        // Git does not list what it ignores, so a clean checkout there proves nothing.
        sh(&new, "git init -q -b main; echo '*' >.git/info/exclude", "");
        let result = restored(&sh(&new, RESTORE, &format!("{link}\n")));
        assert_eq!(result.failed, ["."]);
        assert_eq!(
            sh(&new, "cat .profile; ls .vimrc 2>/dev/null || :", ""),
            "own\n"
        );
    }

    #[test]
    fn what_cannot_be_saved_is_told_there_and_on_the_next_machine() {
        let directory = tempfile::tempdir().expect("directory");
        let directory = directory.path().canonicalize().expect("path");
        let [old, new] = ["old", "new"].map(|name| directory.join(name));
        std::fs::create_dir(&old).expect("home");
        std::fs::create_dir(&new).expect("home");
        // Git refuses to add a repository without commits, and passes over closed directories.
        let set_up = "git init -q web; echo kept >web/new; git init -q web/tool; echo x >web/tool/x
            git init -q closed; mkdir closed/off; echo x >closed/off/x; echo kept >closed/new
            chmod 0 closed/off; git init -q broken; rm broken/.git/HEAD; git init -q good";
        sh(&old, set_up, "");
        let link = format!("file://{}/saved", directory.display());
        let start = start_script(0).replace("nohup sh", ": ");
        let links = format!("{link}\nfile://{}/in-use", directory.display());
        sh(&old, &start, &links);
        let work = old.join(".local/state/bcode/work");
        std::fs::write(work.join("in_use"), "").expect("written");
        let once = || {
            let mut told = unsaved(&sh(&old, "sh .local/state/bcode/work/save once", ""));
            told.sort();
            told
        };
        let mut expected = vec!["broken", "closed", "web"];
        if std::fs::read_dir(old.join("closed/off")).is_ok() {
            // Nothing is closed to this user.
            expected.remove(1);
        }
        assert_eq!(once(), expected);
        assert_eq!(once(), expected, "also when nothing changed");
        sh(&old, "chmod 700 closed/off", "");

        let restored = restored(&sh(&new, RESTORE, &format!("{link}\n")));
        let mut lacking = restored.unsaved;
        lacking.sort();
        assert_eq!(lacking, expected);
        assert_eq!(restored.failed, Vec::<String>::new());
        assert!(restored.checkouts.contains(&"good".to_owned()));
        assert!(!restored.checkouts.contains(&"web".to_owned()));
        assert_eq!(sh(&new, "cat web/new closed/new", ""), "kept\nkept\n");

        sh(&old, "rm -r web/tool broken", "");
        assert_eq!(once(), Vec::<String>::new());
        assert_eq!(unsaved("Welcome!\ncould not save own work"), ["own work"]);
    }

    #[test]
    fn worktrees_go_on_elsewhere_from_wherever_they_are() {
        let directory = tempfile::tempdir().expect("directory");
        let directory = directory.path().canonicalize().expect("path");
        let [old, new] = ["old", "new"].map(|name| directory.join(name));
        std::fs::create_dir(&old).expect("home");
        std::fs::create_dir(&new).expect("home");
        let set_up = "git init -q web; cd web; echo one >one; git add .
            git -c user.name=a -c user.email=a@b commit -qm one
            for at in .claude/worktrees/x a/b/c/d/deep ../../clean ../../outside; do
                git worktree add -q -b \"$(basename $at)\" $at 2>/dev/null
            done
            for at in .claude/worktrees/x a/b/c/d/deep ../../outside; do echo $at >$at/new; done";
        sh(&old, set_up, "");
        let link = format!("file://{}/saved", directory.display());
        let start = start_script(0).replace("nohup sh", ": ");
        let links = format!("{link}\nfile://{}/in-use", directory.display());
        sh(&old, &start, &links);
        std::fs::write(old.join(".local/state/bcode/work/in_use"), "").expect("written");
        let told = unsaved(&sh(&old, "sh .local/state/bcode/work/save once", ""));
        // There may be no such place on another machine, so that this has to be known.
        let outside = directory.join("outside").display().to_string();
        assert_eq!(told, [outside]);
        let restored = restored(&sh(&new, RESTORE, &format!("{link}\n")));
        assert_eq!(restored.failed, Vec::<String>::new());
        let there = "cd web; for at in .claude/worktrees/x a/b/c/d/deep; do
            git -C $at symbolic-ref --short HEAD; cat $at/one $at/new; done";
        let same = "x\none\n.claude/worktrees/x\ndeep\none\na/b/c/d/deep\n";
        assert_eq!(sh(&new, there, ""), same);
    }

    #[test]
    fn sessions_in_use_are_told_by_the_machine() {
        let directory = tempfile::tempdir().expect("directory");
        let home = directory.path();
        let set_up = r#"mkdir bin; cat >bin/bcode <<'END'
#!/bin/sh
echo "$*" >>"$HOME/asked"
list() { printf '{"parent_id":%s,"id":"%s","name":"a \\"id\\":\\"b\\"","updated_at_ms":%s,"location":{"location_id":"x"}}\n' "$@"; }
case "$1 $2" in
"session list")
    if [ "$4" = --with-status ]; then echo '{"catalog_status":"loaded"}'; exit; fi
    list null 6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a10 300
    list null 6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a11 200
    list null 6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a12 1000
    list '"6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a10"' 6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a13 2000 ;;
"session activity")
    case $3 in
    *a10) state=$(cat "$HOME/own") ;;
    *a13) if grep -q "^cancel $3" "$HOME/asked"; then state=interrupted; else state=running; fi ;;
    *a11) state=$(cat "$HOME/state") ;;
    *) state=idle ;;
    esac
    printf '%s\t["%s"]\n' "$3" $state
    [ "${4:-}" = --children ] || exit 0
    [ "$3" != 6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a10 ] || "$0" session activity 6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a13
    echo 'coverage="complete" next_after=none observed_at_ms=1' ;;
"session limits")
    printf '[{"continues_at_ms":1800000030500,"limit":"five_hour","resets_at_ms":1800000000000,"session_id":"%s"}' 6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a11
    printf ',{"continues_at_ms":1800000060500,"limit":null,"resets_at_ms":null,"session_id":"%s"}]\n' 6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a12 ;;
esac
END
echo idle >state; echo running >own
cat >bin/ps <<'END'
#!/bin/sh
cat "$HOME/programs"
END
chmod +x bin/bcode bin/ps
printf '?? bcode server run\npts/0 -bash\npts/1 bcode tui 6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a11\n' >programs"#;
        sh(home, set_up, "");
        let ask = |what: &str| {
            let script = format!("PATH=\"$HOME/bin:$PATH\"\n{IN_USE}\n{what}");
            InUse::read(&sh(home, &script, ""))
        };
        let [working, shown] = [0, 1].map(|last| {
            format!("6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a1{last}")
                .parse::<SessionId>()
                .expect("id")
        });
        let before = ask("in_use");
        assert_eq!(before.working, [working]);
        assert_eq!(before.shown, Some(shown));
        sh(home, "echo 'ttys001 /opt/bin/bcode' >programs", "");
        let newest = "6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a12".parse::<SessionId>();
        assert_eq!(ask("in_use").shown, newest.ok(), "nothing tells which");
        let script = format!("PATH=\"$HOME/bin:$PATH\"\n{}", list_sessions());
        let output = sh(home, &script, "");
        assert_eq!(output.matches("\"parent_id\"").count(), 4);
        assert_eq!(doing(&output), BTreeMap::from([(working, Doing::Working)]));
        let asks = format!("{working}\t[\"running\",\"input_wait\"]\n{shown}\t[\"idle\"]");
        assert_eq!(doing(&asks), BTreeMap::from([(working, Doing::Waiting)]));

        // One that waits for a usage limit is no work, and is left as it is.
        sh(home, "echo limit_wait >state; echo '?? x' >programs", "");
        let limited = |until| Limited { id: shown, until };
        let waits = ask("in_use");
        assert_eq!(waits.working, [working]);
        assert_eq!(waits.shown, None);
        assert_eq!(waits.limited, [limited(1_800_000_030)]);
        let output = sh(home, &script, "");
        let until = Doing::Limited(Some(1_800_000_030));
        assert_eq!(doing(&output).get(&shown), Some(&until));
        assert_eq!(until.limit(), Some(limited(1_800_000_030).state()));
        assert_eq!(limited(0).state(), waits_for_limit(None));
        let unknown = format!("{shown}\t[\"limit_wait\"]");
        assert_eq!(
            doing(&unknown),
            BTreeMap::from([(shown, Doing::Limited(None))])
        );

        for (programs, has_terminal) in [("??\n?  \n-", false), ("?\npts/0", true)] {
            std::fs::write(home.join("programs"), programs).expect("programs");
            let script = format!("PATH=\"$HOME/bin:$PATH\"\n{IN_USE}\nterminals");
            assert_eq!(!sh(home, &script, "").is_empty(), has_terminal);
        }
        // More sessions than were asked about may do something.
        let many = |most: usize| {
            let script = format!("PATH=\"$HOME/bin:$PATH\"\n{IN_USE}\nsessions {most}");
            LookedOver::read(&sh(home, &script, ""))
        };
        assert!(many(MOST_SESSIONS).is_known && !many(1).is_known);
        // One that rests while another that it began works, works too.
        sh(home, "echo '?? x' >programs; echo idle >own", "");
        assert_eq!(ask("in_use").working, [working]);
        let after = ask("pause_work; in_use");
        assert_eq!(after.working, Vec::<SessionId>::new());
        assert_eq!(after.limited, waits.limited);
        assert!(!after.is_empty() && InUse::default().is_empty());
    }
}
