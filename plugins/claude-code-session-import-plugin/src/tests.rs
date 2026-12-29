//! Tests over a small handmade session that holds every kind of entry.

use super::*;
use crate::log::{UserText, user_text};
use bcode_session_import::ImportableSessionEventKind as Kind;
use bcode_session_import_jsonl::{NO_RESULT, Settings};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;

const SESSION: &str = "11111111-2222-4333-8444-555555555555";

/// `projects/-tmp-claude-project/<SESSION>.jsonl` below a new directory.
fn projects() -> (tempfile::TempDir, Settings, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("projects");
    let project = root.join("-tmp-claude-project");
    std::fs::create_dir_all(&project).unwrap();
    let path = project.join(format!("{SESSION}.jsonl"));
    std::fs::write(&path, include_str!("../fixtures/session.jsonl")).unwrap();
    let settings = Settings {
        enabled: true,
        roots: vec![root],
    };
    (directory, settings, path)
}

fn load(settings: &Settings, path: &std::path::Path) -> Result<ImportableSession, ImportFailure> {
    jsonl::load::<ClaudeCodeLog>(
        settings,
        &LoadImportableSessionRequest {
            source_id: "claude-code".to_owned(),
            external_session_id: SESSION.to_owned(),
            locator: path.to_string_lossy().into_owned(),
        },
    )
}

#[test]
fn discovery_finds_sessions_and_not_subagents() {
    let (_directory, settings, path) = projects();
    std::fs::copy(&path, path.with_file_name("agent-abc.jsonl")).unwrap();
    let found = jsonl::Discovery::default()
        .discover::<ClaudeCodeLog>(
            &settings,
            &DiscoverImportableSessionsRequest::default(),
            || false,
        )
        .unwrap()
        .sessions;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].external_session_id, SESSION);
    assert_eq!(found[0].title.as_deref(), Some("Login test"));
    assert_eq!(
        found[0].working_directory.as_deref(),
        Some("/tmp/claude-project")
    );
    assert_eq!(found[0].created_at_ms, Some(1_779_483_421_000));

    let unnamed = include_str!("../fixtures/session.jsonl").replace("-title\"", "-other\"");
    std::fs::write(&path, unnamed).unwrap();
    let found = jsonl::Discovery::default()
        .discover::<ClaudeCodeLog>(
            &settings,
            &DiscoverImportableSessionsRequest::default(),
            || false,
        )
        .unwrap()
        .sessions;
    assert_eq!(found[0].title.as_deref(), Some("Fix the login test"));
}

#[test]
fn every_entry_kind_is_kept_under_its_speaker_or_counted() {
    let (_directory, settings, path) = projects();
    let before = std::fs::read(&path).unwrap();
    let session = load(&settings, &path).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let user = |text: &str| Kind::UserMessage {
        text: text.to_owned(),
    };
    let assistant = |text: &str| Kind::AssistantMessage {
        text: text.to_owned(),
    };
    let call = |id: &str, name: &str, arguments: &str| Kind::ToolCallRequested {
        tool_call_id: id.to_owned(),
        tool_name: name.to_owned(),
        arguments_json: arguments.to_owned(),
    };
    let end = |id: &str, result: &str, is_error| Kind::ToolCallFinished {
        tool_call_id: id.to_owned(),
        result: result.to_owned(),
        is_error,
    };
    let model = |model: &str| Kind::ModelChanged {
        provider: "anthropic".to_owned(),
        model: model.to_owned(),
    };
    let kinds = session
        .events
        .iter()
        .map(|event| event.kind.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        [
            user("/model opus"),
            user("Fix the login test"),
            Kind::SystemMessage {
                text: "1 image(s) of the imported message were not kept.".to_owned()
            },
            model("claude-opus-4-1"),
            Kind::AssistantReasoningMessage {
                text: "The test needs a user.".to_owned()
            },
            assistant("I will read the test."),
            call("toolu_1", "Read", r#"{"file_path":"login.rs"}"#),
            call("toolu_2", "Bash", r#"{"command":"cargo test"}"#),
            end("toolu_1", "fn login() {}\n[image not imported]", false),
            end("toolu_2", "1 failed", true),
            user("Also check logout"),
            model("claude-sonnet-4-5"),
            assistant("Both are fixed."),
            Kind::ContextCompacted {
                summary: "The user fixed the login test.".to_owned()
            },
            Kind::SystemMessage {
                text: "2 message(s) of abandoned branches were left out; the source keeps them."
                    .to_owned()
            },
            user("Now write the changelog"),
            user("!git status"),
            call("toolu_3", "Write", r#"{"file_path":"CHANGELOG.md"}"#),
            end("toolu_3", NO_RESULT, true),
            call("toolu_lost", "unknown", "{}"),
            end("toolu_lost", "late output", false),
        ]
    );
    let prompt = &session.events[1];
    assert_eq!(prompt.external_event_id.as_deref(), Some("u3"));
    assert_eq!(prompt.timestamp_ms, Some(1_779_483_424_000));

    let counts = session
        .warnings
        .iter()
        .map(|warning| (warning.code.as_str(), warning.count.unwrap()))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        counts,
        BTreeMap::from([
            ("abandoned_messages", 2),
            ("compactions", 1),
            ("damaged_lines", 1),
            ("host_messages", 1),
            ("injected_context", 6),
            ("omitted_images", 2),
            ("repeated_entries", 1),
            ("side_chains", 2),
            ("tool_calls_without_result", 1),
            ("tool_results_without_call", 1),
            ("unfinished_last_line", 1),
            ("unknown_blocks", 1),
            ("unknown_entries", 1),
            ("unreadable_reasoning", 2),
        ])
    );
}

/// What a log of entries like `user id parent text` imports, one text per event.
///
/// `-` is no parent, `?` leaves the parent out.
fn told(lines: &[&str]) -> Vec<String> {
    let content = lines
        .iter()
        .map(|line| {
            let mut words = line.splitn(4, ' ');
            let mut word = || words.next().unwrap_or_default();
            let (kind, id, parent, text) = (word(), word(), word(), word());
            let mut entry = match kind {
                "user" => json!({"type": "user", "message": {"content": text}}),
                "summary" => {
                    json!({"type": "user", "isCompactSummary": true, "message": {"content": text}})
                }
                "assistant" => json!({"type": "assistant", "message": {
                    "id": id, "content": [{"type": "text", "text": text}]}}),
                // The calls of one response are entries of their own.
                "call" => json!({"type": "assistant", "message": {
                    "id": "response", "content": [{"type": "tool_use", "id": text, "name": text}]}}),
                "result" => json!({"type": "user", "message": {
                    "content": [{"type": "tool_result", "tool_use_id": text, "content": text}]}}),
                "side" => json!({"type": "user", "isSidechain": true, "message": {"content": text}}),
                "compact" => {
                    let mut kept = text.split(' ');
                    json!({"type": "system", "logicalParentUuid": parent, "compactMetadata": {
                        "preservedSegment": {"headUuid": kept.next(), "tailUuid": kept.next()}}})
                }
                "system" => json!({"type": "system"}),
                "boundary" => json!({"type": "system", "subtype": "compact_boundary"}),
                "ends" => {
                    return json!({"type": "last-prompt", "leafUuid": id, "explicit": parent == "now"})
                        .to_string();
                }
                other => return other.to_owned(),
            };
            entry["uuid"] = json!(id);
            if kind == "compact" || parent == "-" {
                entry["parentUuid"] = Value::Null;
            } else if parent != "?" {
                entry["parentUuid"] = json!(parent);
            }
            entry.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let (_directory, settings, path) = projects();
    std::fs::write(&path, content).unwrap();
    load(&settings, &path)
        .unwrap()
        .events
        .into_iter()
        .map(|event| match event.kind {
            Kind::UserMessage { text }
            | Kind::AssistantMessage { text }
            | Kind::SystemMessage { text } => text,
            Kind::ContextCompacted { summary } => format!("compacted {summary}"),
            Kind::ToolCallRequested { tool_call_id, .. } => format!("call {tool_call_id}"),
            Kind::ToolCallFinished { result, .. } => format!("result {result}"),
            other => panic!("unexpected {other:?}"),
        })
        .collect()
}

/// Each expectation is what Claude Code 2.1.358 sent to its model after `--resume` of such a
/// log, apart from the note and from what comes before a compaction.
#[test]
fn the_import_follows_the_branch_that_claude_code_resumes() {
    const TWO: &str = "2 message(s) of abandoned branches were left out; the source keeps them.";
    let log = |more: &[&'static str]| {
        let start = [
            "user a - P1",
            "assistant b a A1",
            "user c b OLD",
            "assistant d c OLD2",
        ];
        told(&start.iter().chain(more).copied().collect::<Vec<_>>())
    };
    let old = ["P1", "A1", "OLD", "OLD2"];
    let new = ["P1", "A1", TWO, "NEW", "NEW2"];

    let rewound = ["user e b NEW", "assistant f e NEW2"];
    assert_eq!(log(&rewound), new);
    // A rewind to the first prompt.
    assert_eq!(
        told(&["user a - OLD", "assistant b a OLD2", "user c - NEW"]),
        [TWO, "NEW"]
    );
    // The last entry decides, whatever it is, but not a subagent's.
    assert_eq!(log(&[rewound[0], rewound[1], "system s d"])[..4], old);
    assert_eq!(log(&[rewound[0], rewound[1], "side s d SIDE"]), new);
    // A recorded end wins when the last entry does not follow it.
    assert_eq!(log(&["ends d", rewound[0], rewound[1]])[..4], old);
    assert_eq!(log(&[rewound[0], rewound[1], "ends b"]), new);
    assert_eq!(
        log(&["ends d", "ends nothing now", rewound[0], rewound[1]]),
        new
    );
    assert_eq!(log(&["ends b"]), old);
    // After a rewind without a new prompt the last entry is the abandoned one.
    assert_eq!(log(&["ends b now"]), ["P1", "A1", TWO]);
    assert_eq!(log(&["ends b now", rewound[0], rewound[1]]), new);
}

#[test]
fn a_branch_goes_on_over_gaps_parallel_calls_and_compactions() {
    assert_eq!(
        told(&["user a - P1", "assistant b a A1", "{broken", "user d c P2"]),
        ["P1", "A1", "P2"]
    );
    assert_eq!(
        told(&["user a ? P1", "assistant b ? A1", "user c ? P2"]),
        ["P1", "A1", "P2"]
    );
    assert_eq!(
        told(&[
            "user a - P1",
            "call b a one",
            "call c b two",
            "result d b one",
            "result e c two",
            "assistant f e A1"
        ]),
        [
            "P1",
            "call one",
            "call two",
            "result one",
            "result two",
            "A1"
        ]
    );
    let before = [
        "user a - P1",
        "assistant b a A1",
        "user c b P2",
        "assistant d c A2",
    ];
    let compacted =
        |more: &[&'static str]| told(&before.iter().chain(more).copied().collect::<Vec<_>>());
    assert_eq!(
        compacted(&["compact s d", "summary t s SUM", "user e t P3"]),
        ["P1", "A1", "P2", "A2", "compacted SUM", "P3"]
    );
    // A compaction that names nothing before it follows the entry before it.
    for unlinked in [
        &["boundary s -", "summary t s SUM", "user e t P3"][..],
        &["summary t - SUM", "user e t P3"],
    ] {
        assert_eq!(
            compacted(unlinked),
            ["P1", "A1", "P2", "A2", "compacted SUM", "P3"]
        );
    }
    // The last messages were kept word for word, so the summary stands in front of them.
    assert_eq!(
        compacted(&["compact s d c d", "summary t s SUM", "user e d P3"]),
        ["P1", "A1", "compacted SUM", "P2", "A2", "P3"]
    );
    // A rewind to before the compaction abandons it.
    assert_eq!(
        compacted(&["compact s d", "summary t s SUM", "user e b P3"]),
        [
            "P1",
            "A1",
            "3 message(s) of abandoned branches were left out; the source keeps them.",
            "P3"
        ]
    );
}

#[test]
fn only_whole_editor_blocks_are_the_editors() {
    for block in [
        "<ide_opened_file>The user opened x</ide_opened_file>",
        "\n<ide_selection>The user selected\nx</ide_selection>\n",
        "<ide_diagnostics>x</ide_diagnostics>",
        "<terminal name=\"zsh\">x</terminal>",
    ] {
        assert_eq!(user_text(block), UserText::Host, "{block}");
    }
    for words in [
        "<ide_selection>x</ide_selection> What is this tag?",
        "Why <ide_selection>x</ide_selection>",
        "<ide_selection>x</ide_selection> and <ide_selection>y</ide_selection>",
        "<ide_selection> without an end",
        "<div>x</div>",
        "<terminal>x</terminal>",
        "<ide_>x</ide_>",
    ] {
        assert_eq!(user_text(words), UserText::Prompt(words), "{words}");
    }
}

#[test]
fn sign_in_files_are_refused() {
    let (directory, settings, path) = projects();
    let credentials = directory.path().join(".credentials.json");
    std::fs::copy(&path, &credentials).unwrap();
    assert_eq!(
        load(&settings, &credentials).unwrap_err().code,
        "outside_source"
    );
}
