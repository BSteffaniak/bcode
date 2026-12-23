//! Forwarding a turn's queued events to the host.

use crate::{ProviderOutputPositionAllocator, TurnState};
use bcode_model::{ProviderTurnEvent, RunTurnResponse, StopReason};
use bmux_plugin_sdk::ServiceCancellation;
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use std::future::Future as _;
use std::task::Poll;

/// Forward `turn`'s events to the host in order, as the worker queues them, until it ends.
///
/// `observe` sees each event once, positioned as the host receives it.
///
/// A cancelled invocation, or a host that takes no more events, cancels the turn. The stream is
/// over then, so the response carries the usage its worker still reports while it stops. This
/// waits for the worker's `TurnFinished`: whoever runs the turn publishes one however it ends.
pub async fn forward_turn(
    turn: &TurnState,
    cancellation: &ServiceCancellation,
    events: &TypedServiceEventSink<ProviderTurnEvent>,
    observe: impl Fn(&ProviderTurnEvent) + Send + Sync,
) -> RunTurnResponse {
    let mut positions = ProviderOutputPositionAllocator::default();
    let cancelled = cancellation.waiter();
    loop {
        let produced = {
            let mut produced = std::pin::pin!(turn.produced());
            std::future::poll_fn(|cx| {
                if cancelled.poll_cancelled(cx).is_ready() {
                    return Poll::Ready(None);
                }
                produced.as_mut().poll(cx).map(Some)
            })
            .await
        };
        let Some(produced) = produced else {
            let response = RunTurnResponse::stopped(StopReason::Cancelled);
            return end_cancelled(turn, response, Vec::new(), &mut positions, &observe).await;
        };
        let mut produced = produced.into_iter();
        while let Some(event) = produced.next() {
            let event = positions.position(event);
            observe(&event);
            if events.emit(event.clone()).await.is_err() {
                let mut response = RunTurnResponse::stopped(StopReason::Cancelled);
                if absorb(&mut response, event) {
                    turn.cancel();
                    return response;
                }
                let undelivered = produced.collect();
                return end_cancelled(turn, response, undelivered, &mut positions, &observe).await;
            }
            if let ProviderTurnEvent::TurnFinished { stop_reason } = event {
                return RunTurnResponse::stopped(stop_reason);
            }
        }
    }
}

/// Cancel `turn` and collect what its stream can no longer report from `undelivered` events and
/// those the worker still queues. The call ends as cancelled even if the worker finished first,
/// because its consumer never saw that end.
async fn end_cancelled(
    turn: &TurnState,
    mut response: RunTurnResponse,
    mut undelivered: Vec<ProviderTurnEvent>,
    positions: &mut ProviderOutputPositionAllocator,
    observe: &(impl Fn(&ProviderTurnEvent) + Send + Sync),
) -> RunTurnResponse {
    turn.cancel();
    loop {
        for event in undelivered {
            let event = positions.position(event);
            observe(&event);
            if absorb(&mut response, event) {
                return response;
            }
        }
        undelivered = turn.produced().await;
    }
}

/// Take what the response reports from an undelivered event, and say whether it ended the turn.
fn absorb(response: &mut RunTurnResponse, event: ProviderTurnEvent) -> bool {
    match event {
        ProviderTurnEvent::Usage { usage } => response.final_usage = Some(usage),
        ProviderTurnEvent::OriginalUsage { original } => {
            response.final_original_usage = Some(original);
        }
        ProviderTurnEvent::TurnFinished { .. } => return true,
        _ => {}
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_model::TokenUsage;
    use std::sync::{Arc, Mutex};

    fn usage(total: u32) -> ProviderTurnEvent {
        ProviderTurnEvent::Usage {
            usage: TokenUsage {
                total_tokens: Some(total),
                ..TokenUsage::default()
            },
        }
    }

    const fn finished(stop_reason: StopReason) -> ProviderTurnEvent {
        ProviderTurnEvent::TurnFinished { stop_reason }
    }

    /// A host that takes `accepted` events and refuses the rest.
    fn host(
        accepted: usize,
    ) -> (
        TypedServiceEventSink<ProviderTurnEvent>,
        Arc<Mutex<Vec<ProviderTurnEvent>>>,
    ) {
        let taken = Arc::new(Mutex::new(Vec::new()));
        let events = Arc::clone(&taken);
        let sink = TypedServiceEventSink::new(move |event| {
            let mut events = events.lock().unwrap();
            if events.len() == accepted {
                return Err(bmux_plugin_sdk::PluginError::InvocationCancelled);
            }
            events.push(event);
            drop(events);
            Ok(())
        });
        (sink, taken)
    }

    #[tokio::test]
    async fn events_queued_while_waiting_are_forwarded_until_the_turn_finishes() {
        let turn = TurnState::default();
        let (sink, taken) = host(usize::MAX);
        let cancellation = ServiceCancellation::default();
        let observed = Mutex::new(0);
        let (response, ()) = tokio::join!(
            forward_turn(&turn, &cancellation, &sink, |_| *observed
                .lock()
                .unwrap() += 1),
            async {
                for event in [usage(3), finished(StopReason::EndTurn)] {
                    tokio::task::yield_now().await;
                    turn.push(event);
                }
            }
        );
        assert_eq!(response, RunTurnResponse::stopped(StopReason::EndTurn));
        assert_eq!(taken.lock().unwrap().len(), 2);
        assert_eq!(*observed.lock().unwrap(), 2);
        assert!(!turn.is_cancelled());
    }

    #[tokio::test]
    async fn a_cancelled_turn_reports_the_usage_its_worker_ends_with() {
        let turn = TurnState::default();
        let (sink, taken) = host(usize::MAX);
        let cancellation = ServiceCancellation::default();
        let (response, ()) =
            tokio::join!(forward_turn(&turn, &cancellation, &sink, |_| {}), async {
                tokio::task::yield_now().await;
                cancellation.cancel();
                turn.cancelled().await;
                turn.push(usage(7));
                turn.push(finished(StopReason::Cancelled));
            });
        assert_eq!(response.stop_reason, Some(StopReason::Cancelled));
        assert_eq!(response.final_usage.unwrap().total_tokens, Some(7));
        assert_eq!(*taken.lock().unwrap(), []);
    }

    #[tokio::test]
    async fn usage_the_host_refused_is_reported_in_the_response() {
        let turn = TurnState::default();
        turn.push(ProviderTurnEvent::TurnStarted);
        turn.push(usage(5));
        turn.push(finished(StopReason::EndTurn));
        let (sink, _) = host(1);
        let response = forward_turn(&turn, &ServiceCancellation::default(), &sink, |_| {}).await;
        assert!(turn.is_cancelled());
        assert_eq!(response.stop_reason, Some(StopReason::Cancelled));
        assert_eq!(response.final_usage.unwrap().total_tokens, Some(5));
    }
}
