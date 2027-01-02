//! Additive schema for reports, occurrences, learned matching rules and merges.
//!
//! Compatibility: every table and column here is added on open when missing, inside the
//! store's opening transaction. Builds that predate them ignore them; items those builds record
//! have no reporter and no occurrences, which reads as a person's feedback.

use switchy_database::Database;
use switchy_database::query::FilterableQuery as _;
use switchy_database::schema::{Column, DataType, alter_table, create_index, create_table};

use crate::FeedbackStoreError;
use crate::database::column;

/// Reports as received, with how each was settled and its delivery to the intake agent.
pub const REPORTS: &str = "feedback_reports";
/// Reports of an item's problem; a session's repeats raise the count of its row.
pub const OCCURRENCES: &str = "feedback_occurrences";
/// Report shapes tied to an item by the intake agent or a merge; later identical reports attach
/// directly.
pub const ALIASES: &str = "feedback_aliases";
/// Report shapes ruled distinct from an item, by the intake agent or by detaching an
/// occurrence; never shortlisted again.
pub const DISTINCT: &str = "feedback_distinct_pairs";
/// Merges, with what moved so they can be undone.
pub const MERGES: &str = "feedback_merges";
/// Running totals for statistics, and where the settling passes stopped, one row per counter.
pub const COUNTERS: &str = "feedback_counters";
/// Reports queued locally while a remote feedback service was unreachable.
pub const OUTBOX: &str = "feedback_outbox";

/// Columns added to `feedback_items`, all nullable.
const ITEM_COLUMNS: [(&str, DataType); 8] = [
    ("reporter_json", DataType::Text),
    ("fingerprint", DataType::Text),
    ("occurrence_count", DataType::BigInt),
    ("session_count", DataType::BigInt),
    ("first_seen_ms", DataType::BigInt),
    ("last_seen_ms", DataType::BigInt),
    ("merged_into", DataType::BigInt),
    ("suspected_regression", DataType::BigInt),
];

/// Columns added to this module's tables after they were first created, all nullable.
const LATER_COLUMNS: [(&str, &str, DataType); 22] = [
    // Why the last delivery to the intake agent, or the turn it started, failed.
    (REPORTS, "last_error", DataType::Text),
    // Generations that count toward no limit, because their turn never started or they belong
    // to an earlier review of the report; absent means 0.
    (REPORTS, "uncounted", DataType::BigInt),
    // Whether the merge added the duplicate link, 0 when a person had linked the items before;
    // absent on older merges, which reads as added.
    (MERGES, "added_link", DataType::BigInt),
    // Machine that filed the report, for provenance and per-machine scoping.
    (REPORTS, "machine", DataType::Text),
    // Authority of the reporting session store owning `session_id` (for notice routing).
    (REPORTS, "session_authority", DataType::Text),
    // Authority of the intake session store owning `intake_session_id` / `turn_id`.
    (REPORTS, "intake_session_authority", DataType::Text),
    // Stable delivery key for idempotent offline replay and cross-machine collection.
    (REPORTS, "delivery_id", DataType::Text),
    // Canonical content digest for duplicate-delivery conflict detection.
    (REPORTS, "payload_hash", DataType::Text),
    // Captured session transcript snapshot on the report.
    (REPORTS, "transcript_text", DataType::Text),
    (REPORTS, "transcript_truncated", DataType::BigInt),
    (REPORTS, "transcript_events", DataType::BigInt),
    // Machine that filed the occurrence, and its captured transcript snapshot.
    (OCCURRENCES, "machine", DataType::Text),
    (OCCURRENCES, "transcript_text", DataType::Text),
    (OCCURRENCES, "transcript_truncated", DataType::BigInt),
    (OCCURRENCES, "transcript_events", DataType::BigInt),
    // Outbox destination binding, provenance machine, sender scope, imported flag, payload hash,
    // quarantine status, and retry backoff.
    (OUTBOX, "target_origin", DataType::Text),
    (OUTBOX, "machine", DataType::Text),
    (OUTBOX, "sender_machine", DataType::Text),
    (OUTBOX, "imported", DataType::BigInt),
    (OUTBOX, "payload_hash", DataType::Text),
    (OUTBOX, "status", DataType::Text),
    (OUTBOX, "next_attempt_at_ms", DataType::BigInt),
];

/// Add whatever is missing, inside the caller's transaction.
///
/// # Errors
/// A database error.
pub async fn upgrade(db: &dyn Database) -> Result<(), FeedbackStoreError> {
    for (name, data_type) in ITEM_COLUMNS {
        if !db.column_exists("feedback_items", name).await? {
            alter_table("feedback_items")
                .add_column(name.into(), data_type, true, None)
                .execute(db)
                .await?;
        }
    }
    if !table_exists(db, "feedback_items_fingerprint", "index").await? {
        create_index("feedback_items_fingerprint")
            .table("feedback_items")
            .columns(vec!["fingerprint", "id"])
            .execute(db)
            .await?;
    }
    if !table_exists(db, REPORTS, "table").await? {
        create_reports(db).await?;
    }
    if !table_exists(db, OCCURRENCES, "table").await? {
        create_occurrences(db).await?;
    }
    if !table_exists(db, ALIASES, "table").await? {
        create_table(ALIASES)
            .columns(vec![
                column("shape", DataType::Text, false),
                column("item_id", DataType::BigInt, false),
                column("report_id", DataType::BigInt, true),
                column("at_ms", DataType::BigInt, false),
            ])
            .primary_key_columns(["shape", "item_id"])
            .foreign_key_column("item_id", "feedback_items", "id")
            .execute(db)
            .await?;
    }
    if !table_exists(db, DISTINCT, "table").await? {
        create_table(DISTINCT)
            .columns(vec![
                column("shape", DataType::Text, false),
                column("item_id", DataType::BigInt, false),
                column("report_id", DataType::BigInt, true),
                column("at_ms", DataType::BigInt, false),
            ])
            .primary_key_columns(["shape", "item_id"])
            .foreign_key_column("item_id", "feedback_items", "id")
            .execute(db)
            .await?;
    }
    if !table_exists(db, MERGES, "table").await? {
        create_merges(db).await?;
    }
    if !table_exists(db, OUTBOX, "table").await? {
        create_outbox(db).await?;
    }
    for (table, name, data_type) in LATER_COLUMNS {
        if !db.column_exists(table, name).await? {
            alter_table(table)
                .add_column(name.into(), data_type, true, None)
                .execute(db)
                .await?;
        }
    }
    if !table_exists(db, COUNTERS, "table").await? {
        create_table(COUNTERS)
            .columns(vec![
                column("name", DataType::Text, false),
                column("value", DataType::BigInt, false),
            ])
            .primary_key("name")
            .execute(db)
            .await?;
    }
    for (index_name, columns) in [
        ("feedback_reports_delivery", vec!["delivery_id", "id"]),
        (
            "feedback_reports_intake_authority",
            vec!["intake_session_authority", "id"],
        ),
        (
            "feedback_reports_notice_authority",
            vec!["notice", "session_authority", "id"],
        ),
    ] {
        if !table_exists(db, index_name, "index").await? {
            create_index(index_name)
                .table(REPORTS)
                .columns(columns)
                .execute(db)
                .await?;
        }
    }
    Ok(())
}

async fn create_outbox(db: &dyn Database) -> Result<(), FeedbackStoreError> {
    create_table(OUTBOX)
        .columns(vec![
            auto_id(),
            column("delivery_id", DataType::Text, false),
            column("at_ms", DataType::BigInt, false),
            column("request_json", DataType::Text, false),
            column("attempts", DataType::BigInt, false),
            column("last_error", DataType::Text, true),
        ])
        .primary_key("id")
        .execute(db)
        .await?;
    create_index("feedback_outbox_delivery")
        .table(OUTBOX)
        .columns(vec!["delivery_id", "id"])
        .execute(db)
        .await?;
    Ok(())
}

async fn create_reports(db: &dyn Database) -> Result<(), FeedbackStoreError> {
    create_table(REPORTS)
        .columns(vec![
            auto_id(),
            column("at_ms", DataType::BigInt, false),
            column("app", DataType::Text, false),
            column("session_id", DataType::Text, true),
            column("reporter_json", DataType::Text, false),
            column("report_json", DataType::Text, false),
            column("fingerprint", DataType::Text, true),
            column("shape", DataType::Text, true),
            column("state", DataType::Text, false),
            column("item_id", DataType::BigInt, true),
            column("decided_by", DataType::Text, true),
            column("score_permille", DataType::BigInt, true),
            column("signals_json", DataType::Text, true),
            column("held_reason", DataType::Text, true),
            column("settled_at_ms", DataType::BigInt, true),
            column("notice", DataType::Text, true),
            // Delivery to the intake agent: `review` or `audit` while queued.
            column("queue", DataType::Text, true),
            column("shortlist_json", DataType::Text, true),
            column("batch_key", DataType::Text, true),
            column("generation", DataType::BigInt, true),
            column("attempts", DataType::BigInt, true),
            column("next_attempt_at_ms", DataType::BigInt, true),
            column("lease_holder", DataType::Text, true),
            column("lease_until_ms", DataType::BigInt, true),
            column("intake_session_id", DataType::Text, true),
            column("turn_id", DataType::Text, true),
            column("audit_verdict", DataType::Text, true),
        ])
        .primary_key("id")
        .foreign_key_column("item_id", "feedback_items", "id")
        .execute(db)
        .await?;
    for (name, columns) in [
        ("feedback_reports_state", vec!["state", "id"]),
        ("feedback_reports_session", vec!["session_id", "id"]),
        ("feedback_reports_queue", vec!["queue", "id"]),
        ("feedback_reports_batch", vec!["batch_key", "id"]),
        ("feedback_reports_notice", vec!["notice", "id"]),
        ("feedback_reports_settled", vec!["state", "settled_at_ms"]),
    ] {
        create_index(name)
            .table(REPORTS)
            .columns(columns)
            .execute(db)
            .await?;
    }
    Ok(())
}

async fn create_occurrences(db: &dyn Database) -> Result<(), FeedbackStoreError> {
    create_table(OCCURRENCES)
        .columns(vec![
            auto_id(),
            column("item_id", DataType::BigInt, false),
            column("report_id", DataType::BigInt, true),
            column("session_id", DataType::Text, true),
            column("reporter_json", DataType::Text, false),
            column("app", DataType::Text, false),
            column("at_ms", DataType::BigInt, false),
            column("last_at_ms", DataType::BigInt, false),
            column("repeat_count", DataType::BigInt, false),
            column("context", DataType::Text, false),
            column("evidence", DataType::Text, true),
            column("matcher", DataType::Text, false),
            column("score_permille", DataType::BigInt, false),
            column("signals_json", DataType::Text, true),
            column("moved_from", DataType::BigInt, true),
            column("merge_id", DataType::BigInt, true),
            column("detached_at_ms", DataType::BigInt, true),
        ])
        .primary_key("id")
        .foreign_key_column("item_id", "feedback_items", "id")
        .execute(db)
        .await?;
    for (name, columns) in [
        ("feedback_occurrences_item", vec!["item_id", "id"]),
        (
            "feedback_occurrences_session",
            vec!["session_id", "item_id"],
        ),
    ] {
        create_index(name)
            .table(OCCURRENCES)
            .columns(columns)
            .execute(db)
            .await?;
    }
    Ok(())
}

async fn create_merges(db: &dyn Database) -> Result<(), FeedbackStoreError> {
    create_table(MERGES)
        .columns(vec![
            auto_id(),
            column("survivor", DataType::BigInt, false),
            column("loser", DataType::BigInt, false),
            column("at_ms", DataType::BigInt, false),
            column("actor", DataType::Text, false),
            column("reasoning", DataType::Text, false),
            column("previous_status", DataType::Text, false),
            column("previous_status_change_json", DataType::Text, true),
            column("moved_notes_json", DataType::Text, false),
            column("undone_at_ms", DataType::BigInt, true),
        ])
        .primary_key("id")
        .foreign_key_column("survivor", "feedback_items", "id")
        .foreign_key_column("loser", "feedback_items", "id")
        .execute(db)
        .await?;
    create_index("feedback_merges_loser")
        .table(MERGES)
        .columns(vec!["loser", "id"])
        .execute(db)
        .await?;
    Ok(())
}

fn auto_id() -> Column {
    Column {
        auto_increment: true,
        ..column("id", DataType::BigInt, false)
    }
}

async fn table_exists(
    db: &dyn Database,
    name: &str,
    kind: &str,
) -> Result<bool, FeedbackStoreError> {
    Ok(!db
        .select("sqlite_master")
        .columns(&["name"])
        .where_eq("type", kind)
        .where_eq("name", name)
        .execute(db)
        .await?
        .is_empty())
}
