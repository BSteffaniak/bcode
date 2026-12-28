//! Sessions followed by their own events, for a frontend that draws them itself.

mod support;

use bcode_session_bridge::BridgeEvents;
use bcode_session_bridge::models::{BridgeEvent, FollowedEvent, VersionRange};
use support::{bridge, connect, next_event, start_daemon};

/// Whether a followed event is the recorded `kind`.
fn is_recorded(event: &FollowedEvent, kind: &str) -> bool {
    let recorded = event.event.get("kind");
    !event.live && recorded.is_some_and(|recorded| recorded.get(kind).is_some())
}

/// Why the next observation ends.
async fn ended(events: &mut BridgeEvents) -> String {
    next_event(events, |event| match event {
        BridgeEvent::ObservationEnded { reason, .. } => Some(reason),
        _ => None,
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn several_sessions_are_followed_at_once_and_paged_through() {
    let daemon = start_daemon(Vec::new()).await;
    let (app, mut events) = bridge(&daemon).await;
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let session = app
            .create_session(None, daemon.workspace(), None, None, None)
            .await
            .expect("session");
        let observation = app.follow_events(&session.id).await.expect("follow");
        next_event(&mut events, |event| match event {
            BridgeEvent::SessionEvents {
                observation_id,
                gap: true,
                ..
            } if observation_id == observation => Some(()),
            _ => None,
        })
        .await;
        sessions.push((session.id, observation));
    }
    let (asked, observation) = &sessions[1];
    app.submit(asked, "hello there", Vec::new(), None)
        .await
        .expect("submit");
    let mut streamed = false;
    next_event(&mut events, |event| match event {
        BridgeEvent::SessionEvents {
            observation_id,
            events,
            ..
        } => {
            assert_eq!(&observation_id, observation, "the other one is silent");
            streamed |= events.iter().any(|event| event.live);
            // The last that a turn records, so that nothing is added while the pages are read.
            let finished = events
                .iter()
                .any(|event| is_recorded(event, "runtime_work_finished"));
            finished.then_some(())
        }
        _ => None,
    })
    .await;
    assert!(streamed, "what is not recorded comes too");

    let whole = app.event_page(asked, None, false, 512).await.expect("page");
    assert_eq!(whole.next_sequence, None);
    let mut backward = Vec::new();
    let mut from = None;
    loop {
        let page = app.event_page(asked, from, true, 2).await.expect("page");
        assert!(page.events.len() <= 2);
        backward.splice(0..0, page.events);
        from = page.next_sequence;
        if from.is_none() {
            break;
        }
    }
    let shared = whole.events.len();
    assert!(shared > 2);
    let answer = whole.events.iter().any(|event| {
        let kind = event.get("kind");
        kind.is_some_and(|kind| kind.get("positioned_assistant_response_segment").is_some())
    });
    assert!(answer, "the recorded answer is in the page");
    assert_eq!(backward[..shared], whole.events[..]);

    app.stop_observing(observation).await.expect("stop");
    assert_eq!(ended(&mut events).await, "stopped");
    app.follow_events("00000000-0000-4000-8000-000000000000")
        .await
        .expect("accepted");
    assert!(!ended(&mut events).await.is_empty());
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_application_of_an_earlier_version_is_refused_events_but_nothing_else() {
    let daemon = start_daemon(Vec::new()).await;
    for version in [3, 6] {
        let (app, _events) = connect(
            &daemon,
            VersionRange::supported(),
            VersionRange::exactly(version),
        )
        .await
        .expect("still accepted");
        let refused = app.follow_events("any").await.expect_err("too early");
        assert_eq!(refused.code(), Some("unsupported_request"));
        app.list_sessions(None, None, None, 10).await.expect("list");
    }
    daemon.stop().await;
}
