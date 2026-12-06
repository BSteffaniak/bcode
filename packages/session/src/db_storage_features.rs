//! Durable session storage features: record what a session's content uses and decide what this
//! build may do with the session.

use bcode_session_models::{RecordedStorageFeature, StorageFeature, StorageFeatureAccess};
use switchy::database::{Database, DatabaseValue, query::FilterableQuery as _};

use crate::db::{SessionDbError, SessionDbResult};
use crate::db_row::{optional_string, required_string};

const TABLE: &str = "session_storage_features";

/// The build recorded as introducing a feature.
const RECORDING_BUILD: Option<&str> = option_env!("BCODE_BUILD_FINGERPRINT");

/// Every storage feature the session records.
///
/// # Errors
/// Database failures and malformed rows.
pub async fn recorded_storage_features(
    db: &dyn Database,
) -> SessionDbResult<Vec<RecordedStorageFeature>> {
    let rows = db
        .select(TABLE)
        .columns(&["feature_id", "class", "first_event_seq", "introduced_by"])
        .execute(db)
        .await?;
    rows.iter()
        .map(|row| {
            Ok(RecordedStorageFeature {
                id: required_string(row, "feature_id")?,
                class: required_string(row, "class")?,
                first_event_seq: row
                    .get("first_event_seq")
                    .and_then(|value| value.as_i64())
                    .and_then(|value| u64::try_from(value).ok()),
                introduced_by: optional_string(row, "introduced_by"),
            })
        })
        .collect()
}

/// Decide what this build may do with the session.
///
/// # Errors
/// [`SessionDbError::RequiresStorageFeatures`] when the session needs a feature this build lacks
/// for `writing` (or for reading at all); database failures.
pub async fn validate_storage_feature_access(
    db: &dyn Database,
    writing: bool,
) -> SessionDbResult<()> {
    let recorded = recorded_storage_features(db).await?;
    match StorageFeatureAccess::for_this_build(&recorded) {
        StorageFeatureAccess::Full => Ok(()),
        StorageFeatureAccess::ReadOnly { .. } if !writing => Ok(()),
        StorageFeatureAccess::ReadOnly { missing } => {
            Err(SessionDbError::RequiresStorageFeatures {
                features: missing,
                readable: true,
            })
        }
        StorageFeatureAccess::Unavailable { missing } => {
            Err(SessionDbError::RequiresStorageFeatures {
                features: missing,
                readable: false,
            })
        }
    }
}

/// Record features the session's content now uses, keeping the first record of each.
///
/// Called in the transaction that writes the first event or row using a feature; a feature is
/// never recorded otherwise.
///
/// # Errors
/// Database failures.
pub async fn record_storage_features(
    db: &dyn Database,
    features: &[StorageFeature],
    first_event_seq: Option<u64>,
    recorded_at_ms: u64,
) -> SessionDbResult<()> {
    if features.is_empty() {
        return Ok(());
    }
    let ids = features
        .iter()
        .map(|feature| feature.id.to_owned())
        .collect::<Vec<_>>();
    let present = db
        .select(TABLE)
        .columns(&["feature_id"])
        .where_in("feature_id", ids)
        .execute(db)
        .await?
        .iter()
        .map(|row| required_string(row, "feature_id"))
        .collect::<SessionDbResult<std::collections::BTreeSet<_>>>()?;
    for feature in features {
        if present.contains(feature.id) {
            continue;
        }
        db.insert(TABLE)
            .value("feature_id", feature.id)
            .value("class", feature.class.as_str())
            .value(
                "first_event_seq",
                first_event_seq.map_or(DatabaseValue::Null, crate::db_event_store::seq_to_value),
            )
            .value(
                "introduced_by",
                RECORDING_BUILD.map_or(DatabaseValue::Null, |build| {
                    DatabaseValue::String(build.to_owned())
                }),
            )
            .value(
                "recorded_at_ms",
                crate::db_event_store::seq_to_value(recorded_at_ms),
            )
            .execute(db)
            .await?;
    }
    Ok(())
}
