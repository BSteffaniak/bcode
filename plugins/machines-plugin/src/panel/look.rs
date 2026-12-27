//! One look at what is on a machine: what the machine commands tell of it, with what a person needs to
//! answer an agent and to see what it does right now.
use super::talk::{self, Talk, bounded, brief, plain};
use crate::{
    look::{self, At},
    overview::remember,
    providers::Provider,
    setup,
};
use bcode_machine_models::{Machine, MachineLook};
use bcode_machines_ui::models::{Ask, AskKind, Choice, Question};
use bcode_session_models::SessionId;
use serde_json::Value;
use std::{collections::BTreeMap, fmt::Write as _, time::Duration};

/// A machine that tells nothing for this long is taken as out of reach.
const LIMIT: Duration = Duration::from_secs(45);
/// Of how many busy agents the conversation is read at each look.
const MOST_TALKS: usize = 8;

const BESIDE: &str = include_str!("look.sh");

/// What a look found.
#[derive(Clone, Debug, Default)]
pub struct Found {
    /// What the machine commands tell too.
    pub look: Option<MachineLook>,
    /// What each session asks.
    pub asks: Asks,
    /// The machine's home directory.
    pub home: String,
    /// What to add to the machine's time to get this computer's, in seconds.
    pub ahead: i64,
    /// The conversations of agents that work.
    pub talks: BTreeMap<SessionId, Talk>,
}

/// Look at a machine. `earlier` is what was found last. The checkouts are as they were then unless
/// `thorough`.
pub async fn at(
    provider: &Provider<'_>,
    machine: &Machine,
    earlier: &Found,
    thorough: bool,
) -> Result<Found, String> {
    let command = setup::login(&script(earlier, thorough));
    let (output, cut) = setup::remote_within(provider, machine, &command, LIMIT).await?;
    let mut found = read(&output, cut, earlier, thorough, crate::cli::now())?;
    if thorough {
        found.look = found.look.map(|look| remember(provider, machine, look));
    }
    Ok(found)
}

const fn part(thorough: bool) -> At {
    if thorough {
        At::Everything
    } else {
        At::AllButCheckouts
    }
}

/// What a person needs comes first, so that a slow disk does not hide it.
fn script(earlier: &Found, thorough: bool) -> String {
    let agents = earlier.look.iter().flat_map(|look| &look.agents);
    let talks: Vec<_> = agents
        .filter(|agent| agent.state.is_busy())
        .take(MOST_TALKS)
        .map(|agent| agent.session_id.to_string())
        .collect();
    format!(
        "talks='{}'\n{BESIDE}\n{}",
        talks.join(" "),
        look::script(part(thorough))
    )
}

/// What a machine told until it was done, or until `cut` came between.
fn read(
    output: &str,
    cut: Option<String>,
    earlier: &Found,
    thorough: bool,
    now: u64,
) -> Result<Found, String> {
    let mut found = Found::default();
    let mut heard = false;
    for line in output.lines() {
        // A login shell may print something of its own, and the look has its own lines.
        let Some(line) = line.strip_prefix("@look ") else {
            continue;
        };
        let (fact, rest) = line.split_once(' ').unwrap_or((line, ""));
        match fact {
            "time" => {
                heard = true;
                if let Ok(time) = rest.trim().parse::<u64>() {
                    found.ahead = now.cast_signed() - time.cast_signed();
                }
            }
            "home" => rest.clone_into(&mut found.home),
            "permissions" => permissions(rest, &mut found.asks),
            "interactions" => interactions(rest, &mut found.asks),
            "history" => {
                if let Some((id, history)) = rest.split_once(' ')
                    && let (Ok(id), Some(talk)) = (id.parse(), Talk::read(history))
                {
                    found.talks.insert(id, talk);
                }
            }
            _ => {}
        }
    }
    if !heard {
        return Err(cut.unwrap_or_else(|| "did not tell anything".to_owned()));
    }
    let mut look = look::read(output, part(thorough), cut)?;
    if !thorough && let Some(earlier) = &earlier.look {
        look.checkouts.clone_from(&earlier.checkouts);
        look.checkouts_unknown = earlier.checkouts_unknown;
    }
    found.look = Some(look);
    Ok(found)
}

/// What each session asks, with all that is needed to answer.
pub type Asks = BTreeMap<SessionId, Vec<Ask>>;

/// Most characters of what an agent wants to do. The rest is only in its session.
const MOST_ASKED: usize = 20_000;
/// Most characters of a question, and of each of its answers.
const MOST_QUESTION: usize = 4000;
const MOST_CHOICE: usize = 400;

/// What somebody is to decide about, who is told first when some of it is missing.
fn whole_or_told(detail: &str) -> String {
    let detail = detail.trim();
    let Some((end, _)) = detail.char_indices().nth(MOST_ASKED) else {
        return detail.to_owned();
    };
    format!(
        "This is only the beginning: it is too long to show here. Open the session to see all.\n\n\
         {}…\n\nCut here. Open the session to see all.",
        &detail[..end]
    )
}

/// The entries of a list in JSON, each with its session.
fn listed(text: &str) -> impl Iterator<Item = (SessionId, Value)> {
    let all: Vec<Value> = serde_json::from_str(text).unwrap_or_default();
    all.into_iter()
        .filter_map(|one| Some((one.get("session_id")?.as_str()?.parse().ok()?, one)))
}

fn text(value: &Value, name: &str) -> Option<String> {
    let text = plain(value.get(name)?.as_str()?);
    (!text.trim().is_empty()).then_some(text)
}

fn flag(value: &Value, name: &str) -> bool {
    value.get(name).and_then(Value::as_bool) == Some(true)
}

fn permissions(list: &str, asks: &mut Asks) {
    for (session, one) in listed(list) {
        let Some(id) = one.get("permission_id").and_then(Value::as_str) else {
            continue;
        };
        let arguments = one.get("arguments_json").and_then(Value::as_str);
        let mut detail = arguments.map_or_else(String::new, talk::arguments_in_full);
        detail = whole_or_told(&detail);
        if let Some(reason) = text(&one, "policy_reason") {
            let _ = write!(detail, "\n\nWhy it asks: {}", brief(&reason, 200));
        }
        let tool = text(&one, "tool_name");
        let tool = tool.map_or_else(|| "something".to_owned(), |tool| brief(&tool, 200));
        let ask = Ask {
            id: id.to_owned(),
            kind: AskKind::Permission {
                tool,
                detail: detail.trim().to_owned(),
                can_remember: flag(&one, "can_remember_policy"),
            },
        };
        asks.entry(session).or_default().push(ask);
    }
}

/// The schema of requests that hold questions.
const QUESTIONS: &str = "bcode.question.request";

fn interactions(list: &str, asks: &mut Asks) {
    for (session, one) in listed(list) {
        let Some(request) = one.get("request") else {
            continue;
        };
        let Some(id) = request.get("exchange_id").and_then(Value::as_str) else {
            continue;
        };
        let payload = request.get("payload");
        let questions: Vec<_> = payload
            .filter(|_| request.get("schema").and_then(Value::as_str) == Some(QUESTIONS))
            .and_then(|payload| payload.get("questions")?.as_array())
            .into_iter()
            .flatten()
            .map(question)
            .collect();
        let kind = if questions.is_empty() {
            let title = payload.and_then(|payload| text(payload, "title"));
            let title = title.map(|title| bounded(title, MOST_QUESTION));
            AskKind::Other {
                text: title.unwrap_or_else(|| "It waits for you in its session".to_owned()),
            }
        } else {
            AskKind::Questions { questions }
        };
        let ask = Ask {
            id: id.to_owned(),
            kind,
        };
        asks.entry(session).or_default().push(ask);
    }
}

fn question(question: &Value) -> Question {
    let options = question.get("options").and_then(Value::as_array);
    let options = options.into_iter().flatten().filter_map(|option| {
        let label = text(option, "label")?;
        // It is sent back as it came.
        let raw = |name| option.get(name).and_then(Value::as_str);
        Some(Choice {
            value: raw("value").or_else(|| raw("label"))?.to_owned(),
            label: bounded(label, MOST_CHOICE),
            about: text(option, "description").map(|about| bounded(about, MOST_CHOICE)),
        })
    });
    Question {
        text: text(question, "question").map_or_default(|text| bounded(text, MOST_QUESTION)),
        options: options.collect(),
        several: question.get("selection_mode").and_then(Value::as_str) == Some("multiple"),
        free: flag(question, "custom"),
    }
}

/// Read the end of one conversation.
pub async fn conversation(
    provider: &Provider<'_>,
    machine: &Machine,
    session: &SessionId,
) -> Result<Talk, String> {
    let command = setup::login(&format!(
        "bcode session history {session} --json --limit 240 --before 9223372036854775807 \
         2>/dev/null </dev/null | tr -d '\\n' | sed 's/^/@look history /'"
    ));
    let answer = setup::remote(provider, machine, &command, &[]);
    let output = tokio::time::timeout(LIMIT, answer)
        .await
        .unwrap_or_else(|_| Err("does not answer".to_owned()))?;
    output
        .lines()
        .find_map(|line| Talk::read(line.strip_prefix("@look history ")?))
        .ok_or_else(|| "the conversation cannot be read".to_owned())
}

#[cfg(all(test, unix))]
#[path = "look_tests.rs"]
mod tests;
