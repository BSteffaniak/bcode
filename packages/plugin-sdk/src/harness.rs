//! The harness services on the shared author API.
//!
//! A harness plugin declares `harness/v1` like any service and provides its generated trait
//! through [`harness_provider!`](crate::harness_provider): every operation carries the same
//! request envelope, so one handler serves them all. The host remains responsible for
//! admission, credential delivery and ownership fencing.

pub use bcode_harness_models::*;
use bmux_plugin_sdk::author;
use std::{collections::VecDeque, task::Poll};

/// Refuse a request that is not a valid `operation` addressed to `plugin_id`.
///
/// Every harness operation carries the same envelope, whose kind names its operation; the
/// generated contract cannot express that they agree.
///
/// # Errors
/// Returns the secret-safe `invalid_request` service error for an oversized or invalid request,
/// an operation mismatch, or a request addressed to another plugin.
pub fn admit_harness_request(
    request: &HarnessRequest,
    operation: HarnessOperation,
    plugin_id: &str,
) -> author::Result<()> {
    if request.validate().is_err()
        || request.kind.operation() != operation
        || request.instance.plugin_id != plugin_id
    {
        return Err(author::Error::service(
            "invalid_request",
            "Harness contract or operation mismatch",
        ));
    }
    Ok(())
}

/// Bounded memory of the mutations a harness was asked for, so that a retry is not sent again.
///
/// A mutation is open until its outcome is known. A new one takes the place of the oldest settled
/// one once the memory is full; an open one is never dropped.
#[derive(Debug)]
pub struct RetryMemory<T> {
    /// Oldest first. Few enough that a search costs nothing.
    entries: VecDeque<RetryEntry<T>>,
    capacity: usize,
}

#[derive(Debug)]
struct RetryEntry<T> {
    id: String,
    value: T,
    settled: bool,
}

impl<T> RetryMemory<T> {
    /// Remember at most `capacity` mutations.
    #[must_use]
    pub const fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            capacity,
        }
    }

    /// What is remembered of the mutation `id`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&T> {
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| &entry.value)
    }

    /// Remember `id` as open, before it is sent. Returns false, and remembers nothing, if every
    /// place is held by an open mutation: then it must not be sent.
    #[must_use]
    pub fn begin(&mut self, id: &str, value: T) -> bool {
        self.remember(id, value, false)
    }

    /// Remember the known outcome of `id`, begun or not. One that was not begun is not kept if
    /// every place is held by an open mutation.
    pub fn settle(&mut self, id: &str, value: T) {
        self.remember(id, value, true);
    }

    fn remember(&mut self, id: &str, value: T, settled: bool) -> bool {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.value = value;
            entry.settled = settled;
            return true;
        }
        if self.entries.len() >= self.capacity {
            let Some(oldest) = self.entries.iter().position(|entry| entry.settled) else {
                return false;
            };
            self.entries.remove(oldest);
        }
        self.entries.push_back(RetryEntry {
            id: id.to_owned(),
            value,
            settled,
        });
        true
    }
}

/// Tells held drains of one tool queue that the queue changed.
///
/// The queue keeps it beside its state and calls [`Self::notify`] under the queue's own lock
/// whenever a drain might now answer differently: a request was queued, or the binding ended.
/// Dropping the queue notifies too.
#[derive(Debug, Default)]
pub struct ToolQueueSignal(bmux_plugin_sdk::ServiceCancellation);

impl ToolQueueSignal {
    /// Wake every wait taken before now.
    pub fn notify(&mut self) {
        std::mem::take(&mut self.0).cancel();
    }

    /// Wait for the next change. Take it before looking at the queue, so that no change between
    /// the look and the wait is missed.
    #[must_use]
    pub fn wait(&self) -> ToolQueueWait {
        ToolQueueWait(self.0.waiter())
    }
}

impl Drop for ToolQueueSignal {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// A wait for one change of a tool queue; see [`ToolQueueSignal::wait`].
#[derive(Debug)]
pub struct ToolQueueWait(bmux_plugin_sdk::CancellationWaiter);

/// What one look at the tool queue found.
#[derive(Debug)]
pub enum ToolQueueAttempt {
    /// Answer the host now.
    Answer(ManagedToolQueueResponse),
    /// Nothing is queued: look again once the queue changes.
    Wait(ToolQueueWait),
}

impl ToolQueueAttempt {
    /// Answer with `response`, unless it is an empty drain the host lets the plugin hold for
    /// `wait_millis` and `changes`, taken before the look, announces the queue's next change.
    #[must_use]
    pub fn new(
        response: ManagedToolQueueResponse,
        wait_millis: u32,
        changes: Option<ToolQueueWait>,
    ) -> Self {
        match (&response, changes) {
            (ManagedToolQueueResponse::Requests { requests }, Some(changes))
                if requests.is_empty() && wait_millis > 0 =>
            {
                Self::Wait(changes)
            }
            _ => Self::Answer(response),
        }
    }
}

/// Serve a tool queue request the host may let the plugin hold: look with `attempt` until it has
/// an answer, waiting for queue changes in between. `attempt` must not leave the queue locked.
///
/// Answers without requests when `deadline` completes (the host's `wait_millis`) or the
/// invocation is cancelled.
///
/// # Errors
/// Returns the first error of `attempt`.
pub async fn hold_tool_queue_drain<E, F>(
    mut attempt: impl FnMut() -> F + Send,
    deadline: impl Future<Output = ()> + Send,
    cancellation: &bmux_plugin_sdk::ServiceCancellation,
) -> Result<ManagedToolQueueResponse, E>
where
    F: Future<Output = Result<ToolQueueAttempt, E>> + Send,
{
    let mut deadline = std::pin::pin!(deadline);
    let cancelled = cancellation.waiter();
    loop {
        let changed = match attempt().await? {
            ToolQueueAttempt::Answer(response) => return Ok(response),
            ToolQueueAttempt::Wait(ToolQueueWait(changed)) => changed,
        };
        let look_again = std::future::poll_fn(|cx| {
            if cancelled.poll_cancelled(cx).is_ready() {
                Poll::Ready(false)
            } else if changed.poll_cancelled(cx).is_ready() {
                Poll::Ready(true)
            } else {
                deadline.as_mut().poll(cx).map(|()| false)
            }
        })
        .await;
        if !look_again {
            return Ok(ManagedToolQueueResponse::Requests {
                requests: Vec::new(),
            });
        }
    }
}

/// Provide `harness/v1` through one inherent method:
/// `async fn serve(&self, cx: &Call, operation: HarnessOperation, request: HarnessRequest) ->
/// author::Result<HarnessServiceResponse>`.
#[macro_export]
macro_rules! harness_provider {
    ($plugin:ty, $serve:ident) => {
        $crate::harness_provider!(@operations $plugin, $serve,
            inspect => Inspect,
            open => Open,
            submit => Submit,
            observe => Observe,
            respond => Respond,
            interrupt => Interrupt,
            configure => Configure,
            close => Close,
            reconcile => Reconcile,
            auth_status => AuthStatus,
            auth_begin => AuthBegin,
            auth_continue => AuthContinue,
            auth_cancel => AuthCancel,
        );
    };
    (@operations $plugin:ty, $serve:ident, $($operation:ident => $variant:ident,)+) => {
        impl $crate::harness::contract::v1::Harness for $plugin {
            $(async fn $operation(
                &self,
                cx: &::bmux_plugin_sdk::author::Call,
                request: $crate::harness::HarnessRequest,
            ) -> ::bmux_plugin_sdk::author::Result<$crate::harness::HarnessServiceResponse> {
                self.$serve(cx, $crate::harness::HarnessOperation::$variant, request).await
            })+
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_memory_drops_the_oldest_settled_mutation_and_never_an_open_one() {
        let mut memory = RetryMemory::new(3);
        // Against the order of the IDs, which says nothing about age.
        assert!(memory.begin("9-open", 0));
        memory.settle("8", 1);
        assert!(memory.begin("7", 0));
        memory.settle("7", 2);
        memory.settle("1", 3);
        assert_eq!(memory.get("8"), None);
        assert_eq!(memory.get("7"), Some(&2));
        assert!(memory.begin("0", 0));
        assert_eq!(memory.get("7"), None);
        assert!(memory.begin("2", 0));
        assert_eq!(memory.get("1"), None);

        // Full of open ones: nothing more is taken until one of them is settled.
        assert!(!memory.begin("3", 0));
        assert_eq!(memory.get("3"), None);
        memory.settle("9-open", 4);
        assert_eq!(memory.get("9-open"), Some(&4));
        assert!(memory.begin("3", 0));
        assert_eq!(memory.get("9-open"), None);
        assert_eq!(memory.get("0"), Some(&0));
    }

    #[test]
    fn admission_refuses_foreign_mismatched_and_oversized_requests() {
        let request = HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "inspect-1".into(),
            instance: HarnessInstance {
                instance_id: "instance".into(),
                plugin_id: "plugin".into(),
                executable: "/native/bin".into(),
                config_namespace: "/native/config".into(),
                auth: HarnessAuthBinding {
                    provider_id: "provider".into(),
                    profile: "profile".into(),
                    credential_namespace: "namespace".into(),
                    custody: HarnessAuthCustody::NativeManaged,
                },
            },
            kind: HarnessRequestKind::Inspect,
        };
        let admit = |request: &HarnessRequest, operation, plugin| {
            admit_harness_request(request, operation, plugin).is_ok()
        };
        assert!(admit(&request, HarnessOperation::Inspect, "plugin"));
        assert!(!admit(&request, HarnessOperation::Open, "plugin"));
        assert!(!admit(&request, HarnessOperation::Inspect, "other"));
        let mut oversized = request.clone();
        oversized.request_id = "x".repeat(MAX_HARNESS_WIRE_BYTES);
        assert!(!admit(&oversized, HarnessOperation::Inspect, "plugin"));
        let mut future = request;
        future.schema_version = u16::MAX;
        assert!(!admit(&future, HarnessOperation::Inspect, "plugin"));
    }

    /// A queue as the plugins keep it: the signal lives beside what it announces.
    #[derive(Default)]
    struct Queue {
        changed: ToolQueueSignal,
        revoked: bool,
        looks: usize,
    }

    fn look(queue: &mut Queue) -> ToolQueueAttempt {
        let changes = queue.changed.wait();
        queue.looks += 1;
        let response = if queue.revoked {
            ManagedToolQueueResponse::Rejected
        } else {
            empty()
        };
        ToolQueueAttempt::new(response, 1, Some(changes))
    }

    const fn empty() -> ManagedToolQueueResponse {
        ManagedToolQueueResponse::Requests {
            requests: Vec::new(),
        }
    }

    fn poll<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    }

    #[test]
    fn a_held_drain_looks_again_only_when_the_queue_changes() {
        let queue = std::sync::Mutex::new(Queue::default());
        let cancellation = bmux_plugin_sdk::ServiceCancellation::default();
        let mut held = std::pin::pin!(hold_tool_queue_drain(
            || std::future::ready(Ok::<_, ()>(look(&mut queue.lock().unwrap()))),
            std::future::pending(),
            &cancellation,
        ));
        assert!(poll(held.as_mut()).is_pending());
        assert!(poll(held.as_mut()).is_pending());
        assert_eq!(queue.lock().unwrap().looks, 1);
        // A change that leaves nothing to answer keeps the drain held.
        queue.lock().unwrap().changed.notify();
        assert!(poll(held.as_mut()).is_pending());
        assert_eq!(queue.lock().unwrap().looks, 2);
        {
            let mut queue = queue.lock().unwrap();
            queue.revoked = true;
            queue.changed.notify();
        }
        assert_eq!(
            poll(held.as_mut()),
            Poll::Ready(Ok(ManagedToolQueueResponse::Rejected))
        );
    }

    #[test]
    fn a_change_between_the_look_and_the_wait_is_not_missed() {
        let mut queue = Queue::default();
        let cancellation = bmux_plugin_sdk::ServiceCancellation::default();
        let mut held = std::pin::pin!(hold_tool_queue_drain(
            || {
                let attempt = look(&mut queue);
                if !queue.revoked {
                    queue.revoked = true;
                    queue.changed.notify();
                }
                std::future::ready(Ok::<_, ()>(attempt))
            },
            std::future::pending(),
            &cancellation,
        ));
        assert_eq!(
            poll(held.as_mut()),
            Poll::Ready(Ok(ManagedToolQueueResponse::Rejected))
        );
    }

    #[test]
    fn a_held_drain_ends_empty_at_its_deadline_and_when_cancelled() {
        let mut queue = Queue::default();
        let cancellation = bmux_plugin_sdk::ServiceCancellation::default();
        let mut held = std::pin::pin!(hold_tool_queue_drain(
            || std::future::ready(Ok::<_, ()>(look(&mut queue))),
            std::future::ready(()),
            &cancellation,
        ));
        assert_eq!(poll(held.as_mut()), Poll::Ready(Ok(empty())));

        let mut queue = Queue::default();
        let mut held = std::pin::pin!(hold_tool_queue_drain(
            || std::future::ready(Ok::<_, ()>(look(&mut queue))),
            std::future::pending(),
            &cancellation,
        ));
        assert!(poll(held.as_mut()).is_pending());
        cancellation.cancel();
        assert_eq!(poll(held.as_mut()), Poll::Ready(Ok(empty())));
    }

    #[test]
    fn a_drain_that_may_not_wait_or_whose_queue_is_gone_is_answered() {
        let announced = |wait: &bmux_plugin_sdk::CancellationWaiter| {
            wait.poll_cancelled(&std::task::Context::from_waker(std::task::Waker::noop()))
                .is_ready()
        };
        let mut signal = ToolQueueSignal::default();
        let answered = |attempt| matches!(attempt, ToolQueueAttempt::Answer(_));
        assert!(answered(ToolQueueAttempt::new(
            empty(),
            0,
            Some(signal.wait())
        )));
        assert!(answered(ToolQueueAttempt::new(empty(), 1, None)));
        let ToolQueueAttempt::Wait(ToolQueueWait(ended)) =
            ToolQueueAttempt::new(empty(), 1, Some(signal.wait()))
        else {
            panic!("an empty drain may wait");
        };
        signal.notify();
        assert!(announced(&ended));
        let ToolQueueWait(ended) = signal.wait();
        drop(signal);
        assert!(announced(&ended));
    }
}
