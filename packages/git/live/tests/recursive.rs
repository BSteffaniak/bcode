//! Changing what a recursive source watches never loses events in trees it already watches.
//!
//! The source promises that every change is reported, or its loss is (as a rescan). It does
//! not promise how soon: that is up to the operating system. So these tests do not judge by
//! the time events take. After the last change they write a marker; a tree's events arrive
//! in order, so whatever was not reported before the marker is lost.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use bcode_git_live::source::{
    ChangeSource, EventSink, RecursiveSource, SourceEvent, WatchKind, WatchTarget,
};

fn target(path: &Path) -> WatchTarget {
    WatchTarget {
        path: path.to_owned(),
        kind: WatchKind::GitDir,
    }
}

/// Longest wait for a marker: only a system that stopped delivering events altogether takes
/// this long, which is not what these tests are about (see `tests/guard.rs`).
const STOPPED: Duration = Duration::from_secs(60);

/// Take events up to the one that names `marker`: the paths reported before it, and whether
/// events in `tree` were reported as lost.
fn until_marker(
    events: &mpsc::Receiver<SourceEvent>,
    tree: &Path,
    marker: &Path,
) -> (BTreeSet<PathBuf>, bool) {
    let mut reported = BTreeSet::new();
    let mut rescan = false;
    let deadline = Instant::now() + STOPPED;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(SourceEvent::Changed(paths)) => {
                let last = paths.iter().any(|path| path == marker);
                reported.extend(paths);
                if last {
                    return (reported, rescan);
                }
            }
            // The marker may be among the events lost, so the wait ends here too.
            Ok(SourceEvent::Rescan(path))
                if path.as_deref().is_none_or(|path| tree.starts_with(path)) =>
            {
                rescan = true;
                if marker.exists() {
                    return (reported, rescan);
                }
            }
            Ok(SourceEvent::Degraded(message)) => panic!("watching failed: {message}"),
            Ok(_) => {}
            Err(_) => panic!("the system delivers no events: {} seen", reported.len()),
        }
    }
}

/// Files written into one watched tree for a while, with other trees watched and let go
/// meanwhile when `churn` holds, that the source reported neither as changed nor as lost.
fn unreported(churn: bool) -> (usize, Option<PathBuf>, usize) {
    let root = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(root.path()).unwrap();
    let watched = root.join("watched");
    std::fs::create_dir(&watched).unwrap();
    let others: Vec<PathBuf> = (0..8)
        .map(|index| {
            let other = root.join(format!("other-{index}"));
            std::fs::create_dir(&other).unwrap();
            other
        })
        .collect();

    let (sender, events) = mpsc::channel();
    let sink: EventSink = Arc::new(move |event| {
        let _ = sender.send(event);
    });
    let mut source = RecursiveSource::new(sink).unwrap();
    source.watch(&target(&watched)).unwrap();
    // Wait until the watch delivers.
    let ready = watched.join("ready");
    std::fs::write(&ready, "").unwrap();
    until_marker(&events, &watched, &ready);

    let writing = Arc::new(AtomicBool::new(true));
    let writer = {
        let writing = writing.clone();
        let watched = watched.clone();
        std::thread::spawn(move || {
            let mut written = Vec::new();
            while writing.load(Ordering::SeqCst) {
                let file = watched.join(format!("{}.txt", written.len()));
                std::fs::write(&file, "x").unwrap();
                written.push(file);
                std::thread::sleep(Duration::from_millis(1));
            }
            written
        })
    };
    let until = Instant::now() + Duration::from_secs(1);
    while Instant::now() < until {
        if churn {
            for other in &others {
                source.watch(&target(other)).unwrap();
            }
            for other in &others {
                source.unwatch(other).unwrap();
            }
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    writing.store(false, Ordering::SeqCst);
    let written = writer.join().unwrap();

    let marker = watched.join("marker");
    std::fs::write(&marker, "").unwrap();
    let (reported, rescan) = until_marker(&events, &watched, &marker);
    let missing: Vec<&PathBuf> = written
        .iter()
        .filter(|path| !rescan && !reported.contains(*path))
        .collect();
    (
        missing.len(),
        missing.first().copied().cloned(),
        written.len(),
    )
}

#[test]
fn files_in_a_watched_tree_are_all_reported() {
    let (missing, first, written) = unreported(false);
    assert_eq!(
        missing, 0,
        "{missing} of {written} never reported, first {first:?}"
    );
}

#[test]
fn watching_and_unwatching_other_trees_loses_no_events() {
    let (missing, first, written) = unreported(true);
    assert_eq!(
        missing, 0,
        "{missing} of {written} never reported, first {first:?}"
    );
}

/// A tree let go is no longer watched once `unwatch` returns: its native watcher is back with
/// the operating system, which allows a user only so many (128 inotify instances by default).
#[test]
fn trees_let_go_leave_no_native_watchers_behind() {
    let root = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(root.path()).unwrap();
    let mut source = RecursiveSource::new(Arc::new(|_| {})).unwrap();
    for round in 0..500 {
        if let Err(error) = source.watch(&target(&root)) {
            panic!("round {round}: {error}");
        }
        source.unwatch(&root).unwrap();
    }
}

/// A tree watched through another's watch gets its own when the other is let go. When that
/// cannot start, the source says so and can be asked to try again.
#[test]
fn a_tree_that_loses_its_cover_is_missing_until_restored() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let (outer, away) = (root.join("outer"), root.join("away"));
    let inner = outer.join("inner");
    std::fs::create_dir_all(&inner).unwrap();
    let (sender, events) = mpsc::channel();
    let mut source = RecursiveSource::new(Arc::new(move |event| {
        let _ = sender.send(event);
    }))
    .unwrap();
    source.watch(&target(&outer)).unwrap();
    source.watch(&target(&inner)).unwrap();

    std::fs::rename(&inner, &away).unwrap();
    assert!(source.unwatch(&outer).is_err());
    assert!(source.restore().is_err());
    std::fs::rename(&away, &inner).unwrap();
    source.restore().unwrap();
    let file = inner.join("file");
    std::fs::write(&file, "").unwrap();
    until_marker(&events, &inner, &file);
}
