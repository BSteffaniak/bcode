//! Push worktree changes to Atlas instead of being polled.
//!
//! Listing nodes registers each listed repository with one bounded filesystem watcher. It
//! watches only the Git metadata that changes the worktree nodes:
//!
//! * the common Git directory itself (`HEAD` and `packed-refs` of the main worktree, and the
//!   appearance of `worktrees/`);
//! * `worktrees/` (worktrees added or removed) and each linked worktree's administrative
//!   directory (its `HEAD`);
//! * `refs/heads/` (branch tips shown in node summaries).
//!
//! Every relevant change bumps the plugin's notification feed with the `nodes` scope; the feed
//! folds bursts into one notification and the host turns it into one re-read. At most
//! [`MAX_WATCHED_REPOSITORIES`] repositories and [`MAX_WATCHED_PATHS`] paths are watched. Past
//! the repository limit, the least recently listed repository is dropped; past the path limit,
//! the remaining paths of the repository being registered go unwatched. Disabling the plugin
//! drops the watcher.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use bcode_atlas_models::plugin::SCOPE_NODES;
use bcode_plugin_sdk::notifications::NotificationFeed;
use notify::{EventKind, RecursiveMode, Watcher as _};

/// Repositories watched at once.
pub const MAX_WATCHED_REPOSITORIES: usize = 16;
/// Filesystem paths watched at once, across repositories.
pub const MAX_WATCHED_PATHS: usize = 256;

/// One watched repository: its common Git directory and the paths watched for it.
#[derive(Debug)]
struct Repository {
    common: PathBuf,
    paths: Vec<PathBuf>,
}

struct Active {
    watcher: notify::RecommendedWatcher,
    /// Watched repositories, least recently listed first.
    repositories: VecDeque<Repository>,
}

impl Active {
    fn path_count(&self) -> usize {
        self.repositories
            .iter()
            .map(|repository| repository.paths.len())
            .sum()
    }

    fn unwatch(&mut self, repository: &Repository) {
        for path in &repository.paths {
            let _ = self.watcher.unwatch(path);
        }
    }
}

/// The worktree plugin's Atlas change feed and the watcher that drives it.
#[derive(Default)]
pub struct AtlasWatch {
    feed: NotificationFeed,
    active: Mutex<Option<Active>>,
}

impl AtlasWatch {
    /// The feed served to the host's notification watch.
    pub const fn feed(&self) -> &NotificationFeed {
        &self.feed
    }

    fn active(&self) -> std::sync::MutexGuard<'_, Option<Active>> {
        self.active.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Watch the repository whose main worktree is `root`, or refresh its watched paths (a
    /// worktree may have been added). Failures leave the repository unwatched: its nodes are
    /// still listed, just not pushed.
    pub fn register(&self, root: &Path) {
        let Some(common) = common_git_dir(root) else {
            return;
        };
        let mut guard = self.active();
        if guard.is_none() {
            let feed = self.feed.clone();
            let watcher =
                notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                    if let Ok(event) = event
                        && relevant(&event)
                    {
                        feed.notify([SCOPE_NODES]);
                    }
                });
            match watcher {
                Ok(watcher) => {
                    *guard = Some(Active {
                        watcher,
                        repositories: VecDeque::new(),
                    });
                }
                Err(_) => return,
            }
        }
        let Some(active) = guard.as_mut() else {
            return;
        };
        if let Some(index) = active
            .repositories
            .iter()
            .position(|repository| repository.common == common)
            && let Some(previous) = active.repositories.remove(index)
        {
            active.unwatch(&previous);
        }
        while active.repositories.len() >= MAX_WATCHED_REPOSITORIES {
            if let Some(oldest) = active.repositories.pop_front() {
                active.unwatch(&oldest);
            }
        }
        let mut budget = MAX_WATCHED_PATHS.saturating_sub(active.path_count());
        let mut paths = Vec::new();
        for (path, mode) in watch_targets(&common) {
            if budget == 0 {
                break;
            }
            if active.watcher.watch(&path, mode).is_ok() {
                paths.push(path);
                budget -= 1;
            }
        }
        active.repositories.push_back(Repository { common, paths });
        drop(guard);
    }

    /// Stop watching everything.
    pub fn stop(&self) {
        self.active().take();
    }

    #[cfg(test)]
    fn watched_repositories(&self) -> usize {
        self.active()
            .as_ref()
            .map_or(0, |active| active.repositories.len())
    }
}

/// The common Git directory of the repository whose main worktree is `root`.
fn common_git_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        // A `.git` file points at the real directory (`gitdir: <path>`).
        let contents = std::fs::read_to_string(&dot_git).ok()?;
        let pointed = contents
            .lines()
            .find_map(|line| line.strip_prefix("gitdir:"))?;
        root.join(pointed.trim())
    };
    let common = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(relative) => git_dir.join(relative.trim()),
        Err(_) => git_dir,
    };
    common.canonicalize().ok()
}

/// What to watch for one repository, most important first.
fn watch_targets(common: &Path) -> Vec<(PathBuf, RecursiveMode)> {
    let mut targets = vec![(common.to_path_buf(), RecursiveMode::NonRecursive)];
    let worktrees = common.join("worktrees");
    if worktrees.is_dir() {
        targets.push((worktrees.clone(), RecursiveMode::NonRecursive));
    }
    let heads = common.join("refs").join("heads");
    if heads.is_dir() {
        targets.push((heads, RecursiveMode::Recursive));
    }
    if let Ok(entries) = std::fs::read_dir(&worktrees) {
        let mut linked: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        linked.sort();
        targets.extend(
            linked
                .into_iter()
                .map(|path| (path, RecursiveMode::NonRecursive)),
        );
    }
    targets
}

/// Whether a filesystem event can change worktree nodes: a worktree added or removed, a
/// `HEAD` moved, or a branch tip or packed refs rewritten. Lock files, the index and object
/// writes are noise.
fn relevant(event: &notify::Event) -> bool {
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    event.paths.iter().any(|path| relevant_path(path))
}

fn relevant_path(path: &Path) -> bool {
    let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
    if Path::new(name)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("lock"))
    {
        return false;
    }
    if matches!(name, "HEAD" | "packed-refs" | "worktrees") {
        return true;
    }
    let components: Vec<&OsStr> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect();
    // `refs/heads/...` tips, and entries directly inside `worktrees/` (added or removed).
    components
        .windows(2)
        .any(|pair| pair[0] == "refs" && pair[1] == "heads")
        || components
            .iter()
            .rev()
            .nth(1)
            .is_some_and(|parent| *parent == "worktrees")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: EventKind, path: &str) -> notify::Event {
        notify::Event::new(kind).add_path(path.into())
    }

    #[test]
    fn only_worktree_metadata_changes_are_relevant() {
        let modify = EventKind::Modify(notify::event::ModifyKind::Any);
        assert!(relevant(&event(modify, "/repo/.git/HEAD")));
        assert!(relevant(&event(modify, "/repo/.git/packed-refs")));
        assert!(relevant(&event(
            modify,
            "/repo/.git/refs/heads/feature/auth"
        )));
        assert!(relevant(&event(
            EventKind::Create(notify::event::CreateKind::Folder),
            "/repo/.git/worktrees/auth"
        )));
        assert!(relevant(&event(modify, "/repo/.git/worktrees/auth/HEAD")));
        assert!(!relevant(&event(modify, "/repo/.git/index")));
        assert!(!relevant(&event(modify, "/repo/.git/HEAD.lock")));
        assert!(!relevant(&event(modify, "/repo/.git/worktrees/auth/index")));
        assert!(!relevant(&event(
            EventKind::Access(notify::event::AccessKind::Any),
            "/repo/.git/HEAD"
        )));
    }

    fn git(root: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn adding_a_worktree_pushes_a_nodes_notification() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["commit", "-q", "--allow-empty", "-m", "initial"]);

        let watch = AtlasWatch::default();
        watch.register(&root);
        assert_eq!(watch.watched_repositories(), 1);
        let before = watch.feed().revision();
        git(
            &root,
            &["worktree", "add", "-q", "../auth", "-b", "feature/auth"],
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while watch.feed().revision() == before {
            assert!(std::time::Instant::now() < deadline, "no notification");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Registering again picks up the new worktree's administrative directory; stopping
        // releases the watcher.
        watch.register(&root);
        assert_eq!(watch.watched_repositories(), 1);
        watch.stop();
        assert_eq!(watch.watched_repositories(), 0);
    }

    #[test]
    fn linked_worktrees_resolve_to_the_common_directory() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["commit", "-q", "--allow-empty", "-m", "initial"]);
        git(&root, &["worktree", "add", "-q", "../linked"]);
        let main = common_git_dir(&root).unwrap();
        let linked = common_git_dir(&directory.path().join("linked")).unwrap();
        assert_eq!(main, linked);
        assert!(common_git_dir(directory.path()).is_none());
    }
}
