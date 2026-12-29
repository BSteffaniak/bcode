//! Taking what Bcode put on a computer that the user already had off it again: `bcode machine clear`.
//!
//! That computer keeps a record of it, see [`crate::put`], and only that is undone. Whatever cannot be
//! undone stays noted there and here, so that the same command goes on with it.
use crate::{
    carry::forget_work,
    claude,
    cli::{printable, settings_of},
    config::Settings,
    ending::{self, Lost},
    find::find,
    placement::going::For,
    providers::{Provider, Providers},
    put::Put,
    record, rest,
    setup::{self, login, quote, remote},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bcode_client::BcodeClient;
use bcode_machine_models::Machine;
use bcode_session_models::SessionId;
use clap::Args;
use serde::Deserialize;
use std::{collections::BTreeSet, fmt::Write as _, path::PathBuf};

#[derive(Debug, Args)]
pub struct Clear {
    /// A computer that you already had, by name.
    pub name: String,
    /// Delete the sessions there too that were started from this computer, with those that their
    /// agents started. All others stay in any case.
    #[arg(long)]
    pub sessions: bool,
    /// Do not ask before sessions are deleted. What was put there before there was a record of it is
    /// asked for in any case.
    #[arg(long, short)]
    pub yes: bool,
}

/// Separates an answer from what a login shell prints first.
const MARK: &str = "--- record ---";
/// What the record calls the settings of Claude Code there, of whatever path.
const CLAUDE: &str = "the settings of Claude Code";
/// How many sessions are deleted at most, with those that their agents started.
const MOST_SESSIONS: usize = 10_000;

pub async fn clear(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    options: Clear,
) -> Result<(), String> {
    let tell = |line: &str| eprintln!("{line}");
    let last = clear_with(
        client,
        providers,
        settings,
        options,
        (ending::confirm, tell),
    )
    .await?;
    if let Some(last) = last {
        println!("{last}");
    }
    Ok(())
}

/// The same, with what asks a question that is answered with yes or no, and what tells a line. Returns the
/// last line, unless something from here is left there.
pub async fn clear_with(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    options: Clear,
    (ask, tell): (
        impl Fn(&str) -> Result<bool, String> + Send + Sync,
        impl Fn(&str) + Send + Sync,
    ),
) -> Result<Option<String>, String> {
    let name = &options.name;
    let (provider, machine) = find(providers, name).await?;
    if !provider.info.existing {
        return Err(format!(
            "{name} is no computer that you already had; `bcode machine delete {name}` ends it"
        ));
    }
    let id = &provider.info.provider_id;
    let is_known = record::is_known(id, &machine.id);
    provider.has_no_broker(&machine.id).await?;
    let (_used, machine) = rest::keep_running(provider, &machine, For::Moment).await?;
    let put = Put::on(provider, &machine)?.ok_or("there is no record of such a computer")?;
    let there = There {
        put,
        provider,
        machine: &machine,
    };
    let told = there.told().await?;
    let is_mine = told.iter().any(|(kind, _)| kind == "mine");
    let has_older = told.iter().any(|(kind, _)| kind.starts_with(OLDER));
    if !is_mine && !has_older && !is_known {
        return Err(format!("nothing was put on {name} from this computer"));
    }
    let sessions: Vec<_> = of(&told, "sessions").collect();
    if options.sessions && !sessions.is_empty() {
        let lost = format!("{} sessions of agents, for good", sessions.len());
        let lost = [Lost::of(machine.name.clone(), &[lost])];
        ending::agree_to(("Clear", "taken away"), &lost, options.yes)?;
    }
    there.stop_daemons().await.map_err(|reason| {
        format!("Bcode on {name} may be in use, so nothing was taken away: {reason}")
    })?;

    let mut done = Done::default();
    there.undo(settings, &mut done).await;
    if options.sessions {
        for session in &sessions {
            if let Err(error) = there.delete_session(session).await {
                done.failed
                    .push(format!("the session {session} stays: {error}"));
            }
        }
    }
    // One may have begun since, and would lose its program.
    if let Err(error) = there.stop_daemons().await {
        done.failed.push(error);
    }
    if done.failed.is_empty() {
        // Until then it may be needed to undo the rest.
        done.of(there.script("undo_program").await);
    }
    let left = there.ask_for_older((ask, &tell), &mut done).await?;
    if done.failed.is_empty() {
        there.close(&mut done).await;
    }
    done.tell(name, &tell);
    if !options.sessions && !sessions.is_empty() {
        tell(&format!(
            "{} sessions that were started from here stay in ~/.local/state/bcode there.",
            sessions.len()
        ));
    }
    let notes: Vec<_> = of(&told, "notes").map(printable).collect();
    if !notes.is_empty() {
        tell(&format!(
            "Nobody can tell what this did there: {}.",
            notes.join("; ")
        ));
    }
    if !done.failed.is_empty() {
        return Err(format!(
            "not everything was taken off {name}: {}\nThe same command goes on with it.",
            done.failed.join("; ")
        ));
    }
    if left > 0 {
        return if is_mine {
            Ok(None)
        } else {
            Err(format!(
                "nothing else is known to be from this computer on {name}"
            ))
        };
    }
    let record = record::load(id, &machine);
    match record.and_then(|record| record.work) {
        Some(work) => forget_work(client, settings, &work).await?,
        None => record::forget(id, &machine.id)?,
    }
    Ok(done.last(name))
}

/// What the kinds of things begin with that were put there before there was a record.
const OLDER: &str = "older-";

type Told = Vec<(String, String)>;

fn of<'t>(told: &'t Told, kind: &'t str) -> impl Iterator<Item = &'t str> {
    let all = told.iter().filter(move |(one, _)| one == kind);
    all.map(|(_, what)| &**what)
}

/// What was undone, and what was not.
#[derive(Default)]
struct Done {
    told: Told,
    notes: Vec<String>,
    failed: Vec<String>,
}

impl Done {
    fn of(&mut self, step: Result<Told, String>) {
        match step {
            Ok(told) => {
                for (kind, what) in &told {
                    let what = printable(what);
                    self.failed.extend(match &**kind {
                        "failed" => Some(format!("{what} could not be put back as it was")),
                        "failed-sign-in" => Some(format!("the sign-in {what} stays")),
                        "running" => Some(format!("Bcode runs there again, so {what} stays")),
                        _ => None,
                    });
                }
                self.told.extend(told);
            }
            Err(error) => self.failed.push(error),
        }
    }

    /// What is said in the end, unless something from here is left there.
    fn last(&self, name: &str) -> Option<String> {
        let has = |kind| of(&self.told, kind).next().is_some();
        if has("holds") {
            None
        } else if has("changed") {
            Some(format!(
                "{name}: everything else that Bcode put there from here is gone"
            ))
        } else {
            Some(format!("{name}: what Bcode put there from here is gone"))
        }
    }

    fn tell(&self, name: &str, tell: &impl Fn(&str)) {
        for (kind, words) in [
            ("back", "as they were before again"),
            ("changed", "changed there, so they stay"),
            (
                "beside",
                "what was there before Bcode came, for you to compare",
            ),
            (
                "holds",
                "changed there, and still with a credential from here; take that out, and the same \
                 command looks again",
            ),
            (
                "renewed",
                "had a newer sign-in of the same account, which is gone too",
            ),
            ("shared", "still used by another computer, so they stay"),
        ] {
            let paths: BTreeSet<_> = of(&self.told, kind).map(printable).collect();
            if !paths.is_empty() {
                let paths: Vec<_> = paths.into_iter().collect();
                tell(&format!("{name}: {words}: {}", paths.join(", ")));
            }
        }
        for note in &self.notes {
            tell(&format!("{name}: {note}"));
        }
    }
}

/// The computer that is cleared.
struct There<'t> {
    put: Put,
    provider: &'t Provider<'t>,
    machine: &'t Machine,
}

/// As a daemon notes itself. Whatever else is in there, these say whether it runs.
#[derive(Deserialize)]
struct Daemon {
    pid: Option<u32>,
    executable_path: Option<PathBuf>,
}

impl There<'_> {
    async fn run(&self, script: &str) -> Result<String, String> {
        // On standard input, as an argument may not be that long.
        remote(
            self.provider,
            self.machine,
            &login("sh -s"),
            script.as_bytes(),
        )
        .await
    }

    async fn answer(&self, script: &str) -> Result<Told, String> {
        let answer = self.run(&format!("echo '{MARK}'\n{script}\n")).await?;
        let (_, answer) = (answer.rsplit_once(MARK)).ok_or("unexpected output from the machine")?;
        let lines = answer.lines().filter_map(|line| line.split_once('\t'));
        Ok(lines
            .map(|(kind, what)| (kind.to_owned(), what.to_owned()))
            .collect())
    }

    async fn told(&self) -> Result<Told, String> {
        let library = self.put.library();
        self.answer(&format!("{library}tell_record")).await
    }

    /// Run a part of the library that changes something, unless there is no record.
    async fn script(&self, what: &str) -> Result<Told, String> {
        let library = self.put.library();
        self.answer(&format!("{library}[ -d \"$P\" ] || exit 0\nalone\n{what}"))
            .await
    }

    /// Take away all but sessions and Bcode itself, and go on when a part of it fails.
    async fn undo(&self, settings: &Settings, done: &mut Done) {
        // What signs in goes first, so that nothing that fails later leaves the computer signed in.
        done.of(self.script("undo_sign_ins").await);
        match claude::undo(&self.put, self.provider, self.machine).await {
            // Whether one is held is looked at when the files are back.
            Ok(told) => (done.told).extend(told.into_iter().filter(|(kind, _)| kind != "holds")),
            Err(error) => done.failed.push(error),
        }
        // Those of other computers may be in files that come back.
        done.of(
            match claude::kept_apart(&self.put, self.provider, self.machine).await {
                Ok(None) => self.script("undo_files").await,
                Ok(Some(apart)) => {
                    let undone = self.script(&format!("{apart}undo_files")).await;
                    let added = claude::add_back(
                        &self.put,
                        self.provider,
                        self.machine,
                        Some(&self.put.here.id),
                    )
                    .await;
                    undone.and_then(|told| added.map(|()| told))
                }
                Err(error) => Err(error),
            },
        );
        match claude::held(&self.put, self.provider, self.machine).await {
            Ok(paths) => {
                if !paths.is_empty() {
                    done.told.push(("held".to_owned(), CLAUDE.to_owned()));
                }
                let holds = paths.into_iter().map(|path| ("holds".to_owned(), path));
                done.told.extend(holds);
            }
            Err(error) => done.failed.push(error),
        }
        let record = record::load(&self.provider.info.provider_id, self.machine);
        if record.is_some_and(|record| record.broker.is_some()) {
            // The copies are gone by now, whether or not the broker answers.
            let ended = match settings_of(settings, self.provider, self.machine) {
                Ok((_, config)) => setup::disconnect(self.provider, self.machine, &config).await,
                Err(error) => Err(error),
            };
            match ended {
                Ok(note) => done.notes.extend(note),
                Err(error) => done.failed.push(format!(
                    "its access at the auth broker was not ended: {error}"
                )),
            }
        }
    }

    /// Close the record. Whether nothing is left is looked at there, as somebody may have put something
    /// there meanwhile.
    async fn close(&self, done: &mut Done) {
        let library = self.put.library();
        let closed = self.answer(&format!("{library}alone\nleave")).await;
        if let Ok(told) = &closed {
            let is_held = |what: &str| of(&done.told, "held").any(|held| held == what);
            let left: Vec<_> = of(told, "left")
                .filter(|what| !is_held(what))
                .map(|what| format!("{} is there again or still", printable(what)))
                .collect();
            done.failed.extend(left);
        }
        done.of(closed);
    }

    /// Stop every Bcode there that has nothing to do.
    ///
    /// # Errors
    /// When one has work, or when nobody can say whether it has.
    async fn stop_daemons(&self) -> Result<(), String> {
        let list = r#"for one in "$HOME"/.local/state/bcode/daemons/*.json; do
    [ ! -e "$one" ] || printf '%s\t%s\n' "${one##*/}" "$(base64 <"$one" | tr -d '\n')"
done"#;
        for (name, text) in self.answer(list).await? {
            let unknown = |why: &str| {
                format!(
                    "nobody can say whether {} has work: {why}",
                    printable(&name)
                )
            };
            let text = STANDARD.decode(text.trim()).unwrap_or_default();
            let daemon: Daemon = serde_json::from_slice(&text)
                .map_err(|_| unknown("what it noted of itself cannot be read"))?;
            let pid = (daemon.pid).ok_or_else(|| unknown("its process is not known"))?;
            let program = daemon.executable_path.unwrap_or_default();
            let script = STOP
                .replace("PID", &pid.to_string())
                .replace("PROGRAM", &quote(&program.display().to_string()));
            let answer = self.answer(&script).await?;
            if let Some(why) = of(&answer, "unknown").next() {
                return Err(unknown(&printable(why)));
            }
            if let Some(why) = of(&answer, "busy").next() {
                return Err(printable(why));
            }
            if of(&answer, "stopped").next().is_none() {
                return Err(unknown("it gave no answer"));
            }
        }
        Ok(())
    }

    /// Delete a session with those that its agents started, which go first.
    async fn delete_session(&self, session: &str) -> Result<(), String> {
        let root: SessionId = session.parse().map_err(|_| "it has no valid name")?;
        let mut all = vec![root];
        let mut next = 0;
        while let Some(parent) = all.get(next).copied() {
            next += 1;
            let mut after = String::new();
            loop {
                let command = format!("bcode session children {parent} --json{after}");
                let Ok(page) = self.run(&command).await else {
                    // It may be gone already.
                    break;
                };
                let page = page
                    .lines()
                    .find_map(|line| serde_json::from_str(line).ok());
                let page: Children = page.ok_or("its Bcode did not tell what it started")?;
                for child in page.children {
                    if !all.contains(&child.id) {
                        all.push(child.id);
                    }
                }
                if all.len() > MOST_SESSIONS {
                    return Err("it started too many others".to_owned());
                }
                match page.next_after {
                    Some(last) => after = format!(" --after {last}"),
                    None => break,
                }
            }
        }
        for one in all.iter().rev() {
            // One that somebody deleted there is as good.
            let command = format!(
                "bcode session delete {one} --yes >/dev/null 2>&1 || {{\n\
                 all=$(bcode session list --all-directories --json) || exit 1\n\
                 case $all in *{one}*) exit 1 ;; esac\n}}"
            );
            let deleted = self.run(&command).await;
            deleted.map_err(|_| format!("{one} could not be deleted"))?;
        }
        let forget = format!("forget_sessions {root}");
        self.script(&forget).await.map(drop)
    }

    /// Show what was probably put there before there was a record, and delete what the user says yes
    /// to. Returns how much of it is left.
    async fn ask_for_older(
        &self,
        (ask, tell): (
            impl Fn(&str) -> Result<bool, String> + Send + Sync,
            impl Fn(&str) + Send + Sync,
        ),
        done: &mut Done,
    ) -> Result<usize, String> {
        let name = &self.machine.name;
        let library = self.put.library();
        let all = self.answer(&format!("{library}tell_older")).await?;
        if all.is_empty() {
            return Ok(0);
        }
        let mut text = format!(
            "{name}: Bcode put things there before it kept a record. These are probably from it, and \
             nobody can say what was there before:"
        );
        for (kind, path) in &all {
            let _ = write!(text, "\n  {}", described(kind, path));
        }
        tell(&format!(
            "{text}\nNothing of that is deleted without your yes."
        ));
        let mut left = 0;
        for (kind, path) in &all {
            let does = match kind.strip_prefix(OLDER) {
                Some("instructions") => "Put back",
                _ => "Delete",
            };
            if !ask(&format!("{does} {}?", described(kind, path)))? {
                left += 1;
                continue;
            }
            let kind = kind.strip_prefix(OLDER).unwrap_or(kind);
            let deleted = if kind == "claude" {
                claude::forget_older(&self.put, self.provider, self.machine).await
            } else {
                let script = format!("{library}alone\nforget_older {kind} {}", quote(path));
                self.answer(&script)
                    .await
                    .map(|told| done.told.extend(told))
            };
            if let Err(error) = deleted {
                left += 1;
                done.failed
                    .push(format!("{} stays: {error}", printable(path)));
            }
        }
        done.of(self.script("renew_older").await);
        if left > 0 {
            tell(&format!(
                "{name}: what you did not say yes to stays. `bcode machine clear` in a terminal asks again."
            ));
        }
        Ok(left)
    }
}

/// One thing of an earlier Bcode, for the user.
fn described(kind: &str, path: &str) -> String {
    let path = printable(path);
    match kind.strip_prefix(OLDER).unwrap_or(kind) {
        "lines" => format!("the lines in {path} that lead to what Bcode put there"),
        "sign-in" => format!("the sign-in of an agent, noted in {path}"),
        "claude" => format!("the sign-in of Claude Code in {path}"),
        "program" => format!("Bcode itself, in {path}"),
        "instructions" => format!("the instructions in {path} as they were before Bcode came"),
        "notes" => format!("credentials and notes in {path}"),
        _ => format!("the file {path}"),
    }
}

/// A page of the sessions that the agent of another one started.
#[derive(Deserialize)]
struct Children {
    children: Vec<Child>,
    next_after: Option<SessionId>,
}

#[derive(Deserialize)]
struct Child {
    id: SessionId,
}

/// Has the daemon with the process PID stop by its own PROGRAM, as another build would not find it.
/// A process that has nothing to do with Bcode got the number of one that ended.
const STOP: &str = r#"runs() { kill -0 PID 2>/dev/null; }
runs || { printf 'stopped\t\n'; exit 0; }
args=$(ps -o args= -p PID 2>/dev/null || :)
case $args in *bcode* | '') ;; *) printf 'stopped\t\n'; exit 0 ;; esac
[ -x PROGRAM ] || { printf 'unknown\tits program is gone\n'; exit 0; }
said=$(PROGRAM server stop-if-idle --wait </dev/null 2>&1) || {
    runs || { printf 'stopped\t\n'; exit 0; }
    case $said in
    *'(os error 2)'* | *'(os error 111)'* | *'(os error 61)'*) printf 'unknown\tit does not answer\n' ;;
    *) printf 'busy\t%s\n' "$(printf '%s\n' "$said" | head -n 1)" ;;
    esac
    exit 0
}
tries=0
while runs; do
    tries=$((tries + 1))
    [ $tries -le 50 ] || { printf 'unknown\tit goes on though it said that it stops\n'; exit 0; }
    sleep 0.1
done
printf 'stopped\t\n'"#;
