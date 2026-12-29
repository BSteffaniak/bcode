//! Tests over small handmade rollouts.

use super::*;
use crate::log::{Outcome, UNKNOWN_OUTCOME, header_outcome};
use bcode_session_import::ImportableSessionEventKind as Kind;
use bcode_session_import_jsonl::{NO_RESULT, Settings};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const ROLLOUT: &str = include_str!("../fixtures/rollout.jsonl");

const COMMAND_OUTPUT: &str = "Chunk ID: b81608\nWall time: 0.0100 seconds\n\
    Process exited with code 0\nOriginal token count: 4\nOutput:\nfn login() {}";

/// `sessions/2026/05/22/rollout-1.jsonl` with `content` below a new directory.
fn sessions(content: &str) -> (tempfile::TempDir, Settings, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("sessions");
    let day = root.join("2026/05/22");
    std::fs::create_dir_all(&day).unwrap();
    let path = day.join("rollout-1.jsonl");
    std::fs::write(&path, content).unwrap();
    let settings = Settings {
        enabled: true,
        roots: vec![root],
    };
    (directory, settings, path)
}

fn load(settings: &Settings, path: &Path) -> Result<ImportableSession, ImportFailure> {
    jsonl::load::<CodexLog>(
        settings,
        &LoadImportableSessionRequest {
            source_id: "codex".to_owned(),
            external_session_id: String::new(),
            locator: path.to_string_lossy().into_owned(),
        },
    )
}

fn discover(settings: &Settings) -> Vec<bcode_session_import::ImportableSessionSummary> {
    jsonl::Discovery::default()
        .discover::<CodexLog>(
            settings,
            &DiscoverImportableSessionsRequest::default(),
            || false,
        )
        .unwrap()
        .sessions
}

/// The warnings of a session by code, with their numbers.
fn counts(session: &ImportableSession) -> BTreeMap<&str, u64> {
    session
        .warnings
        .iter()
        .map(|warning| (warning.code.as_str(), warning.count.unwrap()))
        .collect()
}

#[test]
fn discovery_takes_the_first_header_and_the_users_words() {
    let (_directory, settings, path) = sessions(ROLLOUT);
    let found = discover(&settings);
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].external_session_id,
        "01900000-0000-7000-8000-000000000001"
    );
    assert_eq!(found[0].title.as_deref(), Some("Login test"));
    assert_eq!(
        found[0].working_directory.as_deref(),
        Some("/tmp/codex-project")
    );
    assert_eq!(found[0].created_at_ms, Some(1_779_483_420_000));

    std::fs::write(&path, ROLLOUT.replace("thread_name_updated", "other")).unwrap();
    assert_eq!(
        discover(&settings)[0].title.as_deref(),
        Some("Fix the login test")
    );

    let request = "Editor state\\n## My request for Codex:\\nFix it";
    std::fs::write(
        &path,
        ROLLOUT
            .replace("thread_name_updated", "other")
            .replace("Fix the login test", request),
    )
    .unwrap();
    assert_eq!(discover(&settings)[0].title.as_deref(), Some("Fix it"));
}

#[test]
fn subagent_rollouts_are_not_sessions() {
    let subagent = r#""source":{"subagent":{"thread_spawn":{}}}"#;
    let (_directory, settings, path) = sessions(&ROLLOUT.replace(r#""source":"cli""#, subagent));
    assert_eq!(discover(&settings), []);
    assert_eq!(load(&settings, &path).unwrap_err().code, "not_a_session");
}

#[test]
fn every_entry_kind_is_kept_under_its_speaker_or_counted() {
    let (_directory, settings, path) = sessions(ROLLOUT);
    let session = load(&settings, &path).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), ROLLOUT);

    let user = |text: &str| Kind::UserMessage {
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
        provider: "openai".to_owned(),
        model: model.to_owned(),
    };
    let note = |text: &str| Kind::SystemMessage {
        text: text.to_owned(),
    };
    let kinds = session
        .events
        .iter()
        .map(|event| event.kind.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        [
            model("gpt-5"),
            user("Fix the login test"),
            user("<image is what I see here"),
            note("1 image(s) of the imported message were not kept."),
            Kind::AssistantReasoningMessage {
                text: "Look at the test".to_owned()
            },
            Kind::AssistantMessage {
                text: "I will read the test.".to_owned()
            },
            call("call_1", "exec_command", r#"{"cmd":"cat login.rs"}"#),
            end("call_1", COMMAND_OUTPUT, false),
            call("call_2", "shell", r#"{"command":["false"]}"#),
            end("call_2", "failed", true),
            call("call_3", "apply_patch", r#"{"input":"*** Begin Patch"}"#),
            end(
                "call_3",
                &format!("Done\n[image not imported]\n{UNKNOWN_OUTCOME}"),
                false
            ),
            call(
                "call_4",
                "local_shell",
                r#"{"command":["ls"],"type":"exec"}"#
            ),
            end("call_4", "denied", true),
            call(
                "codex-entry-23",
                "web_search",
                r#"{"query":"login","type":"search"}"#
            ),
            end("codex-entry-23", "completed", false),
            call("call_5", "tool_search", r#"{"query":"docs"}"#),
            end("call_5", "[]", false),
            call("ig_1", "image_generation", r#"{"prompt":"a key"}"#),
            end("ig_1", "completed [image not imported]", false),
            model("gpt-5-codex"),
            Kind::ContextCompacted {
                summary: "The user fixed the login test.".to_owned()
            },
            user("Now write docs"),
            note("The user took back the last 1 turn(s) before this point in Codex."),
            user("Now write the changelog"),
            call("call_6", "exec_command", r#"{"input":"not json"}"#),
            end("call_6", NO_RESULT, true),
        ]
    );
    assert_eq!(session.events[1].timestamp_ms, Some(1_779_483_429_000));

    assert_eq!(
        counts(&session),
        BTreeMap::from([
            ("compactions", 1),
            ("damaged_lines", 1),
            ("injected_context", 4),
            ("omitted_images", 3),
            ("rolled_back_turns", 1),
            ("side_chains", 2),
            ("tool_calls_without_result", 1),
            ("unfinished_last_line", 1),
            ("unknown_entries", 2),
            ("unknown_outcomes", 1),
            ("unreadable_compactions", 1),
            ("unreadable_reasoning", 1),
        ])
    );
}

#[test]
fn rollouts_of_the_first_versions_are_read() {
    let (_directory, settings, path) =
        sessions(include_str!("../fixtures/rollout-first-version.jsonl"));
    let found = discover(&settings);
    assert_eq!(found[0].external_session_id, "old-session");
    assert_eq!(found[0].title.as_deref(), Some("Old question"));
    let session = load(&settings, &path).unwrap();
    assert_eq!(session.events.len(), 4);
    assert_eq!(session.warnings.len(), 1);
    assert_eq!(session.warnings[0].code, "unknown_outcomes");
}

#[test]
fn only_the_header_of_a_result_tells_the_outcome() {
    for (text, outcome) in [
        (
            "Chunk ID: b8\nWall time: 0.1 seconds\nProcess exited with code 3\nOutput:\nhi\n",
            Outcome::Failed,
        ),
        ("Process exited with code 0\nOutput:\n", Outcome::Succeeded),
        (
            "Exit code: 1\nWall time: 0 seconds\nOutput:\n",
            Outcome::Failed,
        ),
        (
            "Wall time: 0.3 seconds\nProcess running with session ID 7\nOutput:\n",
            Outcome::Unknown,
        ),
        (
            "Wall time: 0.3 seconds\nOutput:\nProcess exited with code 1",
            Outcome::Unknown,
        ),
        ("I saw: Process exited with code 1", Outcome::Unknown),
        ("Process exited with code x", Outcome::Unknown),
        ("unsupported call: shell", Outcome::Unknown),
        ("", Outcome::Unknown),
    ] {
        assert_eq!(header_outcome(text), outcome, "{text}");
    }
}

#[test]
fn only_the_wrapper_beside_an_image_is_left_out() {
    let texts = |content: &str| {
        let line = format!(
            "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{content}]}}}}"
        );
        let (_directory, settings, path) = sessions(&line);
        load(&settings, &path)
            .unwrap()
            .events
            .into_iter()
            .filter_map(|event| match event.kind {
                Kind::UserMessage { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let image = r#"{"type":"input_image","image_url":"data:"}"#;
    let text = |text: &str| serde_json::json!({"type": "input_text", "text": text}).to_string();
    let join = |parts: &[&str]| parts.join(",");
    let end = text("</image>");
    for open in ["<image>", "<image name=[Image #1] path=\"/tmp/a.png\">"] {
        let parts = join(&[&text(open), image, &end, &text("look")]);
        assert_eq!(texts(&parts), ["look"]);
        // The same words without an image are the user's.
        assert_eq!(texts(&text(open)), [open]);
    }
    for words in ["<image name=x> does not load", "<images>", "<image>\n<p>"] {
        assert_eq!(texts(&join(&[&text(words), image])), [words]);
    }
}

#[test]
fn sign_in_files_are_refused() {
    let (directory, settings, path) = sessions(ROLLOUT);
    for name in ["auth.json", "history.jsonl"] {
        let private = directory.path().join(name);
        std::fs::copy(&path, &private).unwrap();
        assert_eq!(
            load(&settings, &private).unwrap_err().code,
            "outside_source"
        );
    }
}
