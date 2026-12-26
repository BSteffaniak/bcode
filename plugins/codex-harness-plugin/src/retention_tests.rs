use super::*;
use bcode_harness_models::{
    HarnessCompleteness, HarnessHydrationResolution, HarnessObservationKind,
};
fn event() -> HarnessObservation {
    HarnessObservation {
        observation_id: "event".into(),
        session_id: "session".into(),
        generation: 1,
        native_correlations: Vec::new(),
        completeness: HarnessCompleteness::Complete,
        kind: HarnessObservationKind::Text {
            segment_id: None,
            text: "recorded".into(),
        },
    }
}
#[test]
fn exact_postcommit_ack_is_idempotent_and_wrong_connection_or_digest_cannot_evict() {
    let mut retention = Retention::default();
    let page = retention.deliver(&[event()]).unwrap();
    let mut context = HarnessRetentionContext {
        connection_id: page.connection_id.clone(),
        acknowledgment: Some(HarnessCanonicalAck {
            page_id: page.page_id.clone(),
            canonical_revision: 1,
            observations_digest: page.observations_digest.clone(),
        }),
        hydration: Vec::new(),
    };
    context.connection_id = "wrong".into();
    assert!(retention.apply(&context, "session", 1).is_err());
    context.connection_id = page.connection_id;
    context.acknowledgment.as_mut().unwrap().observations_digest = "0".repeat(64);
    assert!(retention.apply(&context, "session", 1).is_err());
    context.acknowledgment.as_mut().unwrap().observations_digest = page.observations_digest;
    assert_eq!(
        retention.apply(&context, "session", 1).unwrap().0,
        vec![event()]
    );
    assert_eq!(
        retention.apply(&context, "session", 1).unwrap().0,
        [] as [bcode_harness_models::HarnessObservation; 0]
    );
    assert!(retention.ready());
}
#[test]
fn unsolicited_hydration_is_rejected_and_matching_read_is_correlated() {
    let mut retention = Retention::default();
    let page = retention.deliver(&[]).unwrap();
    let reference = HarnessNativeReference {
        kind: bcode_harness_models::HarnessNativeReferenceKind::Turn,
        native_id: "turn".into(),
        native_turn_id: None,
    };
    let mut context = HarnessRetentionContext {
        connection_id: page.connection_id,
        acknowledgment: None,
        hydration: vec![HarnessHydrationReply {
            request_id: "unsolicited".into(),
            reference: reference.clone(),
            canonical_revision: 1,
            resolution: HarnessHydrationResolution::Absent,
        }],
    };
    assert!(retention.apply(&context, "session", 1).is_err());
    retention.request(reference).unwrap();
    context.hydration[0].request_id = retention.requests()[0].request_id.clone();
    retention.apply(&context, "session", 1).unwrap();
    assert_eq!(
        retention.requests(),
        [] as [bcode_harness_models::HarnessHydrationRequest; 0]
    );
}

/// The host reads its replies again for every attempt at a page, so an attempt repeated after
/// something else was recorded carries the same lookup at a later revision.
#[test]
fn a_repeated_context_is_applied_once_even_at_a_later_revision() {
    let mut retention = Retention::default();
    let reference = HarnessNativeReference {
        kind: bcode_harness_models::HarnessNativeReferenceKind::Turn,
        native_id: "turn".into(),
        native_turn_id: None,
    };
    retention.request(reference.clone()).unwrap();
    let page = retention.deliver(&[]).unwrap();
    let mut context = HarnessRetentionContext {
        connection_id: page.connection_id,
        acknowledgment: Some(HarnessCanonicalAck {
            page_id: page.page_id,
            canonical_revision: 1,
            observations_digest: page.observations_digest,
        }),
        hydration: vec![HarnessHydrationReply {
            request_id: retention.requests()[0].request_id.clone(),
            reference,
            canonical_revision: 1,
            resolution: HarnessHydrationResolution::Unavailable,
        }],
    };
    assert_eq!(retention.apply(&context, "session", 1).unwrap().1.len(), 1);
    for revision in [1, 7] {
        context.hydration[0].canonical_revision = revision;
        let (observations, replies) = retention.apply(&context, "session", 1).unwrap();
        assert!(
            observations.is_empty() && replies.is_empty(),
            "applied once"
        );
    }
    // Asking about the same reference again is a new lookup, which its own reply answers.
    retention
        .request(context.hydration[0].reference.clone())
        .unwrap();
    assert_eq!(
        retention.apply(&context, "session", 1).unwrap().1,
        Vec::new()
    );
    assert_eq!(retention.requests().len(), 1);
    context.hydration[0].request_id = "unasked".into();
    assert!(retention.apply(&context, "session", 1).is_err());
}
