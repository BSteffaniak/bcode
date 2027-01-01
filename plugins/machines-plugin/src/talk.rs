//! `bcode machine send` and `answer`: talking to agents that work on machines already.
//!
//! The Bcode there does it, with the commands that it has for its own sessions.
use crate::{
    choose::{LOOKS_AT_ONCE, One, Which, at_once, choose, the_session},
    cli::{given_text, printable, start_again, stopped, summaries},
    config::Settings,
    look::{self, At},
    placement::{going::For, is_agent},
    providers::{Provider, Providers},
    record, rest,
    setup::{login, quote, remote},
    sizing,
    work::LIST_SESSIONS,
};
use bcode_client::BcodeClient;
use bcode_machine_models::{
    AgentAskKind, AgentState, MACHINE_STATUS_VERSION, Machine, MachineAsk, MachineState,
    MachinesAsks,
};
use bcode_session_models::{SessionId, current_unix_timestamp_ms};
use clap::Args;
use futures_util::future::BoxFuture;
use std::{collections::BTreeSet, path::PathBuf, time::Duration};

/// How long an agent may take to get a message. One that has to start first needs a while.
const LIMIT: Duration = Duration::from_mins(5);
/// The same for all agents of a machine, of which several are told at once.
const GO_ON_LIMIT: Duration = Duration::from_mins(15);
/// Before the status of the command, after what it printed.
const STATUS: &str = "--- status ";

#[derive(Debug, Args)]
pub struct Send {
    /// Whom to tell, and what: machines by name or by a pattern such as 'web*', then the text. A
    /// session is named as in NAME/SESSION, where the first eight letters of its identifier are enough;
    /// otherwise the machine's newest gets it.
    #[arg(value_name = "NAME[/SESSION]> <TEXT", required_unless_present = "all")]
    words: Vec<String>,
    /// Send this file's text. `-` is standard input. All words are names then.
    #[arg(long, value_name = "FILE")]
    file: Option<PathBuf>,
    /// To this session of the machine, as NAME/SESSION does.
    #[arg(long, conflicts_with = "all")]
    session: Option<String>,
    /// To the newest session of every running machine.
    #[arg(long)]
    all: bool,
    /// Interrupt what the agent does now. Without it, the message waits until that is done.
    ///
    /// Messages that wait already still come first.
    #[arg(long)]
    now: bool,
}

#[derive(Debug, Args)]
pub struct GoOn {
    #[command(flatten)]
    which: Which,
    /// Tell the agents this, instead of that the limit is over.
    #[arg(long, value_name = "TEXT")]
    text: Option<String>,
    /// Tell them this file's text. `-` is standard input.
    #[arg(long, value_name = "FILE", conflicts_with = "text")]
    file: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct Answer {
    /// Machines, by name or by a pattern such as 'web*' [default: every running machine].
    #[arg(value_name = "NAME")]
    name: Option<String>,
    /// What to answer, as listed. Without an answer, all of it is shown.
    id: Option<String>,
    #[command(flatten)]
    reply: Reply,
    /// Print the list as JSON.
    #[arg(long, conflicts_with_all = ["approve", "deny", "payload"])]
    json: bool,
}

#[derive(Debug, Default, Args)]
struct Reply {
    /// Permit it.
    #[arg(long, requires = "id")]
    approve: bool,
    /// Permit it from now on, where that is supported.
    #[arg(long, requires = "approve")]
    remember: bool,
    /// Refuse it.
    #[arg(long, requires = "id", conflicts_with = "approve")]
    deny: bool,
    /// Answer a question with this JSON file, as `bcode interaction respond` takes it. `-` is
    /// standard input.
    #[arg(long, value_name = "FILE", requires = "id", conflicts_with_all = ["approve", "deny"])]
    payload: Option<PathBuf>,
}

/// Whom to send to, and what.
#[derive(Debug, PartialEq)]
struct Letter {
    names: Vec<String>,
    text: Option<String>,
}

/// Tell the names from the text.
fn letter(
    mut words: Vec<String>,
    session: Option<&str>,
    all: bool,
    has_file: bool,
) -> Result<Letter, String> {
    let text = if has_file { None } else { words.pop() };
    if all && !words.is_empty() {
        return Err(
            "name machines or use --all, not both; a text of several words needs quotes".into(),
        );
    }
    if !all && words.is_empty() {
        return Err(
            "name a machine and then the text, as in `bcode machine send web \"Go on.\"`".into(),
        );
    }
    if !has_file && text.is_none() {
        return Err("there is no text to send".into());
    }
    if let Some(session) = session {
        let [name] = &mut words[..] else {
            return Err("a session belongs to one machine; name that and then the text".into());
        };
        // One word may hold several names.
        if name.is_empty() || name.contains(',') {
            return Err("a session belongs to one machine; name only that".into());
        }
        *name = format!("{name}/{session}");
    }
    Ok(Letter { names: words, text })
}

pub async fn send(providers: &Providers<'_>, options: Send) -> Result<(), String> {
    let letter = letter(
        options.words,
        options.session.as_deref(),
        options.all,
        options.file.is_some(),
    )?;
    let text = match (&letter.text, &options.file) {
        (_, Some(file)) => given_text(file)?,
        (text, None) => text.clone().unwrap_or_default(),
    };
    if text.trim().is_empty() {
        return Err("there is no text to send".to_owned());
    }
    let which = Which::with_sessions(providers, &letter.names, options.all).await?;
    if let Some(session) = &options.session
        && which.sessions.is_empty()
    {
        return Err(format!(
            "{session} is no session; write at least eight letters of its identifier"
        ));
    }
    let (text, which, now) = (&*text, &which, options.now);
    choose(providers, which)
        .await
        .found()?
        .in_state(which, &[MachineState::Running])
        .await
        .each(|provider, machine| {
            Box::pin(async move {
                let (_used, machine) = rest::keep_running(provider, &machine, For::Agent).await?;
                let on = &provider.info.provider_id;
                let named = which.sessions_on(on, &machine.name);
                let mut wanted = named_sessions(provider, &machine, &named).await?;
                if wanted.is_empty() {
                    wanted.push(newest(provider, &machine).await?);
                }
                // Each one is told, so that nobody sends a message again to one that has it.
                let mut said = Vec::new();
                let mut failed = false;
                for session in wanted {
                    let answer = deliver(provider, &machine, session, text, now).await;
                    failed |= answer.is_err();
                    let answer = answer.unwrap_or_else(|error| error);
                    said.push(format!("{session}: {answer}"));
                }
                let said = said.join("\n");
                if failed { Err(said) } else { Ok(said) }
            })
        })
        .await
}

/// The sessions on a machine that these letters mean, each once.
async fn named_sessions(
    provider: &Provider<'_>,
    machine: &Machine,
    named: &[&str],
) -> Result<Vec<SessionId>, String> {
    // A whole identifier needs no question.
    let whole: Result<Vec<SessionId>, _> = named.iter().map(|named| named.parse()).collect();
    let mut found = if let Ok(whole) = whole {
        whole
    } else {
        let output = sessions(provider, machine).await?;
        let all: Vec<_> = summaries(&output).collect();
        let of = |letters: &&str| {
            the_session(&all, |session| session.id, letters, &machine.name)
                .map(|session| session.id)
                .map_err(|error| format!("{error}. Nothing was sent"))
        };
        named.iter().map(of).collect::<Result<_, _>>()?
    };
    let mut seen = BTreeSet::new();
    found.retain(|session| seen.insert(*session));
    Ok(found)
}

/// What the machine lists of its sessions.
async fn sessions(provider: &Provider<'_>, machine: &Machine) -> Result<String, String> {
    let command = login(LIST_SESSIONS);
    let answer = remote(provider, machine, &command, &[]);
    tokio::time::timeout(look::LIMIT, answer)
        .await
        .unwrap_or_else(|_| Err("it did not answer, and nothing was sent".to_owned()))
}

/// The session on a machine that was used last, without those that another one began.
async fn newest(provider: &Provider<'_>, machine: &Machine) -> Result<SessionId, String> {
    let output = sessions(provider, machine).await?;
    summaries(&output)
        .filter(|session| session.parent_id.is_none())
        .max_by_key(|session| session.updated_at_ms)
        .map(|session| session.id)
        .ok_or_else(|| {
            format!(
                "it has no session yet; begin one with `bcode machine task {} \"TASK\"`",
                machine.name
            )
        })
}

fn send_command(session: SessionId, now: bool) -> String {
    let interrupt = if now {
        format!(
            "bcode cancel {session} --json </dev/null 2>&1 || {{ echo 'It was not interrupted, so \
             nothing was sent.'; echo '{STATUS}1'; exit 0; }}\n"
        )
    } else {
        String::new()
    };
    format!("{interrupt}bcode send {session} --stdin --json 2>&1\necho \"{STATUS}$?\"")
}

async fn deliver(
    provider: &Provider<'_>,
    machine: &Machine,
    session: SessionId,
    text: &str,
    now: bool,
) -> Result<String, String> {
    let command = login(&send_command(session, now));
    let answer = remote(provider, machine, &command, text.as_bytes());
    let uncertain = |why: &str| {
        format!(
            "{why}. It is not certain that the message arrived: look at `bcode machine status {}` \
             before you send it again",
            machine.name
        )
    };
    let output = tokio::time::timeout(LIMIT, answer)
        .await
        .map_err(|_| uncertain("it did not answer"))?
        .map_err(|error| uncertain(&error))?;
    let (said, succeeded) = told(&output).ok_or_else(|| uncertain("it gave no answer"))?;
    if !succeeded {
        return Err(said);
    }
    let said = match queued(&output) {
        Some(true) => "queued; the agent gets the message when it is done with what it does now",
        Some(false) => "the agent has the message",
        None => "the session has the message; its agent gets it after any other work",
    };
    let stopped = if now { "interrupted, " } else { "" };
    Ok(format!("{stopped}{said}"))
}

/// Let every agent on machines go on that a usage limit stopped. Which those are is known to the
/// Bcode there.
pub async fn go_on(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    options: GoOn,
) -> Result<(), String> {
    let text = match options.file {
        Some(file) => Some(given_text(&file)?),
        None => options.text,
    };
    if text.as_ref().is_some_and(|text| text.trim().is_empty()) {
        return Err("there is no text to send".to_owned());
    }
    let (which, text) = (options.which, text.as_deref());
    let mut chosen = choose(providers, &which)
        .await
        .found()?
        .in_state(
            &which,
            &[
                MachineState::Running,
                MachineState::Stopping,
                MachineState::Stopped,
            ],
        )
        .await;
    // Another one that is off has no agent that waits for this.
    (chosen.machines).retain(|one| {
        one.named
            || one.machine.state == MachineState::Running
            || rest::of(one.provider, &one.machine).is_some()
    });
    chosen
        .each(|provider, machine| {
            Box::pin(async move {
                let machine = if rest::of(provider, &machine).is_some() {
                    start_rested(client, settings, provider, machine).await?
                } else {
                    machine
                };
                let (_used, machine) = rest::keep_running(provider, &machine, For::Agent).await?;
                let stdin = if text.is_some() { " --stdin" } else { "" };
                let command = login(&format!(
                    "bcode session go-on --all --json{stdin} 2>&1\necho \"{STATUS}$?\""
                ));
                let input = text.unwrap_or_default().as_bytes();
                let answer = remote(provider, &machine, &command, input);
                let unsure = |why: &str| {
                    format!(
                        "{why}. Some agents may go on already: look at `bcode machine status {}`",
                        machine.name
                    )
                };
                let output = tokio::time::timeout(GO_ON_LIMIT, answer)
                    .await
                    .map_err(|_| unsure("it did not answer"))?
                    .map_err(|error| unsure(&error))?;
                went_on(&output).unwrap_or_else(|| Err(unsure("it gave no answer")))
            })
        })
        .await
}

/// Start a machine that is off for a usage limit, or about to be, unless somebody was faster.
async fn start_rested(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: Machine,
) -> Result<Machine, String> {
    let machine = stopped(provider, machine).await?;
    if machine.state != MachineState::Stopped {
        return Ok(machine);
    }
    // Somebody may have stopped it for good meanwhile.
    if rest::of(provider, &machine).is_none() {
        return Err(format!(
            "{} was stopped meanwhile and stays off",
            machine.name
        ));
    }
    let hours = record::load(&provider.info.provider_id, &machine).and_then(|record| record.hours);
    start_again(client, settings, provider, &machine, hours, false).await
}

/// What a machine tells of its agents that a usage limit stopped.
#[derive(serde::Deserialize)]
struct WentOn {
    sessions: Vec<OneWentOn>,
}

#[derive(serde::Deserialize)]
struct OneWentOn {
    session_id: String,
    /// Not when somebody cancelled its wait meanwhile. An older Bcode does not tell.
    #[serde(default = "yes")]
    went_on: bool,
    #[serde(default)]
    problem: Option<String>,
    /// Whether it got the text that the user gave. Nothing when there was none, or from an older
    /// Bcode.
    #[serde(default)]
    text_sent: Option<bool>,
}

const fn yes() -> bool {
    true
}

/// How many agents go on, and why others do not. Nothing when the command did not come to its end.
fn went_on(output: &str) -> Option<Result<String, String>> {
    let (said, succeeded) = told(output)?;
    let Some(answer) =
        json_values(output).find_map(|value| serde_json::from_value::<WentOn>(value).ok())
    else {
        // An older Bcode does not know the command.
        let is_old = !succeeded
            && ["unrecognized subcommand", "unexpected argument"]
                .iter()
                .any(|words| said.contains(words));
        return Some(Err(if is_old {
            "its Bcode is too old for this; send the agents a message with `bcode machine send`"
                .to_owned()
        } else {
            said
        }));
    };
    let problems: Vec<_> = (answer.sessions.iter())
        .filter_map(|one| {
            let problem = printable(one.problem.as_deref()?);
            Some(format!("{}: {problem}", printable(&one.session_id)))
        })
        .collect();
    let count = (answer.sessions.iter())
        .filter(|one| one.went_on && one.problem.is_none())
        .count();
    let words = match count {
        0 if problems.is_empty() => "no agent is stopped by a usage limit".to_owned(),
        1 => "one agent goes on".to_owned(),
        count => format!("{count} agents go on"),
    };
    let without_text = (answer.sessions.iter())
        .filter(|one| one.went_on && one.text_sent == Some(false))
        .map(|one| {
            let id = printable(&one.session_id);
            format!(
                "\n{id}: went on meanwhile, without your message; send it with `bcode machine send`"
            )
        });
    let words = words + &without_text.collect::<String>();
    Some(if problems.is_empty() {
        Ok(words)
    } else {
        Err(format!("{words}\n{}", problems.join("\n")))
    })
}

/// Whether the agent has other work before the message, where the machine tells.
fn queued(output: &str) -> Option<bool> {
    // The answer to an interruption comes first and names no session.
    json_values(output.split(STATUS).next()?)
        .find(|value| value.get("session_id").is_some())?
        .get("queued")?
        .as_bool()
}

/// The JSON values among what a command printed, on one line or on many.
fn json_values(output: &str) -> impl Iterator<Item = serde_json::Value> {
    let mut from = 0;
    output.match_indices(['{', '[']).filter_map(move |(at, _)| {
        if at < from {
            return None;
        }
        let mut values = serde_json::Deserializer::from_str(&output[at..]).into_iter();
        let value = values.next()?.ok()?;
        from = at + values.byte_offset();
        Some(value)
    })
}

/// What a command said, and whether it succeeded. Nothing when it did not come to its end.
fn told(output: &str) -> Option<(String, bool)> {
    let (said, status) = output.rsplit_once(STATUS)?;
    let said: Vec<_> = said
        .lines()
        .map(|line| printable(line.trim()))
        .filter(|line| !line.is_empty())
        .collect();
    Some((said.join(" "), status.trim() == "0"))
}

pub async fn answer(providers: &Providers<'_>, options: Answer) -> Result<(), String> {
    let words: Vec<_> = options.name.into_iter().collect();
    let which = Which::new(&words, words.is_empty());
    let Some(id) = options.id else {
        return list(providers, &which, options.json).await;
    };
    if id.starts_with('-') {
        return Err(format!("{id} is nothing that an agent asked"));
    }
    if which.is_open() || which.names.len() != 1 {
        return Err("name the one machine whose agent asked".to_owned());
    }
    let (provider, machine) = crate::find::find(providers, &which.names[0]).await?;
    if id.starts_with(sizing::ASK) {
        return answer_size(provider, &machine, &id, &options.reply);
    }
    let (_used, machine) = rest::for_answer(provider, &machine).await?;
    let mut payload = Vec::new();
    let reply = options.reply;
    let kind = if reply.approve || reply.deny {
        let does = if reply.approve { "approve" } else { "deny" };
        let remember = if reply.remember { " --remember" } else { "" };
        format!("bcode permission {does} {}{remember} --json", quote(&id))
    } else if let Some(file) = &reply.payload {
        let text = given_text(file)?;
        serde_json::from_str::<serde_json::Value>(&text)
            .map_err(|error| format!("the answer is no JSON: {error}"))?;
        payload = text.into_bytes();
        format!(
            "bcode interaction respond {} --payload - --json",
            quote(&id)
        )
    } else {
        return whole(provider, &machine, &id).await;
    };
    let command = login(&format!("{kind} 2>&1\necho \"{STATUS}$?\""));
    let asked = remote(provider, &machine, &command, &payload);
    let output = tokio::time::timeout(LIMIT, asked)
        .await
        .unwrap_or_else(|_| Err(format!("{} did not answer", machine.name)))?;
    match told(&output) {
        Some((_, true)) => {
            println!("{}: answered", machine.name);
            Ok(())
        }
        Some((said, false)) => Err(format!("{}: {said}", machine.name)),
        None => Err(format!("{} gave no answer", machine.name)),
    }
}

/// Answer whether a machine gets a larger size, which Bcode asks here and no agent there.
fn answer_size(
    provider: &Provider<'_>,
    machine: &Machine,
    id: &str,
    reply: &Reply,
) -> Result<(), String> {
    if !reply.approve && !reply.deny {
        if reply.payload.is_some() {
            return Err("this is answered with --approve or --deny".to_owned());
        }
        let record = record::load(&provider.info.provider_id, machine).unwrap_or_default();
        let ask = sizing::ask_of(&record)
            .ok_or_else(|| format!("{}: nobody asks for another size", machine.name))?;
        // With its name, as only that can be agreed to.
        println!("{}\t{}", ask.id, printable(&ask.text));
        return Ok(());
    }
    let now = crate::cli::now();
    let said = sizing::answer(provider, machine, id, reply.approve, is_agent(), now)?;
    println!("{}: {said}", machine.name);
    // The background sees to it.
    crate::carry::wake();
    Ok(())
}

async fn list(providers: &Providers<'_>, which: &Which, json: bool) -> Result<(), String> {
    let asked = all_asked(providers, which).await?;
    if json {
        let text = serde_json::to_string_pretty(&asked).map_err(|error| error.to_string())?;
        println!("{text}");
    } else {
        for ask in &asked.asks {
            println!("{}", line(ask));
        }
        if asked.asks.is_empty() && asked.problems.is_empty() {
            eprintln!("nothing is asked");
        }
    }
    if asked.problems.is_empty() {
        Ok(())
    } else {
        Err(asked.problems.join("\n"))
    }
}

/// A request for people.
fn line(asked: &MachineAsk) -> String {
    let machine = printable(&asked.machine);
    // Bcode itself asks about the machine.
    let session = (asked.session_id).map_or_else(|| "-".to_owned(), |id| id.to_string());
    let Some(ask) = &asked.ask else {
        return format!(
            "{machine}\t-\tin its window\t{session}\tonly its own window can answer: \
             `bcode machine open {machine} --session {session}`"
        );
    };
    let kind = match ask.kind {
        AgentAskKind::Permission => "permission",
        AgentAskKind::Question => "question",
    };
    let (id, text) = (printable(&ask.id), printable(&ask.text));
    format!("{machine}\t{id}\t{kind}\t{session}\t{text}")
}

/// What all agents on these machines ask, and what is asked about the machines, also while they are off.
async fn all_asked(providers: &Providers<'_>, which: &Which) -> Result<MachinesAsks, String> {
    let mut chosen = choose(providers, which).await.found()?;
    let mut all = Vec::new();
    chosen.machines.retain(|one| {
        let (provider, machine) = (&one.provider.info.provider_id, &one.machine);
        let record = record::load(provider, machine).unwrap_or_default();
        let Some(ask) = sizing::ask_of(&record) else {
            return true;
        };
        all.push(MachineAsk {
            machine: machine.name.clone(),
            provider: provider.clone(),
            session_id: None,
            ask: Some(ask),
        });
        // No agent asks anything while it is off.
        machine.state != MachineState::Stopped || one.provider.is_asleep(machine)
    });
    let chosen = chosen
        .in_state(which, &[MachineState::Running, MachineState::Starting])
        .await;
    let mut problems = chosen.problems;
    let mut looks: Vec<BoxFuture<'_, _>> = Vec::new();
    for One {
        provider,
        machine,
        named,
    } in chosen.machines
    {
        looks.push(Box::pin(async move {
            let starting = machine.state == MachineState::Starting;
            // A fleet listing can catch an early ask before boot finishes, but SSH may not be up yet.
            let optional = starting && !named;
            let limit = if optional {
                Duration::from_secs(5)
            } else {
                look::LIMIT
            };
            let ready = if starting {
                Ok(machine.clone())
            } else {
                provider.usable(machine.clone())
            };
            let look = match ready {
                Ok(machine) => look::look(provider, &machine, At::Agents, limit).await,
                Err(error) => Err(error),
            };
            (
                provider.info.provider_id.clone(),
                machine.name,
                optional,
                look,
            )
        }));
    }
    let looks = at_once(LOOKS_AT_ONCE, looks).await;
    for (provider, machine, optional, look) in looks {
        match look {
            Ok(look) => {
                let before = all.len();
                for agent in look.agents {
                    let AgentState::NeedsAnswer { asks } = agent.state else {
                        continue;
                    };
                    let window = asks.is_empty().then_some(None);
                    let asks = asks.into_iter().map(Some).chain(window);
                    all.extend(asks.map(|ask| MachineAsk {
                        machine: machine.clone(),
                        provider: provider.clone(),
                        session_id: Some(agent.session_id),
                        ask,
                    }));
                }
                if look.agents_unknown && (!optional || all.len() != before) {
                    problems.push(format!("{machine}: {}", look.problems.join("; ")));
                }
            }
            Err(_) if optional => {}
            Err(error) => problems.push(format!("{machine}: {error}")),
        }
    }
    Ok(MachinesAsks {
        version: MACHINE_STATUS_VERSION,
        observed_at_ms: current_unix_timestamp_ms(),
        asks: all,
        problems,
    })
}

/// Show everything about one request.
async fn whole(provider: &Provider<'_>, machine: &Machine, id: &str) -> Result<(), String> {
    let command = login(&format!(
        "bcode permission list --json 2>/dev/null\nbcode interaction inspect {} 2>/dev/null\n:",
        quote(id)
    ));
    let asked = remote(provider, machine, &command, &[]);
    let output = tokio::time::timeout(look::LIMIT, asked)
        .await
        .unwrap_or_else(|_| Err(format!("{} did not answer", machine.name)))?;
    let request =
        request(&output, id).ok_or_else(|| format!("{}: nothing asks {id}", machine.name))?;
    let text = serde_json::to_string_pretty(&request).map_err(|error| error.to_string())?;
    for line in text.lines() {
        println!("{}", printable(line));
    }
    Ok(())
}

/// The request of this identifier among what was printed, beside what a login shell may print.
fn request(output: &str, id: &str) -> Option<serde_json::Value> {
    json_values(output).find_map(|value| named(value, id))
}

fn named(value: serde_json::Value, id: &str) -> Option<serde_json::Value> {
    match value {
        serde_json::Value::Array(values) => values.into_iter().find_map(|value| named(value, id)),
        value => {
            let is = |at| value.pointer(at).and_then(serde_json::Value::as_str) == Some(id);
            let found = ["/permission_id", "/exchange_id", "/request/exchange_id"];
            found.into_iter().any(is).then_some(value)
        }
    }
}

#[cfg(test)]
#[path = "talk_tests.rs"]
mod tests;
