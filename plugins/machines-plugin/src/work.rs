//! Work on machines that run out of time. Such a machine saves what is only on it to a store, by
//! itself, so that another one can go on with it even when this computer was off meanwhile.
use crate::{
    providers::Provider,
    setup::{login, quote, remote},
    stores::Store,
};
use bcode_machine_models::Machine;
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
const IN_USE: &str = include_str!("in_use.sh");
const RESTORE: &str = include_str!("restore.sh");
/// Stores do not make links that last longer.
const LONGEST_LINK: u64 = 7 * 24 * 60 * 60;
/// For one that is used right away.
const SHORT_LINK: u64 = 60 * 60;
/// Assumed of a machine that does not tell when it stops.
const USUAL_LIFE: u64 = 24 * 60 * 60;

const GO_ON: &str = "The machine you were working on reached its time limit, so this session goes on \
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
}

impl InUse {
    pub const fn is_empty(&self) -> bool {
        self.working.is_empty() && self.shown.is_none()
    }

    fn read(text: &str) -> Self {
        let mut found = Self::default();
        for line in text.lines() {
            let mut words = line.split_whitespace();
            let (Some(state @ ("working" | "shown")), Some(terminals), Some(id), None) =
                (words.next(), words.next(), words.next(), words.next())
            else {
                continue;
            };
            let Ok(id) = id.parse::<SessionId>() else {
                continue;
            };
            if state == "working" {
                found.working.push(id);
            }
            if terminals != "0" {
                found.shown.get_or_insert(id);
            }
        }
        found
    }
}

/// What the agent of a session does now.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Doing {
    Working,
    /// It asked something, or needs a permission.
    Waiting,
}

impl Doing {
    /// How it is shown.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Waiting => "waits for you",
        }
    }
}

/// The command that lists a machine's sessions, and after them what the newest ones do.
pub fn list_sessions() -> String {
    format!(
        "{IN_USE}\n{LIST_SESSIONS} </dev/null || exit\n\
         newest 20 | while read -r id; do activity \"$id\"; done"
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
    } else {
        None
    }
}

/// What the sessions do whose agents do something.
pub fn doing(output: &str) -> BTreeMap<SessionId, Doing> {
    activities(output)
        .into_iter()
        .filter_map(|(id, states)| Some((id, doing_in(&states)?)))
        .collect()
}

/// The sessions in use on a running machine.
pub async fn in_use(provider: &Provider<'_>, machine: &Machine) -> Result<InUse, String> {
    let command = login(&format!("{IN_USE}\nin_use"));
    let output = remote(provider, machine, &command, &[]).await?;
    Ok(InUse::read(&output))
}

/// The sessions that were in use when an ended machine last saved its work.
pub async fn were_in_use(store: &Store<'_>, work: &Work) -> Result<InUse, String> {
    let text = store.read(&work.in_use_file()).await?;
    Ok(InUse::read(&text.unwrap_or_default()))
}

/// End what agents are doing on a machine, so that their sessions can go on elsewhere.
pub async fn pause(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    let command = login(&format!("{IN_USE}\npause_work"));
    remote(provider, machine, &command, &[]).await.map(drop)
}

/// Tell the agents of a machine that ended to go on here.
pub async fn resume(
    provider: &Provider<'_>,
    machine: &Machine,
    sessions: &[SessionId],
) -> Result<(), String> {
    for session in sessions {
        let command = login(&format!("bcode send {session} --stdin >&2"));
        remote(provider, machine, &command, GO_ON.as_bytes()).await?;
    }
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

/// Have a running machine save its work now.
pub async fn save_now(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    let command =
        login("sh \"${XDG_STATE_HOME:-$HOME/.local/state}/bcode/work/save\" once </dev/null >&2");
    remote(provider, machine, &command, &[])
        .await
        .map(drop)
        .map_err(|error| format!("{} could not save its work: {error}", machine.name))
}

/// What came of putting work back.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Restored {
    /// Checkouts that are as they were.
    pub checkouts: Vec<String>,
    /// Checkouts that could not be put back. What was saved of them is in ~/unrestored there.
    pub failed: Vec<String>,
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
        }
    }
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
        let output = sh(&new, RESTORE, &format!("{link}\n"));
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
    fn sessions_in_use_are_told_by_the_machine() {
        let directory = tempfile::tempdir().expect("directory");
        let home = directory.path();
        let set_up = r#"mkdir bin; cat >bin/bcode <<'END'
#!/bin/sh
echo "$*" >>"$HOME/asked"
list() { printf '{"parent_id":%s,"id":"%s","name":"a \\"id\\":\\"b\\"","updated_at_ms":%s,"location":{"location_id":"x"}}\n' "$@"; }
case "$1 $2" in
"session list")
    list null 6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a10 300
    list null 6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a11 200
    list null 6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a12 1000
    list '"6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a10"' 6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a13 2000 ;;
"session activity")
    case $3 in
    *a10 | *a13) if grep -q "^cancel $3" "$HOME/asked"; then state=interrupted; else state=running; fi ;;
    *) state=idle ;;
    esac
    printf '%s\t["%s"]\n' "$3" $state ;;
esac
END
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
        let after = ask("pause_work; in_use");
        assert_eq!(after.working, Vec::<SessionId>::new());
        assert!(!after.is_empty() && InUse::default().is_empty());
    }
}
