//! An attach reads and carries a bounded part of the input history, however long the session is.
//! Older prompts are read in pages.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use bcode_metrics::MetricsRegistry;
use bcode_session::SessionManager;
use bcode_session::db::SessionDb;
use bcode_session_models::{
    ClientId, SESSION_INPUT_HISTORY_PAGE_BYTES, SESSION_INPUT_HISTORY_PAGE_ENTRIES,
    SessionEventKind, SessionId, SessionInputHistoryEntry, TurnAdmissionMetadata,
};
use std::path::Path;
use switchy::database::{Database, DatabaseValue, query::identifier};

/// Transcript items that an attach asks for.
const WINDOW: usize = 4;
/// Most events that an attach scans to fill its transcript window.
const SCANNED_EVENTS: u64 = 2_048;

fn number(value: u64) -> DatabaseValue {
    DatabaseValue::Int64(i64::try_from(value).unwrap())
}

fn prompt(text: String) -> SessionEventKind {
    SessionEventKind::UserMessage {
        client_id: ClientId::new(),
        text,
        admission: TurnAdmissionMetadata::default(),
    }
}

async fn insert(
    db: &dyn Database,
    table: &'static str,
    key: &'static str,
    rows: Vec<Vec<(&'static str, DatabaseValue)>>,
) {
    let mut statement = db.upsert_multi(table);
    statement
        .values(rows)
        .unique(vec![Box::new(identifier(key))]);
    statement.execute(db).await.unwrap();
}

/// Store a session with `count` prompts, which are answered at the end.
///
/// Appending this many one by one takes minutes, so all but the first are copies of its rows. The
/// answers are appended normally, which checks that the session is still sound.
async fn store(root: &Path, count: u64) -> SessionId {
    let manager = SessionManager::persistent(root).unwrap();
    let session = manager
        .create_session(None, root.to_owned())
        .await
        .unwrap()
        .id;
    let first = manager
        .append_event(session, prompt("prompt 000000".to_owned()))
        .await
        .unwrap();
    manager.shutdown_catalog_updates().await;
    drop(manager);

    let db = SessionDb::open_existing_turso_in_root(session, root)
        .await
        .unwrap();
    let tail = first.sequence + count - 1;
    let sequences: Vec<_> = (first.sequence + 1..=tail).collect();
    let transaction = db.database().begin_transaction().await.unwrap();
    for chunk in sequences.chunks(200) {
        let (mut events, mut context) = (Vec::new(), Vec::new());
        let (mut base, mut user) = (Vec::new(), Vec::new());
        for sequence in chunk {
            let text = format!("prompt {:06}", sequence - first.sequence);
            let mut event = first.clone();
            event.sequence = *sequence;
            event.kind = prompt(text.clone());
            let created = ("created_at_ms", number(event.timestamp_ms));
            let row = [
                ("event_seq", number(*sequence)),
                ("event_type", "user_message".to_owned().into()),
                ("payload", serde_json::to_string(&event).unwrap().into()),
            ];
            context.push(row.to_vec());
            let version = ("schema_version", number(event.schema_version.into()));
            events.push([row.to_vec(), vec![version, created.clone()]].concat());
            let input = [
                ("event_seq", number(*sequence)),
                created,
                ("text", text.into()),
            ];
            user.push(input.to_vec());
            base.push([vec![("input_seq", number(*sequence))], input.to_vec()].concat());
        }
        insert(&*transaction, "events", "event_seq", events).await;
        insert(&*transaction, "model_context_entries", "event_seq", context).await;
        insert(&*transaction, "input_messages", "input_seq", base).await;
        insert(&*transaction, "user_input_messages", "event_seq", user).await;
    }
    for table in [
        "projection_checkpoints",
        "session_state",
        "model_context_projection_state",
    ] {
        transaction
            .update(table)
            .value("last_event_seq", number(tail))
            .execute(&*transaction)
            .await
            .unwrap();
    }
    transaction.commit().await.unwrap();
    drop(db);

    let manager = SessionManager::persistent(root).unwrap();
    for index in 0..WINDOW {
        let text = format!("answer {index}");
        manager
            .append_event(session, SessionEventKind::AssistantMessage { text })
            .await
            .unwrap();
    }
    manager.shutdown_catalog_updates().await;
    session
}

/// Rows and bytes that a manager's databases returned.
fn returned(metrics: &MetricsRegistry) -> (u64, u64) {
    let histograms = metrics.snapshot().histograms;
    let sum = |name: &str| {
        histograms
            .get(&format!("database.physical.select.returned_{name}"))
            .map_or(0, |histogram| histogram.sum)
    };
    (sum("rows"), sum("bytes"))
}

fn texts(entries: &[SessionInputHistoryEntry]) -> Vec<&str> {
    entries.iter().map(|entry| entry.text.as_str()).collect()
}

/// Read all pages before `older_before`, and put them before `entries`.
async fn read_older(
    manager: &SessionManager,
    session: SessionId,
    mut entries: Vec<SessionInputHistoryEntry>,
    mut older_before: Option<u64>,
) -> Vec<SessionInputHistoryEntry> {
    while let Some(before) = older_before {
        let page = manager
            .session_input_history_before(session, before)
            .await
            .unwrap();
        assert!(!page.entries.is_empty(), "every page gets further");
        assert!(page.entries.len() <= SESSION_INPUT_HISTORY_PAGE_ENTRIES);
        older_before = page.older_before;
        entries.splice(..0, page.entries);
    }
    entries
}

#[tokio::test]
async fn an_attach_reads_no_more_of_10_000_prompts_than_the_bound_for_10() {
    // The transcript window, the lengths and texts of the prompts, and single rows.
    let most_rows = SCANNED_EVENTS + 2 * SESSION_INPUT_HISTORY_PAGE_ENTRIES as u64 + 50;
    // An event of this session has less than 400 bytes.
    let most_bytes = SCANNED_EVENTS * 400 + SESSION_INPUT_HISTORY_PAGE_BYTES as u64;
    for count in [10, 10_000] {
        let root = tempfile::tempdir().unwrap();
        let session = store(root.path(), count).await;
        let metrics = MetricsRegistry::in_memory();
        let manager =
            SessionManager::persistent_with_metrics(root.path(), metrics.clone()).unwrap();
        let before = returned(&metrics);
        let attachment = manager
            .attach_session_recent(session, ClientId::new(), WINDOW)
            .await
            .unwrap();
        let after = returned(&metrics);
        let (rows, bytes) = (after.0 - before.0, after.1 - before.1);
        eprintln!("{count} prompts: {rows} rows, {bytes} bytes");
        assert!(rows >= attachment.input_history.len() as u64, "counted");
        assert!(rows <= most_rows, "{count} prompts: {rows} rows");
        assert!(bytes <= most_bytes, "{count} prompts: {bytes} bytes");

        assert_eq!(attachment.history.len(), WINDOW);
        assert_eq!(
            attachment.input_history.len() as u64,
            count.min(SESSION_INPUT_HISTORY_PAGE_ENTRIES as u64)
        );
        assert_eq!(
            texts(&attachment.input_history).last().copied(),
            Some(format!("prompt {:06}", count - 1).as_str())
        );

        let before = returned(&metrics);
        let all = read_older(
            &manager,
            session,
            attachment.input_history,
            attachment.input_history_older_before,
        )
        .await;
        let rows = returned(&metrics).0 - before.0;
        // A page reads its prompts' lengths, their texts and a few single rows.
        assert!(rows <= 3 * count, "{count} prompts: pages read {rows} rows");
        let expected: Vec<_> = (0..count)
            .map(|index| format!("prompt {index:06}"))
            .collect();
        assert_eq!(texts(&all), expected);
        manager.shutdown_catalog_updates().await;
    }
}

#[tokio::test]
async fn long_prompts_are_bounded_in_bytes_and_left_to_pages() {
    let root = tempfile::tempdir().unwrap();
    for manager in [
        SessionManager::persistent(root.path()).unwrap(),
        SessionManager::default(),
    ] {
        let session = manager
            .create_session(None, root.path().to_owned())
            .await
            .unwrap()
            .id;
        // Characters of several bytes, to tell bytes from characters.
        let long = "\u{e9}".repeat(SESSION_INPUT_HISTORY_PAGE_BYTES);
        let half = "\u{e9}".repeat(SESSION_INPUT_HISTORY_PAGE_BYTES / 4);
        let prompts = [&long, "short", &half, &half, "last"];
        for text in prompts {
            manager
                .append_user_message(session, ClientId::new(), text.to_owned())
                .await
                .unwrap();
        }
        let attach = async || {
            manager
                .attach_session_recent(session, ClientId::new(), WINDOW)
                .await
                .unwrap()
        };
        let attachment = attach().await;
        assert_eq!(texts(&attachment.input_history), [half.as_str(), "last"]);
        let all = read_older(
            &manager,
            session,
            attachment.input_history,
            attachment.input_history_older_before,
        )
        .await;
        assert_eq!(texts(&all), prompts);

        // The newest prompt does not fit: the attach names it instead of carrying it.
        manager
            .append_user_message(session, ClientId::new(), long.clone())
            .await
            .unwrap();
        let attachment = attach().await;
        assert_eq!(texts(&attachment.input_history), [] as [&str; 0]);
        let all = read_older(
            &manager,
            session,
            Vec::new(),
            attachment.input_history_older_before,
        )
        .await;
        assert_eq!(texts(&all), [&prompts[..], &[&long]].concat());
        manager.shutdown_catalog_updates().await;
    }
}
