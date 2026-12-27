//! While a turn has an open tool round, its session is held from builds that do not know rounds.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use bcode_session::SessionManager;
use bcode_session::db::SessionDb;
use bcode_session::persisted::{decode_session_event, encode_session_event};
use bcode_session_models::{
    ModelTurnOutcome, OPEN_TURN_ROUND, OPEN_TURN_ROUND_VERSION, OpenTurnRound,
    RecordedStorageFeature, SessionEventKind, SessionId, StorageFeatureAccess, TURN_ROUNDS,
    TurnRoundCall, TurnRoundResume, TurnRoundState, known_storage_feature_ids,
};

fn round(turn: &str, state: TurnRoundState) -> SessionEventKind {
    SessionEventKind::TurnRoundChanged {
        turn_id: turn.into(),
        round: state,
    }
}

fn open(turn: &str) -> SessionEventKind {
    round(
        turn,
        TurnRoundState::Open {
            round: Box::new(OpenTurnRound {
                version: OPEN_TURN_ROUND_VERSION,
                activation_sequence: 0,
                attempts: 0,
                calls: vec![TurnRoundCall {
                    tool_call_id: "call".into(),
                    request_sequence: 1,
                    checked: None,
                    provider: None,
                    superseded_request: None,
                }],
                resume: TurnRoundResume {
                    schema: "host".into(),
                    version: 1,
                    json: "{}".into(),
                },
            }),
        },
    )
}

fn finished(turn: &str) -> SessionEventKind {
    SessionEventKind::ModelTurnFinished {
        turn_id: turn.into(),
        outcome: ModelTurnOutcome::Completed,
        message: None,
    }
}

struct Session {
    root: tempfile::TempDir,
    manager: SessionManager,
    id: SessionId,
}

impl Session {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let manager = SessionManager::persistent(root.path()).unwrap();
        let id = manager
            .create_session(None, root.path().into())
            .await
            .unwrap()
            .id;
        Self { root, manager, id }
    }

    async fn append(&self, kind: SessionEventKind) {
        self.manager.append_event(self.id, kind).await.unwrap();
    }

    /// The features the session records.
    async fn recorded(&self) -> Vec<RecordedStorageFeature> {
        let db = SessionDb::open_existing_turso_in_root(self.id, self.root.path())
            .await
            .unwrap();
        let rows = db
            .database()
            .select("session_storage_features")
            .columns(&["feature_id", "class"])
            .execute(db.database())
            .await
            .unwrap();
        let text = |row: &switchy::database::Row, column: &str| {
            row.get(column).unwrap().as_str().unwrap().to_owned()
        };
        rows.iter()
            .map(|row| RecordedStorageFeature {
                id: text(row, "feature_id"),
                class: text(row, "class"),
                first_event_seq: None,
                introduced_by: None,
            })
            .collect()
    }

    /// What a build from before tool rounds may do with the session.
    async fn for_an_older_build(&self) -> StorageFeatureAccess {
        let mut known = known_storage_feature_ids();
        known.remove(TURN_ROUNDS.id);
        known.remove(OPEN_TURN_ROUND.id);
        StorageFeatureAccess::decide(&self.recorded().await, &known)
    }
}

#[tokio::test]
async fn an_older_build_cannot_open_the_session_until_the_round_is_closed() {
    let session = Session::new().await;
    assert_eq!(
        session.for_an_older_build().await,
        StorageFeatureAccess::Full
    );
    for _ in 0..2 {
        session.append(open("turn")).await;
        let access = session.for_an_older_build().await;
        assert!(
            matches!(&access, StorageFeatureAccess::Unavailable { missing }
                if missing.iter().map(|it| it.id.as_str()).eq(["open_turn_round"])),
            "{access:?}"
        );
        session.append(round("turn", TurnRoundState::Closed)).await;
        assert_eq!(
            session.for_an_older_build().await,
            StorageFeatureAccess::Full
        );
    }
}

#[tokio::test]
async fn only_the_end_of_its_own_turn_ends_a_round() {
    let session = Session::new().await;
    session.append(open("turn")).await;
    session.append(finished("another")).await;
    session
        .append(round("another", TurnRoundState::Closed))
        .await;
    assert!(matches!(
        session.for_an_older_build().await,
        StorageFeatureAccess::Unavailable { .. }
    ));
    // A second turn cannot take over the hold of the first one.
    assert!(
        session
            .manager
            .append_event(session.id, open("another"))
            .await
            .is_err()
    );
    session.append(finished("turn")).await;
    assert_eq!(
        session.for_an_older_build().await,
        StorageFeatureAccess::Full
    );
}

#[tokio::test]
async fn a_round_that_breaks_its_bounds_is_not_stored() {
    let session = Session::new().await;
    let mut kind = open("turn");
    if let SessionEventKind::TurnRoundChanged {
        round: TurnRoundState::Open { round },
        ..
    } = &mut kind
    {
        round.version += 1;
    }
    assert!(
        session
            .manager
            .append_event(session.id, kind)
            .await
            .is_err()
    );
    assert_eq!(
        session.for_an_older_build().await,
        StorageFeatureAccess::Full
    );
    session.append(open("turn")).await;
}

/// The event lists only the feature that older builds may ignore, so that they can read the
/// history again once the round is over. Such a build meets an event kind it does not know.
#[tokio::test]
async fn an_older_reader_keeps_the_events_as_inert_history() {
    let session = Session::new().await;
    session.append(open("turn")).await;
    let event = session
        .manager
        .session_history(session.id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let encoded = encode_session_event(&event).unwrap();
    assert_eq!(decode_session_event(&encoded).unwrap(), event);
    let value: serde_json::Value = serde_json::from_str(&encoded).unwrap();
    let features = value["storage_features"].as_array().unwrap();
    assert_eq!(features.len(), 1);
    assert_eq!(features[0]["id"], TURN_ROUNDS.id);
    assert_eq!(features[0]["class"], "compat");

    let unknown = encoded
        .replace("turn_round_changed", "unknown_round_changed")
        .replace("\"turn_rounds\"", "\"unknown_rounds\"");
    assert!(matches!(
        decode_session_event(&unknown).unwrap().kind,
        SessionEventKind::InertHistory { .. }
    ));
}
