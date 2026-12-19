//! Changing what a recursive source watches never loses events in trees it already watches.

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

/// Files written into one watched tree for a while, with other trees watched and let go
/// meanwhile when `churn` holds, that the source never reported.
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
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "the watch never delivered");
        if let Ok(SourceEvent::Changed(paths)) = events.recv_timeout(left)
            && paths.contains(&ready)
        {
            break;
        }
    }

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
                source.unwatch(other);
            }
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    writing.store(false, Ordering::SeqCst);
    let written = writer.join().unwrap();

    let mut missing: BTreeSet<PathBuf> = written.iter().cloned().collect();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !missing.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match events.recv_timeout(left) {
            Ok(SourceEvent::Changed(paths)) => {
                for path in paths {
                    missing.remove(&path);
                }
            }
            // Lost events reported as lost are not lost.
            Ok(SourceEvent::Rescan(None)) => missing.clear(),
            Ok(SourceEvent::Rescan(Some(path))) if watched.starts_with(&path) => missing.clear(),
            Ok(_) | Err(_) => {}
        }
    }
    (missing.len(), missing.first().cloned(), written.len())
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
