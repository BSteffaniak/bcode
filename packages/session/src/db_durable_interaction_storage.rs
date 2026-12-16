//! Storage for durable interactions and accepted-turn continuations.
//!
//! The tables are schema steps and the derived rows are extension projections, so a session
//! created before this storage existed gains the tables and catches its locators up from its
//! canonical events the next time it is opened for writing.

use bcode_session_models::SessionEvent;
use switchy::database::Database;
use switchy::database::schema::{Column, DataType, create_index, create_table};

use crate::db::SessionDbResult;
use crate::storage_upgrade::{AdditiveSchemaOperation, ExtensionProjection, SchemaStep};

/// The label the schema-step ledger records for these steps.
const FEATURE: &str = "durable_interactions";

fn column(name: &str, data_type: DataType, nullable: bool) -> Column {
    Column {
        name: name.into(),
        data_type,
        nullable,
        auto_increment: false,
        default: None,
    }
}

fn text(name: &str) -> Column {
    column(name, DataType::Text, false)
}

const fn step(id: &'static str, operation: fn() -> AdditiveSchemaOperation) -> SchemaStep {
    SchemaStep {
        id,
        feature: FEATURE,
        operation,
    }
}

/// Every schema step this storage needs, in application order.
pub const SCHEMA_STEPS: [SchemaStep; 9] = [
    step("durable_interactions.table", || {
        AdditiveSchemaOperation::CreateTable(
            create_table("durable_interactions")
                .if_not_exists(true)
                .column(text("interaction_key"))
                .primary_key("interaction_key")
                .column(text("invocation_id"))
                .column(column("event_seq", DataType::Int, false))
                .column(text("locator"))
                .column(text("record")),
        )
    }),
    step("durable_interactions.event_index", || {
        AdditiveSchemaOperation::CreateIndex(
            create_index("idx_durable_interaction_event")
                .if_not_exists(true)
                .table("durable_interactions")
                .columns(vec!["event_seq"]),
        )
    }),
    step("durable_interactions.invocation_index", || {
        AdditiveSchemaOperation::CreateIndex(
            create_index("idx_durable_interaction_invocation")
                .if_not_exists(true)
                .table("durable_interactions")
                .columns(vec!["invocation_id"]),
        )
    }),
    step("durable_interaction_operations.table", || {
        AdditiveSchemaOperation::CreateTable(
            create_table("durable_interaction_operations")
                .if_not_exists(true)
                .column(text("operation_key"))
                .primary_key("operation_key")
                .column(text("operation"))
                .column(text("receipt")),
        )
    }),
    step("turn_continuations.table", || {
        AdditiveSchemaOperation::CreateTable(
            create_table("turn_continuations")
                .if_not_exists(true)
                .column(text("continuation_key"))
                .primary_key("continuation_key")
                .column(text("record")),
        )
    }),
    step("turn_continuation_operations.table", || {
        AdditiveSchemaOperation::CreateTable(
            create_table("turn_continuation_operations")
                .if_not_exists(true)
                .column(text("operation_key"))
                .primary_key("operation_key")
                .column(text("operation"))
                .column(text("receipt")),
        )
    }),
    step("turn_continuation_members.table", || {
        AdditiveSchemaOperation::CreateTable(
            create_table("turn_continuation_members")
                .if_not_exists(true)
                .column(text("invocation_id"))
                .primary_key("invocation_id")
                .column(text("continuation_key")),
        )
    }),
    step("interaction_exchange_locators.table", || {
        AdditiveSchemaOperation::CreateTable(
            create_table("interaction_exchange_locators")
                .if_not_exists(true)
                .column(text("exchange_key"))
                .primary_key("exchange_key")
                .column(text("invocation_id"))
                .column(text("exchange_id"))
                .column(column("request_seq", DataType::Int, false))
                .column(column("resolution_seq", DataType::Int, true)),
        )
    }),
    step("interaction_exchange_locators.identity_index", || {
        AdditiveSchemaOperation::CreateIndex(
            create_index("idx_interaction_exchange_identity")
                .if_not_exists(true)
                .table("interaction_exchange_locators")
                .columns(vec!["invocation_id", "exchange_id"]),
        )
    }),
];

type ProjectionFuture<'a> =
    std::pin::Pin<Box<dyn Future<Output = SessionDbResult<()>> + Send + 'a>>;

async fn delete_all(db: &dyn Database, tables: &[&str]) -> SessionDbResult<()> {
    for table in tables {
        db.delete(table).execute(db).await?;
    }
    Ok(())
}

/// Payload-free locators of every tool exchange request and its resolution.
pub struct InteractionExchangeLocators;

impl ExtensionProjection for InteractionExchangeLocators {
    fn id(&self) -> &'static str {
        "interaction_exchange_locators"
    }

    fn version(&self) -> u32 {
        1
    }

    fn project<'a>(
        &'a self,
        db: &'a dyn Database,
        event: &'a SessionEvent,
    ) -> ProjectionFuture<'a> {
        Box::pin(crate::durable_interaction::project_exchange_locator(
            db, event,
        ))
    }

    fn reset<'a>(&'a self, db: &'a dyn Database) -> ProjectionFuture<'a> {
        Box::pin(delete_all(db, &["interaction_exchange_locators"]))
    }
}

/// Durable interaction checkpoints and their retained operations.
pub struct DurableInteractions;

impl ExtensionProjection for DurableInteractions {
    fn id(&self) -> &'static str {
        "durable_interactions"
    }

    fn version(&self) -> u32 {
        1
    }

    fn project<'a>(
        &'a self,
        db: &'a dyn Database,
        event: &'a SessionEvent,
    ) -> ProjectionFuture<'a> {
        Box::pin(crate::durable_interaction::project(db, event))
    }

    fn reset<'a>(&'a self, db: &'a dyn Database) -> ProjectionFuture<'a> {
        Box::pin(delete_all(
            db,
            &["durable_interactions", "durable_interaction_operations"],
        ))
    }
}

/// Accepted-turn continuations, their members and retained operations.
pub struct TurnContinuations;

impl ExtensionProjection for TurnContinuations {
    fn id(&self) -> &'static str {
        "turn_continuations"
    }

    fn version(&self) -> u32 {
        1
    }

    fn project<'a>(
        &'a self,
        db: &'a dyn Database,
        event: &'a SessionEvent,
    ) -> ProjectionFuture<'a> {
        Box::pin(crate::turn_continuation::project(db, event))
    }

    fn reset<'a>(&'a self, db: &'a dyn Database) -> ProjectionFuture<'a> {
        Box::pin(delete_all(
            db,
            &[
                "turn_continuations",
                "turn_continuation_operations",
                "turn_continuation_members",
            ],
        ))
    }
}

/// Create these tables and their initial checkpoints in a bare test database.
#[cfg(test)]
pub async fn install_for_test(db: &dyn Database) {
    use switchy::database::query::FilterableQuery as _;

    for step in &SCHEMA_STEPS {
        (step.operation)().execute(db).await.unwrap();
    }
    for (projection, last_event_seq) in [
        ("interaction_exchange_locators", -1_i64),
        ("turn_continuations", -1),
        ("durable_interactions", 0),
    ] {
        if db
            .select("projection_checkpoints")
            .where_eq("projection_name", projection)
            .execute_first(db)
            .await
            .unwrap()
            .is_none()
        {
            db.insert("projection_checkpoints")
                .value("projection_name", projection)
                .value("last_event_seq", last_event_seq)
                .value("projection_version", 1_i64)
                .value("updated_at_ms", 0_i64)
                .execute(db)
                .await
                .unwrap();
        }
    }
}

/// Record that `projection` reflects every event through `sequence`, as an append would.
#[cfg(test)]
pub async fn checkpoint_for_test(db: &dyn Database, projection: &str, sequence: u64) {
    db.upsert("projection_checkpoints")
        .unique(&["projection_name"])
        .value("projection_name", projection)
        .value("projection_version", 1_i64)
        .value(
            "last_event_seq",
            crate::db_event_store::seq_to_value(sequence),
        )
        .value("updated_at_ms", 0_i64)
        .execute(db)
        .await
        .unwrap();
}
