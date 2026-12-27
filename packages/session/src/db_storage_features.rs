//! Durable session storage features: record what a session's content uses and decide what this
//! build may do with the session.

use bcode_session_models::{
    OPEN_TURN_ROUND, RecordedStorageFeature, SessionEvent, SessionEventKind, StorageFeature,
    StorageFeatureAccess, TurnRoundState,
};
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

/// Record [`OPEN_TURN_ROUND`] with the event that opens a tool round, and remove it with the event
/// that closes the round or ends its turn. Called in the transaction that writes the event.
///
/// # Errors
/// An invalid round, a round opened while another turn's is open, database failures and
/// malformed rows.
pub async fn hold_open_turn_round(db: &dyn Database, event: &SessionEvent) -> SessionDbResult<()> {
    let (turn_id, opens) = match &event.kind {
        SessionEventKind::TurnRoundChanged { turn_id, round } => match round {
            TurnRoundState::Open { round } => {
                round.validate().map_err(|reason| {
                    SessionDbError::InvalidData(format!("invalid open {reason}"))
                })?;
                (turn_id, true)
            }
            TurnRoundState::Closed => (turn_id, false),
        },
        SessionEventKind::ModelTurnFinished { turn_id, .. } => (turn_id, false),
        _ => return Ok(()),
    };
    let held = db
        .select(TABLE)
        .columns(&["first_event_seq"])
        .where_eq("feature_id", OPEN_TURN_ROUND.id)
        .execute_first(db)
        .await?;
    if let Some(row) = &held {
        let opened = crate::db_row::required_non_negative_u64(row, "first_event_seq")?;
        let row = db
            .select("events")
            .columns(&["event_seq", "payload"])
            .where_eq("event_seq", crate::db_event_store::seq_to_value(opened))
            .execute_first(db)
            .await?
            .ok_or_else(|| {
                SessionDbError::InvalidData("the open turn round has no event".into())
            })?;
        let opened = crate::db_event_store::strict_event_from_row(&row, event.session_id)?;
        if !matches!(&opened.kind, SessionEventKind::TurnRoundChanged { turn_id: owner, .. } if owner == turn_id)
        {
            // The end of another turn, such as a queued one that was cancelled, changes nothing.
            return if opens {
                Err(SessionDbError::InvalidData(
                    "another turn has an open turn round".into(),
                ))
            } else {
                Ok(())
            };
        }
        db.delete(TABLE)
            .where_eq("feature_id", OPEN_TURN_ROUND.id)
            .execute(db)
            .await?;
    }
    if opens {
        record_storage_features(
            db,
            &[OPEN_TURN_ROUND],
            Some(event.sequence),
            event.timestamp_ms,
        )
        .await?;
    }
    Ok(())
}
