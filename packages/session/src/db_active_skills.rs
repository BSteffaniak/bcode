//! The skills active in a session: activated, and not deactivated since.
//!
//! An extension projection with one row per active skill, so opening a session reads the set
//! without its history. Events a build that does not maintain the projection appended lie after
//! its checkpoint until the next write open catches it up. Readers fold those in from the
//! event-type index, which touches only skill activations and deactivations, so a read never
//! replays or mutates the session, and never reports an incomplete set.

use std::collections::BTreeMap;

use bcode_session_models::{SessionEvent, SessionEventKind, SessionId};
use bcode_skill_models::SkillId;
use switchy::database::Database;
use switchy::database::query::{FilterableQuery as _, SortDirection};
use switchy::database::schema::{Column, DataType, create_table};

use crate::db::{SessionDbError, SessionDbResult};
use crate::db_event_store::{last_sequence, seq_to_value, strict_event_from_row};
use crate::db_row::{required_non_negative_u64, required_string};
use crate::storage_upgrade::{
    AdditiveSchemaOperation, ExtensionProjection, SchemaStep, maintained_through,
};

const TABLE: &str = "active_skills";

/// Skill events decoded per page of a read behind the projection.
const PAGE_EVENTS: usize = 256;

/// The schema step that stores this projection.
pub const SCHEMA_STEP: SchemaStep = SchemaStep {
    id: "active_skills.table",
    feature: "active_skills",
    operation: create_active_skills_table,
};

fn column(name: &str, data_type: DataType) -> Column {
    Column {
        name: name.into(),
        data_type,
        nullable: false,
        auto_increment: false,
        default: None,
    }
}

fn create_active_skills_table() -> AdditiveSchemaOperation {
    AdditiveSchemaOperation::CreateTable(
        create_table(TABLE)
            .if_not_exists(true)
            .column(column("skill_id", DataType::Text))
            .primary_key("skill_id")
            .column(column("activated_event_seq", DataType::BigInt)),
    )
}

/// Keeps one row per active skill.
pub struct ActiveSkills;

impl ExtensionProjection for ActiveSkills {
    fn id(&self) -> &'static str {
        "active_skills"
    }

    fn version(&self) -> u32 {
        1
    }

    fn project<'a>(
        &'a self,
        db: &'a dyn Database,
        event: &'a SessionEvent,
    ) -> std::pin::Pin<Box<dyn Future<Output = SessionDbResult<()>> + Send + 'a>> {
        Box::pin(async move {
            match &event.kind {
                SessionEventKind::SkillActivated { skill_id, .. } => {
                    db.upsert(TABLE)
                        .unique(&["skill_id"])
                        .value("skill_id", skill_id.as_str().to_owned())
                        .value("activated_event_seq", seq_to_value(event.sequence))
                        .execute(db)
                        .await?;
                }
                SessionEventKind::SkillDeactivated { skill_id, .. } => {
                    db.delete(TABLE)
                        .where_eq("skill_id", skill_id.as_str().to_owned())
                        .execute(db)
                        .await?;
                }
                _ => {}
            }
            Ok(())
        })
    }

    fn reset<'a>(
        &'a self,
        db: &'a dyn Database,
    ) -> std::pin::Pin<Box<dyn Future<Output = SessionDbResult<()>> + Send + 'a>> {
        Box::pin(async move {
            db.delete(TABLE).execute(db).await?;
            Ok(())
        })
    }
}

/// Record in `latest` the last event of `event_type` after `after` for each skill.
async fn latest_by_skill(
    db: &dyn Database,
    session_id: SessionId,
    event_type: &'static str,
    mut after: Option<u64>,
    latest: &mut BTreeMap<SkillId, u64>,
) -> SessionDbResult<()> {
    loop {
        let mut select = db
            .select("events")
            .columns(&["event_seq", "payload"])
            .where_eq("event_type", event_type)
            .sort("event_seq", SortDirection::Asc)
            .limit(PAGE_EVENTS);
        if let Some(after) = after {
            select = select.where_gt("event_seq", seq_to_value(after));
        }
        let rows = select.execute(db).await?;
        for row in &rows {
            let event = strict_event_from_row(row, session_id)?;
            let (SessionEventKind::SkillActivated { skill_id, .. }
            | SessionEventKind::SkillDeactivated { skill_id, .. }) = event.kind
            else {
                return Err(SessionDbError::InvalidRow {
                    column: "events.event_type".to_owned(),
                });
            };
            latest.insert(skill_id, event.sequence);
            after = Some(event.sequence);
        }
        if rows.len() < PAGE_EVENTS {
            return Ok(());
        }
    }
}

/// The skills active at the canonical tail, each with the sequence of its last activation.
///
/// # Errors
/// A checkpoint ahead of the tail, malformed rows or events, or database failures.
pub async fn active_skills(
    db: &dyn Database,
    session_id: SessionId,
) -> SessionDbResult<BTreeMap<SkillId, u64>> {
    // The checkpoint first: another daemon may append between these reads, and history only
    // grows, so a tail read later is behind the checkpoint only when the projection is wrong.
    let checkpoint = maintained_through(db, &ActiveSkills).await?;
    let tail = last_sequence(db).await?;
    let mut activated = BTreeMap::new();
    let mut projected_through = None;
    if let Some(checkpoint) = checkpoint {
        projected_through = checkpoint.last_event_seq;
        if projected_through > tail {
            return Err(SessionDbError::ProjectionStale {
                projection: ActiveSkills.id(),
                checkpoint: projected_through,
                expected: tail.unwrap_or(0),
            });
        }
        for row in db
            .select(TABLE)
            .columns(&["skill_id", "activated_event_seq"])
            .execute(db)
            .await?
        {
            activated.insert(
                SkillId::new(required_string(&row, "skill_id")?),
                required_non_negative_u64(&row, "activated_event_seq")?,
            );
        }
    }
    if projected_through < tail {
        let mut deactivated = BTreeMap::new();
        for (event_type, latest) in [
            ("skill_activated", &mut activated),
            ("skill_deactivated", &mut deactivated),
        ] {
            latest_by_skill(db, session_id, event_type, projected_through, latest).await?;
        }
        activated.retain(|skill_id, activated_at| {
            deactivated
                .get(skill_id)
                .is_none_or(|deactivated_at| deactivated_at < activated_at)
        });
    }
    Ok(activated)
}
