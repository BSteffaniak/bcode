//! `bcode machine runs`: the commands that this computer runs on machines, for people and agents.
//!
//! Nothing here asks a machine to list them. What is known of a command is with Bcode's server, which hears
//! of its end from the machine and tells it to whoever waits.
use super::{
    FAILED, FIRST_TRIES, Shown,
    attached::{ELSEWHERE, FORGOTTEN, Server, bring, follow_again, peek},
    owned::is_over,
    pause,
    service::RUN_ELSEWHERE,
};
use crate::{
    PLUGIN_ID,
    choose::fits,
    cli::printable,
    overview::{minutes, span},
    providers::{Host, call},
    record::Named,
};
use bcode_machine_models::{
    folders::BringRequest,
    runs::{FollowRequest, Run, RunPosition, RunState, RunStop, RunsRequest, client as api},
};
use bcode_plugin_sdk::{ServiceError, is_unsupported_service_code};
use bcode_session_models::current_unix_timestamp_ms;
use clap::{Args, Subcommand};
use std::{
    fmt::Write as _,
    time::{Duration, Instant},
};

/// How many commands that ended are shown without `--all`.
const MOST_ENDED: usize = 10;
/// The fewest letters that may stand for an identifier.
const FEWEST_LETTERS: usize = 4;
/// The fewest for what cannot be taken back. A machine may be called like fewer.
const FEWEST_TO_LOSE: usize = 8;
/// How many commands one call may name.
const MOST_NAMED: usize = 64;
/// How long to wait for the end of commands in one call.
const WAIT_MS: u32 = 10_000;
/// How often a server that does not answer is asked, which takes about ten minutes.
const TRIES: u32 = 24;
/// The exit status when the time was up before the end, as that of `timeout`.
const TIME_IS_UP: u8 = 124;

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct Options {
    /// Only those on these machines, by name or by a pattern such as 'web*', or of these identifiers.
    #[arg(value_name = "NAME")]
    names: Vec<String>,
    /// Every one that is known, and not only the last ten that ended.
    #[arg(long)]
    all: bool,
    /// Print everything that is known of them as JSON.
    #[arg(long)]
    json: bool,
    #[command(subcommand)]
    act: Option<Act>,
}

#[derive(Debug, Subcommand)]
enum Act {
    /// Show what a command printed so far. That never makes one begin.
    #[command(visible_alias = "logs")]
    Read {
        /// The command, as `runs` shows it.
        #[arg(value_name = "ID")]
        run: String,
        /// Go on until it ends, and exit with its status. The command goes on when you stop this.
        #[arg(long, short)]
        follow: bool,
    },
    /// Wait until commands ended, without looking again and again.
    ///
    /// One that waits for somebody since Bcode's server restarted begins then.
    ///
    /// Exits with the status of the command, or with 1 when one of several failed. With 124 when the time
    /// is up, and with 255 when nobody can tell how a command ended.
    Wait {
        /// The commands, as `runs` shows them.
        #[arg(value_name = "ID", required = true)]
        runs: Vec<String>,
        /// Give up after so many minutes. The commands go on.
        #[arg(long, value_name = "MINUTES", value_parser = minutes)]
        timeout: Option<Duration>,
    },
    /// End commands with all that they started there, or have them never begin.
    #[command(visible_alias = "cancel", aliases = ["stop", "kill"])]
    End {
        /// The commands, by eight letters or more, as `runs` shows them.
        #[arg(value_name = "ID", required = true)]
        runs: Vec<String>,
    },
    /// Have the files here that a command changed which began with `--from-here`.
    ///
    /// Exits with 1 when some of them are not as the command left them.
    ///
    /// One that changed here meanwhile is left alone, and you are told where the machine's version is.
    Bring {
        /// The command, as `runs` shows it.
        #[arg(value_name = "ID")]
        run: String,
        /// Only these, from the top of the checkout.
        #[arg(value_name = "FILE")]
        files: Vec<String>,
        /// Also when they have more than 200 MB.
        #[arg(long)]
        large: bool,
    },
    /// Remove what is kept of commands that ended, here and there. It goes by itself after a week.
    Forget {
        /// The commands, by eight letters or more, as `runs` shows them.
        #[arg(value_name = "ID", required = true)]
        runs: Vec<String>,
        /// Also when they changed files there that were never brought.
        #[arg(long)]
        with_changes: bool,
    },
}

/// How a command is called everywhere: by the beginning of its identifier.
pub fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// The command line that does this with a command.
pub(super) fn does(what: &str, id: &str) -> String {
    format!("`bcode machine runs {what} {}`", short(id))
}

/// Whether a word may be the beginning of an identifier.
pub fn is_like_id(word: &str) -> bool {
    (FEWEST_LETTERS..=36).contains(&word.len())
        && (word.bytes()).all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

/// What to say to somebody who may have taken the name of a command for that of a machine.
pub fn named_like(name: &str) -> Option<String> {
    let id = Named::new(name).name;
    (id.len() >= 8 && is_like_id(id)).then(|| {
        format!(
            "if that is a command on a machine, {} waits for its end and {} ends it",
            does("wait", id),
            does("end", id)
        )
    })
}

/// Whether a command is on that machine, or waits for it.
pub fn is_on(run: &Run, provider: &str, id: &str, name: &str) -> bool {
    run.on.as_ref().map_or_else(
        || Named::new(&run.machine).is(provider, name),
        |on| on.provider == provider && on.id == id,
    )
}

/// What the machine is called that a command is on or waits for.
pub fn machine(run: &Run) -> &str {
    run.on.as_ref().map_or(&run.machine, |on| &on.name)
}

/// How a command is, in a word or two.
pub fn word(run: &Run) -> String {
    let word = match (run.state, run.stop) {
        (RunState::Waiting | RunState::Preparing | RunState::Running, Some(_)) => "ending",
        (RunState::Waiting, None) => "waiting",
        (RunState::Preparing, None) => "preparing",
        (RunState::Running, None) => "running",
        (RunState::Ended, Some(RunStop::Cancelled)) => "cancelled",
        (RunState::Ended, Some(RunStop::Limit)) => "out of time",
        (RunState::Ended, Some(RunStop::InputLost)) => "lost its input",
        (RunState::Ended, None) => return format!("exit {}", run.exit_code.unwrap_or(FAILED)),
        (RunState::NotStarted, _) => "never began",
        (RunState::Lost, _) => "lost",
    };
    word.to_owned()
}

/// Whose it is.
fn whose(run: &Run) -> String {
    let session = run.session.as_deref().map(printable);
    session.map_or_else(
        || "you".to_owned(),
        |session| format!("session {}", short(&session)),
    )
}

/// A command in a list of what goes on: how it is, for how long, and what it is.
pub fn brief(run: &Run, now: u64) -> (String, String, String) {
    let since = run.began_at_ms.unwrap_or(run.asked_at_ms);
    let mut what = format!("{} {}", short(&run.id), one_line(&run.command));
    if run.session.is_some() {
        let _ = write!(what, " · {}", whose(run));
    }
    if let Some(detail) = &run.detail {
        let _ = write!(what, " · {}", printable(detail));
    }
    let word = match run.state {
        RunState::Running if run.stop.is_none() => "command".to_owned(),
        _ => format!("command {}", word(run)),
    };
    (word, span(now.saturating_sub(since)), what)
}

/// The beginning of a command line.
pub fn one_line(command: &str) -> String {
    const LETTERS: usize = 80;
    let command = printable(command);
    let command = command.split_whitespace().collect::<Vec<_>>().join(" ");
    match command.char_indices().nth(LETTERS) {
        Some((end, _)) => format!("{}…", &command[..end]),
        None => command,
    }
}

fn problem(error: ServiceError) -> String {
    if is_unsupported_service_code(&error.code) {
        "Bcode's server is of an earlier version, which cannot tell of commands on machines; restart it with \
         `bcode server stop`"
            .to_owned()
    } else {
        error.message
    }
}

const ALL: RunsRequest = RunsRequest {
    ids: Vec::new(),
    session: None,
    group: None,
    unfinished: false,
    after: None,
};

/// The commands that have not ended. A server of an earlier version knows none.
///
/// # Errors
/// When the server does not tell.
pub async fn unfinished(host: &dyn Host) -> Result<Vec<Run>, String> {
    let request = RunsRequest {
        unfinished: true,
        ..ALL
    };
    let request = api::ListRunsRequest { request };
    match call::<api::ListRunsEndpoint>(host, PLUGIN_ID, &request).await {
        Ok(list) => Ok(list.runs),
        Err(error) if is_unsupported_service_code(&error.code) => Ok(Vec::new()),
        Err(error) => Err(error.message),
    }
}

/// All commands that are known, the latest first, and the identifiers of those that nobody can read.
async fn all(server: &dyn Server) -> Result<(Vec<Run>, Vec<String>), String> {
    let (mut runs, mut unreadable) = (Vec::new(), Vec::new());
    let mut request = ALL;
    loop {
        let list = server.list(request.clone()).await.map_err(problem)?;
        runs.extend(list.runs);
        unreadable.extend(list.unreadable);
        if list.next.is_none() {
            return Ok((runs, unreadable));
        }
        request.after = list.next;
    }
}

/// Whether a command is on the machine of this name, as far as is known.
fn is_there(run: &Run, on: &Named<'_>, fits: impl Fn(&str, &str) -> bool) -> bool {
    let known = Named::new(machine(run));
    let provider = run.on.as_ref().map(|on| &*on.provider).or(known.provider);
    fits(on.name, known.name) && provider.is_none_or(|provider| on.may_be_on(provider))
}

/// The commands whose identifier begins like this word, which may follow their machine, as in `web/3f9a21c0`.
fn called<'r>(runs: &'r [Run], word: &str) -> Vec<&'r Run> {
    let (on, id) = match word.rsplit_once('/') {
        Some((on, id)) => (Some(Named::new(on)), id),
        None => (None, word),
    };
    if !is_like_id(id) {
        return Vec::new();
    }
    let id = id.to_ascii_lowercase();
    let is_called = |run: &&Run| {
        let is_on = |on| is_there(run, on, |wanted, name| wanted == name);
        run.id.starts_with(&id) && on.as_ref().is_none_or(is_on)
    };
    runs.iter().filter(is_called).collect()
}

/// The one command that a word means.
fn meant<'r>(runs: &'r [Run], unreadable: &[String], word: &str) -> Result<&'r Run, String> {
    let found = called(runs, word);
    if let [run] = found[..] {
        return Ok(run);
    }
    let name = printable(word);
    let named = Named::new(word);
    if found.is_empty() && is_like_id(named.name) {
        let id = named.name.to_ascii_lowercase();
        if unreadable.iter().any(|other| other.starts_with(&id)) {
            return Err(format!(
                "what is kept of the command {name} is damaged or of a later version of Bcode"
            ));
        }
    }
    let (why, likely) = if found.is_empty() {
        let on = |run: &&Run| {
            !is_over(run.state) && is_there(run, &named, |wanted, name| wanted == name)
        };
        let why = format!("{name} is a machine; name one of its commands:");
        (why, runs.iter().filter(on).collect())
    } else {
        let why = format!("{name} may be one of several commands; write more of its letters:");
        (why, found)
    };
    if likely.is_empty() {
        return Err(format!(
            "no command {name} is known here; `bcode machine runs --all` shows all that are. One is forgotten \
             once `bcode machine run` told its end"
        ));
    }
    let likely = likely.iter().take(MOST_ENDED).fold(why, |mut all, run| {
        let _ = write!(all, "\n  {}  {}", run.id, one_line(&run.command));
        all
    });
    Err(likely)
}

/// The commands that these words mean, each once.
async fn those(server: &dyn Server, words: &[String]) -> Result<Vec<Run>, String> {
    let (runs, unreadable) = all(server).await?;
    let mut found: Vec<Run> = Vec::new();
    for word in words.iter().flat_map(|word| word.split(',')) {
        let run = meant(&runs, &unreadable, word)?;
        if !found.iter().any(|other| other.id == run.id) {
            found.push(run.clone());
        }
    }
    Ok(found)
}

/// The same for what cannot be taken back.
async fn those_to_lose(server: &dyn Server, words: &[String]) -> Result<Vec<Run>, String> {
    let found = those(server, words).await?;
    for word in words.iter().flat_map(|word| word.split(',')) {
        if Named::new(word).name.len() < FEWEST_TO_LOSE {
            return Err(format!(
                "write at least eight letters of the command {}; nothing was done",
                printable(word)
            ));
        }
    }
    Ok(found)
}

async fn one(server: &dyn Server, word: String) -> Result<Run, String> {
    let (runs, unreadable) = all(server).await?;
    meant(&runs, &unreadable, &word).cloned()
}

/// Do what the user wants with the commands on machines. Returns the exit status.
///
/// # Errors
/// When that did not work.
pub async fn manage(host: &impl Host, options: Options) -> Result<u8, String> {
    let shown = Shown::to(std::io::stdout(), std::io::stderr());
    let (told, status) = act(host, options, shown).await?;
    print!("{told}");
    Ok(status)
}

/// Does the same with the output of a command going to `shown`. Returns what to print beside that, and the exit
/// status.
async fn act(server: &dyn Server, options: Options, shown: Shown) -> Result<(String, u8), String> {
    let mut told = String::new();
    match options.act {
        None => told = list(server, &options.names, options.all, options.json).await?,
        Some(Act::Read { run, follow }) => {
            let run = one(server, run).await?;
            if follow {
                return Ok((told, follow_again(server, &run, shown).await?));
            }
            // Whoever follows it lets it begin when it waits for somebody.
            if matches!(run.state, RunState::Waiting | RunState::Preparing) {
                eprintln!("{}", state(&run));
                return Ok((told, 0));
            }
            let news = peek(server, &run, shown).await?;
            if let Some(problem) = &news.problem {
                eprintln!("{}", printable(problem));
            }
            eprintln!("{}", state(&news.run));
        }
        Some(Act::Wait { runs, timeout }) => {
            return wait(server, those(server, &runs).await?, timeout).await;
        }
        Some(Act::End { runs }) => {
            for run in those_to_lose(server, &runs).await? {
                let id = short(&run.id);
                if is_over(run.state) {
                    let _ = writeln!(told, "{id} is over already: {}", word(&run));
                    continue;
                }
                server.cancel(&run.id).await.map_err(problem)?;
                let waits = does("wait", id);
                let _ = writeln!(told, "{id} is being ended; {waits} tells when it is over");
            }
        }
        Some(Act::Bring { run, files, large }) => {
            let run = one(server, run).await?;
            let request = BringRequest {
                run: run.id.clone(),
                paths: (!files.is_empty()).then_some(files),
                large,
            };
            let brought = bring(server, request, machine(&run)).await?;
            let is_all = brought.conflicts.is_empty() && brought.failed.is_empty();
            return Ok((told, u8::from(!is_all)));
        }
        Some(Act::Forget { runs, with_changes }) => {
            let runs = those_to_lose(server, &runs).await?;
            if let Some(run) = runs.iter().find(|run| !is_over(run.state)) {
                let (id, ends) = (short(&run.id), does("end", &run.id));
                return Err(format!(
                    "{id} goes on, so nothing was forgotten; {ends} ends it"
                ));
            }
            let lost = runs.iter().find_map(|run| Some((run, left_there(run)?)));
            if let Some((run, files)) = lost.filter(|_| !with_changes) {
                let (id, brings) = (short(&run.id), does("bring", &run.id));
                let s = if files == 1 { "" } else { "s" };
                return Err(format!(
                    "{id} changed {files} file{s} there that nobody brought here, so nothing was forgotten; {brings} \
                     has them here, and --with-changes forgets them too"
                ));
            }
            for run in runs {
                server.forget(&run.id).await.map_err(problem)?;
                let _ = writeln!(told, "{} is forgotten", short(&run.id));
            }
        }
    }
    Ok((told, 0))
}

/// How many files a command changed that are only on its machine.
fn left_there(run: &Run) -> Option<u64> {
    (run.changed_files).filter(|files| *files > 0 && !run.changes_brought)
}

/// How a command is and what can be done next.
fn state(run: &Run) -> String {
    let id = short(&run.id);
    // That says no more than the state.
    let is_told = run.state == RunState::Ended && run.stop == Some(RunStop::Cancelled);
    let detail = run.detail.as_deref().filter(|_| !is_told).map(printable);
    let detail = detail.map_or_else(String::new, |detail| format!(", {detail}"));
    let took = run.began_at_ms.zip(run.ended_at_ms);
    let took = took.map(|(began, ended)| span(ended.saturating_sub(began)));
    let took = took.map_or_else(String::new, |took| format!(" after {took}"));
    let told = format!(
        "{id} on {}: {}{took}{detail}",
        printable(machine(run)),
        word(run)
    );
    if !is_over(run.state) {
        let (waits, ends) = (does("wait", id), does("end", id));
        return format!("{told}. {waits} waits for its end, {ends} ends it");
    }
    if left_there(run).is_some() {
        let brings = does("bring", id);
        return format!("{told}. {brings} has the files here that it changed");
    }
    told
}

async fn list(
    server: &dyn Server,
    names: &[String],
    every: bool,
    json: bool,
) -> Result<String, String> {
    let (mut runs, unreadable) = all(server).await?;
    let words: Vec<_> = names.iter().flat_map(|word| word.split(',')).collect();
    if !words.is_empty() {
        runs.retain(|run| {
            words.iter().any(|word| {
                is_there(run, &Named::new(word), fits)
                    || !called(std::slice::from_ref(run), word).is_empty()
            })
        });
    }
    if json {
        let runs = serde_json::to_string_pretty(&runs).map_err(|error| error.to_string())?;
        return Ok(runs + "\n");
    }
    // Those that go on come first.
    runs.sort_by_key(|run| is_over(run.state));
    let ended = runs.iter().filter(|run| is_over(run.state)).count();
    let left = ended.saturating_sub(if every { ended } else { MOST_ENDED });
    runs.truncate(runs.len() - left);
    if left > 0 {
        eprintln!("{left} more ended before; `bcode machine runs --all` shows them");
    }
    if !unreadable.is_empty() {
        eprintln!(
            "nobody can read what is kept of these, which is damaged or of a later version of Bcode: {}",
            unreadable.join(", ")
        );
    }
    let Some(first) = runs.first() else {
        eprintln!("no command is known; `bcode machine run NAME -- COMMAND` begins one");
        return Ok(String::new());
    };
    let id = short(&first.id);
    eprintln!(
        "{} shows what one printed, `wait {id}` waits for its end, and `end {id}` ends it",
        does("read", id)
    );
    Ok(table(&runs, current_unix_timestamp_ms()))
}

const HEAD: [&str; 6] = ["ID", "STATE", "MACHINE", "SINCE", "BY", "COMMAND"];

/// One line for each command, and below it what else there is to know.
fn table(runs: &[Run], now: u64) -> String {
    let rows = runs.iter().map(|run| {
        let since = run.ended_at_ms.or(run.began_at_ms);
        let since = span(now.saturating_sub(since.unwrap_or(run.asked_at_ms)));
        [
            short(&run.id).to_owned(),
            word(run),
            printable(machine(run)),
            since,
            whose(run),
            one_line(&run.command),
        ]
    });
    let rows: Vec<_> = (std::iter::once(HEAD.map(str::to_owned)))
        .chain(rows)
        .collect();
    let width = |column: usize| rows.iter().map(|row| row[column].chars().count()).max();
    let widths = [0, 1, 2, 3, 4, 5].map(|column| width(column).unwrap_or_default());
    let details = std::iter::once(None).chain(runs.iter().map(|run| run.detail.as_deref()));
    let mut text = String::new();
    for (row, detail) in rows.iter().zip(details) {
        let line = row
            .iter()
            .zip(widths)
            .fold(String::new(), |mut line, (cell, width)| {
                let _ = write!(line, "{cell:width$}  ");
                line
            });
        let _ = writeln!(text, "{}", line.trim_end());
        if let Some(detail) = detail {
            let _ = writeln!(text, "{:10}{}", "", printable(detail));
        }
    }
    text
}

/// How a command ended, as an exit status.
fn status(run: &Run) -> u8 {
    match run.exit_code {
        Some(status) if run.state == RunState::Ended && run.stop != Some(RunStop::InputLost) => {
            status
        }
        _ => FAILED,
    }
}

/// Wait until all of these are over. The server answers when one is, and hears that from the machine.
async fn wait(
    server: &dyn Server,
    runs: Vec<Run>,
    limit: Option<Duration>,
) -> Result<(String, u8), String> {
    let until = limit.map(|limit| Instant::now() + limit);
    let count = runs.len();
    let (mut over, mut going): (Vec<_>, Vec<_>) =
        runs.into_iter().partition(|run| is_over(run.state));
    let mut failures = 0;
    while !going.is_empty() {
        let left = until.map(|until| until.saturating_duration_since(Instant::now()));
        if left.is_some_and(|left| left.is_zero()) {
            let ids: Vec<_> = going.iter().map(|run| short(&run.id)).collect();
            let ids = ids.join(" ");
            eprintln!(
                "the time is up before the end; `bcode machine runs wait {ids}` goes on waiting"
            );
            return Ok((over.iter().map(ended).collect(), TIME_IS_UP));
        }
        let left = left.and_then(|left| u32::try_from(left.as_millis()).ok());
        let positions = going.iter().take(MOST_NAMED).map(|run| RunPosition {
            id: run.id.clone(),
            out: 0,
            err: 0,
        });
        let request = FollowRequest {
            runs: positions.collect(),
            wait_ms: left.unwrap_or(WAIT_MS).clamp(1, WAIT_MS),
            state_only: true,
        };
        match server.follow(request).await {
            Ok(news) => {
                failures = 0;
                for news in news.into_iter().filter(|news| is_over(news.run.state)) {
                    going.retain(|run| run.id != news.run.id);
                    over.push(news.run);
                }
            }
            // The error does not name which one.
            Err(error) if error.code == "run_unknown" => {
                let (known, _) = all(server).await?;
                going.retain(|run| {
                    let is_known = known.iter().any(|known| known.id == run.id);
                    if !is_known {
                        eprintln!("{}: {FORGOTTEN}", short(&run.id));
                    }
                    is_known
                });
            }
            Err(error) => {
                failures += 1;
                if error.code == RUN_ELSEWHERE && failures >= FIRST_TRIES {
                    return Err(format!("{ELSEWHERE}, which alone hears of its end"));
                }
                if failures == TRIES {
                    return Err(problem(error));
                }
                tokio::time::sleep(pause(failures)).await;
            }
        }
    }
    let status = match &over[..] {
        [run] if count == 1 => status(run),
        [] => FAILED,
        over => u8::from(over.len() < count || over.iter().any(|run| status(run) != 0)),
    };
    Ok((over.iter().map(ended).collect(), status))
}

/// One line about a command that is over, with where to go on.
fn ended(run: &Run) -> String {
    let reads = if run.state == RunState::NotStarted {
        String::new()
    } else {
        let reads = does("read", &run.id);
        format!(". {reads} shows what it printed, unless somebody followed it to its end")
    };
    format!("{}{reads}\n", state(run))
}

#[cfg(all(test, unix))]
#[path = "listed_tests.rs"]
mod tests;
