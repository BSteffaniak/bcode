//! Live change detection for trigger polls: one watcher per worktree, shared by every
//! binding on it, built on `bcode_git_live`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bcode_git::Repository;
use bcode_git_live::scan::ScannerKind;
use bcode_git_live::source::SourceKind;
use bcode_git_live::{EngineConfig, Hub};

/// A watcher nobody polled for this long is stopped at the next [`Watchers::watch`].
const IDLE: Duration = Duration::from_secs(600);

/// Counts change reports for one worktree and wakes polls waiting for the next one.
#[derive(Debug, Default)]
pub struct Changes {
    generation: Mutex<u64>,
    changed: Condvar,
}

impl Changes {
    /// How many changes were reported so far.
    #[must_use]
    pub fn generation(&self) -> u64 {
        *self
            .generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn bump(&self) {
        *self
            .generation
            .lock()
            .unwrap_or_else(PoisonError::into_inner) += 1;
        self.changed.notify_all();
    }

    /// Block until a change after `seen` is reported or `wait` passes.
    pub fn wait_past(&self, seen: u64, wait: Duration) {
        drop(
            self.changed
                .wait_timeout_while(
                    self.generation
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner),
                    wait,
                    |generation| *generation <= seen,
                )
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
}

struct Watch {
    _hub: Hub,
    changes: Arc<Changes>,
    last_used: Instant,
}

/// The live watchers trigger polls share, one per worktree.
#[derive(Default)]
pub struct Watchers {
    watches: Mutex<BTreeMap<PathBuf, Watch>>,
}

impl std::fmt::Debug for Watchers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let roots: Vec<PathBuf> = self
            .watches
            .lock()
            .map(|watches| watches.keys().cloned().collect())
            .unwrap_or_default();
        f.debug_struct("Watchers").field("roots", &roots).finish()
    }
}

impl Watchers {
    /// The change counter of `repo`'s worktree, starting a watcher on first use. Each call also
    /// stops the watchers unused for a while.
    pub fn watch(&self, repo: &Repository) -> Arc<Changes> {
        let mut watches = self.watches.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        watches.retain(|_, watch| now.duration_since(watch.last_used) < IDLE);
        let watch = watches
            .entry(repo.root().to_owned())
            .or_insert_with(|| start(repo));
        watch.last_used = now;
        let changes = Arc::clone(&watch.changes);
        drop(watches);
        changes
    }
}

fn start(repo: &Repository) -> Watch {
    let changes = Arc::new(Changes::default());
    let hub = Hub::start(repo, ScannerKind::Plain, Some(SourceKind::Auto));
    let reported = Arc::clone(&changes);
    hub.subscribe(
        repo,
        EngineConfig::default(),
        Arc::new(move |update| {
            if update.metadata || update.files || update.primary.is_some() {
                reported.bump();
            }
        }),
    );
    Watch {
        _hub: hub,
        changes,
        last_used: Instant::now(),
    }
}
