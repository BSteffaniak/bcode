//! The clock the review's time-dependent display reads: how long ago something happened
//! ("5m ago", "stack confirmed just now") and when a toast goes away.
//!
//! The system's clocks, except on a test thread that [`hold`]s them: there both stand still,
//! so how slowly a loaded machine runs the test cannot change a label between two frames or
//! expire a toast before the test reads it. Timestamps the review records keep the system's
//! clock; only what is shown about them is judged here.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[cfg(test)]
thread_local! {
    static HELD: std::cell::Cell<Option<(Instant, SystemTime)>> = const { std::cell::Cell::new(None) };
}

/// The monotonic instant toasts expire by.
#[must_use]
pub fn instant() -> Instant {
    #[cfg(test)]
    if let Some((instant, _)) = HELD.with(std::cell::Cell::get) {
        return instant;
    }
    Instant::now()
}

/// The wall-clock time labels are judged by.
#[must_use]
pub fn wall() -> SystemTime {
    #[cfg(test)]
    if let Some((_, wall)) = HELD.with(std::cell::Cell::get) {
        return wall;
    }
    SystemTime::now()
}

/// [`wall`] in milliseconds since the Unix epoch.
#[must_use]
pub fn wall_ms() -> u64 {
    wall()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| u64::try_from(since.as_millis()).ok())
        .unwrap_or(0)
}

/// Hold this thread's display clocks at the current time, unless they are held already:
/// everything recorded from then on happened "just now", and no toast expires.
#[cfg(test)]
pub fn hold() {
    HELD.with(|held| {
        if held.get().is_none() {
            held.set(Some((Instant::now(), SystemTime::now())));
        }
    });
}
