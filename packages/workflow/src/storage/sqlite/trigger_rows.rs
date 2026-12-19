//! Trigger cursor and binding lease rows.

use bcode_workflow_models::{LeaseState, TriggerCursor};
use switchy_database::Database;
use switchy_database::query::FilterableQuery as _;

use super::rows::{decode, encode, int};
use super::schema::{TRIGGER_CURSORS, TRIGGER_LEASES};
use crate::storage::StorageResult;

pub async fn select_cursor(
    db: &dyn Database,
    binding: &str,
) -> StorageResult<Option<TriggerCursor>> {
    db.select(TRIGGER_CURSORS)
        .columns(&["cursor_json"])
        .where_eq("binding", binding)
        .execute_first(db)
        .await?
        .map(|row| decode(&row, "cursor_json"))
        .transpose()
}

pub async fn put_cursor(
    db: &dyn Database,
    cursor: &TriggerCursor,
    created: bool,
) -> StorageResult<()> {
    if created {
        db.insert(TRIGGER_CURSORS)
            .value("binding", cursor.binding.as_str())
            .value("cursor_json", encode(cursor)?)
            .value("updated_at", int(cursor.updated_at.0)?)
            .execute(db)
            .await?;
    } else {
        db.update(TRIGGER_CURSORS)
            .value("cursor_json", encode(cursor)?)
            .value("updated_at", int(cursor.updated_at.0)?)
            .where_eq("binding", cursor.binding.as_str())
            .execute(db)
            .await?;
    }
    Ok(())
}

pub async fn select_lease(db: &dyn Database, binding: &str) -> StorageResult<Option<LeaseState>> {
    db.select(TRIGGER_LEASES)
        .columns(&["lease_json"])
        .where_eq("binding", binding)
        .execute_first(db)
        .await?
        .map(|row| decode(&row, "lease_json"))
        .transpose()
}

pub async fn put_lease(
    db: &dyn Database,
    binding: &str,
    lease: &LeaseState,
    created: bool,
) -> StorageResult<()> {
    if created {
        db.insert(TRIGGER_LEASES)
            .value("binding", binding)
            .value("owner", lease.owner.as_str())
            .value("epoch", int(lease.epoch)?)
            .value("heartbeat_at", int(lease.heartbeat_at.0)?)
            .value("lease_json", encode(lease)?)
            .execute(db)
            .await?;
    } else {
        db.update(TRIGGER_LEASES)
            .value("owner", lease.owner.as_str())
            .value("epoch", int(lease.epoch)?)
            .value("heartbeat_at", int(lease.heartbeat_at.0)?)
            .value("lease_json", encode(lease)?)
            .where_eq("binding", binding)
            .execute(db)
            .await?;
    }
    Ok(())
}
