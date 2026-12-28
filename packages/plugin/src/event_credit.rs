//! The consumer's credit window over one streaming invocation's events.
//!
//! A provider emits an event only once the consumer holds credit for it: while the window is
//! full, emitting waits (a bundled provider parks its thread, a dynamic library's guest lends its
//! waker through the stream's `emit_ready` port), and the consumer returns credit as it takes
//! each event. Events therefore never queue beyond the window, and none are dropped. Closing the
//! window (the consumer finished, cancelled or went away) ends every wait with an error.

use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

use tokio::sync::mpsc;

/// Whether an invocation's consumer holds credit for its next event: `Pending` (waking the
/// context later) while its window is full, an error once the stream ended.
pub type EventReadiness = Arc<dyn Fn(&mut Context<'_>) -> Poll<Result<(), String>> + Send + Sync>;

/// Events a consumer may hold undelivered.
pub const MAX_WINDOW_EVENTS: usize = 256;
/// Encoded bytes a consumer may hold undelivered. One event larger than this is still admitted
/// when the window is otherwise empty.
pub const MAX_WINDOW_BYTES: usize = 1024 * 1024;

#[derive(Debug, Default)]
struct Window {
    events: usize,
    bytes: usize,
    closed: bool,
    waiter: Option<Waker>,
}

/// Shared credit window of one invocation's event stream.
#[derive(Debug, Clone, Default)]
struct EventCredit(Arc<Mutex<Window>>);

impl EventCredit {
    fn window(&self) -> std::sync::MutexGuard<'_, Window> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn poll_ready(&self, cx: &Context<'_>) -> Poll<Result<(), String>> {
        let mut window = self.window();
        if window.closed {
            return Poll::Ready(Err("invocation event stream closed".to_owned()));
        }
        if window.events < MAX_WINDOW_EVENTS && window.bytes < MAX_WINDOW_BYTES {
            return Poll::Ready(Ok(()));
        }
        window.waiter = Some(cx.waker().clone());
        Poll::Pending
    }

    fn deliver(&self, bytes: usize) {
        let mut window = self.window();
        window.events = window.events.saturating_add(1);
        window.bytes = window.bytes.saturating_add(bytes);
    }

    fn take(&self, bytes: usize) {
        let waiter = {
            let mut window = self.window();
            window.events = window.events.saturating_sub(1);
            window.bytes = window.bytes.saturating_sub(bytes);
            window.waiter.take()
        };
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }

    fn close(&self) {
        let waiter = {
            let mut window = self.window();
            window.closed = true;
            window.waiter.take()
        };
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    }
}

/// A streaming invocation's event channel, bounded by its consumer's credit window.
pub fn event_channel() -> (EventSender, EventReceiver) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let credit = EventCredit::default();
    (
        EventSender {
            sender,
            credit: credit.clone(),
        },
        EventReceiver { receiver, credit },
    )
}

/// The producer's end: emitters wait on [`Self::readiness`] before each [`Self::send`].
#[derive(Debug, Clone)]
pub struct EventSender {
    sender: mpsc::UnboundedSender<Vec<u8>>,
    credit: EventCredit,
}

impl EventSender {
    /// Hand one event to the consumer, charging it against the window.
    pub fn send(&self, payload: Vec<u8>) -> Result<(), mpsc::error::SendError<Vec<u8>>> {
        let bytes = payload.len();
        self.sender.send(payload)?;
        self.credit.deliver(bytes);
        Ok(())
    }

    /// Whether the consumer holds credit for the next event.
    pub fn readiness(&self) -> EventReadiness {
        let credit = self.credit.clone();
        Arc::new(move |cx| credit.poll_ready(cx))
    }
}

/// The consumer's end: taking an event returns its credit; closing or dropping it ends the
/// stream for the producer.
#[derive(Debug)]
pub struct EventReceiver {
    receiver: mpsc::UnboundedReceiver<Vec<u8>>,
    credit: EventCredit,
}

impl EventReceiver {
    pub fn try_recv(&mut self) -> Result<Vec<u8>, mpsc::error::TryRecvError> {
        let payload = self.receiver.try_recv()?;
        self.credit.take(payload.len());
        Ok(payload)
    }

    pub async fn recv(&mut self) -> Option<Vec<u8>> {
        let payload = self.receiver.recv().await?;
        self.credit.take(payload.len());
        Some(payload)
    }

    pub fn close(&mut self) {
        self.credit.close();
        self.receiver.close();
    }
}

impl Drop for EventReceiver {
    fn drop(&mut self) {
        self.credit.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn poll(sender: &EventSender) -> Poll<Result<(), String>> {
        sender.readiness()(&mut Context::from_waker(Waker::noop()))
    }

    #[tokio::test]
    async fn a_full_window_waits_until_the_consumer_takes_an_event() {
        let (sender, mut receiver) = event_channel();
        for _ in 0..MAX_WINDOW_EVENTS {
            assert_eq!(poll(&sender), Poll::Ready(Ok(())));
            sender.send(vec![0]).unwrap();
        }
        assert_eq!(poll(&sender), Poll::Pending);
        assert_eq!(receiver.recv().await, Some(vec![0]));
        assert_eq!(poll(&sender), Poll::Ready(Ok(())));
    }

    #[test]
    fn the_byte_bound_admits_one_oversized_event_into_an_empty_window() {
        let (sender, mut receiver) = event_channel();
        assert_eq!(poll(&sender), Poll::Ready(Ok(())));
        sender.send(vec![0; MAX_WINDOW_BYTES + 1]).unwrap();
        assert_eq!(poll(&sender), Poll::Pending);
        assert_eq!(receiver.try_recv().unwrap().len(), MAX_WINDOW_BYTES + 1);
        assert_eq!(poll(&sender), Poll::Ready(Ok(())));
    }

    #[test]
    fn closing_or_dropping_the_consumer_ends_the_wait() {
        struct Flag(std::sync::atomic::AtomicBool);
        impl std::task::Wake for Flag {
            fn wake(self: Arc<Self>) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        for close in [true, false] {
            let (sender, mut receiver) = event_channel();
            sender.send(vec![0; MAX_WINDOW_BYTES]).unwrap();
            let flag = Arc::new(Flag(std::sync::atomic::AtomicBool::new(false)));
            let waker = Waker::from(Arc::clone(&flag));
            assert_eq!(
                sender.readiness()(&mut Context::from_waker(&waker)),
                Poll::Pending
            );
            if close {
                receiver.close();
            } else {
                drop(receiver);
            }
            assert!(flag.0.load(std::sync::atomic::Ordering::SeqCst));
            assert!(matches!(poll(&sender), Poll::Ready(Err(_))));
        }
    }
}
