//! Scoped SIGTERM and SIGINT notification for the blocking service loop.
use crate::{Error, Result};
use rustix::event::{PollFd, PollFlags, poll};
use std::os::unix::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};

/// Watches for a request to end the process while this value lives.
///
/// The process keeps ignoring the signals' default action after the value is dropped.
pub(super) struct Termination {
    /// Reaches its end once a signal arrives; nothing is ever written to it.
    requested: UnixStream,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Termination {
    /// Register the signals before any resource is claimed that they must release.
    ///
    /// # Errors
    /// Returns a backend error if signal handling cannot be initialized, or an IO error if
    /// the notification socket or the listener thread cannot be created.
    pub(super) fn new() -> Result<Self> {
        let failed = |_| Error::Backend("could not initialize signal handling".into());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(failed)?;
        let (mut terminate, mut interrupt) = {
            let _context = runtime.enter();
            (
                signal(SignalKind::terminate()).map_err(failed)?,
                signal(SignalKind::interrupt()).map_err(failed)?,
            )
        };
        let (requested, notify) = UnixStream::pair()?;
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("vox-signals".into())
            .spawn(move || {
                runtime.block_on(async move {
                    tokio::select! {
                        _ = terminate.recv() => {}
                        _ = interrupt.recv() => {}
                        _ = stopped => {}
                    }
                });
                // Closing this end wakes the service loop, also if this thread panics.
                drop(notify);
            })?;
        Ok(Self {
            requested,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    /// Block until `listener` may have a connection; `false` once the process must end.
    ///
    /// # Errors
    /// Returns an IO error if waiting fails.
    pub(super) fn wait_for_connection(&self, listener: &UnixListener) -> Result<bool> {
        let mut ready = [
            PollFd::new(&self.requested, PollFlags::IN),
            PollFd::new(listener, PollFlags::IN),
        ];
        loop {
            match poll(&mut ready, None) {
                Ok(_) => return Ok(ready[0].revents().is_empty()),
                Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(std::io::Error::from(error).into()),
            }
        }
    }
}

impl Drop for Termination {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
