//! A made-up log with `say`, `call`, `result` and `head` entries exercises what is common.

use super::*;
use bcode_session_import::{
    DiscoverImportableSessionsRequest, ImportableSession, ImportableSessionEventKind as Kind,
    ImportableSessionStatus, LoadImportableSessionRequest,
};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

struct TestLog;

impl SessionLog for TestLog {
    const SOURCE_ID: &'static str = "test";
    const DISPLAY_NAME: &'static str = "Test";
    const DESCRIPTION: &'static str = "Test logs";
    const DEPTH: usize = 1;

    fn is_session(stem: &str) -> bool {
        stem != "hidden"
    }

    fn preview(entry: &Value, preview: &mut Preview) {
        preview.created(text_at(entry, "/at"));
        if let Some(directory) = text_at(entry, "/cwd") {
            preview.working_directory = Some(directory.to_owned());
        }
        if let Some(title) = text_at(entry, "/title") {
            preview.title = Some(title.to_owned());
        }
        if let Some(text) = text_at(entry, "/say") {
            preview.has_conversation = true;
            preview.prompt(text);
        }
    }

    fn reader() -> impl LogReader {
        TestReader
    }
}

struct TestReader;

impl LogReader for TestReader {
    fn read(&mut self, entry: &Value, transcript: &mut Transcript) {
        let origin = Origin::default();
        if let Some(text) = text_at(entry, "/say") {
            transcript.user(&origin, text);
        }
        if let Some(id) = text_at(entry, "/call") {
            transcript.tool_call(&origin, id, "tool", "{}".to_owned());
        }
        if let Some(id) = text_at(entry, "/result") {
            transcript.tool_result(&origin, id, "done".to_owned(), false);
        }
    }
}

const HEAD: &str =
    "{\"at\":\"2026-05-22T20:57:13.970Z\",\"cwd\":\"/tmp/a\"}\n{\"say\":\"hello\"}\n";

/// What an importer that was just loaded finds.
fn discover_all(
    settings: &Settings,
    request: &DiscoverImportableSessionsRequest,
) -> Result<
    bcode_session_import::DiscoverImportableSessionsResponse,
    bcode_session_import::ImportFailure,
> {
    Discovery::default().discover::<TestLog>(settings, request, || false)
}

struct Logs {
    directory: tempfile::TempDir,
}

impl Logs {
    fn new() -> Self {
        let logs = Self {
            directory: tempfile::tempdir().unwrap(),
        };
        fs::create_dir_all(logs.root().join("project")).unwrap();
        logs
    }

    fn root(&self) -> PathBuf {
        self.directory.path().join("logs")
    }

    fn settings(&self) -> Settings {
        Settings {
            enabled: true,
            roots: vec![self.root()],
        }
    }

    fn write(&self, name: &str, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.root().join("project").join(name);
        fs::write(&path, content).unwrap();
        path
    }

    fn found(&self) -> Vec<bcode_session_import::ImportableSessionSummary> {
        discover_all(
            &self.settings(),
            &DiscoverImportableSessionsRequest::default(),
        )
        .unwrap()
        .sessions
    }

    fn load(&self, path: &Path) -> Result<ImportableSession, String> {
        load::<TestLog>(
            &self.settings(),
            &LoadImportableSessionRequest {
                source_id: "test".to_owned(),
                external_session_id: String::new(),
                locator: path.to_string_lossy().into_owned(),
            },
        )
        .map_err(|failure| failure.code)
    }
}

fn count(session: &ImportableSession, code: &str) -> Option<u64> {
    session
        .warnings
        .iter()
        .find(|warning| warning.code == code)
        .and_then(|warning| warning.count)
}

#[test]
fn damaged_and_half_written_lines_leave_the_rest() {
    let logs = Logs::new();
    // The last line stops inside a character.
    let mut content =
        format!("{HEAD}{{broken\n\n{{\"say\":\"again\"}}\n{{\"say\":\"h").into_bytes();
    content.push(0xc3);
    let session = logs.load(&logs.write("a.jsonl", content)).unwrap();
    assert_eq!(session.events.len(), 2);
    assert_eq!(count(&session, "damaged_lines"), Some(1));
    assert_eq!(count(&session, "unfinished_last_line"), Some(1));

    // A whole entry without its line break is complete.
    let session = logs
        .load(&logs.write("b.jsonl", format!("{HEAD}{{\"say\":\"last\"}}")))
        .unwrap();
    assert_eq!(session.events.len(), 2);
    assert_eq!(session.warnings, []);
}

#[test]
fn every_tool_call_is_kept_and_closed_once() {
    let logs = Logs::new();
    let path = logs.write(
        "a.jsonl",
        format!(
            "{HEAD}{}",
            "{\"call\":\"1\"}\n{\"call\":\"2\"}\n{\"result\":\"2\"}\n{\"result\":\"2\"}\n\
             {\"call\":\"2\"}\n{\"say\":\"go on\"}\n{\"result\":\"lost\"}\n"
        ),
    );
    let session = logs.load(&path).unwrap();
    let steps = session
        .events
        .iter()
        .map(|event| match &event.kind {
            Kind::UserMessage { text } => text.clone(),
            Kind::ToolCallRequested { tool_call_id, .. } => format!("call {tool_call_id}"),
            Kind::ToolCallFinished {
                tool_call_id,
                is_error,
                ..
            } => format!("end {tool_call_id} {is_error}"),
            other => panic!("unexpected {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        steps,
        [
            "hello",
            "call 1",
            "end 1 true",
            "call 2",
            "end 2 false",
            "call 2",
            "end 2 true",
            "go on",
            "call lost",
            "end lost false"
        ]
    );
    assert_eq!(count(&session, "tool_calls_without_result"), Some(2));
    assert_eq!(count(&session, "tool_results_without_call"), Some(1));
    assert_eq!(count(&session, "repeated_tool_results"), Some(1));
}

#[test]
fn discovery_reads_both_ends_of_a_large_log_and_not_the_middle() {
    let logs = Logs::new();
    let mut content = HEAD.to_owned();
    let filler = "x".repeat(1000);
    for line in 0..2_000 {
        if line == 1_000 {
            content.push_str("{\"title\":\"middle\",\"cwd\":\"/tmp/middle\"}\n");
        }
        writeln!(content, "{{\"filler\":\"{filler}\"}}").unwrap();
    }
    logs.write("middle.jsonl", &content);
    content.push_str("{\"title\":\"end\"}\n");
    let large = logs.write("end.jsonl", &content);

    let mut found = logs
        .found()
        .into_iter()
        .map(|summary| {
            assert_eq!(summary.working_directory.as_deref(), Some("/tmp/a"));
            assert_eq!(summary.created_at_ms, Some(1_779_483_433_970));
            (summary.external_session_id, summary.title.unwrap())
        })
        .collect::<Vec<_>>();
    found.sort();
    assert_eq!(
        found,
        [
            ("end".to_owned(), "end".to_owned()),
            ("middle".to_owned(), "hello".to_owned())
        ]
    );
    assert_eq!(logs.load(&large).unwrap().events.len(), 1);
}

#[test]
fn a_line_beyond_the_limit_is_skipped() {
    let logs = Logs::new();
    let long = "x".repeat(usize::try_from(MAX_LINE_BYTES).unwrap() + 10);
    let path = logs.write(
        "a.jsonl",
        format!("{HEAD}{{\"say\":\"{long}\"}}\n{{\"say\":\"after\"}}\n"),
    );
    let session = logs.load(&path).unwrap();
    assert_eq!(session.events.len(), 2);
    assert_eq!(count(&session, "damaged_lines"), Some(1));
}

#[test]
fn compressed_logs_are_read_as_far_as_they_go() {
    let logs = Logs::new();
    let content = format!("{HEAD}{{\"say\":\"again\"}}\n");
    let packed = zstd::encode_all(content.as_bytes(), 0).unwrap();
    let whole = logs.write("a.jsonl.zst", &packed);
    assert_eq!(logs.found()[0].external_session_id, "a");
    assert_eq!(logs.load(&whole).unwrap().events.len(), 2);

    let mut two = packed.clone();
    two.extend_from_slice(&packed[..packed.len() / 2]);
    let session = logs.load(&logs.write("b.jsonl.zst", two)).unwrap();
    assert!(session.events.len() >= 2);
    assert_eq!(count(&session, "truncated_log"), Some(1));
}

#[test]
fn only_session_files_below_the_root_are_read() {
    let logs = Logs::new();
    let session = logs.write("a.jsonl", HEAD);
    let hidden = logs.write("hidden.jsonl", HEAD);
    let secret = logs.write("credentials.json", HEAD);
    let shallow = logs.root().join("history.jsonl");
    fs::write(&shallow, HEAD).unwrap();
    let outside = logs.directory.path().join("outside.jsonl");
    fs::write(&outside, HEAD).unwrap();
    let nested = logs.root().join("project/deeper");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("b.jsonl"), HEAD).unwrap();

    let found = logs.found();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].locator, session.to_string_lossy());
    assert!(logs.load(&session).is_ok());
    for refused in [
        hidden,
        secret,
        shallow,
        outside.clone(),
        nested.join("b.jsonl"),
        logs.root().join("project/../../outside.jsonl"),
        logs.root().join("project/missing.jsonl"),
    ] {
        assert_eq!(logs.load(&refused).unwrap_err(), "outside_source");
    }
    #[cfg(unix)]
    {
        let link = logs.root().join("project/link.jsonl");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert_eq!(logs.load(&link).unwrap_err(), "outside_source");
        assert_eq!(logs.found().len(), 1);
    }
}

#[test]
fn a_disabled_or_missing_source_has_no_sessions() {
    let logs = Logs::new();
    let path = logs.write("a.jsonl", HEAD);
    let mut settings = logs.settings();
    settings.enabled = false;
    let request = DiscoverImportableSessionsRequest {
        include_diagnostics: true,
        ..Default::default()
    };
    assert_eq!(discover_all(&settings, &request).unwrap().sessions, []);
    let refused = load::<TestLog>(
        &settings,
        &LoadImportableSessionRequest {
            source_id: "test".to_owned(),
            external_session_id: "a".to_owned(),
            locator: path.to_string_lossy().into_owned(),
        },
    );
    assert_eq!(refused.unwrap_err().code, "source_disabled");

    settings.enabled = true;
    settings.roots = vec![logs.directory.path().join("missing")];
    assert_eq!(
        discover_all(&settings, &DiscoverImportableSessionsRequest::default())
            .unwrap()
            .sessions,
        []
    );
    let rows = discover_all(&settings, &request).unwrap().sessions;
    assert_eq!(rows[0].status, ImportableSessionStatus::Diagnostic);
    assert_eq!(rows[0].warnings[0].code, "missing_path");
}

#[test]
fn an_unreadable_root_is_reported_and_the_others_are_read() {
    let logs = Logs::new();
    logs.write("a.jsonl", HEAD);
    // A file in place of the directory cannot be scanned, whoever runs the test.
    let broken = logs.directory.path().join("broken");
    fs::write(&broken, "").unwrap();
    let mut settings = logs.settings();
    settings.roots.insert(0, broken.clone());
    let request = DiscoverImportableSessionsRequest::default();
    let found = discover_all(&settings, &request).unwrap().sessions;
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].external_session_id, "a");
    assert_eq!(found[1].status, ImportableSessionStatus::Unavailable);
    assert_eq!(found[1].warnings[0].code, "scan_failed");

    settings.roots = vec![broken];
    let failure = discover_all(&settings, &request).unwrap_err();
    assert_eq!(failure.code, "discover_failed");
}

#[test]
fn discovery_filters_by_directory_and_leaves_out_logs_without_conversation() {
    let logs = Logs::new();
    logs.write("a.jsonl", HEAD);
    logs.write("b.jsonl", HEAD.replace("/tmp/a", "/tmp/b"));
    logs.write("empty.jsonl", "");
    logs.write("quiet.jsonl", "{\"cwd\":\"/tmp/a\"}\n");
    let request = DiscoverImportableSessionsRequest {
        working_directory: Some("/tmp/b".to_owned()),
        ..Default::default()
    };
    let found = discover_all(&logs.settings(), &request).unwrap().sessions;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].external_session_id, "b");
    assert_eq!(logs.found().len(), 2);
}

/// The titles that `discovery` finds in `/tmp/a`, newest first.
fn titles(discovery: &Discovery, logs: &Logs) -> Vec<String> {
    let request = DiscoverImportableSessionsRequest {
        working_directory: Some("/tmp/a".to_owned()),
        ..DiscoverImportableSessionsRequest::default()
    };
    let found = discovery
        .discover::<TestLog>(&logs.settings(), &request, || false)
        .unwrap();
    (found.sessions.into_iter())
        .filter_map(|session| session.title)
        .collect()
}

/// Give a log another title without changing its size, and set its time.
fn rewrite(logs: &Logs, name: &str, title: &str, seconds: u64) {
    let path = logs.write(name, format!("{HEAD}{{\"title\":\"{title}\"}}\n"));
    let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
    (fs::File::options().write(true).open(path).unwrap())
        .set_modified(time)
        .unwrap();
}

#[test]
fn a_log_is_read_again_only_after_it_changed() {
    let logs = Logs::new();
    let discovery = Discovery::default();
    rewrite(&logs, "one.jsonl", "aaa", 1_000);
    assert_eq!(titles(&discovery, &logs), ["aaa"]);
    // Nobody could tell this change from none, so what was read before shows that nothing was
    // read again.
    rewrite(&logs, "one.jsonl", "bbb", 1_000);
    assert_eq!(titles(&discovery, &logs), ["aaa"]);
    rewrite(&logs, "one.jsonl", "ccc", 1_001);
    assert_eq!(titles(&discovery, &logs), ["ccc"]);
    rewrite(&logs, "one.jsonl", "longer", 1_001);
    assert_eq!(titles(&discovery, &logs), ["longer"]);
    fs::remove_file(logs.root().join("project/one.jsonl")).unwrap();
    assert_eq!(titles(&discovery, &logs), [] as [String; 0]);
}

#[test]
fn a_list_reads_the_newest_logs_and_the_next_one_goes_on() {
    let logs = Logs::new();
    let count = MAX_NEW_LOGS + 3;
    for index in 0..count {
        let seconds = 1_000 + u64::try_from(index).unwrap();
        rewrite(
            &logs,
            &format!("{index}.jsonl"),
            &index.to_string(),
            seconds,
        );
    }
    let newest_first: Vec<_> = (0..count).rev().map(|index| index.to_string()).collect();
    let discovery = Discovery::default();
    assert_eq!(titles(&discovery, &logs), newest_first[..MAX_NEW_LOGS]);
    assert_eq!(titles(&discovery, &logs), newest_first);
    // Who asks for the sessions of all directories did not open a list.
    assert_eq!(logs.found().len(), count);
}

#[test]
fn a_list_that_nobody_waits_for_ends_and_leaves_what_it_read() {
    let logs = Logs::new();
    rewrite(&logs, "new.jsonl", "new", 2_000);
    rewrite(&logs, "old.jsonl", "old", 1_000);
    let discovery = Discovery::default();
    let asked = std::cell::Cell::new(0);
    let ended = discovery.discover::<TestLog>(
        &logs.settings(),
        &DiscoverImportableSessionsRequest::default(),
        || asked.replace(asked.get() + 1) == 1,
    );
    assert_eq!(ended.unwrap_err().code, "cancelled");
    rewrite(&logs, "new.jsonl", "NEW", 2_000);
    rewrite(&logs, "old.jsonl", "OLD", 1_000);
    // Only the newest was read before.
    assert_eq!(titles(&discovery, &logs), ["new", "OLD"]);
}
