//! One worktree's live status and line counts, updated by the narrowest git queries.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use bcode_git::models::{BranchStatus, LineStats, StatusEntry, StatusSnapshot};
use bcode_git::{CountTarget, GitError, IndexEntry, Repository, StatusScope};

use crate::counts::{CountsMode, LineCounts, Modes};
use crate::filter::{IgnoreFilter, leads_to};
use crate::scan::StatusScanner;
use crate::source::Tracked;

/// Longest wait for git to finish writing a file it holds locked.
const LOCK_WAIT: Duration = Duration::from_millis(250);

/// Wait after a failed full scan; it doubles with every further one.
const FAILURE_FIRST: Duration = Duration::from_millis(500);
/// Longest such wait.
const FAILURE_LONGEST: Duration = Duration::from_secs(60);

/// A full scan that failed.
struct Failure {
    /// When to try again.
    retry_at: Instant,
    /// How long that is after the failure.
    wait: Duration,
}

/// Most paths one narrowed query names; more are widened to their directories.
const PATHS_PER_QUERY: usize = 256;

/// Limits on counting untracked files, which git does not count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UntrackedLimits {
    /// Files counted; the rest show no count.
    pub files: usize,
    /// Largest file counted, in bytes.
    pub bytes: u64,
}

/// How `HEAD` moved since it was last seen.
pub enum HeadMove {
    /// It did not.
    Same,
    /// Between two commits that differ in these paths.
    Paths(Vec<String>),
    /// To or from an unborn branch: everything is checked again.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CachedCount {
    modified: Option<SystemTime>,
    len: u64,
    stats: LineStats,
}

pub struct WorktreeState {
    pub repo: Repository,
    /// Root as git reports it.
    pub root: PathBuf,
    /// Own git directory, as change events name it.
    pub git_dir: PathBuf,
    /// Path `git worktree list` gives, when listed.
    pub listed: Option<PathBuf>,
    modes: Modes,
    limits: UntrackedLimits,
    pub filter: IgnoreFilter,
    pub loaded: bool,
    /// Set while the last full scan failed, so changes may be missing.
    failure: Option<Failure>,
    branch: BranchStatus,
    entries: BTreeMap<String, StatusEntry>,
    /// `HEAD` to worktree, for [`CountsMode::Total`].
    total: BTreeMap<String, LineStats>,
    /// `HEAD` to index, for [`CountsMode::Split`].
    staged: BTreeMap<String, LineStats>,
    /// Index to worktree, for [`CountsMode::Split`].
    unstaged: BTreeMap<String, LineStats>,
    untracked: BTreeMap<String, CachedCount>,
    /// Index entries, to tell which an index rewrite changed.
    index: Option<BTreeMap<String, IndexEntry>>,
    /// Submodules checked out, by path (relative), with their git directories as change
    /// events name them.
    submodules: BTreeMap<PathBuf, PathBuf>,
    /// Tracked paths that ignore rules match in a submodule (relative to it), by its path,
    /// read when needed.
    submodule_ignored: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    /// What git follows whatever ignore rules say may have changed since last asked.
    tracking_changed: bool,
    /// Paths whose status was read while the index was being replaced, so it may show an
    /// index other than the fingerprints do; checked again at the next index change.
    index_unsettled: BTreeSet<String>,
    head: Option<String>,
    /// Paths whose status was measured against another `HEAD` than [`Self::head`]
    /// (everything when it holds the empty path); checked again at the next `HEAD` reading.
    head_unsettled: BTreeSet<String>,
}

/// What a change inside a submodule's git directory says about its checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmoduleChange {
    /// Another commit may be checked out.
    Commit,
    /// Something was staged or unstaged.
    Index,
}

impl SubmoduleChange {
    /// What a change at `path`, the parts of a path in or above a git directory, says;
    /// `None` when nothing.
    pub fn of(path: &[&str]) -> Option<Self> {
        match path {
            [.., "index"] => Some(Self::Index),
            [.., "HEAD" | "packed-refs"] if !path.contains(&"logs") => Some(Self::Commit),
            _ if path.windows(2).any(|pair| pair == ["refs", "heads"])
                || path.contains(&"reftable") =>
            {
                Some(Self::Commit)
            }
            _ => None,
        }
    }
}

/// Identity of the index file. git replaces the index by renaming a new file over it, so
/// any write, even one restoring earlier contents, changes it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    #[cfg(unix)]
    inode: u64,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
            #[cfg(unix)]
            inode: std::os::unix::fs::MetadataExt::ino(&metadata),
        })
    }
}

impl WorktreeState {
    pub fn new(repo: Repository, common_dir: &Path, modes: Modes, limits: UntrackedLimits) -> Self {
        let root = repo.root().to_owned();
        let watch_root = canonical(&root);
        let git_dir = canonical(&repo.paths().git_dir);
        Self {
            filter: IgnoreFilter::new(&watch_root, common_dir),
            repo,
            root,
            git_dir,
            listed: None,
            modes,
            limits,
            loaded: false,
            failure: None,
            branch: BranchStatus::default(),
            entries: BTreeMap::new(),
            total: BTreeMap::new(),
            staged: BTreeMap::new(),
            unstaged: BTreeMap::new(),
            untracked: BTreeMap::new(),
            index: None,
            submodules: BTreeMap::new(),
            submodule_ignored: BTreeMap::new(),
            tracking_changed: true,
            index_unsettled: BTreeSet::new(),
            head: None,
            head_unsettled: BTreeSet::new(),
        }
    }

    fn index_stamp(&self) -> Option<FileStamp> {
        FileStamp::of(&self.git_dir.join("index"))
    }

    /// Scan everything again. After a failure [`Self::retry_at`] says when to try again.
    pub fn full(&mut self, scanner: &mut dyn StatusScanner) -> Result<(), GitError> {
        let result = self.scan(scanner);
        self.failure = result.is_err().then(|| {
            let wait = self.failure.as_ref().map_or(FAILURE_FIRST, |failure| {
                (failure.wait * 2).min(FAILURE_LONGEST)
            });
            Failure {
                retry_at: Instant::now() + wait,
                wait,
            }
        });
        result
    }

    /// When to scan again after a failed full scan; `None` when the last one worked.
    pub fn retry_at(&self) -> Option<Instant> {
        self.failure.as_ref().map(|failure| failure.retry_at)
    }

    /// Try again now what failed.
    pub fn retry_now(&mut self) {
        if let Some(failure) = &mut self.failure {
            failure.retry_at = Instant::now();
        }
    }

    fn scan(&mut self, scanner: &mut dyn StatusScanner) -> Result<(), GitError> {
        // Changed rules may be among what made this scan necessary.
        self.ignore_rules_changed();
        let repo = &self.repo;
        let modes = self.modes;
        // Readings that tell what changed later are taken before the status they stand for,
        // so they are never newer than it: a change between the two is seen again, not lost.
        // Each step's independent queries run at once. Whether another command replaced the
        // index meanwhile is checked afterwards: the status may then show either index, and
        // only knowing that keeps a later index matching the earlier reading from hiding it.
        let stamp = self.index_stamp();
        let (index, head) = std::thread::scope(|scope| {
            let head = scope.spawn(|| repo.rev_parse("HEAD").ok());
            let index = repo.index_entries(None).ok();
            (index, head.join().ok().flatten())
        });
        let (status, total, staged, unstaged) = std::thread::scope(|scope| {
            let count = |wanted: bool, target| {
                wanted.then(|| scope.spawn(move || repo.numstat_scoped(target, None)))
            };
            let total = count(modes.total, CountTarget::Worktree);
            let staged = count(modes.split, CountTarget::Staged);
            let unstaged = count(modes.split, CountTarget::Unstaged);
            let joined = |handle: Option<std::thread::ScopedJoinHandle<'_, _>>| {
                handle.map_or_else(
                    || Ok(BTreeMap::new()),
                    |handle| {
                        handle.join().unwrap_or_else(|_| {
                            Err(GitError::Io(std::io::Error::other(
                                "line counting panicked",
                            )))
                        })
                    },
                )
            };
            (
                scanner.full_status(repo),
                joined(total),
                joined(staged),
                joined(unstaged),
            )
        });
        let status = status?;
        let index = if self.index_stamp() == stamp {
            index
        } else if scanner.rewrites_index() {
            // The scan's own write keeps the entries; another command's changes them.
            repo.index_entries(None)
                .ok()
                .filter(|after| index.as_ref() == Some(after))
        } else {
            None
        };
        self.loaded = true;
        self.index = index;
        self.find_submodules();
        self.index_unsettled.clear();
        // The status names the `HEAD` it measured against; another than the one read
        // before means `HEAD` moved meanwhile, and may move back before it is read again.
        self.head_unsettled = if status.branch.oid == head {
            BTreeSet::new()
        } else {
            BTreeSet::from([String::new()])
        };
        self.head = head;
        self.branch = status.branch;
        self.entries = status
            .entries
            .into_iter()
            .map(|entry| (entry.path.clone(), entry))
            .collect();
        self.total = total?;
        self.staged = staged?;
        self.unstaged = unstaged?;
        self.recount_untracked(None);
        Ok(())
    }

    /// Check `paths` (relative; directories cover everything beneath) again. Returns
    /// `false` when they are too widespread to narrow and need a full scan instead.
    pub fn verify(&mut self, paths: &BTreeSet<String>) -> Result<bool, GitError> {
        // Asked about a path inside a submodule, git answers nothing.
        let paths = paths
            .iter()
            .map(|path| self.submodule_of(path).unwrap_or(path).to_owned())
            .collect();
        let Some(mut paths) = narrow(&paths) else {
            return Ok(false);
        };
        // Renames pair two paths; check both sides so the pair is seen again.
        for entry in self.entries.values() {
            if let Some(orig) = &entry.orig_path
                && (covers(&paths, &entry.path) || covers(&paths, orig))
            {
                paths.insert(entry.path.clone());
                paths.insert(orig.clone());
            }
        }
        let Some(paths) = narrow(&paths) else {
            return Ok(false);
        };
        let list: Vec<String> = paths.iter().cloned().collect();
        // As in a full scan, the index reading for these paths comes first. `HEAD` is left
        // alone: only a reading of how it moved may advance it, so no move goes unchecked.
        let stamp = self.index_stamp();
        let mut submodules_changed = false;
        if self.index.is_some() {
            let fresh = self.repo.index_entries(Some(&list))?;
            if let Some(index) = &mut self.index {
                let known = index.len();
                // One may be checked out only now, of which its directory alone may tell.
                submodules_changed = fresh.values().any(|entry| entry.submodule)
                    || self
                        .submodules
                        .keys()
                        .any(|path| covers(&paths, &path.to_string_lossy()));
                index.retain(|path, _| !covers(&paths, path) || fresh.contains_key(path));
                let removed = known != index.len();
                let kept = index.len();
                index.extend(fresh);
                if removed || kept != index.len() {
                    self.tracking_changed = true;
                }
            }
        }
        if submodules_changed {
            self.find_submodules();
        }
        let status = self.repo.status_scoped(StatusScope::Paths(&list))?;
        if status.branch.oid != self.head {
            self.head_unsettled.extend(paths.iter().cloned());
        }
        self.branch = status.branch;
        self.entries.retain(|path, entry| {
            !(covers(&paths, path)
                || entry
                    .orig_path
                    .as_ref()
                    .is_some_and(|orig| covers(&paths, orig)))
        });
        self.entries.extend(
            status
                .entries
                .into_iter()
                .map(|entry| (entry.path.clone(), entry)),
        );
        let recount = |target, map: &mut BTreeMap<String, LineStats>| -> Result<(), GitError> {
            let counts = self.repo.numstat_scoped(target, Some(&list))?;
            map.retain(|path, _| !covers(&paths, path));
            map.extend(counts);
            Ok(())
        };
        if self.modes.total {
            recount(CountTarget::Worktree, &mut self.total)?;
        }
        if self.modes.split {
            recount(CountTarget::Staged, &mut self.staged)?;
            recount(CountTarget::Unstaged, &mut self.unstaged)?;
        }
        // Another command replaced the index while these paths were read: what was read may
        // show an index other than the fingerprints, and a later index matching them would
        // hide it. That replacement's own event comes after this round and checks them again.
        if self.index_stamp() != stamp {
            self.index_unsettled.extend(paths.iter().cloned());
        }
        self.recount_untracked(Some(&paths));
        Ok(true)
    }

    /// Paths whose index entries changed since last seen; `None` without an earlier
    /// reading to compare with.
    pub fn index_changes(&mut self) -> Result<Option<BTreeSet<String>>, GitError> {
        let current = self.repo.index_entries(None)?;
        let unsettled = std::mem::take(&mut self.index_unsettled);
        let Some(previous) = self.index.replace(current) else {
            return Ok(None);
        };
        let current = self.index.as_ref().unwrap_or(&previous);
        if !previous.keys().eq(current.keys()) {
            self.tracking_changed = true;
        }
        let mut changed: BTreeSet<String> = previous
            .iter()
            .filter(|(path, fingerprint)| current.get(*path) != Some(fingerprint))
            .map(|(path, _)| path.clone())
            .collect();
        changed.extend(
            current
                .keys()
                .filter(|path| !previous.contains_key(*path))
                .cloned(),
        );
        changed.extend(unsettled);
        if !changed.is_empty() {
            self.find_submodules();
        }
        Ok(Some(changed))
    }

    /// The submodule `path` (relative) is inside of, the outermost one, as far as the index is
    /// known.
    pub fn submodule_of<'a>(&self, path: &'a str) -> Option<&'a str> {
        let index = self.index.as_ref()?;
        path.match_indices('/')
            .map(|(end, _)| &path[..end])
            .find(|ancestor| index.get(*ancestor).is_some_and(|entry| entry.submodule))
    }

    /// Find the git directories of the submodules in the index that are checked out.
    fn find_submodules(&mut self) {
        let found: BTreeMap<PathBuf, PathBuf> = self
            .index
            .iter()
            .flatten()
            .filter(|(_, entry)| entry.submodule)
            .filter_map(|(path, _)| {
                let git_dir = nested_git_dir(&self.root.join(path))?;
                Some((PathBuf::from(path), git_dir))
            })
            .collect();
        if found != self.submodules {
            self.filter.set_submodules(&found);
            self.submodule_ignored
                .retain(|path, _| self.submodules.get(path) == found.get(path));
            self.submodules = found;
            self.tracking_changed = true;
        }
    }

    /// The submodules whose git directories hold one of `changed`, or are inside one.
    pub fn submodules_at(&mut self, changed: &BTreeSet<PathBuf>) -> Vec<String> {
        let known = |path: &PathBuf| self.submodules.values().any(|dir| path.starts_with(dir));
        if !changed.iter().all(known) {
            // Checked out only now, or being so: its own events come in any order.
            self.find_submodules();
        }
        let at: Vec<PathBuf> = self
            .submodules
            .iter()
            .filter(|(_, git_dir)| {
                changed
                    .iter()
                    .any(|path| path.starts_with(git_dir) || git_dir.starts_with(path))
            })
            .map(|(path, _)| path.clone())
            .collect();
        for path in &at {
            self.submodule_changed(path);
        }
        at.iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    }

    /// What a submodule tracks, or ignores, may have changed.
    fn submodule_changed(&mut self, submodule: &Path) {
        self.submodule_ignored.remove(submodule);
        self.tracking_changed = true;
    }

    /// Whether a change at `relative`, inside `submodule`, may change what git says of the
    /// submodule: then whether another commit may be checked out in it, else `None`.
    pub fn concerns_submodule(
        &mut self,
        submodule: &str,
        relative: &Path,
        is_dir: bool,
    ) -> Option<bool> {
        let submodule = Path::new(submodule);
        let inside = relative.strip_prefix(submodule).ok()?;
        let names: Vec<_> = inside.iter().map(|part| part.to_string_lossy()).collect();
        if let Some(at) = names.iter().position(|name| name == ".git") {
            let mut names: Vec<&str> = names[at + 1..].iter().map(AsRef::as_ref).collect();
            if names.is_empty() {
                // Checked out only now, or no longer.
                self.find_submodules();
                self.submodule_changed(submodule);
                return Some(true);
            }
            // As in `Engine::route`: the lock may be all that is named.
            if let Some(last) = names.last_mut() {
                *last = last.strip_suffix(".lock").unwrap_or(last);
            }
            let change = SubmoduleChange::of(&names)?;
            self.submodule_changed(submodule);
            return Some(change == SubmoduleChange::Commit);
        }
        if relative
            .file_name()
            .is_some_and(|name| name == ".gitignore")
        {
            self.ignore_rules_changed();
            return Some(false);
        }
        if !self.filter.is_ignored(relative, is_dir) {
            return Some(false);
        }
        // Read only now: most repositories have nothing ignored inside a submodule.
        let tracked = self
            .ignored_in_submodule(submodule)
            .is_none_or(|tracked| leads_to(tracked, inside));
        tracked.then_some(false)
    }

    /// Tracked paths that ignore rules match in `submodule`, relative to it; `None` when they
    /// cannot be read.
    fn ignored_in_submodule(&mut self, submodule: &Path) -> Option<&BTreeSet<PathBuf>> {
        if !self.submodule_ignored.contains_key(submodule) {
            // Not checked out, git would answer for the repository around it.
            self.submodules.get(submodule)?;
            let paths = self
                .repo
                .ignored_index_paths(Some(&submodule.to_string_lossy()))
                .ok()?;
            self.submodule_ignored.insert(
                submodule.to_owned(),
                paths.into_iter().map(PathBuf::from).collect(),
            );
        }
        self.submodule_ignored.get(submodule)
    }

    /// Whether git follows something at or beneath `path` (relative, not inside a submodule),
    /// as far as is known: while what the index holds is unknown, everything counts as
    /// tracked.
    pub fn tracks(&self, path: &str) -> bool {
        let Some(index) = &self.index else {
            return true;
        };
        if index.contains_key(path) {
            return true;
        }
        let beneath = format!("{path}/");
        index
            .range(beneath.clone()..)
            .next()
            .is_some_and(|(first, _)| first.starts_with(&beneath))
    }

    /// Ignore rules changed: load them again when next needed.
    pub fn ignore_rules_changed(&mut self) {
        self.filter.reset();
        self.submodule_ignored.clear();
        self.tracking_changed = true;
    }

    /// What git follows whatever ignore rules say, when that may have changed since last
    /// asked; `None` otherwise.
    ///
    /// # Errors
    /// * [`GitError`] when git fails; asking again then tries again.
    pub fn take_tracked(&mut self) -> Result<Option<Tracked>, GitError> {
        if !self.tracking_changed {
            return Ok(None);
        }
        let paths = self.repo.ignored_index_paths(None)?;
        self.tracking_changed = false;
        let mut ignored: BTreeSet<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
        let submodules = self.submodules.clone();
        for submodule in submodules.keys() {
            if let Some(inside) = self.ignored_in_submodule(submodule) {
                ignored.extend(inside.iter().map(|path| submodule.join(path)));
            }
        }
        Ok(Some(Tracked {
            ignored,
            submodules,
        }))
    }

    /// How `HEAD` moved since last seen.
    pub fn head_move(&mut self) -> Result<HeadMove, GitError> {
        let current = self.repo.rev_parse("HEAD").ok();
        let mut paths = if current == self.head {
            Vec::new()
        } else {
            let previous = std::mem::replace(&mut self.head, current.clone());
            let (Some(from), Some(to)) = (previous, current) else {
                self.head_unsettled.clear();
                return Ok(HeadMove::Unknown);
            };
            self.repo.paths_between(&from, &to)?
        };
        // Paths last measured against another `HEAD` are checked too, even when `HEAD` is
        // back where it was last read.
        paths.extend(std::mem::take(&mut self.head_unsettled));
        Ok(if paths.is_empty() {
            HeadMove::Same
        } else {
            HeadMove::Paths(paths)
        })
    }

    /// Wait briefly (at most [`LOCK_WAIT`]) while git holds the lock on `file` of this
    /// worktree's git directory, so a write in progress is read once finished.
    pub fn await_unlocked(&self, file: &str) {
        let lock = self.git_dir.join(format!("{file}.lock"));
        let deadline = Instant::now() + LOCK_WAIT;
        while lock.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Wait briefly (at most [`LOCK_WAIT`]) while git makes the git directory of a submodule:
    /// until that is whole, `git status` fails for the entire worktree.
    pub fn await_submodules(&self) {
        let submodules: Vec<PathBuf> = self
            .index
            .iter()
            .flatten()
            .filter(|(_, entry)| entry.submodule)
            .map(|(path, _)| self.root.join(path))
            .collect();
        let half_made = || {
            submodules.iter().any(|root| {
                root.join(".git").exists()
                    && nested_git_dir(root).is_none_or(|git_dir| {
                        ["HEAD", "objects", "refs"]
                            .iter()
                            .any(|name| !git_dir.join(name).exists())
                    })
            })
        };
        let deadline = Instant::now() + LOCK_WAIT;
        while half_made() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Read the branch header (upstream and ahead/behind) again.
    pub fn header(&mut self) -> Result<(), GitError> {
        self.branch = self.repo.status_scoped(StatusScope::Header)?.branch;
        Ok(())
    }

    pub fn head(&self) -> Option<&str> {
        self.head.as_deref()
    }

    pub fn status(&self) -> StatusSnapshot {
        StatusSnapshot {
            branch: self.branch.clone(),
            entries: self.entries.values().cloned().collect(),
        }
    }

    /// Count lines as `modes` say (for every client showing this worktree) and untracked
    /// files within `limits`; a change takes a full scan to apply.
    pub fn set_counting(&mut self, modes: Modes, limits: UntrackedLimits) {
        if self.modes != modes || self.limits != limits {
            self.modes = modes;
            self.limits = limits;
            self.loaded = false;
        }
    }

    /// Line counts as `mode` measures them; [`LineCounts::Off`] when not counted that way.
    pub fn counts(&self, mode: CountsMode) -> LineCounts {
        let untracked = self
            .untracked
            .iter()
            .map(|(path, cached)| (path.clone(), cached.stats));
        match mode {
            CountsMode::Total if self.modes.total => {
                let mut total = self.total.clone();
                total.extend(untracked);
                LineCounts::Total(total)
            }
            CountsMode::Split if self.modes.split => {
                let mut unstaged = self.unstaged.clone();
                unstaged.extend(untracked);
                LineCounts::Split {
                    staged: self.staged.clone(),
                    unstaged,
                }
            }
            _ => LineCounts::Off,
        }
    }

    /// Every changed line, staged, unstaged and untracked together.
    pub fn total(&self) -> LineStats {
        let tracked: LineStats = if self.modes.total {
            self.total.values().copied().sum()
        } else {
            self.staged
                .values()
                .chain(self.unstaged.values())
                .copied()
                .sum()
        };
        std::iter::once(tracked)
            .chain(self.untracked.values().map(|cached| cached.stats))
            .sum()
    }

    /// Count untracked files again, within `paths` or everywhere, reusing counts of files
    /// whose size and modification time are unchanged.
    fn recount_untracked(&mut self, paths: Option<&BTreeSet<String>>) {
        if !self.modes.any() {
            self.untracked.clear();
            return;
        }
        let within = |path: &str| paths.is_none_or(|paths| covers(paths, path));
        let mut previous = std::mem::take(&mut self.untracked);
        // Counts outside the checked paths stand; inside, they are rebuilt.
        self.untracked = previous
            .iter()
            .filter(|(path, _)| !within(path))
            .filter(|(path, _)| {
                self.entries
                    .get(*path)
                    .is_some_and(StatusEntry::is_untracked)
            })
            .map(|(path, cached)| (path.clone(), *cached))
            .collect();
        let candidates: Vec<String> = self
            .entries
            .values()
            .filter(|entry| entry.is_untracked() && within(&entry.path))
            .map(|entry| entry.path.clone())
            .collect();
        for path in candidates {
            if self.untracked.len() >= self.limits.files {
                break;
            }
            let Ok(metadata) = std::fs::symlink_metadata(self.root.join(&path)) else {
                continue;
            };
            let (modified, len) = (metadata.modified().ok(), metadata.len());
            if let Some(cached) = previous.remove(&path)
                && cached.modified == modified
                && cached.len == len
                && modified.is_some()
            {
                self.untracked.insert(path, cached);
                continue;
            }
            let counted = self
                .repo
                .untracked_line_stats([path.as_str()], 1, self.limits.bytes);
            if let Some(stats) = counted.into_values().next() {
                self.untracked.insert(
                    path,
                    CachedCount {
                        modified,
                        len,
                        stats,
                    },
                );
            }
        }
    }
}

/// `path` with symbolic links resolved, as change events report it; itself when it cannot
/// be resolved.
pub fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// The git directory of the repository checked out at `root`, if there is one.
fn nested_git_dir(root: &Path) -> Option<PathBuf> {
    let link = root.join(".git");
    if link.is_dir() {
        return Some(canonical(&link));
    }
    let content = std::fs::read_to_string(link).ok()?;
    let git_dir = root.join(content.strip_prefix("gitdir:")?.trim());
    git_dir.is_dir().then(|| canonical(&git_dir))
}

/// Whether `path` is one of `paths` or beneath one of them. The empty path covers all.
pub fn covers(paths: &BTreeSet<String>, path: &str) -> bool {
    if paths.contains("") || paths.contains(path) {
        return true;
    }
    path.match_indices('/')
        .any(|(index, _)| paths.contains(&path[..index]))
}

/// `paths` without those another covers, widened to parent directories until one query
/// can name them; `None` when that reaches the root.
fn narrow(paths: &BTreeSet<String>) -> Option<BTreeSet<String>> {
    let mut paths = minimal(paths);
    while paths.len() > PATHS_PER_QUERY {
        paths = minimal(
            &paths
                .into_iter()
                .map(|path| {
                    path.rsplit_once('/')
                        .map_or_default(|(parent, _)| parent.to_owned())
                })
                .collect(),
        );
    }
    (!paths.contains("")).then_some(paths)
}

fn minimal(paths: &BTreeSet<String>) -> BTreeSet<String> {
    if paths.contains("") {
        return BTreeSet::from([String::new()]);
    }
    paths
        .iter()
        .filter(|path| {
            !path
                .match_indices('/')
                .any(|(index, _)| paths.contains(&path[..index]))
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    #[test]
    fn directories_cover_their_contents() {
        let paths = set(&["src", "README.md"]);
        assert!(covers(&paths, "src/main.rs"));
        assert!(covers(&paths, "src"));
        assert!(!covers(&paths, "srcs/main.rs"));
        assert!(!covers(&paths, "docs/README.md"));
        assert!(covers(&set(&[""]), "anything"));
    }

    #[test]
    fn narrowing_widens_bursts_to_directories() {
        assert_eq!(narrow(&set(&["a/b", "a", "c"])), Some(set(&["a", "c"])));
        let burst: BTreeSet<String> = (0..1000).map(|index| format!("gen/{index}.rs")).collect();
        assert_eq!(narrow(&burst), Some(set(&["gen"])));
        let scattered: BTreeSet<String> = (0..1000).map(|index| format!("{index}.rs")).collect();
        assert_eq!(narrow(&scattered), None);
    }
}
