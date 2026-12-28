//! What a session's events tell of its conversation.
//!
//! A machine may run another version of Bcode than this computer. So events are read as they come:
//! what is not known is passed over, and never keeps the rest from being shown.
use bcode_harness_models::HARNESS_USAGE_LIMIT_DIAGNOSTIC;
use bcode_machines_ui::models::{Conversation, Entry, Speaker};
use bcode_session_models::{SessionEvent, SessionEventKind};
use serde_json::Value;

/// Most entries that are shown of a conversation.
const MOST_ENTRIES: usize = 60;
/// Most characters of one entry. Whoever wants all of it opens the session.
const MOST_LETTERS: usize = 4000;
/// Most characters of what a tool was asked to do.
const MOST_BRIEF: usize = 160;

/// The end of a session, from its newest events.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Talk {
    pub conversation: Conversation,
    /// When the last turn began, in milliseconds.
    pub began_ms: Option<u64>,
    /// Whether the last turn failed.
    failed: bool,
    /// The newest reason that a harness gave, and whether it is a limit of use.
    reason: Option<(bool, String)>,
    /// Identifiers of what the user sent, which some events tell twice.
    sent: Vec<String>,
}

/// Text without what could control a terminal or hide how it reads. Lines are kept.
pub fn plain(text: &str) -> String {
    text.chars()
        .filter_map(|letter| match letter {
            '\n' => Some('\n'),
            '\t' => Some(' '),
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' => None,
            letter if letter.is_control() => None,
            letter => Some(letter),
        })
        .collect()
}

/// The same in one line of at most so many characters.
pub fn brief(text: &str, most: usize) -> String {
    let words = plain(text);
    let mut line = String::new();
    for word in words.split_whitespace() {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
        if line.len() > most * 4 {
            break;
        }
    }
    bounded(line, most)
}

/// The beginning of a text, of at most so many characters.
pub fn bounded(text: String, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text,
    }
}

fn text<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value.get(name)?.as_str().filter(|text| !text.is_empty())
}

/// The arguments that tell most about what a tool does, the first most of all.
const TELLING: [&str; 10] = [
    "command",
    "cmd",
    "file_path",
    "path",
    "pattern",
    "query",
    "url",
    "description",
    "prompt",
    "question",
];

/// What a tool is asked to do, from its arguments: the one that tells most, or all of them.
pub fn asked_of(arguments: &str) -> String {
    let Ok(Value::Object(arguments)) = serde_json::from_str::<Value>(arguments) else {
        return brief(arguments, MOST_BRIEF);
    };
    let told = telling(&arguments).unwrap_or_else(|| {
        // What is in lists and objects reads like code, so it is only for whoever wants all.
        let given = arguments
            .iter()
            .filter(|(_, value)| !(value.is_null() || value.is_array() || value.is_object()));
        given.map(argument).collect::<Vec<_>>().join(", ")
    });
    brief(&told, MOST_BRIEF)
}

/// The argument that tells most, or what the parts of a list tell, as those of several questions.
fn telling(arguments: &serde_json::Map<String, Value>) -> Option<String> {
    let told = TELLING.iter().find_map(|name| match arguments.get(*name)? {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Array(words) => {
            let words: Vec<_> = words.iter().filter_map(Value::as_str).collect();
            (!words.is_empty()).then(|| words.join(" "))
        }
        _ => None,
    });
    told.or_else(|| {
        arguments
            .values()
            .filter_map(Value::as_array)
            .find_map(|parts| {
                let parts = parts.iter().filter_map(Value::as_object);
                let told: Vec<_> = parts.filter_map(telling).collect();
                (!told.is_empty()).then(|| told.join(" · "))
            })
    })
}

/// The arguments of a tool, one on each line, for whoever decides about them. Those that tell most
/// come first, and long ones last.
pub fn arguments_in_full(arguments: &str) -> String {
    let Ok(Value::Object(arguments)) = serde_json::from_str::<Value>(arguments) else {
        return plain(arguments);
    };
    let mut lines: Vec<_> = arguments
        .iter()
        .map(|one| {
            let told = TELLING.iter().position(|name| name == one.0);
            let line = argument(one);
            (line.contains('\n'), told.unwrap_or(TELLING.len()), line)
        })
        .collect();
    // Those that are equal so far stay in their order.
    lines.sort_by_key(|(long, told, _)| (*long, *told));
    let lines: Vec<_> = lines.into_iter().map(|(_, _, line)| line).collect();
    plain(&lines.join("\n"))
}

fn argument((name, value): (&String, &Value)) -> String {
    match value {
        Value::String(text) if text.contains('\n') => format!("{name}:\n{text}"),
        Value::String(text) => format!("{name}: {text}"),
        other => format!("{name}: {other}"),
    }
}

impl Talk {
    /// Read the output of `bcode session history --json`.
    pub fn read(history: &str) -> Option<Self> {
        let history: Value = serde_json::from_str(history).ok()?;
        let events = history.get("events")?.as_array()?;
        let mut talk = Self::default();
        for event in events {
            talk.see(event);
        }
        let first = events.first().and_then(|event| event.get("sequence"));
        let whole = first.and_then(Value::as_u64).is_none_or(|first| first == 0);
        let entries = &mut talk.conversation.entries;
        let beyond = entries.len().saturating_sub(MOST_ENTRIES);
        entries.drain(..beyond);
        talk.conversation.earlier = !whole || beyond > 0;
        Some(talk)
    }

    /// What the user said with this event, if that is what it tells.
    pub fn said_in(event: &SessionEvent) -> Option<String> {
        // Others are many, and some are large.
        let may = matches!(
            event.kind,
            SessionEventKind::UserMessage { .. }
                | SessionEventKind::SubmissionActivated { .. }
                | SessionEventKind::ExternalSubmissionAccepted { .. }
                | SessionEventKind::ExternalHarnessOperation { .. }
        );
        let event = may.then(|| serde_json::to_value(event).ok()).flatten()?;
        let mut talk = Self::default();
        talk.see(&event);
        let mut entries = talk.conversation.entries.into_iter();
        let said = entries.find(|entry| entry.speaker == Speaker::Person)?;
        Some(said.text)
    }

    /// The last that was said by the agent.
    pub fn last_text(&self) -> Option<&str> {
        let entries = &self.conversation.entries;
        let said = entries
            .iter()
            .rev()
            .find(|entry| entry.speaker == Speaker::Agent)?;
        Some(&said.text)
    }

    /// The tool that was used last, if nothing was said since.
    pub fn last_tool(&self) -> Option<&str> {
        let last = self.conversation.entries.last()?;
        (last.speaker == Speaker::Tool).then_some(&last.text)
    }

    fn see(&mut self, event: &Value) {
        let at = event.get("timestamp_ms").and_then(Value::as_u64);
        let Some((kind, about)) = event
            .get("kind")
            .and_then(Value::as_object)
            .and_then(|kind| kind.iter().next())
        else {
            return;
        };
        match &**kind {
            "submission_activated" => {
                self.sent(text(about, "submission_id"), text(about, "text"), at);
            }
            "external_submission_accepted" => self.submitted(about.get("submission"), at),
            "user_message" => self.sent(None, text(about, "text"), at),
            "model_turn_started" => self.begin(at),
            "model_turn_finished" => {
                if !matches!(text(about, "outcome"), Some("completed" | "cancelled")) {
                    self.say(Speaker::Problem, text(about, "message"), at);
                }
            }
            "assistant_message"
            | "assistant_response_segment"
            | "positioned_assistant_response_segment" => {
                self.say(Speaker::Agent, text(about, "text"), at);
            }
            "tool_call_requested" | "positioned_tool_call_requested" => {
                let asked = text(about, "arguments_json").map_or_else(String::new, asked_of);
                self.tool(text(about, "tool_name"), &asked, at);
            }
            "external_observation_recorded" => {
                if let Some(observation) = about.get("observation") {
                    self.observe(observation, at);
                }
            }
            "external_harness_operation" => self.operate(about, at),
            _ => {}
        }
    }

    /// Take in what was exchanged with a harness.
    fn operate(&mut self, about: &Value, at: Option<u64>) {
        let Some(record) = about
            .get("operation")
            .and_then(|operation| operation.get("record"))
        else {
            return;
        };
        match text(record, "kind") {
            Some("delivery_claimed") => {
                let kind = record
                    .get("request")
                    .and_then(|request| request.get("kind"));
                if let Some(kind) = kind.filter(|kind| text(kind, "operation") == Some("submit")) {
                    let submit = kind.get("request");
                    self.submitted(submit.and_then(|submit| submit.get("submission")), at);
                }
            }
            Some("observation_page") => {
                let page = record
                    .get("page")
                    .and_then(|page| page.get("observations"))
                    .and_then(Value::as_array);
                for observation in page.into_iter().flatten() {
                    self.observe(observation, at);
                }
            }
            _ => {}
        }
    }

    /// Take in what a harness did.
    fn observe(&mut self, observation: &Value, at: Option<u64>) {
        let Some(kind) = observation.get("kind") else {
            return;
        };
        match text(kind, "kind") {
            Some("text") => self.say(Speaker::Agent, text(kind, "text"), at),
            Some("result") => {
                let said = text(kind, "text");
                let known = said.is_some_and(|said| self.last_text() == Some(&*long(said)));
                if !known {
                    self.say(Speaker::Agent, said, at);
                }
            }
            Some("tool") => {
                let asked = text(kind, "input_json").map_or_else(String::new, asked_of);
                self.tool(text(kind, "name"), &asked, at);
            }
            Some("tool_result") if kind.get("is_error").and_then(Value::as_bool) == Some(true) => {
                let output = text(kind, "output").map(|output| brief(output, MOST_BRIEF));
                self.say(Speaker::Problem, output.as_deref(), at);
            }
            Some("diagnostic") => {
                let limited = text(kind, "code") == Some(HARNESS_USAGE_LIMIT_DIAGNOSTIC);
                if let Some(message) = text(kind, "message") {
                    self.explain(limited, message, at);
                }
            }
            Some("native_turn_terminal") if text(kind, "disposition") == Some("failed") => {
                self.fail(at);
            }
            Some("submission_result_observed")
                if kind.get("is_error").and_then(Value::as_bool) == Some(true) =>
            {
                self.fail(at);
            }
            Some("execution") => {
                if let Some(event) = kind.get("event")
                    && text(event, "event") == Some("submission_terminal")
                    && text(event, "disposition") == Some("failed")
                {
                    self.fail(at);
                }
            }
            _ => {}
        }
    }

    fn submitted(&mut self, submission: Option<&Value>, at: Option<u64>) {
        if let Some(submission) = submission {
            self.sent(
                text(submission, "submission_id"),
                text(submission, "text"),
                at,
            );
        }
    }

    fn sent(&mut self, id: Option<&str>, said: Option<&str>, at: Option<u64>) {
        if let Some(id) = id {
            if self.sent.iter().any(|sent| sent == id) {
                return;
            }
            self.sent.push(id.to_owned());
        }
        self.begin(at);
        self.say(Speaker::Person, said, at);
    }

    fn begin(&mut self, at: Option<u64>) {
        self.began_ms = at;
        self.failed = false;
        self.reason = None;
    }

    /// The turn failed. A turn's end is told in several ways.
    fn fail(&mut self, at: Option<u64>) {
        self.failed = true;
        if let Some((_, message)) = self.reason.take() {
            self.say(Speaker::Problem, Some(&message), at);
        }
    }

    /// A harness says why something went wrong, before or after it says that it did.
    fn explain(&mut self, limited: bool, message: &str, at: Option<u64>) {
        if self.failed {
            self.say(Speaker::Problem, Some(message), at);
        } else if limited || self.reason.is_none() {
            self.reason = Some((limited, message.to_owned()));
        }
    }

    fn tool(&mut self, name: Option<&str>, asked: &str, at: Option<u64>) {
        let name = brief(name.unwrap_or("a tool"), 60);
        let told = if asked.is_empty() {
            name
        } else {
            format!("{name}  {asked}")
        };
        self.say(Speaker::Tool, Some(&told), at);
    }

    fn say(&mut self, speaker: Speaker, said: Option<&str>, at: Option<u64>) {
        let Some(said) = said else { return };
        let said = long(said);
        if said.is_empty() {
            return;
        }
        let entries = &mut self.conversation.entries;
        // Some parts of a conversation are recorded as they come and once more as a whole.
        if entries
            .last()
            .is_some_and(|last| last.speaker == speaker && last.text == said)
        {
            return;
        }
        entries.push(Entry {
            at: at.map(|at| at / 1000),
            speaker,
            text: said,
        });
    }
}

fn long(text: &str) -> String {
    bounded(plain(text).trim().to_owned(), MOST_LETTERS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn talk(kinds: &[Value]) -> Talk {
        let events: Vec<_> = kinds
            .iter()
            .enumerate()
            .map(
                |(at, kind)| json!({"sequence": at, "timestamp_ms": (at + 1) * 1000, "kind": kind}),
            )
            .collect();
        Talk::read(&json!({"events": events}).to_string()).expect("history")
    }

    fn said(talk: &Talk) -> Vec<(Speaker, &str)> {
        let entries = &talk.conversation.entries;
        entries
            .iter()
            .map(|one| (one.speaker, &*one.text))
            .collect()
    }

    #[test]
    fn a_turn_of_bcodes_own_agent_is_told() {
        let ask = json!({"submission_activated": {"submission_id": "a", "text": "Fix it"}});
        let started = json!({"model_turn_started": {"turn_id": "1"}});
        let tool = json!({"positioned_tool_call_requested": {
            "tool_name": "shell.run", "arguments_json": "{\"command\":\"cargo  test\\n\",\"x\":1}"}});
        let unknown = json!({"added_later": {"text": "?"}});
        let working = talk(&[ask.clone(), started.clone(), tool.clone(), unknown.clone()]);
        assert_eq!(working.last_tool(), Some("shell.run  cargo test"));
        assert_eq!(working.began_ms, Some(2000));
        let done = talk(&[
            ask,
            started,
            tool,
            unknown,
            json!({"assistant_message": {"text": "Done\u{1b}[2J.\u{202e}"}}),
            json!({"model_turn_finished": {"outcome": "completed", "message": null}}),
        ]);
        assert_eq!(
            said(&done),
            [
                (Speaker::Person, "Fix it"),
                (Speaker::Tool, "shell.run  cargo test"),
                (Speaker::Agent, "Done[2J."),
            ]
        );
        assert_eq!(done.last_tool(), None);
        assert!(!done.conversation.earlier);
    }

    #[test]
    fn a_harness_tells_the_same_in_its_own_way() {
        let operation = |record: Value| json!({"external_harness_operation": {"operation": {"record": record}}});
        let page = |observations: &[Value]| {
            let all: Vec<_> = observations
                .iter()
                .map(|kind| json!({"kind": kind}))
                .collect();
            operation(
                json!({"kind": "observation_page", "instance": {"instance_id": "some-tool"},
                "page": {"observations": all}}),
            )
        };
        let submit = operation(json!({"kind": "delivery_claimed", "request": {
            "instance": {"instance_id": "some-tool"},
            "kind": {"operation": "submit", "request": {"submission": {
                "submission_id": "a", "text": "Go"}}}}}));
        let told = talk(&[
            submit.clone(),
            submit.clone(),
            page(&[
                json!({"kind": "text", "text": "On it"}),
                json!({"kind": "usage", "model": "large"}),
                json!({"kind": "result", "text": "On it"}),
                json!({"kind": "native_turn_terminal", "disposition": "completed"}),
            ]),
        ]);
        assert_eq!(
            said(&told),
            [(Speaker::Person, "Go"), (Speaker::Agent, "On it")]
        );

        let limit = json!({"kind": "diagnostic", "code": HARNESS_USAGE_LIMIT_DIAGNOSTIC,
            "message": "Until 5 pm"});
        let failed = json!({"kind": "native_turn_terminal", "disposition": "failed"});
        for order in [[limit.clone(), failed.clone()], [failed, limit]] {
            let told = talk(&[submit.clone(), page(&order)]);
            assert_eq!(
                said(&told),
                [(Speaker::Person, "Go"), (Speaker::Problem, "Until 5 pm")]
            );
        }
    }

    #[test]
    fn what_a_tool_would_do_can_be_read_in_full() {
        let arguments = r#"{"path":"a.txt","contents":"one\ntwo","flag":true}"#;
        assert_eq!(asked_of(arguments), "a.txt");
        assert_eq!(
            arguments_in_full(arguments),
            "path: a.txt\nflag: true\ncontents:\none\ntwo"
        );
        assert_eq!(asked_of(r#"{"a":1,"b":null}"#), "a: 1");
        let questions = r#"{"questions":[
            {"header":"Database","question":"Which one?","options":[{"label":"One"}]},
            {"question":"And where?"}
        ]}"#;
        assert_eq!(asked_of(questions), "Which one? · And where?");
        assert_eq!(asked_of(r#"{"a":1,"b":[{"c":2}]}"#), "a: 1");
    }
}
