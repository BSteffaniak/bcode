//! Submission lifecycle rows painted by the V2 host: producer attribution and the pending label
//! clearing on activation.

use std::time::{Duration, Instant};

use bcode_session_models::{
    ClientId, PromptSubmission, SessionEventKind, SessionId, SubmissionId, SubmissionPlacement,
    SubmissionTarget, TurnAdmissionMetadata, TurnId, TurnOrigin,
};
use bcode_tui_transcript::window::LiveInput;

use super::TranscriptV2Host;
use super::test_fixtures::{REGION, attached_with_events, event, paint};

fn steer(id: &str, origin: Option<TurnOrigin>) -> PromptSubmission {
    PromptSubmission {
        execution_descriptor: None,
        id: SubmissionId(id.to_owned()),
        client_id: ClientId::new(),
        text: format!("{id} body"),
        admission: TurnAdmissionMetadata {
            origin,
            ..TurnAdmissionMetadata::default()
        },
        requested_placement: SubmissionPlacement::Steer,
        target: SubmissionTarget::Steering {
            turn_id: TurnId("turn".to_owned()),
        },
        redirected_from: None,
        steering_refusal: None,
        work: None,
    }
}

fn queue_update(id: &str) -> PromptSubmission {
    steer(
        id,
        Some(TurnOrigin {
            producer: "bcode.harness".to_owned(),
            correlation_id: Some(id.to_owned()),
            display_label: Some("Work queue update".to_owned()),
        }),
    )
}

fn activation(submission: &PromptSubmission) -> SessionEventKind {
    SessionEventKind::SubmissionActivated {
        submission_id: submission.id.clone(),
        turn_id: TurnId("turn".to_owned()),
        client_id: submission.client_id,
        text: submission.text.clone(),
        admission: submission.admission.clone(),
    }
}

fn deliver(
    host: &mut TranscriptV2Host,
    session: SessionId,
    sequence: u64,
    kind: SessionEventKind,
    at: Instant,
) {
    let input = LiveInput::Durable(Box::new(event(session, sequence, kind)));
    let _ = host.apply_live_input(input, false, at);
}

fn rows(host: &mut TranscriptV2Host, at: Instant) -> Vec<String> {
    let painted = paint(host, at, Duration::ZERO);
    (REGION.y..REGION.bottom())
        .map(|y| painted.row(y))
        .collect()
}

/// Two notifications steered into the active turn render as Bcode's, not the user's, and each
/// loses its pending label when it activates, one live event at a time.
#[test]
fn steered_notifications_are_attributed_and_clear_their_pending_label() {
    let at = Instant::now();
    let session = SessionId::new();
    let first = queue_update("notification:a");
    let second = queue_update("notification:b");
    let mut host = attached_with_events(
        session,
        vec![event(
            session,
            1,
            SessionEventKind::AssistantMessage {
                text: "working".to_owned(),
            },
        )],
        at,
    );
    deliver(
        &mut host,
        session,
        2,
        SessionEventKind::SubmissionAccepted {
            submission: first.clone(),
        },
        at,
    );
    deliver(
        &mut host,
        session,
        3,
        SessionEventKind::SubmissionAccepted {
            submission: second.clone(),
        },
        at,
    );
    let pending = rows(&mut host, at);
    assert_eq!(
        pending
            .iter()
            .filter(|row| row.contains("Bcode · Work queue update · Steer"))
            .count(),
        2,
        "{pending:#?}"
    );
    assert!(
        !pending.iter().any(|row| row.contains("You")),
        "{pending:#?}"
    );

    deliver(&mut host, session, 4, activation(&first), at);
    deliver(&mut host, session, 5, activation(&second), at);
    let activated = rows(&mut host, at);
    assert!(
        !activated.iter().any(|row| row.contains("pending")),
        "{activated:#?}"
    );
    assert_eq!(
        activated
            .iter()
            .filter(|row| row.trim_end().ends_with("Bcode · Work queue update"))
            .count(),
        2,
        "{activated:#?}"
    );
    assert!(
        !activated.iter().any(|row| row.contains("You")),
        "{activated:#?}"
    );
}

/// The user's own steering keeps the `You` speaker and also loses its pending label when it
/// activates as the newest item.
#[test]
fn own_steering_at_the_tail_clears_its_pending_label() {
    let at = Instant::now();
    let session = SessionId::new();
    let own = steer("own", None);
    let mut host = attached_with_events(
        session,
        vec![event(
            session,
            1,
            SessionEventKind::AssistantMessage {
                text: "working".to_owned(),
            },
        )],
        at,
    );
    deliver(
        &mut host,
        session,
        2,
        SessionEventKind::SubmissionAccepted {
            submission: own.clone(),
        },
        at,
    );
    let pending = rows(&mut host, at);
    assert!(
        pending
            .iter()
            .any(|row| row.contains("You · Steer · waiting for next step")),
        "{pending:#?}"
    );
    deliver(&mut host, session, 3, activation(&own), at);
    let activated = rows(&mut host, at);
    assert!(
        !activated.iter().any(|row| row.contains("pending")),
        "{activated:#?}"
    );
    assert!(
        activated.iter().any(|row| row.trim() == "You"),
        "{activated:#?}"
    );
}
