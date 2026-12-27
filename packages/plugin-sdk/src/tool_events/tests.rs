use super::*;
use crate::on_this_thread as now;
use std::sync::{Arc, Mutex};

/// The progress envelopes that were sent.
fn contributions(recorded: &RecordedEvents) -> Vec<bcode_tool::ToolContributionEnvelope> {
    recorded
        .all()
        .into_iter()
        .map(|event| match event {
            TypedToolEvent::ContributionEnvelope(envelope) => envelope,
            other => panic!("not a contribution envelope: {other:?}"),
        })
        .collect()
}

#[test]
fn primary_presentation_publisher_replaces_without_terminal_cleanup() {
    let (emitter, events) = recording();
    let mut presentation = PrimaryPresentationPublisher::with_limits_and_cancellation(
        emitter,
        "call-1",
        "example.plugin",
        "example.presentation",
        1,
        bcode_tool::ToolPresentationRetention::RetainLatest,
        TransientProgressLimits {
            max_encoded_bytes: 1024,
            min_interval_ms: 0,
        },
        ServiceCancellation::default(),
    );

    assert_eq!(
        now(presentation.replace(&serde_json::json!({"step": 1}))).expect("first replacement"),
        1
    );
    assert_eq!(
        now(presentation.replace(&serde_json::json!({"step": 2}))).expect("second replacement"),
        2
    );
    assert_eq!(
        now(presentation.replace_with_artifact_if_ready(
            &serde_json::json!({"step": 3}),
            bcode_tool::ToolContributionArtifact {
                artifact_id: "artifact-1".to_owned(),
                reference_key: "bytes".to_owned(),
                content_type: None,
                storage_uri: "file:///tmp/artifact".to_owned(),
                committed_bytes: 3,
                revision: 3,
                finalized: true,
                availability: Some("complete".to_owned()),
            },
        ))
        .expect("finalized replacement"),
        Some(3)
    );

    let decoded = events.presentations();
    assert_eq!(decoded.len(), 3);
    assert!(decoded.iter().all(|update| {
        update.invocation_id == "call-1"
            && update.producer_id == "example.plugin"
            && update.identity == bcode_tool::ToolPresentationIdentity::Primary
            && update.retention == bcode_tool::ToolPresentationRetention::RetainLatest
    }));
    assert_eq!(decoded[0].revision, 1);
    assert_eq!(decoded[1].revision, 2);
    assert_eq!(decoded[1].payload, serde_json::json!({"step": 2}));
    assert_eq!(decoded[2].revision, 3);
    assert!(
        decoded[2]
            .artifact
            .as_ref()
            .is_some_and(|artifact| artifact.finalized)
    );
    assert_eq!(
        now(presentation.replace_as(
            "example.presentation.final",
            2,
            &serde_json::json!({"step": 4}),
        ))
        .expect("schema replacement"),
        4
    );
    let final_update = events
        .presentations()
        .pop()
        .expect("final presentation update");
    assert_eq!(final_update.schema, "example.presentation.final");
    assert_eq!(final_update.schema_version, 2);
}

#[test]
fn primary_presentation_publisher_enforces_limits_and_cancellation() {
    let (emitter, events) = recording();
    let mut oversized = PrimaryPresentationPublisher::with_limits_and_cancellation(
        emitter.clone(),
        "call-1",
        "example.plugin",
        "example.presentation",
        1,
        bcode_tool::ToolPresentationRetention::ActiveOnly,
        TransientProgressLimits {
            max_encoded_bytes: 1,
            min_interval_ms: 0,
        },
        ServiceCancellation::default(),
    );
    assert!(matches!(
        now(oversized.replace(&serde_json::json!({"value": "large"}))),
        Err(PresentationUpdateError::TooLarge { maximum: 1, .. })
    ));
    assert_eq!(oversized.revision(), 0);

    let cancellation = ServiceCancellation::default();
    let mut cancelled = PrimaryPresentationPublisher::with_limits_and_cancellation(
        emitter,
        "call-2",
        "example.plugin",
        "example.presentation",
        1,
        bcode_tool::ToolPresentationRetention::RetainLatest,
        TransientProgressLimits::default(),
        cancellation.clone(),
    );
    cancellation.cancel();
    assert!(matches!(
        now(cancelled.replace(&serde_json::json!({"step": 1}))),
        Err(PresentationUpdateError::Cancelled)
    ));
    assert_eq!(events.all(), []);
}

#[test]
fn transient_progress_publisher_owns_safe_envelope_defaults_and_cleanup() {
    let (emitter, events) = recording();
    let mut progress = TransientProgressPublisher::new(
        emitter,
        "call-1",
        "preview",
        "example.plugin",
        "example.progress",
        1,
    );

    assert_eq!(
        now(progress.upsert(&serde_json::json!({"step": 1}))).expect("first progress"),
        1
    );
    assert_eq!(
        now(progress.upsert(&serde_json::json!({"step": 2}))).expect("second progress"),
        2
    );
    assert_eq!(
        now(progress.append(&serde_json::json!({"lines": ["next"]}))).expect("append progress"),
        3
    );
    assert_eq!(now(progress.finish()).expect("finish progress"), 4);
    assert_eq!(now(progress.finish()).expect("repeat finish"), 4);

    let decoded = contributions(&events);
    assert_eq!(decoded.len(), 4);
    assert!(decoded.iter().all(|envelope| {
        envelope.placement == bcode_tool::ToolContributionPlacement::Progress
            && envelope.contribution.persistence
                == bcode_tool::ToolContributionPersistence::Transient
    }));
    assert_eq!(decoded[0].contribution.sequence, 1);
    assert_eq!(decoded[1].contribution.sequence, 2);
    assert_eq!(decoded[2].contribution.sequence, 3);
    assert_eq!(
        decoded[2].contribution.operation,
        bcode_tool::ToolContributionOperation::Append
    );
    assert_eq!(decoded[3].contribution.sequence, 4);
    assert_eq!(
        decoded[3].contribution.operation,
        bcode_tool::ToolContributionOperation::Remove
    );
    assert_eq!(decoded[3].contribution.payload, serde_json::Value::Null);
}

#[test]
fn the_context_gives_publishers_the_hosts_limits_and_the_cancellation() {
    let (events, sent) = recording();
    let context = crate::ProductInvocationContext {
        transient_progress_limits: TransientProgressLimits {
            max_encoded_bytes: 1024,
            min_interval_ms: 7,
        },
        ..Default::default()
    };
    let mut progress = context.transient_progress(
        &events,
        "example.plugin",
        "call-1",
        "preview",
        "example.progress",
        1,
    );
    assert_eq!(progress.limits(), context.transient_progress_limits);
    now(progress.upsert(&serde_json::json!({"step": 1}))).expect("context progress");
    let envelope = contributions(&sent).remove(0);
    assert_eq!(envelope.contribution.producer_id, "example.plugin");
    let mut presentation =
        context.primary_presentation(&events, "example.plugin", "call-1", "example.request", 1);
    context.cancellation.cancel();
    assert!(matches!(
        now(presentation.replace(&serde_json::json!({"step": 1}))),
        Err(PresentationUpdateError::Cancelled)
    ));
}

/// A slow consumer suspends the producer, and an ended stream fails it.
#[test]
fn sending_waits_for_credit_and_stops_when_the_stream_ends() {
    use std::task::Poll;
    #[derive(Default)]
    struct Window {
        ready: bool,
        closed: bool,
        waiting: Option<std::task::Waker>,
    }
    let window = Arc::new(Mutex::new(Window::default()));
    let (events, sent) = recording();
    let events = {
        let window = Arc::clone(&window);
        ToolEventSink::with_credit(
            move |event| events.try_emit(event),
            move |cx| {
                let mut window = window.lock().unwrap();
                if window.closed {
                    Poll::Ready(Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
                        details: "closed".to_owned(),
                    }))
                } else if window.ready {
                    Poll::Ready(Ok(()))
                } else {
                    window.waiting = Some(cx.waker().clone());
                    Poll::Pending
                }
            },
        )
    };
    let event = TypedToolEvent::Lifecycle(bcode_tool::ToolInvocationLifecycleEvent {
        invocation_id: "call".to_owned(),
        sequence: 1,
        stage: bcode_tool::ToolInvocationLifecycleStage::Progress,
        message: None,
        metadata: serde_json::Value::Null,
    });
    std::thread::scope(|scope| {
        let sending = scope.spawn(|| now(send(&events, &event)));
        while window.lock().unwrap().waiting.is_none() {
            std::thread::yield_now();
        }
        assert_eq!(sent.all().len(), 0);
        let waiting = {
            let mut window = window.lock().unwrap();
            window.ready = true;
            window.waiting.take()
        };
        waiting.expect("the producer waits").wake();
        assert_eq!(sending.join().unwrap(), Ok(()));
    });
    assert_eq!(sent.all().len(), 1);
    window.lock().unwrap().closed = true;
    assert!(now(send(&events, &event)).is_err());
    assert_eq!(sent.all().len(), 1);
}

/// A refused event is not published: the next one has its revision.
#[test]
fn a_rejected_event_advances_no_publisher() {
    let events = ToolEventSink::new(|_| {
        Err(bmux_plugin_sdk::PluginError::ServiceProtocol {
            details: "closed".to_owned(),
        })
    });
    let context = crate::ProductInvocationContext::default();
    let mut progress =
        context.transient_progress(&events, "example.plugin", "call", "progress", "test", 1);
    assert!(matches!(
        now(progress.upsert(&serde_json::json!({"step": 1}))),
        Err(TransientProgressError::EventRejected(_))
    ));
    assert_eq!(progress.sequence(), 0);
    let mut primary = context.primary_presentation(&events, "example.plugin", "call", "test", 1);
    assert!(matches!(
        now(primary.replace(&serde_json::json!({"step": 1}))),
        Err(PresentationUpdateError::EventRejected(_))
    ));
    assert_eq!(primary.revision(), 0);
}

#[test]
fn transient_progress_publisher_enforces_bounds_and_cadence() {
    let (emitter, events) = recording();
    let mut bounded = TransientProgressPublisher::with_limits(
        emitter.clone(),
        "call-1",
        "preview",
        "example.plugin",
        "example.progress",
        1,
        TransientProgressLimits {
            max_encoded_bytes: 1,
            min_interval_ms: 0,
        },
    );
    assert!(matches!(
        now(bounded.upsert(&serde_json::json!({"step": 1}))),
        Err(TransientProgressError::TooLarge { maximum: 1, .. })
    ));
    assert_eq!(bounded.sequence(), 0);
    assert_eq!(events.all(), []);

    let mut cadence = TransientProgressPublisher::with_limits(
        emitter.clone(),
        "call-1",
        "preview",
        "example.plugin",
        "example.progress",
        1,
        TransientProgressLimits {
            max_encoded_bytes: 1024,
            min_interval_ms: 60_000,
        },
    );
    assert_eq!(
        now(cadence.upsert_if_ready(&serde_json::json!({"step": 1}))).expect("first snapshot"),
        Some(1)
    );
    assert_eq!(
        now(cadence.upsert_if_ready(&serde_json::json!({"step": 2}))).expect("coalesced snapshot"),
        None
    );
    assert_eq!(now(cadence.finish()).expect("terminal cleanup"), 2);
    assert!(matches!(
        now(cadence.upsert(&serde_json::json!({"step": 3}))),
        Err(TransientProgressError::Finished)
    ));
    assert_eq!(now(cadence.finish()).expect("idempotent cleanup"), 2);

    let cancelled = ServiceCancellation::default();
    let mut cancelled_progress = TransientProgressPublisher::with_limits_and_cancellation(
        emitter,
        "call-cancelled",
        "preview",
        "example.plugin",
        "example.progress",
        1,
        TransientProgressLimits {
            max_encoded_bytes: 1024,
            min_interval_ms: 0,
        },
        cancelled.clone(),
    );
    cancelled.cancel();
    assert!(matches!(
        now(cancelled_progress.upsert(&serde_json::json!({"step": 1}))),
        Err(TransientProgressError::Cancelled)
    ));
    assert_eq!(
        now(cancelled_progress.finish()).expect("cancelled cleanup"),
        1
    );
}

#[test]
fn transient_progress_publisher_reports_serialization_failure() {
    struct BrokenPayload;
    impl Serialize for BrokenPayload {
        fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            Err(serde::ser::Error::custom("broken payload"))
        }
    }

    let (emitter, events) = recording();
    let mut progress = TransientProgressPublisher::new(
        emitter,
        "call-1",
        "preview",
        "example.plugin",
        "example.progress",
        1,
    );
    assert!(matches!(
        now(progress.upsert(&BrokenPayload)),
        Err(TransientProgressError::Encode(_))
    ));
    assert_eq!(progress.sequence(), 0);
    assert_eq!(events.all(), []);
}

#[test]
fn transient_progress_publisher_rejects_exhausted_sequence() {
    let (emitter, events) = recording();
    let mut progress = TransientProgressPublisher::new(
        emitter,
        "call-1",
        "preview",
        "example.plugin",
        "example.progress",
        1,
    );
    progress.sequence = u64::MAX;
    assert!(matches!(
        now(progress.upsert(&serde_json::json!({"step": 1}))),
        Err(TransientProgressError::SequenceExhausted)
    ));
    assert_eq!(events.all(), []);
}
