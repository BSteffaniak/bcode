//! Live state follows real repositories through real filesystem events.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use bcode_git::models::{ChangeKind, LineStats, StatusEntry};
use bcode_git::{CommandLog, Repository};
use bcode_git_live::source::SourceKind;
use bcode_git_live::{
    CountsMode, EngineConfig, EngineStats, LineCounts, LiveUpdate, LocalSession, WorktreeSnapshot,
};
use tempfile::TempDir;

const SOURCES: [SourceKind; 2] = [SourceKind::Recursive, SourceKind::Pruned];

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn repository() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    git(path, &["init", "--quiet", "--initial-branch", "main"]);
    git(path, &["config", "user.email", "test@example.com"]);
    git(path, &["config", "user.name", "Test"]);
    git(path, &["config", "commit.gpgsign", "false"]);
    std::fs::write(path.join("a.txt"), "1\n").unwrap();
    git(path, &["add", "--all"]);
    git(path, &["commit", "--quiet", "-m", "init"]);
    dir
}

/// A running session and everything it has reported.
struct Live {
    session: LocalSession,
    updates: mpsc::Receiver<LiveUpdate>,
    primary: Option<WorktreeSnapshot>,
    totals: BTreeMap<PathBuf, (Option<String>, LineStats)>,
    stats: EngineStats,
    received: usize,
    /// Updates that reported changed metadata.
    metadata: usize,
}

impl Live {
    fn start(path: &Path, config: EngineConfig, source: SourceKind) -> Self {
        let repo = Repository::discover(path, CommandLog::default()).unwrap();
        Self::start_repository(&repo, config, source)
    }

    fn start_repository(repo: &Repository, config: EngineConfig, source: SourceKind) -> Self {
        let (sender, updates) = mpsc::channel();
        let session = LocalSession::start(
            repo,
            config,
            Some(source),
            std::sync::Arc::new(move |update| {
                let _ = sender.send(update);
            }),
        );
        let mut live = Self {
            session,
            updates,
            primary: None,
            totals: BTreeMap::new(),
            stats: EngineStats::default(),
            received: 0,
            metadata: 0,
        };
        live.wait("the first scan", |live| live.primary.is_some());
        live
    }

    fn take(&mut self, update: LiveUpdate) {
        assert!(update.errors.is_empty(), "{:?}", update.errors);
        self.received += 1;
        self.metadata += usize::from(update.metadata);
        self.stats = update.stats;
        if update.primary.is_some() {
            self.primary = update.primary;
        }
        for (root, (head, total)) in update.totals {
            self.totals.insert(canonical(&root), (head, total.total));
        }
    }

    /// Apply updates until `done` holds (at most ten seconds).
    fn wait(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(self) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for {what}");
            if let Ok(update) = self.updates.recv_timeout(left) {
                self.take(update);
            }
        }
    }

    /// Apply whatever arrives within `period`; how many updates that was.
    fn quiet(&mut self, period: Duration) -> usize {
        let before = self.received;
        let deadline = Instant::now() + period;
        while let Ok(update) = self
            .updates
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            self.take(update);
        }
        self.received - before
    }

    fn entry(&self, path: &str) -> Option<&StatusEntry> {
        self.primary
            .as_ref()?
            .status
            .entries
            .iter()
            .find(|entry| entry.path == path)
    }

    fn count(&self, path: &str) -> Option<LineStats> {
        match &self.primary.as_ref()?.counts {
            LineCounts::Total(total) => total.get(path).copied(),
            _ => None,
        }
    }

    fn total(&self, root: &Path) -> Option<LineStats> {
        self.totals.get(&canonical(root)).map(|(_, total)| *total)
    }
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

fn counting() -> EngineConfig {
    EngineConfig {
        counts: CountsMode::Total,
        ..EngineConfig::default()
    }
}

#[test]
fn edits_are_checked_by_path_without_rescanning() {
    for source in SOURCES {
        let repo = repository();
        let mut live = Live::start(repo.path(), counting(), source);
        assert_eq!(live.stats.full_scans, 1, "{source:?}");

        std::fs::write(repo.path().join("a.txt"), "1\n2\n").unwrap();
        live.wait("the edit", |live| {
            live.count("a.txt") == Some(LineStats::text(1, 0))
        });
        std::fs::write(repo.path().join("new.txt"), "x\ny\n").unwrap();
        live.wait("the new file", |live| {
            live.count("new.txt") == Some(LineStats::text(2, 0))
        });
        assert!(live.entry("new.txt").is_some_and(StatusEntry::is_untracked));
        // Lock files are only git's own business inside its directory.
        std::fs::write(repo.path().join("Cargo.lock"), "lock\n").unwrap();
        live.wait("the lock file", |live| live.entry("Cargo.lock").is_some());
        assert_eq!(live.stats.full_scans, 1, "{source:?}");
        assert!(live.stats.path_checks >= 3, "{source:?}");
    }
}

#[test]
fn ignored_paths_cost_nothing() {
    for source in SOURCES {
        let repo = repository();
        std::fs::write(repo.path().join(".gitignore"), "target/\n").unwrap();
        let mut live = Live::start(repo.path(), counting(), source);
        let checks = live.stats.path_checks;

        std::fs::create_dir_all(repo.path().join("target/debug")).unwrap();
        for index in 0..20 {
            std::fs::write(repo.path().join(format!("target/debug/{index}.o")), "x").unwrap();
        }
        assert_eq!(live.quiet(Duration::from_millis(400)), 0, "{source:?}");

        std::fs::write(repo.path().join("a.txt"), "2\n").unwrap();
        live.wait("the edit", |live| live.entry("a.txt").is_some());
        assert_eq!(live.stats.path_checks, checks + 1, "{source:?}");
        assert_eq!(live.stats.full_scans, 1, "{source:?}");
    }
}

#[test]
fn reading_files_is_no_change() {
    for source in SOURCES {
        let repo = repository();
        let path = repo.path();
        std::fs::write(path.join(".gitignore"), "target/\n").unwrap();
        std::fs::create_dir_all(path.join("src/nested")).unwrap();
        std::fs::write(path.join("src/nested/lib.rs"), "fn main() {}\n").unwrap();
        git(path, &["add", "--all"]);
        git(path, &["commit", "--quiet", "-m", "tree"]);
        let mut live = Live::start(path, counting(), source);
        let checks = live.stats.path_checks;
        let walks = live.stats.watch_walks;
        // Reads (by editors, git, or the watcher's own ignore rules) must not turn into work.
        for _ in 0..200 {
            let _ = std::fs::read_to_string(path.join(".gitignore")).unwrap();
            let _ = std::fs::read_dir(path.join("src/nested")).unwrap().count();
            let _ = std::fs::read_to_string(path.join("src/nested/lib.rs")).unwrap();
        }
        git(path, &["status", "--porcelain"]);
        assert_eq!(live.quiet(Duration::from_millis(400)), 0, "{source:?}");
        std::fs::write(
            path.join("src/nested/lib.rs"),
            "fn main() {}\nfn more() {}\n",
        )
        .unwrap();
        live.wait("the edit", |live| {
            live.count("src/nested/lib.rs") == Some(LineStats::text(1, 0))
        });
        assert_eq!(live.stats.path_checks, checks + 1, "{source:?}");
        assert_eq!(live.stats.watch_walks, walks, "{source:?}");
    }
}

#[test]
fn staging_and_committing_follow_the_index_and_head() {
    for source in SOURCES {
        let repo = repository();
        let path = repo.path();
        let mut live = Live::start(path, counting(), source);

        std::fs::write(path.join("a.txt"), "1\n2\n").unwrap();
        live.wait("the edit", |live| {
            live.entry("a.txt")
                .is_some_and(|entry| entry.worktree == ChangeKind::Modified)
        });
        git(path, &["add", "a.txt"]);
        live.wait("staging", |live| {
            live.entry("a.txt").is_some_and(|entry| {
                entry.index == ChangeKind::Modified && entry.worktree == ChangeKind::Unmodified
            })
        });
        let before = live.primary.as_ref().unwrap().head.clone();
        git(path, &["commit", "--quiet", "-m", "second"]);
        live.wait("the commit", |live| {
            let primary = live.primary.as_ref().unwrap();
            primary.status.entries.is_empty() && primary.head != before
        });
        // Unstaging through the index alone is seen too.
        std::fs::write(path.join("b.txt"), "b\n").unwrap();
        git(path, &["add", "b.txt"]);
        live.wait("the staged file", |live| {
            live.entry("b.txt")
                .is_some_and(|entry| entry.index == ChangeKind::Added)
        });
        git(path, &["rm", "--cached", "--quiet", "b.txt"]);
        live.wait("the unstaged file", |live| {
            live.entry("b.txt").is_some_and(StatusEntry::is_untracked)
        });
        assert_eq!(live.stats.full_scans, 1, "{source:?}");
    }
}

/// A git executable that, the first time it runs a `git status` whose arguments match the
/// shell pattern `status`, after `armed` is created, runs `before` just before it and
/// `after` just after it, as another git command racing live state would. Returns the
/// executable and the file arming it.
#[cfg(unix)]
fn racing_git(dir: &Path, status: &str, before: &str, after: &str) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let armed = dir.join("armed");
    let output = dir.join("status-output");
    let program = dir.join("git");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
             {status})\n\
             \x20 if rm '{armed}' 2>/dev/null; then\n\
             \x20   {before} || exit 1\n\
             \x20   git \"$@\" > '{output}'; code=$?\n\
             \x20   {after} || exit 1\n\
             \x20   cat '{output}'; exit $code\n\
             \x20 fi;;\n\
             esac\n\
             exec git \"$@\"\n",
            armed = armed.display(),
            output = output.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    (program, armed)
}

/// Staged by `racing_git` around a status read, then unstaged again.
#[cfg(unix)]
const STAGE_AROUND: (&str, &str) = ("git add b.txt", "git rm --cached --quiet b.txt");

#[cfg(unix)]
#[test]
fn index_writes_around_a_path_check_are_checked_again() {
    for source in SOURCES {
        let repo = repository();
        let path = repo.path();
        let tools = tempfile::tempdir().unwrap();
        let (program, armed) = racing_git(
            tools.path(),
            "*status*' -- b.txt'",
            STAGE_AROUND.0,
            STAGE_AROUND.1,
        );
        let racing = Repository::discover(path, CommandLog::default())
            .unwrap()
            .with_program(&program);
        let mut live = Live::start_repository(&racing, counting(), source);

        // The check of the new file reads the index as it was, then a status that sees it
        // staged; the index is back as it was before the next event comes.
        std::fs::write(&armed, "").unwrap();
        std::fs::write(path.join("b.txt"), "b\n").unwrap();
        live.wait("the status that saw it staged", |live| {
            live.entry("b.txt")
                .is_some_and(|entry| entry.index == ChangeKind::Added)
        });
        assert!(!armed.exists(), "{source:?}");
        live.wait("the unstaged file", |live| {
            live.entry("b.txt").is_some_and(StatusEntry::is_untracked)
        });
        assert_eq!(live.stats.full_scans, 1, "{source:?}");
    }
}

#[cfg(unix)]
#[test]
fn index_writes_around_a_full_scan_are_checked_again() {
    for source in SOURCES {
        let repo = repository();
        let path = repo.path();
        std::fs::write(path.join("b.txt"), "b\n").unwrap();
        let tools = tempfile::tempdir().unwrap();
        let (program, armed) =
            racing_git(tools.path(), "*' status '*", STAGE_AROUND.0, STAGE_AROUND.1);
        let racing = Repository::discover(path, CommandLog::default())
            .unwrap()
            .with_program(&program);
        std::fs::write(&armed, "").unwrap();
        let mut live = Live::start_repository(&racing, counting(), source);
        assert!(!armed.exists(), "{source:?}");
        assert!(
            live.entry("b.txt")
                .is_some_and(|entry| entry.index == ChangeKind::Added),
            "{source:?}: the scan saw it staged"
        );
        live.wait("the unstaged file", |live| {
            live.entry("b.txt").is_some_and(StatusEntry::is_untracked)
        });
    }
}

#[cfg(unix)]
#[test]
fn head_moves_around_a_path_check_are_checked_again() {
    for source in SOURCES {
        let repo = repository();
        let path = repo.path();
        // A commit `HEAD` visits while a status runs, then leaves again.
        std::fs::write(path.join("a.txt"), "1\n2\n").unwrap();
        git(path, &["commit", "--quiet", "-am", "visited"]);
        let visited = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(path)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let visited = visited.trim();
        git(path, &["reset", "--quiet", "--soft", "HEAD~1"]);
        git(path, &["reset", "--quiet"]);
        let tools = tempfile::tempdir().unwrap();
        let (program, armed) = racing_git(
            tools.path(),
            "*status*' -- a.txt'",
            &format!("git update-ref refs/heads/main {visited}"),
            "git update-ref refs/heads/main HEAD~1",
        );
        let racing = Repository::discover(path, CommandLog::default())
            .unwrap()
            .with_program(&program);
        let mut live = Live::start_repository(&racing, counting(), source);
        let unstaged = |live: &Live| {
            live.entry("a.txt").is_some_and(|entry| {
                entry.index == ChangeKind::Unmodified && entry.worktree == ChangeKind::Modified
            })
        };
        assert!(unstaged(&live), "{source:?}");

        std::fs::write(&armed, "").unwrap();
        std::fs::write(path.join("a.txt"), "1\n2\n").unwrap();
        live.wait("the status measured against the visited commit", |live| {
            !unstaged(live)
        });
        assert!(!armed.exists(), "{source:?}");
        live.wait("the edit measured against HEAD again", unstaged);
        assert_eq!(live.stats.full_scans, 1, "{source:?}");
    }
}

#[test]
fn bursts_coalesce_into_few_narrowed_checks() {
    for source in SOURCES {
        let repo = repository();
        let mut live = Live::start(repo.path(), counting(), source);
        let generated = repo.path().join("generated");
        std::fs::create_dir(&generated).unwrap();
        for index in 0..400 {
            std::fs::write(generated.join(format!("{index}.txt")), "x\n").unwrap();
        }
        live.wait("every file", |live| {
            live.primary.as_ref().unwrap().status.entries.len() == 400
        });
        assert!(live.received < 40, "{source:?}: {} updates", live.received);
        assert_eq!(live.stats.full_scans, 1, "{source:?}");
    }
}

#[test]
fn new_directories_are_followed() {
    for source in SOURCES {
        let repo = repository();
        let mut live = Live::start(repo.path(), counting(), source);
        let nested = repo.path().join("one/two");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("first.txt"), "1\n").unwrap();
        live.wait("the first file", |live| {
            live.entry("one/two/first.txt").is_some()
        });
        // Later files in the new directory are seen through its own watch.
        live.quiet(Duration::from_millis(100));
        std::fs::write(nested.join("second.txt"), "1\n").unwrap();
        live.wait("the second file", |live| {
            live.entry("one/two/second.txt").is_some()
        });
    }
}

#[test]
fn ignore_rule_changes_update_untracked_files() {
    for source in SOURCES {
        let repo = repository();
        std::fs::write(repo.path().join("notes.tmp"), "x\n").unwrap();
        let mut live = Live::start(repo.path(), counting(), source);
        assert!(live.entry("notes.tmp").is_some());

        std::fs::write(repo.path().join(".gitignore"), "*.tmp\n").unwrap();
        live.wait("the ignored file to go", |live| {
            live.entry("notes.tmp").is_none() && live.entry(".gitignore").is_some()
        });
        std::fs::write(repo.path().join(".gitignore"), "").unwrap();
        live.wait("the file to return", |live| {
            live.entry("notes.tmp").is_some()
        });
    }
}

#[test]
fn other_worktrees_report_their_totals() {
    for source in SOURCES {
        let repo = repository();
        let others = tempfile::tempdir().unwrap();
        let topic = others.path().join("topic");
        git(
            repo.path(),
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "topic",
                topic.to_str().unwrap(),
            ],
        );
        let config = EngineConfig {
            other_worktrees: true,
            ..counting()
        };
        let mut live = Live::start(repo.path(), config, source);
        live.wait("the other worktree", |live| live.total(&topic).is_some());

        std::fs::write(topic.join("a.txt"), "1\n2\n3\n").unwrap();
        live.wait("its edit", |live| {
            live.total(&topic) == Some(LineStats::text(2, 0))
        });
        std::fs::write(topic.join("a.txt"), "").unwrap();
        live.wait("its removal", |live| {
            live.total(&topic) == Some(LineStats::text(0, 1))
        });
        // Committing there moves its `HEAD` and empties its changes.
        git(&topic, &["commit", "--quiet", "-am", "empty"]);
        live.wait("its commit", |live| {
            live.total(&topic) == Some(LineStats::default())
        });
        assert_eq!(live.stats.full_scans, 2, "{source:?}");
    }
}

#[test]
fn a_clients_own_worktree_comes_before_the_others_are_scanned() {
    let repo = repository();
    let others = tempfile::tempdir().unwrap();
    let topics: Vec<PathBuf> = (0..3)
        .map(|index| {
            let topic = others.path().join(format!("topic-{index}"));
            git(
                repo.path(),
                &[
                    "worktree",
                    "add",
                    "--quiet",
                    "-b",
                    &format!("topic-{index}"),
                    topic.to_str().unwrap(),
                ],
            );
            topic
        })
        .collect();
    let config = EngineConfig {
        other_worktrees: true,
        ..counting()
    };
    let mut live = Live::start(repo.path(), config, SourceKind::Auto);
    // The first update carries the client's own worktree, scanned alone.
    assert_eq!(live.stats.full_scans, 1);
    assert!(live.totals.is_empty(), "{:?}", live.totals);
    live.wait("the other worktrees", |live| {
        topics.iter().all(|topic| live.total(topic).is_some())
    });
    assert_eq!(live.stats.full_scans, 4);
}

#[test]
fn a_departed_clients_worktree_is_kept_while_retained() {
    let repo = repository();
    let main_repo = Repository::discover(repo.path(), CommandLog::default()).unwrap();
    let hub = bcode_git_live::Hub::start_retaining(
        &main_repo,
        counting().scanner,
        Some(SourceKind::Auto),
        Duration::from_millis(1500),
    );
    let subscribe = || {
        let (sender, updates) = mpsc::channel();
        let id = hub.subscribe(
            &main_repo,
            counting(),
            std::sync::Arc::new(move |update| {
                let _ = sender.send(update);
            }),
        );
        (id, Observer::new(updates))
    };
    let (id, mut first) = subscribe();
    first.wait("the first scan", |seen| seen.primary.is_some());
    hub.unsubscribe(id);
    // Changes while nobody is subscribed are still followed.
    std::fs::write(repo.path().join("a.txt"), "1\n2\n").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let (id, mut again) = subscribe();
    again.wait("everything known", |seen| seen.primary.is_some());
    assert_eq!(again.count("a.txt"), Some(LineStats::text(1, 0)));
    assert_eq!(again.stats.full_scans, 1, "served without scanning again");
    hub.unsubscribe(id);

    // Once retention runs out, the worktree is let go and scanned again when shown.
    std::thread::sleep(Duration::from_millis(2000));
    let (_, mut late) = subscribe();
    late.wait("everything known", |seen| seen.primary.is_some());
    assert_eq!(late.stats.full_scans, 2);
}

#[test]
fn clients_of_one_repository_share_its_work() {
    let repo = repository();
    let others = tempfile::tempdir().unwrap();
    let topic = others.path().join("topic");
    git(
        repo.path(),
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "topic",
            topic.to_str().unwrap(),
        ],
    );
    let config = EngineConfig {
        other_worktrees: true,
        ..counting()
    };
    let main_repo = Repository::discover(repo.path(), CommandLog::default()).unwrap();
    let topic_repo = Repository::discover(&topic, CommandLog::default()).unwrap();
    let hub = bcode_git_live::Hub::start(&main_repo, config.scanner, Some(SourceKind::Auto));
    let subscribe = |repo: &Repository| {
        let (sender, updates) = mpsc::channel();
        hub.subscribe(
            repo,
            config,
            std::sync::Arc::new(move |update| {
                let _ = sender.send(update);
            }),
        );
        updates
    };
    let mut main = Observer::new(subscribe(&main_repo));
    let mut other = Observer::new(subscribe(&topic_repo));
    main.wait("main's scan", |seen| {
        seen.primary.is_some() && seen.total(&topic).is_some()
    });
    other.wait("topic's scan", |seen| {
        seen.primary.is_some() && seen.total(repo.path()).is_some()
    });
    // Each worktree is scanned once, however many clients show it.
    assert_eq!(main.stats.full_scans, 2);

    std::fs::write(repo.path().join("a.txt"), "1\n2\n").unwrap();
    main.wait("its own edit", |seen| {
        seen.count("a.txt") == Some(LineStats::text(1, 0))
    });
    other.wait("main's total", |seen| {
        seen.total(repo.path()) == Some(LineStats::text(1, 0))
    });
    std::fs::write(topic.join("a.txt"), "").unwrap();
    other.wait("its own edit", |seen| {
        seen.count("a.txt") == Some(LineStats::text(0, 1))
    });
    main.wait("topic's total", |seen| {
        seen.total(&topic) == Some(LineStats::text(0, 1))
    });
    // One check per edit, for both clients together.
    assert_eq!(other.stats.full_scans, 2);
    assert_eq!(other.stats.path_checks, 2);
}

/// Updates one subscriber received.
struct Observer {
    updates: mpsc::Receiver<LiveUpdate>,
    primary: Option<WorktreeSnapshot>,
    totals: BTreeMap<PathBuf, LineStats>,
    stats: EngineStats,
}

impl Observer {
    fn new(updates: mpsc::Receiver<LiveUpdate>) -> Self {
        Self {
            updates,
            primary: None,
            totals: BTreeMap::new(),
            stats: EngineStats::default(),
        }
    }

    fn wait(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(self) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for {what}");
            if let Ok(update) = self.updates.recv_timeout(left) {
                assert!(update.errors.is_empty(), "{:?}", update.errors);
                self.stats = update.stats;
                if update.primary.is_some() {
                    self.primary = update.primary;
                }
                for (root, (_, total)) in update.totals {
                    self.totals.insert(canonical(&root), total.total);
                }
            }
        }
    }

    fn count(&self, path: &str) -> Option<LineStats> {
        match &self.primary.as_ref()?.counts {
            LineCounts::Total(total) => total.get(path).copied(),
            _ => None,
        }
    }

    fn total(&self, root: &Path) -> Option<LineStats> {
        self.totals.get(&canonical(root)).copied()
    }
}

/// Dropping an entry below the top changes the stash's log and nothing else that lasts.
#[test]
fn a_stash_dropped_below_the_top_is_seen() {
    for source in SOURCES {
        let repo = repository();
        for content in ["2\n", "3\n"] {
            std::fs::write(repo.path().join("a.txt"), content).unwrap();
            git(repo.path(), &["stash", "push", "--quiet"]);
        }
        let mut live = Live::start(repo.path(), counting(), source);
        live.quiet(Duration::from_millis(300));
        let log = repo.path().join(".git/logs/refs/stash");
        let entries = std::fs::read_to_string(&log).unwrap();
        let top = entries.lines().last().unwrap();
        // As git does it: write the lock, then rename it over the log.
        let lock = repo.path().join(".git/logs/refs/stash.lock");
        std::fs::write(&lock, format!("{top}\n")).unwrap();
        std::fs::rename(&lock, &log).unwrap();
        let before = live.metadata;
        live.wait("the dropped stash", |live| live.metadata > before);
    }
}

/// A directory replaced by a new one of the same name (as a checkout or a build does) is
/// watched again: the old one's watch went with it.
#[test]
fn replaced_directories_are_followed() {
    for source in SOURCES {
        let repo = repository();
        let nested = repo.path().join("one/two");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("first.txt"), "1\n").unwrap();
        let mut live = Live::start(repo.path(), counting(), source);
        for round in 0..5 {
            std::fs::remove_dir_all(repo.path().join("one")).unwrap();
            std::fs::create_dir_all(&nested).unwrap();
            live.quiet(Duration::from_millis(100));
            let name = format!("one/two/{round}.txt");
            std::fs::write(repo.path().join(&name), "1\n").unwrap();
            live.wait(&format!("{name} ({source:?})"), |live| {
                live.entry(&name).is_some()
            });
        }
    }
}

/// Git follows a file added with `git add -f` whatever ignore rules say about it, or about a
/// directory it is in; other ignored files around it still cost nothing.
#[test]
fn tracked_files_that_are_ignored_are_followed() {
    for source in SOURCES {
        let repo = repository();
        let path = repo.path();
        std::fs::write(path.join(".gitignore"), "*.log\nbuild/\n").unwrap();
        std::fs::create_dir_all(path.join("build/deep/er")).unwrap();
        std::fs::create_dir_all(path.join("build/other")).unwrap();
        std::fs::write(path.join("kept.log"), "1\n").unwrap();
        std::fs::write(path.join("build/deep/er/kept.o"), "1\n").unwrap();
        git(
            path,
            &[
                "add",
                "-f",
                ".gitignore",
                "kept.log",
                "build/deep/er/kept.o",
            ],
        );
        git(path, &["commit", "--quiet", "-m", "ignored but tracked"]);
        let mut live = Live::start(path, counting(), source);
        // Let the check of directories watched only now pass.
        live.quiet(Duration::from_millis(300));

        for file in ["kept.log", "build/deep/er/kept.o"] {
            std::fs::write(path.join(file), "1\n2\n").unwrap();
            live.wait(&format!("the edit of {file} ({source:?})"), |live| {
                live.count(file) == Some(LineStats::text(1, 0))
            });
        }
        // Moving the whole directory away names only that.
        std::fs::rename(path.join("build"), path.join(".git/away")).unwrap();
        live.wait(&format!("the deletion ({source:?})"), |live| {
            live.entry("build/deep/er/kept.o")
                .is_some_and(|entry| entry.worktree == ChangeKind::Deleted)
        });
        std::fs::rename(path.join(".git/away"), path.join("build")).unwrap();
        live.wait(&format!("its return ({source:?})"), |live| {
            live.count("build/deep/er/kept.o") == Some(LineStats::text(1, 0))
        });
        live.quiet(Duration::from_millis(300));

        let checks = live.stats.path_checks;
        for file in [
            "other.log",
            "build/other.o",
            "build/deep/er/x.o",
            "build/other/x.o",
        ] {
            std::fs::write(path.join(file), "x\n").unwrap();
        }
        assert_eq!(live.quiet(Duration::from_millis(400)), 0, "{source:?}");
        std::fs::write(path.join("a.txt"), "2\n").unwrap();
        live.wait("the edit", |live| live.entry("a.txt").is_some());
        assert_eq!(live.stats.path_checks, checks + 1, "{source:?}");
        assert_eq!(live.stats.full_scans, 1, "{source:?}");
    }
}

/// Files that become tracked, or whose directory becomes ignored, while the session runs.
#[test]
fn files_added_despite_ignore_rules_are_followed_from_then_on() {
    for source in SOURCES {
        let repo = repository();
        let path = repo.path();
        std::fs::write(path.join(".gitignore"), "build/\n").unwrap();
        std::fs::create_dir(path.join("build")).unwrap();
        std::fs::write(path.join("build/late.o"), "1\n").unwrap();
        let mut live = Live::start(path, counting(), source);
        assert!(live.entry("build/late.o").is_none());

        git(path, &["add", "-f", "build/late.o"]);
        live.wait("the staged file", |live| {
            live.count("build/late.o") == Some(LineStats::text(1, 0))
        });
        // At once, so the edit may come before its directory is watched.
        std::fs::write(path.join("build/late.o"), "1\n2\n").unwrap();
        live.wait(&format!("the first edit ({source:?})"), |live| {
            live.count("build/late.o") == Some(LineStats::text(2, 0))
        });
        live.quiet(Duration::from_millis(200));
        std::fs::write(path.join("build/late.o"), "1\n2\n3\n").unwrap();
        live.wait(&format!("the second edit ({source:?})"), |live| {
            live.count("build/late.o") == Some(LineStats::text(3, 0))
        });

        // Untracked again, it is ignored like the rest.
        git(path, &["rm", "-f", "--cached", "--quiet", "build/late.o"]);
        live.wait("the unstaged file", |live| {
            live.entry("build/late.o").is_none()
        });
        live.quiet(Duration::from_millis(200));
        std::fs::write(path.join("build/late.o"), "1\n").unwrap();
        assert_eq!(live.quiet(Duration::from_millis(300)), 0, "{source:?}");
    }
}

/// Which tracked files are ignored is read only for a source that skips ignored directories,
/// and only after clients were told what is known: it takes a while in a large repository.
#[cfg(unix)]
#[test]
fn updates_do_not_wait_for_what_is_ignored_but_tracked() {
    use std::os::unix::fs::PermissionsExt;

    for source in SOURCES {
        let repo = repository();
        let path = repo.path();
        std::fs::write(path.join(".gitignore"), "*.log\n").unwrap();
        let tools = tempfile::tempdir().unwrap();
        let (asked, go) = (tools.path().join("asked"), tools.path().join("go"));
        let program = tools.path().join("git");
        // Answers that question only once `go` is there.
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\n\
                 case \"$*\" in *' --ignored '*)\n\
                 \x20 echo >> '{asked}'\n\
                 \x20 while ! [ -e '{go}' ]; do sleep 0.01; done;;\n\
                 esac\n\
                 exec git \"$@\"\n",
                asked = asked.display(),
                go = go.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let slow = Repository::discover(path, CommandLog::default())
            .unwrap()
            .with_program(&program);
        // Told of the first scan although the question is not answered yet.
        let mut live = Live::start_repository(&slow, counting(), source);
        std::fs::write(&go, "").unwrap();
        std::fs::write(path.join("kept.log"), "1\n").unwrap();
        git(path, &["add", "-f", "kept.log"]);
        live.wait("the added file", |live| live.entry("kept.log").is_some());
        assert_eq!(asked.exists(), source == SourceKind::Pruned, "{source:?}");
    }
}

/// Two commits in `dir`'s history, `file` with one line, ready to become a submodule.
fn library(dir: &Path) {
    std::fs::create_dir(dir).unwrap();
    git(dir, &["init", "--quiet", "--initial-branch", "main"]);
    std::fs::write(dir.join("lib.txt"), "1\n").unwrap();
    std::fs::write(dir.join(".gitignore"), "*.log\nbuild/\n").unwrap();
    std::fs::create_dir(dir.join("build")).unwrap();
    std::fs::write(dir.join("build/kept.o"), "1\n").unwrap();
    git(dir, &["add", "-f", "."]);
    commit(dir, "library");
}

fn commit(dir: &Path, message: &str) {
    git(
        dir,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            message,
        ],
    );
}

/// What git says about a submodule: another commit, changed files, untracked files.
fn submodule(live: &Live, path: &str) -> Option<(bool, bool, bool)> {
    live.entry(path).map(|entry| {
        let changes = entry.submodule_changes;
        (changes.commit, changes.modified, changes.untracked)
    })
}

/// Git tells of a submodule as a whole: edits, staging and commits inside change what it says
/// of the submodule's path, wherever the submodule's git directory is, and whatever rules of
/// the repository around it match.
#[test]
fn changes_inside_submodules_are_followed() {
    for source in SOURCES {
        for absorbed in [true, false] {
            let context = format!("{source:?}, absorbed: {absorbed}");
            let repo = repository();
            let path = repo.path();
            let library_dir = tempfile::tempdir().unwrap();
            let upstream = library_dir.path().join("lib");
            library(&upstream);
            // Rules of the outer repository do not apply inside.
            std::fs::write(path.join(".gitignore"), "vendor/\n*.txt\n").unwrap();
            let sub = "vendor/objects";
            let dir = path.join(sub);
            if absorbed {
                git(
                    path,
                    &[
                        "-c",
                        "protocol.file.allow=always",
                        "submodule",
                        "--quiet",
                        "add",
                        "-f",
                        upstream.to_str().unwrap(),
                        sub,
                    ],
                );
                assert!(dir.join(".git").is_file());
            } else {
                std::fs::create_dir(path.join("vendor")).unwrap();
                git(path, &["clone", "--quiet", upstream.to_str().unwrap(), sub]);
                git(path, &["add", "-f", sub]);
            }
            git(path, &["add", "-f", ".gitignore"]);
            git(path, &["commit", "--quiet", "-m", "submodule"]);
            let mut live = Live::start(path, counting(), source);
            assert_eq!(submodule(&live, sub), None, "{context}");
            live.quiet(Duration::from_millis(300));

            std::fs::write(dir.join("lib.txt"), "1\n2\n").unwrap();
            live.wait(&format!("the edit ({context})"), |live| {
                submodule(live, sub) == Some((false, true, false))
            });
            git(&dir, &["checkout", "--quiet", "lib.txt"]);
            live.wait(&format!("the edit undone ({context})"), |live| {
                submodule(live, sub).is_none()
            });
            std::fs::write(dir.join("build/kept.o"), "2\n").unwrap();
            live.wait(
                &format!("the ignored but tracked file ({context})"),
                |live| submodule(live, sub) == Some((false, true, false)),
            );
            git(&dir, &["add", "-u"]);
            commit(&dir, "inside");
            live.wait(&format!("the commit ({context})"), |live| {
                submodule(live, sub) == Some((true, false, false))
            });
            // Moves the branch alone, neither the index nor `HEAD`.
            git(&dir, &["update-ref", "refs/heads/main", "HEAD~1"]);
            live.wait(&format!("the branch moved back ({context})"), |live| {
                submodule(live, sub) == Some((false, true, false))
            });
            git(&dir, &["reset", "--quiet", "--hard"]);
            live.wait(&format!("the reset ({context})"), |live| {
                submodule(live, sub).is_none()
            });
            live.quiet(Duration::from_millis(300));

            let checks = live.stats.path_checks;
            std::fs::write(dir.join("noise.log"), "x\n").unwrap();
            std::fs::write(dir.join("build/noise.o"), "x\n").unwrap();
            assert_eq!(live.quiet(Duration::from_millis(300)), 0, "{context}");
            std::fs::write(path.join("a.txt"), "2\n").unwrap();
            live.wait("the edit outside", |live| live.entry("a.txt").is_some());
            assert_eq!(live.stats.path_checks, checks + 1, "{context}");
            assert_eq!(live.stats.full_scans, 1, "{context}");
        }
    }
}

/// A submodule in a linked worktree has its git directory with that worktree's.
#[test]
fn commits_in_a_linked_worktrees_submodule_are_followed() {
    for source in SOURCES {
        let repo = repository();
        let library_dir = tempfile::tempdir().unwrap();
        let upstream = library_dir.path().join("lib");
        library(&upstream);
        let allow = ["-c", "protocol.file.allow=always", "submodule", "--quiet"];
        let run = |dir: &Path, args: &[&str]| git(dir, &[&allow[..], args].concat());
        run(repo.path(), &["add", upstream.to_str().unwrap(), "sub"]);
        git(repo.path(), &["commit", "--quiet", "-m", "submodule"]);
        let linked = library_dir.path().join("linked");
        git(
            repo.path(),
            &["worktree", "add", "--quiet", linked.to_str().unwrap()],
        );
        let mut live = Live::start(&linked, counting(), source);

        // Checked out only while the session runs.
        run(&linked, &["update", "--init"]);
        live.quiet(Duration::from_millis(500));
        commit(&linked.join("sub"), "inside");
        live.wait(&format!("the commit ({source:?})"), |live| {
            submodule(live, "sub") == Some((true, false, false))
        });
    }
}

/// Git may fail for a moment. What changed until then shows up once it works again.
#[test]
fn changes_during_a_failure_of_git_are_not_lost() {
    for source in SOURCES {
        let repo = repository();
        let mut live = Live::start(repo.path(), counting(), source);
        let config = repo.path().join(".git/config");
        let working = std::fs::read(&config).unwrap();

        std::fs::write(&config, "[broken").unwrap();
        std::fs::write(repo.path().join("meanwhile.txt"), "new\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while live
            .updates
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("git's failure is told")
            .errors
            .is_empty()
        {}
        std::fs::write(&config, working).unwrap();
        // Another failed round may still be on its way.
        while live.entry("meanwhile.txt").is_none() {
            let mut update = live
                .updates
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("the change shows up ({source:?})"));
            update.errors.clear();
            live.take(update);
        }
    }
}

/// Changes while git keeps failing do not each start a scan that fails as well, and the status
/// is right again after git works, without any change from then on.
#[test]
fn a_lasting_failure_of_git_is_retried_at_intervals() {
    for source in SOURCES {
        let repo = repository();
        let mut live = Live::start(repo.path(), counting(), source);
        // Not watched, so nothing tells when git works again.
        let away = tempfile::tempdir().unwrap();
        let included = away.path().join("config");
        std::fs::write(&included, "").unwrap();
        git(
            repo.path(),
            &["config", "include.path", included.to_str().unwrap()],
        );
        live.quiet(Duration::from_millis(300));
        let before = live.stats.full_scans;

        std::fs::write(&included, "[broken").unwrap();
        let mut failures = 0;
        for number in 0..60 {
            std::fs::write(repo.path().join(format!("{number}.txt")), "new\n").unwrap();
            std::thread::sleep(Duration::from_millis(40));
            for mut update in live.updates.try_iter().collect::<Vec<_>>() {
                failures += usize::from(!update.errors.is_empty());
                update.errors.clear();
                live.take(update);
            }
        }
        let scans = live.stats.full_scans - before;
        assert!(failures > 0, "git's failure is told ({source:?})");
        assert!(scans <= 6, "{scans} scans ({source:?})");

        std::fs::write(&included, "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while live.entry("59.txt").is_none() {
            let mut update = live
                .updates
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("the changes show up ({source:?})"));
            update.errors.clear();
            live.take(update);
        }
    }
}

/// A worktree moved away while the worktree around it is let go cannot be watched, whether it
/// was watched through the other's watch or by itself. Clients are told, and told again once
/// it is watched.
#[test]
fn a_lost_watch_is_told_and_comes_back() {
    for source in SOURCES {
        lose_a_watch(source);
    }
}

fn lose_a_watch(source: SourceKind) {
    let dir = tempfile::tempdir().unwrap();
    let root = canonical(dir.path());
    let main = root.join("main");
    std::fs::rename(repository().keep(), &main).unwrap();
    let nested = main.join("nested");
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "nested",
            nested.to_str().unwrap(),
        ],
    );
    let config = counting();
    let main_repo = Repository::discover(&main, CommandLog::default()).unwrap();
    let nested_repo = Repository::discover(&nested, CommandLog::default()).unwrap();
    let hub = bcode_git_live::Hub::start(&main_repo, config.scanner, Some(source));
    let subscribe = |repo: &Repository| {
        let (sender, updates) = mpsc::channel();
        let id = hub.subscribe(
            repo,
            config,
            std::sync::Arc::new(move |update| {
                let _ = sender.send(update);
            }),
        );
        (id, updates)
    };
    let until =
        |updates: &mpsc::Receiver<LiveUpdate>, what: &str, done: &dyn Fn(&LiveUpdate) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let update = updates
                    .recv_timeout(left)
                    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
                if done(&update) {
                    return update;
                }
            }
        };
    let (main_id, main_updates) = subscribe(&main_repo);
    until(&main_updates, "main's scan", &|update| {
        update.primary.is_some()
    });
    let (_, updates) = subscribe(&nested_repo);
    let first = until(&updates, "the nested scan", &|update| {
        update.primary.is_some()
    });
    assert!(first.watching && hub.watching());

    // Nothing can be watched where the nested worktree was when the outer watch goes.
    let away = root.join("away");
    std::fs::rename(&nested, &away).unwrap();
    hub.unsubscribe(main_id);
    let lost = until(&updates, "the loss", &|update| !update.watching);
    if lost.errors.is_empty() {
        until(&updates, "the reason", &|update| !update.errors.is_empty());
    }
    assert!(!hub.watching());

    // Changed while nothing watched: found once the watch is back.
    std::fs::write(away.join("a.txt"), "1\n2\n").unwrap();
    std::fs::rename(&away, &nested).unwrap();
    let edited = |update: &LiveUpdate, lines| {
        update.watching
            && update.primary.as_ref().is_some_and(|primary| {
                matches!(&primary.counts, LineCounts::Total(total)
                    if total.get("a.txt") == Some(&LineStats::text(lines, 0)))
            })
    };
    until(&updates, "the watch and the edit", &|update| {
        edited(update, 1)
    });
    assert!(hub.watching());
    std::fs::write(nested.join("a.txt"), "1\n2\n3\n").unwrap();
    until(&updates, "the next edit", &|update| edited(update, 2));
}

/// Another directory may take the place of a worktree's own before anybody can look: the same
/// one moved away and back, or a worktree removed and added again.
#[test]
fn a_replaced_worktree_is_watched_again() {
    for source in SOURCES {
        let repo = repository();
        let others = tempfile::tempdir().unwrap();
        let linked = canonical(others.path()).join("linked");
        let add = || {
            let to = linked.to_str().unwrap();
            git(repo.path(), &["worktree", "add", "--quiet", "--detach", to]);
        };
        add();
        let repository = Repository::discover(&linked, CommandLog::default()).unwrap();
        let hub = bcode_git_live::Hub::start(&repository, counting().scanner, Some(source));
        let (sender, updates) = mpsc::channel();
        hub.subscribe(
            &repository,
            counting(),
            std::sync::Arc::new(move |update: LiveUpdate| {
                let _ = sender.send(update);
            }),
        );
        let wait_for = |what: &str, done: &dyn Fn(&LiveUpdate) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match updates.recv_timeout(left) {
                    Ok(update) if done(&update) => return,
                    Ok(_) => {}
                    Err(_) => panic!("timed out waiting for {what} ({source:?})"),
                }
            }
        };
        let shows = |update: &LiveUpdate, name: &str| {
            let entries = |primary: &WorktreeSnapshot| {
                let mut entries = primary.status.entries.iter();
                entries.any(|entry| entry.path == name)
            };
            update.primary.as_ref().is_some_and(entries)
        };
        wait_for("the first scan", &|update| update.primary.is_some());

        let away = others.path().join("away");
        std::fs::rename(&linked, &away).unwrap();
        std::fs::rename(&away, &linked).unwrap();
        std::fs::write(linked.join("moved.txt"), "").unwrap();
        wait_for("the file after the move", &|update| {
            shows(update, "moved.txt")
        });
        // Long enough for a watch that was lost to be back.
        std::thread::sleep(Duration::from_millis(1500));
        std::fs::write(linked.join("later.txt"), "").unwrap();
        wait_for("the file later on", &|update| shows(update, "later.txt"));

        let to = linked.to_str().unwrap();
        git(repo.path(), &["worktree", "remove", "--force", to]);
        add();
        std::thread::sleep(Duration::from_millis(1500));
        assert!(hub.watching(), "{source:?}");
        std::fs::write(linked.join("again.txt"), "").unwrap();
        wait_for("the file in the new worktree", &|update| {
            shows(update, "again.txt")
        });
    }
}

/// Git cannot look into a directory that may not be read either. It is no lost watch, for
/// which clients would scan everything again and again.
#[cfg(unix)]
#[test]
fn an_unreadable_directory_is_no_lost_watch() {
    use std::os::unix::fs::PermissionsExt;

    let repo = repository();
    let closed = repo.path().join("closed");
    std::fs::create_dir(&closed).unwrap();
    let allow = |mode| {
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o000);
    if std::fs::read_dir(&closed).is_ok() {
        // Root may read everything.
        return;
    }
    let mut live = Live::start(repo.path(), counting(), SourceKind::Pruned);
    // One that comes later is no different.
    let late = repo.path().join("late");
    std::fs::create_dir(repo.path().join(".git/late")).unwrap();
    std::fs::set_permissions(
        repo.path().join(".git/late"),
        std::fs::Permissions::from_mode(0o300),
    )
    .unwrap();
    std::fs::rename(repo.path().join(".git/late"), &late).unwrap();
    live.quiet(Duration::from_millis(1500));
    assert!(bcode_git_live::LiveSession::watching(&live.session));
    assert_eq!(live.stats.full_scans, 1);

    // Once it may be read, it is watched.
    allow(0o755);
    live.quiet(Duration::from_millis(300));
    std::fs::write(closed.join("seen.txt"), "").unwrap();
    live.wait("the file inside", |live| {
        live.entry("closed/seen.txt").is_some()
    });
}
