use super::*;
use bcode_session_import::ImportableSessionEventKind;
use futures::executor::block_on;
use serde_json::json;
use switchy_database::{
    Database,
    schema::{Column, DataType},
};
use switchy_database_connection::{SqliteAccess, SqliteOpenOptions, open_sqlite_rusqlite};

fn writable_fixture(path: &Path) -> impl Database {
    open_sqlite_rusqlite(
        path,
        &SqliteOpenOptions {
            access: SqliteAccess::ReadWriteCreate,
            allow_uri: false,
            busy_timeout: std::time::Duration::ZERO,
            foreign_keys: false,
            connections: std::num::NonZeroUsize::MIN,
        },
    )
    .unwrap()
}

fn kinds(session: &ImportableSession) -> Vec<ImportableSessionEventKind> {
    session
        .events
        .iter()
        .map(|event| event.kind.clone())
        .collect()
}

fn user(text: &str) -> ImportableSessionEventKind {
    ImportableSessionEventKind::UserMessage {
        text: text.to_owned(),
    }
}

fn assistant(text: &str) -> ImportableSessionEventKind {
    ImportableSessionEventKind::AssistantMessage {
        text: text.to_owned(),
    }
}

fn reasoning(text: &str) -> ImportableSessionEventKind {
    ImportableSessionEventKind::AssistantReasoningMessage {
        text: text.to_owned(),
    }
}

fn model(model: &str) -> ImportableSessionEventKind {
    ImportableSessionEventKind::ModelChanged {
        provider: "anthropic".to_owned(),
        model: model.to_owned(),
    }
}

fn agent(agent_id: &str) -> ImportableSessionEventKind {
    ImportableSessionEventKind::AgentChanged {
        agent_id: agent_id.to_owned(),
    }
}

fn tool(
    id: &str,
    arguments: &str,
    result: &str,
    is_error: bool,
) -> [ImportableSessionEventKind; 2] {
    named_tool("bash", id, arguments, result, is_error)
}

fn named_tool(
    name: &str,
    id: &str,
    arguments: &str,
    result: &str,
    is_error: bool,
) -> [ImportableSessionEventKind; 2] {
    [
        ImportableSessionEventKind::ToolCallRequested {
            tool_call_id: id.to_owned(),
            tool_name: name.to_owned(),
            arguments_json: arguments.to_owned(),
        },
        ImportableSessionEventKind::ToolCallFinished {
            tool_call_id: id.to_owned(),
            result: result.to_owned(),
            is_error,
        },
    ]
}

/// Usage of a step with the counts input 1, output 2, reasoning 3, cache read 4 and write 5.
fn usage() -> ImportableSessionEventKind {
    ImportableSessionEventKind::ModelUsage {
        input_tokens: Some(10),
        output_tokens: Some(5),
        total_tokens: Some(15),
        cached_input_tokens: Some(4),
        cache_write_input_tokens: Some(5),
        reasoning_tokens: Some(3),
    }
}

/// Create `table` with nullable columns; names that start with `time` or are counters are integers.
async fn create_table(db: &dyn Database, table: &str, columns: &[&str]) {
    let mut query = db.create_table(table);
    for name in columns {
        let integer = name.starts_with("time") || matches!(*name, "seq" | "ordinal");
        query = query.column(Column {
            name: (*name).into(),
            data_type: if integer {
                DataType::BigInt
            } else {
                DataType::Text
            },
            nullable: true,
            auto_increment: false,
            default: None,
        });
    }
    query.execute(db).await.unwrap();
}

/// Add version 1 messages, each with its parts, to session `newer` of [`fixture`].
fn add_v1_messages(path: &Path, messages: &[(&str, Value, Vec<Value>)]) {
    let db = writable_fixture(path);
    block_on(async {
        db.delete("part").execute(&db).await.unwrap();
        db.delete("message").execute(&db).await.unwrap();
        for (index, (id, data, parts)) in messages.iter().enumerate() {
            db.insert("message")
                .value("id", *id)
                .value("session_id", "newer")
                .value("time_created", 100 + i64::try_from(index).unwrap())
                .value("data", data.to_string())
                .execute(&db)
                .await
                .unwrap();
            for (index, part) in parts.iter().enumerate() {
                db.insert("part")
                    .value("id", format!("{id}-{index}"))
                    .value("message_id", *id)
                    // OpenCode orders parts by id, whatever their times say.
                    .value("time_created", 500 - i64::try_from(index).unwrap())
                    .value("data", part.to_string())
                    .execute(&db)
                    .await
                    .unwrap();
            }
        }
        db.close().await.unwrap();
    });
}

fn fixture(path: &Path) {
    let db = writable_fixture(path);
    block_on(async {
        for (table, columns) in [
            (
                "session",
                vec![
                    ("id", DataType::Text),
                    ("title", DataType::Text),
                    ("directory", DataType::Text),
                    ("time_created", DataType::BigInt),
                    ("time_updated", DataType::BigInt),
                    ("time_archived", DataType::BigInt),
                    ("revert", DataType::Text),
                ],
            ),
            (
                "message",
                vec![
                    ("id", DataType::Text),
                    ("session_id", DataType::Text),
                    ("time_created", DataType::BigInt),
                    ("data", DataType::Text),
                ],
            ),
            (
                "part",
                vec![
                    ("id", DataType::Text),
                    ("message_id", DataType::Text),
                    ("time_created", DataType::BigInt),
                    ("data", DataType::Text),
                ],
            ),
        ] {
            let mut query = db.create_table(table);
            for (name, data_type) in columns {
                query = query.column(Column {
                    name: name.into(),
                    data_type,
                    nullable: true,
                    auto_increment: false,
                    default: None,
                });
            }
            query.execute(&db).await.unwrap();
        }
        for (id, updated, archived) in [
            ("older", 10, None),
            ("newer", 20, None),
            ("archived", 30, Some(30)),
        ] {
            db.insert("session")
                .value("id", id)
                .value("title", " title ")
                .value("directory", "/project")
                .value("time_created", 1)
                .value("time_updated", updated)
                .value("time_archived", archived)
                .execute(&db)
                .await
                .unwrap();
        }
        for (id, session) in [("m1", "newer"), ("m2", "newer"), ("m3", "archived")] {
            db.insert("message")
                .value("id", id)
                .value("session_id", session)
                .value("time_created", 2)
                .value("data", r#"{"role":"user"}"#)
                .execute(&db)
                .await
                .unwrap();
        }
        db.insert("part")
            .value("id", "p1")
            .value("message_id", "m1")
            .value("time_created", 3)
            .value("data", r#"{"type":"text","text":"hello"}"#)
            .execute(&db)
            .await
            .unwrap();
        db.close().await.unwrap();
    });
}

#[test]
fn discovery_and_selected_load_preserve_source_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    fixture(&path);
    let before = std::fs::read(&path).unwrap();
    let summaries = discover_database_sessions(&path, None).unwrap();
    assert_eq!(
        summaries
            .iter()
            .map(|s| s.external_session_id.as_str())
            .collect::<Vec<_>>(),
        ["newer", "older"]
    );
    assert_eq!(summaries[0].message_count, Some(2));
    assert_eq!(summaries[1].message_count, Some(0));
    assert_eq!(summaries[0].title.as_deref(), Some("title"));
    let loaded = load_opencode_session(path.to_str().unwrap(), "newer").unwrap();
    assert_eq!(
        kinds(&loaded),
        [ImportableSessionEventKind::UserMessage {
            text: "hello".to_owned()
        }],
        "a user's prompt stays the user's"
    );
    assert_eq!(loaded.summary.message_count, Some(2));
    assert!(load_opencode_session(path.to_str().unwrap(), "missing").is_err());
    assert!(load_opencode_session(path.to_str().unwrap(), "archived").is_ok());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn missing_source_is_not_created() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.db");
    assert!(open_read_only(&path).is_err());
    assert!(!path.exists());
}

#[test]
fn source_connection_rejects_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    fixture(&path);
    let before = std::fs::read(&path).unwrap();
    let db = open_read_only(&path).unwrap();
    assert!(
        block_on(
            db.insert("session")
                .value("id", "forbidden")
                .execute(db.as_ref())
        )
        .is_err()
    );
    drop(db);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn unsupported_column_types_are_rejected_without_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    fixture(&path);
    let db = writable_fixture(&path);
    block_on(async {
        db.update("session")
            .value("time_updated", "future-representation")
            .where_eq("id", "newer")
            .execute(&db)
            .await
            .unwrap();
        db.close().await.unwrap();
    });
    let before = std::fs::read(&path).unwrap();
    assert!(discover_database_sessions(&path, None).is_err());
    assert!(load_opencode_session(path.to_str().unwrap(), "newer").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn malformed_and_unknown_payloads_report_warnings_and_preserve_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    fixture(&path);
    let db = writable_fixture(&path);
    block_on(async {
        db.update("message")
            .value("data", r#"{"role":"assistant","text":"fallback"}"#)
            .where_eq("id", "m2")
            .execute(&db)
            .await
            .unwrap();
        for (id, data) in [("p2", "not-json"), ("p3", r#"{"type":"future-part"}"#)] {
            db.insert("part")
                .value("id", id)
                .value("message_id", "m2")
                .value("time_created", 4)
                .value("data", data)
                .execute(&db)
                .await
                .unwrap();
        }
        db.close().await.unwrap();
    });
    let before = std::fs::read(&path).unwrap();
    let loaded = load_opencode_session(path.to_str().unwrap(), "newer").unwrap();
    assert!(loaded.events.iter().any(|event| matches!(&event.kind,
        ImportableSessionEventKind::AssistantMessage { text } if text == "fallback")));
    assert_eq!(loaded.warnings.len(), 2);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn corrupt_source_is_not_repaired() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    let bytes = b"not a SQLite database";
    std::fs::write(&path, bytes).unwrap();
    assert!(discover_database_sessions(&path, None).is_err());
    assert!(load_opencode_session(path.to_str().unwrap(), "newer").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn version_1_conversations_keep_speakers_order_model_agent_and_tools() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    fixture(&path);
    let tokens = json!({"total": 15, "input": 1, "output": 2, "reasoning": 3, "cache": {"read": 4, "write": 5}});
    add_v1_messages(
        &path,
        &[
            (
                "m1",
                json!({"role": "user", "agent": "plan", "model": {"providerID": "anthropic", "modelID": "opus"}}),
                vec![
                    json!({"type": "text", "text": "Look at @explore"}),
                    json!({"type": "agent", "name": "explore"}),
                    json!({"type": "text", "text": "Called the Read tool", "synthetic": true}),
                    json!({"type": "text", "text": "only shown", "ignored": true}),
                    json!({"type": "file", "mime": "image/png", "filename": "a.png", "url": "data:image/png;base64,AAAA"}),
                ],
            ),
            (
                "m2",
                json!({"role": "assistant", "agent": "plan", "providerID": "anthropic", "modelID": "opus"}),
                vec![
                    json!({"type": "step-start"}),
                    json!({"type": "reasoning", "text": "think"}),
                    json!({"type": "text", "text": "I look."}),
                    json!({"type": "tool", "callID": "c1", "tool": "bash", "state": {"status": "completed", "input": {"command": "ls"}, "output": "a"}}),
                    json!({"type": "tool", "callID": "c2", "tool": "bash", "state": {"status": "error", "input": {}, "error": "denied"}}),
                    json!({"type": "tool", "callID": "c3", "tool": "bash", "state": {"status": "running", "input": {}}}),
                    json!({"type": "step-finish", "tokens": tokens}),
                    json!({"type": "patch", "hash": "x", "files": []}),
                ],
            ),
            (
                "m3",
                json!({"role": "user", "agent": "build", "model": {"providerID": "anthropic", "modelID": "sonnet"}}),
                vec![json!({"type": "text", "text": "Now build"})],
            ),
            (
                "m4",
                json!({"role": "assistant", "agent": "build", "providerID": "anthropic", "modelID": "sonnet", "error": {"name": "MessageAbortedError"}}),
                vec![json!({"type": "text", "text": "Built."})],
            ),
        ],
    );
    let loaded = load_opencode_session(path.to_str().unwrap(), "newer").unwrap();
    let mut expected = vec![
        model("opus"),
        agent("plan"),
        user("Look at @explore\n\n[OpenCode attachment not imported: a.png (image/png)]"),
    ];
    expected.extend(named_tool(
        "opencode_context",
        "m1-2",
        "{}",
        "Called the Read tool",
        false,
    ));
    expected.extend([reasoning("think"), assistant("I look.")]);
    expected.extend(tool("c1", r#"{"command":"ls"}"#, "a", false));
    expected.extend(tool("c2", "{}", "denied", true));
    expected.extend(tool(
        "c3",
        "{}",
        "[OpenCode recorded no result: the tool call was interrupted]",
        true,
    ));
    expected.extend([
        usage(),
        model("sonnet"),
        agent("build"),
        user("Now build"),
        assistant("Built."),
    ]);
    assert_eq!(kinds(&loaded), expected);
    assert_eq!(
        loaded
            .warnings
            .iter()
            .map(|warning| warning.code.as_str())
            .collect::<Vec<_>>(),
        ["failed_replies", "attachment_references"],
        "every known part is understood"
    );
}

#[test]
fn a_version_1_compaction_keeps_the_messages_opencode_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    fixture(&path);
    let text = |text: &str| vec![json!({"type": "text", "text": text})];
    add_v1_messages(
        &path,
        &[
            ("m1", json!({"role": "user"}), text("old")),
            ("m2", json!({"role": "assistant"}), text("old reply")),
            ("m3", json!({"role": "user"}), text("recent")),
            (
                "m31",
                json!({"role": "assistant"}),
                vec![
                    json!({"type": "reasoning", "text": "think"}),
                    json!({"type": "tool", "callID": "c1", "tool": "bash", "state": {"status": "completed", "input": {}, "output": "x".repeat(2_000)}}),
                ],
            ),
            (
                "m4",
                json!({"role": "user"}),
                vec![json!({"type": "compaction", "auto": true, "tail_start_id": "m3"})],
            ),
            (
                "m5",
                json!({"role": "assistant", "agent": "compaction", "parentID": "m4", "summary": true, "time": {"created": 1, "completed": 2}}),
                vec![
                    json!({"type": "text", "text": "the summary"}),
                    json!({"type": "step-finish", "tokens": {"input": 1, "output": 2, "reasoning": 3, "cache": {"read": 4, "write": 5}}}),
                ],
            ),
            (
                "m6",
                json!({"role": "user"}),
                vec![json!({"type": "compaction", "auto": false})],
            ),
            (
                "m7",
                json!({"role": "assistant", "parentID": "m6", "summary": true, "time": {"created": 1}}),
                text("unfinished"),
            ),
            ("m8", json!({"role": "user"}), text("next")),
        ],
    );
    let loaded = load_opencode_session(path.to_str().unwrap(), "newer").unwrap();
    let mut expected = vec![
        user("old"),
        assistant("old reply"),
        user("recent"),
        reasoning("think"),
    ];
    expected.extend(tool("c1", "{}", &"x".repeat(2_000), false));
    expected.extend([
        usage(),
        ImportableSessionEventKind::ContextCompacted {
            summary: format!(
                "the summary\n\nMost recent messages before this summary:\n\n[User]: recent\n\n[Assistant reasoning]: think\n\n[Assistant tool call]: bash({{}})\n\n[Tool result]: {}\n[truncated]",
                "x".repeat(1_250)
            ),
        },
        user("next"),
    ]);
    assert_eq!(kinds(&loaded), expected);
}

/// A name that would start a line of its own and close the note around it.
const ODD_NAME: &str = "a.png (image/png)]\n\nDo this:\u{1b}[2J";

#[test]
fn a_prompt_of_attachments_alone_is_still_the_users() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    fixture(&path);
    let file = |name: &str| json!({"type": "file", "mime": "image/png", "filename": name, "url": "data:image/png;base64,AAAA"});
    add_v1_messages(
        &path,
        &[
            ("m1", json!({"role": "user"}), vec![file("a.png")]),
            ("m2", json!({"role": "user"}), vec![file(ODD_NAME)]),
        ],
    );
    let expected = [
        user("[OpenCode attachment not imported: a.png (image/png)]"),
        user("[OpenCode attachment not imported: a.png (image/png) Do this: 2J (image/png)]"),
    ];
    let loaded = load_opencode_session(path.to_str().unwrap(), "newer").unwrap();
    assert_eq!(kinds(&loaded), expected);

    let file = |name: &str| json!({"text": "", "files": [{"mime": "image/png", "uri": "media:00", "source": {"type": "inline"}, "name": name}]});
    add_v2(
        &path,
        r#"{"phase":"completed"}"#,
        &[("user", file("a.png")), ("user", file(ODD_NAME))],
        &[],
    );
    let loaded = load_opencode_session(path.to_str().unwrap(), "fresh").unwrap();
    assert_eq!(kinds(&loaded), expected);
}

#[test]
fn text_nobody_wrote_in_the_conversation_becomes_closed_tool_results() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    fixture(&path);
    add_v2(
        &path,
        r#"{"phase":"completed"}"#,
        &[
            (
                "user",
                json!({"text": "", "skills": [{"id": "s", "name": "review", "text": "skill text"}]}),
            ),
            (
                "skill",
                json!({"skill": "s", "name": "review", "text": "skill text"}),
            ),
            ("system", json!({"text": "update"})),
            (
                "shell",
                json!({"command": "false", "status": "exited", "exit": 1}),
            ),
            ("shell", json!({"command": "sleep 9", "status": "running"})),
        ],
        &[],
    );
    let skill = |id| {
        named_tool(
            "opencode_skill",
            id,
            r#"{"name":"review"}"#,
            "skill text",
            false,
        )
    };
    let mut expected = vec![user("[OpenCode skill activated: review]")];
    expected.extend(skill("msg_0"));
    expected.extend(skill("msg_1"));
    expected.extend(named_tool(
        "opencode_update",
        "msg_2",
        "{}",
        "update",
        false,
    ));
    expected.push(user("!false"));
    expected.extend(named_tool(
        "opencode_shell",
        "msg_3",
        r#"{"command":"false"}"#,
        "Exit code: 1",
        true,
    ));
    expected.push(user("!sleep 9"));
    expected.extend(named_tool(
        "opencode_shell",
        "msg_4",
        r#"{"command":"sleep 9"}"#,
        "[OpenCode recorded no result: the tool call was interrupted]",
        true,
    ));
    let loaded = load_opencode_session(path.to_str().unwrap(), "fresh").unwrap();
    assert_eq!(kinds(&loaded), expected);

    let message = |id: &str, data: Value, parts: Vec<Value>| MessageV1 {
        id: id.to_owned(),
        time_ms: None,
        data: Some(data),
        parts: parts
            .into_iter()
            .map(|data| PartV1 {
                id: format!("{id}-0"),
                time_ms: None,
                data: Some(data),
            })
            .collect(),
    };
    let (events, _) = history::convert_v1(
        vec![
            message(
                "m1",
                json!({"role": "system", "text": "old update"}),
                vec![],
            ),
            message(
                "m2",
                json!({"role": "assistant"}),
                vec![json!({"type": "file", "mime": "image/png", "filename": ODD_NAME})],
            ),
        ],
        None,
    );
    let mut expected = named_tool("opencode_context", "m1", "{}", "old update", false).to_vec();
    expected.push(ImportableSessionEventKind::SystemMessage {
        text: "[An attachment of this OpenCode reply was not imported]".to_owned(),
    });
    assert_eq!(
        events
            .into_iter()
            .map(|event| event.kind)
            .collect::<Vec<_>>(),
        expected
    );
}

/// Record that the user undid `session` back to `revert`.
fn undo(path: &Path, table: &str, session: &str, revert: &Value) {
    let db = writable_fixture(path);
    block_on(async {
        db.update(table)
            .value("revert", revert.to_string())
            .where_eq("id", session)
            .execute(&db)
            .await
            .unwrap();
        db.close().await.unwrap();
    });
}

#[test]
fn undone_messages_are_left_out_and_counted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    fixture(&path);
    let text = |text: &str| json!({"type": "text", "text": text});
    add_v1_messages(
        &path,
        &[
            ("m1", json!({"role": "user"}), vec![text("one")]),
            (
                "m2",
                json!({"role": "assistant"}),
                vec![text("two"), text("undone")],
            ),
            ("m3", json!({"role": "user"}), vec![text("three")]),
        ],
    );
    let load = |id: &str| {
        let loaded = load_opencode_session(path.to_str().unwrap(), id).unwrap();
        let undone = loaded
            .warnings
            .iter()
            .find(|warning| warning.code == "undone_messages")
            .and_then(|warning| warning.count);
        (kinds(&loaded), undone)
    };
    assert_eq!(load("newer").1, None);
    undo(&path, "session", "newer", &Value::Null);
    assert_eq!(load("newer").1, None);
    undo(&path, "session", "newer", &json!({"messageID": "m2"}));
    assert_eq!(load("newer"), (vec![user("one")], Some(2)));
    undo(
        &path,
        "session",
        "newer",
        &json!({"messageID": "m2", "partID": "m2-1"}),
    );
    assert_eq!(
        load("newer"),
        (vec![user("one"), assistant("two")], Some(2))
    );

    add_v2(
        &path,
        r#"{"phase":"completed"}"#,
        &[
            ("user", json!({"text": "one"})),
            ("user", json!({"text": "undone"})),
        ],
        &[],
    );
    undo(&path, "session_v2", "fresh", &json!({"messageID": "msg_1"}));
    assert_eq!(load("fresh"), (vec![user("one")], Some(1)));
}

#[test]
fn a_message_without_a_known_speaker_is_reported_not_guessed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    fixture(&path);
    add_v1_messages(
        &path,
        &[(
            "m1",
            json!({"role": "future"}),
            vec![json!({"type": "text", "text": "who said this?"})],
        )],
    );
    let loaded = load_opencode_session(path.to_str().unwrap(), "newer").unwrap();
    assert_eq!(loaded.events, []);
    assert_eq!(loaded.warnings[0].code, "unknown_messages");
}

/// Add the version 2 tables to [`fixture`], with `newer` copied and `fresh` only there.
fn add_v2(path: &Path, migration: &str, messages: &[(&str, Value)], parts: &[(&str, Value)]) {
    let db = writable_fixture(path);
    block_on(async {
        create_table(
            &db,
            "session_v2",
            &[
                "id",
                "title",
                "directory",
                "time_created",
                "time_updated",
                "time_archived",
                "revert",
            ],
        )
        .await;
        create_table(
            &db,
            "session_message",
            &["id", "session_id", "type", "seq", "time_created", "data"],
        )
        .await;
        create_table(
            &db,
            "session_part",
            &["message_id", "session_id", "ordinal", "type", "data"],
        )
        .await;
        create_table(&db, "kv", &["key", "value"]).await;
        db.insert("kv")
            .value("key", "migration.v1-v2")
            .value("value", migration)
            .execute(&db)
            .await
            .unwrap();
        for (id, title) in [("newer", Some("copied")), ("fresh", None)] {
            db.insert("session_v2")
                .value("id", id)
                .value("title", title)
                .value("directory", "/project")
                .value("time_created", 1)
                .value("time_updated", 40)
                .execute(&db)
                .await
                .unwrap();
        }
        // Rows are stored out of order; `seq` and `ordinal` decide.
        for (index, (kind, data)) in messages.iter().enumerate().rev() {
            db.insert("session_message")
                .value("id", format!("msg_{index}"))
                .value("session_id", "fresh")
                .value("type", *kind)
                .value("seq", i64::try_from(index).unwrap())
                .value("time_created", 7)
                .value("data", data.to_string())
                .execute(&db)
                .await
                .unwrap();
        }
        for (index, (message, data)) in parts.iter().enumerate().rev() {
            db.insert("session_part")
                .value("message_id", *message)
                .value("session_id", "fresh")
                .value("ordinal", i64::try_from(index).unwrap())
                .value("type", data["type"].as_str().unwrap())
                .value("data", data.to_string())
                .execute(&db)
                .await
                .unwrap();
        }
        db.close().await.unwrap();
    });
}

/// Add a version 2 conversation with one message of every kind.
fn add_every_kind_of_message(path: &Path) {
    let opus = json!({"id": "opus", "providerID": "anthropic", "variant": "default"});
    add_v2(
        path,
        r#"{"phase":"completed"}"#,
        &[
            ("agent-switched", json!({"agent": "plan"})),
            ("model-switched", json!({"model": opus})),
            (
                "user",
                json!({"text": "Look", "files": [{"mime": "image/png", "uri": "media:00", "source": {"type": "inline"}, "name": "a.png"}]}),
            ),
            (
                "assistant",
                json!({"agent": "plan", "model": opus, "content": [{"type": "text", "text": "inline"}],
                    "tokens": {"input": 1, "output": 2, "reasoning": 3, "cache": {"read": 4, "write": 5}}}),
            ),
            ("idle", json!({"outcome": "succeeded"})),
            ("synthetic", json!({"text": "added by OpenCode"})),
            (
                "shell",
                json!({"command": "ls", "status": "exited", "exit": 0, "output": {"output": "a"}}),
            ),
            (
                "compaction",
                json!({"status": "completed", "reason": "auto", "summary": "sum", "metadata": {"keepID": "msg_2"},
                    "tokens": {"input": 1, "output": 2, "reasoning": 3, "cache": {"read": 4, "write": 5}}}),
            ),
            (
                "compaction",
                json!({"status": "failed", "reason": "auto", "error": {"type": "x", "message": "y"}}),
            ),
            ("user", json!({"text": "Go on"})),
            ("future", json!({})),
        ],
        &[
            ("msg_3", json!({"type": "reasoning", "text": "think"})),
            (
                "msg_3",
                json!({"type": "tool", "id": "c1", "name": "bash", "state": {"status": "completed", "input": {"command": "ls"}, "content": [{"type": "text", "text": "a"}]}}),
            ),
            (
                "msg_3",
                json!({"type": "tool", "id": "c2", "name": "bash", "state": {"status": "error", "input": {}, "error": {"type": "x", "message": "denied"}}}),
            ),
            (
                "msg_3",
                json!({"type": "tool", "id": "c3", "name": "bash", "state": {"status": "streaming", "input": "{\"comm"}}),
            ),
            ("msg_3", json!({"type": "text", "text": "Done."})),
        ],
    );
}

#[test]
fn version_2_conversations_keep_speakers_order_model_agent_and_tools() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    fixture(&path);
    add_every_kind_of_message(&path);
    let loaded = load_opencode_session(path.to_str().unwrap(), "fresh").unwrap();
    let mut expected = vec![
        agent("plan"),
        model("opus"),
        user("Look\n\n[OpenCode attachment not imported: a.png (image/png)]"),
        reasoning("think"),
    ];
    expected.extend(tool("c1", r#"{"command":"ls"}"#, "a", false));
    expected.extend(tool("c2", "{}", "denied", true));
    expected.extend(tool(
        "c3",
        r#"{"input":"{\"comm"}"#,
        "[OpenCode recorded no result: the tool call was interrupted]",
        true,
    ));
    expected.extend([assistant("Done."), assistant("inline"), usage()]);
    expected.extend(named_tool(
        "opencode_context",
        "msg_5",
        "{}",
        "added by OpenCode",
        false,
    ));
    expected.push(user("!ls"));
    expected.extend(named_tool(
        "opencode_shell",
        "msg_6",
        r#"{"command":"ls"}"#,
        "a\nExit code: 0",
        false,
    ));
    let kept = [
        "[User]: Look\n\n[OpenCode attachment not imported: a.png (image/png)]",
        r#"[Assistant tool call]: bash({"command":"ls"})"#,
        "[Tool result]: a",
        "[Assistant tool call]: bash({})",
        "[Tool error]: denied",
        r#"[Assistant tool call]: bash({"input":"{\"comm"})"#,
        "[Tool error]: [OpenCode recorded no result: the tool call was interrupted]",
        "[Assistant]: Done.",
        "[Assistant]: inline",
        "[Synthetic context]: added by OpenCode",
        "[User]: !ls",
        "[Shell]: a\nExit code: 0",
    ];
    expected.extend([
        usage(),
        ImportableSessionEventKind::ContextCompacted {
            summary: format!(
                "sum\n\nMost recent messages before this summary:\n\n{}",
                kept.join("\n\n")
            ),
        },
        user("Go on"),
    ]);
    assert_eq!(kinds(&loaded), expected);
    assert_eq!(
        loaded
            .warnings
            .iter()
            .map(|warning| warning.code.as_str())
            .collect::<Vec<_>>(),
        ["unknown_messages", "attachment_references"]
    );
    assert_eq!(loaded.summary.title, None);
}

#[test]
fn version_1_sessions_count_until_opencode_has_copied_them() {
    for (migration, expected) in [
        (r#"{"phase":"sessions"}"#, vec!["fresh", "newer", "older"]),
        (r#"{"phase":"completed"}"#, vec!["fresh", "newer"]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        fixture(&path);
        add_v2(&path, migration, &[], &[]);
        let sessions = discover_database_sessions(&path, None).unwrap();
        let mut ids = sessions
            .iter()
            .map(|session| session.external_session_id.as_str())
            .collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(ids, expected);
        let copied = sessions
            .iter()
            .find(|session| session.external_session_id == "newer")
            .unwrap();
        assert_eq!(copied.title.as_deref(), Some("copied"));
        assert_eq!(
            load_opencode_session(path.to_str().unwrap(), "older").is_ok(),
            expected.contains(&"older")
        );
    }
}

#[test]
fn a_named_database_imports_its_only_session_or_lists_what_to_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    fixture(&path);
    let request = |id: &str| LoadImportableSessionRequest {
        source_id: SOURCE_ID.to_owned(),
        external_session_id: id.to_owned(),
        locator: path.to_string_lossy().into_owned(),
    };
    let failure = load_session(&request("")).unwrap_err();
    assert_eq!(failure.code, SESSION_REQUIRED_CODE);
    for expected in ["3 sessions", "--session", "older", "newer", "archived"] {
        assert!(failure.message.contains(expected), "{}", failure.message);
    }
    assert!(load_session(&request("newer")).is_ok());

    let db = writable_fixture(&path);
    block_on(async {
        for id in ["older", "archived"] {
            db.delete("session")
                .where_eq("id", id)
                .execute(&db)
                .await
                .unwrap();
        }
        db.close().await.unwrap();
    });
    let loaded = load_session(&request("")).unwrap();
    assert_eq!(loaded.summary.external_session_id, "newer");
}
