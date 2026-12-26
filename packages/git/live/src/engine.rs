//! Turns change events into the narrowest git queries, for every worktree some client cares
//! about.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use bcode_git::models::{LineStats, StatusSnapshot};
use bcode_git::{CommandLog, Repository};
use serde::{Deserialize, Serialize};

use crate::counts::{CountsMode, LineCounts, Modes};
use crate::scan::{ScannerKind, StatusScanner, scanner};
use crate::source::{Tracked, WatchHealth, WatchKind, WatchTarget, wants_git_dir};
use crate::worktree::{HeadMove, SubmoduleChange, UntrackedLimits, WorktreeState, canonical};

/// Untracked files counted in a worktree a client shows.
const SHOWN_UNTRACKED: UntrackedLimits = UntrackedLimits {
    files: 2000,
    bytes: 4 * 1024 * 1024,
};
/// Untracked files counted in a worktree measured only for its total.
const OTHER_UNTRACKED: UntrackedLimits = UntrackedLimits {
    files: 500,
    bytes: 1024 * 1024,
};
/// Most other worktrees scanned at once.
const PARALLEL_SCANS: usize = 4;

/// What one client wants kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineConfig {
    /// How the client's own worktree's lines are counted.
    pub counts: CountsMode,
    /// Also keep the line totals of the repository's other worktrees.
    pub other_worktrees: bool,
    /// Most other worktrees kept. The largest among all clients applies, and worktrees that
    /// clients show do not count toward it.
    pub max_other_worktrees: usize,
    /// How full scans run.
    pub scanner: ScannerKind,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            counts: CountsMode::Off,
            other_worktrees: false,
            max_other_worktrees: 16,
            scanner: ScannerKind::Plain,
        }
    }
}

/// Work asked of live state besides reacting to change events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    /// Scan every worktree fully.
    Full,
    /// Check the index and `HEAD` of every worktree, as after running a git command.
    ///
    /// Without watching, changes to files alone (as by `git restore`) are found only by
    /// [`Self::Full`].
    Check,
    /// Count the client's own worktree's lines this way from now on.
    Counts(CountsMode),
}

/// Status and line counts of a client's own worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeSnapshot {
    /// Status, entries sorted by path.
    pub status: StatusSnapshot,
    /// Line counts.
    pub counts: LineCounts,
    /// `HEAD` commit the counts were measured against, `None` while unborn.
    pub head: Option<String>,
}

/// Lines changed in another worktree.
///
/// At most 500 untracked files of at most 1 MiB each are counted, or as many as in
/// [`LineCounts`] while a client shows the worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeTotal {
    /// Staged, unstaged and untracked changes together.
    pub total: LineStats,
}

/// What changed for one client since its last update.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveUpdate {
    /// The client's own worktree, when its status or counts changed.
    pub primary: Option<WorktreeSnapshot>,
    /// Other worktrees whose totals or `HEAD` changed, by the path git lists them under,
    /// with the `HEAD` they were measured against.
    pub totals: BTreeMap<PathBuf, (Option<String>, WorktreeTotal)>,
    /// Other worktrees no longer kept.
    pub removed: Vec<PathBuf>,
    /// Refs, stashes, tags, configuration, operations in progress or the worktree list
    /// changed; reload what shows them. Only change events and their loss set this: after a
    /// [`Request`] without watching, reload regardless.
    pub metadata: bool,
    /// Change events named files in the client's own worktree; lost events and
    /// [`Request::Full`] do not set this.
    pub files: bool,
    /// Failures, as messages.
    ///
    /// Failures to scan another worktree are left out: its total may then be missing or wrong.
    pub errors: Vec<String>,
    /// How changes are watched, when that changed (a new client is told unless native).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<WatchHealth>,
    /// Whether every change is seen from now on, by native events or by polling them.
    /// Otherwise something cannot be watched, and only requests are sure to find changes.
    #[serde(default)]
    pub watching: bool,
    /// Work done so far by the engine serving the client.
    pub stats: EngineStats,
}

impl LiveUpdate {
    /// Whether nothing changed ([`Self::watching`] and the work done aside).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.primary.is_none()
            && self.totals.is_empty()
            && self.removed.is_empty()
            && !self.metadata
            && !self.files
            && self.errors.is_empty()
            && self.watch.is_none()
    }
}

/// Work an engine has done since it started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineStats {
    /// Change event paths received.
    pub events: u64,
    /// Full status scans of a worktree.
    pub full_scans: u64,
    /// Status checks narrowed to changed paths.
    pub path_checks: u64,
    /// Paths named by those checks.
    pub paths_checked: u64,
    /// Readings of index entries.
    pub index_reads: u64,
    /// Readings of `HEAD`.
    pub head_reads: u64,
    /// Readings of the branch header alone.
    pub header_reads: u64,
    /// Change events the watcher handled.
    pub watch_events: u64,
    /// Directory trees the watcher walked to start watching them.
    pub watch_walks: u64,
}

/// A change to the set of watched locations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchChange {
    /// Start watching.
    Watch(WatchTarget),
    /// Stop watching this path.
    Unwatch(PathBuf),
}

/// One client's interest in a repository.
#[derive(Debug, Clone)]
pub struct Interest {
    /// The client's own worktree.
    pub repo: Repository,
    /// What it wants kept.
    pub config: EngineConfig,
}

/// What one round of work changed, for [`crate::Subscriber`]s to report.
#[derive(Debug, Clone, Default)]
pub struct Applied {
    /// Worktrees (as change events name their roots) with changed files.
    pub files: BTreeSet<PathBuf>,
    /// Git metadata changed.
    pub metadata: bool,
    /// Failures, with the worktree they concern (`None`: the whole repository).
    pub errors: Vec<(Option<PathBuf>, String)>,
    /// Worktrees no longer kept, by the path git lists them under.
    pub removed: Vec<PathBuf>,
}

/// Work gathered from change events and requests, applied together.
#[derive(Debug, Default)]
// Each flag is an independent kind of pending work.
#[allow(clippy::struct_excessive_bools)]
pub struct Pending {
    full: bool,
    full_roots: BTreeSet<PathBuf>,
    paths: BTreeMap<PathBuf, BTreeSet<String>>,
    ignore_dirs: BTreeMap<PathBuf, BTreeSet<String>>,
    /// Changed paths in the git directories of submodules, by worktree root.
    modules: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    index: BTreeSet<PathBuf>,
    heads: BTreeSet<PathBuf>,
    /// Local branches moved: check every `HEAD`.
    refs: bool,
    /// Upstream refs moved: read every branch header.
    remote: bool,
    metadata: bool,
    worktree_list: bool,
    check: bool,
}

impl Pending {
    /// Whether nothing is pending.
    pub fn is_empty(&self) -> bool {
        !self.full
            && self.full_roots.is_empty()
            && self.paths.is_empty()
            && self.ignore_dirs.is_empty()
            && self.modules.is_empty()
            && self.index.is_empty()
            && self.heads.is_empty()
            && !self.refs
            && !self.remote
            && !self.metadata
            && !self.worktree_list
            && !self.check
    }

    /// Add a request that concerns every worktree. Per-client requests
    /// ([`Request::Counts`]) change interests instead and are ignored here.
    pub const fn request(&mut self, request: Request) {
        match request {
            Request::Full => {
                self.full = true;
                self.worktree_list = true;
            }
            Request::Check => self.check = true,
            Request::Counts(_) => {}
        }
    }
}

/// Live state of one repository's worktrees: those clients show in detail, others as
/// totals. Worktrees are keyed by their root as change events name it.
pub struct Engine {
    scanner: Box<dyn StatusScanner>,
    scanner_kind: ScannerKind,
    log: CommandLog,
    /// A worktree of the repository, to list the others.
    repo: Repository,
    /// Common git directory, as change events name it.
    common_dir: PathBuf,
    worktrees: BTreeMap<PathBuf, WorktreeState>,
    interests: Vec<Interest>,
    watch_changes: Vec<WatchChange>,
    /// The kept set needs working out again before the next round.
    unsynced: bool,
    stats: EngineStats,
    /// Results of working out the kept set, for the next round's report.
    carried: Applied,
    /// Worktrees measured only for their totals whose full scans wait for
    /// [`Self::scan_owed`], so clients see their own worktrees first.
    owed: BTreeSet<PathBuf>,
    /// Listing the other worktrees waits for [`Self::prepare_owed`].
    list_owed: bool,
    /// How changes are watched.
    watch_health: WatchHealth,
}

impl Engine {
    /// An engine for the repository `repo` belongs to, keeping nothing until interests are
    /// set.
    #[must_use]
    pub fn new(repo: &Repository, scanner_kind: ScannerKind) -> Self {
        let common_dir = canonical(&repo.paths().common_dir);
        Self {
            scanner: scanner(scanner_kind),
            scanner_kind,
            log: CommandLog::default(),
            repo: repo.clone(),
            watch_changes: vec![WatchChange::Watch(WatchTarget {
                path: common_dir.clone(),
                kind: WatchKind::GitDir,
            })],
            common_dir,
            worktrees: BTreeMap::new(),
            interests: Vec::new(),
            unsynced: true,
            stats: EngineStats::default(),
            carried: Applied::default(),
            owed: BTreeSet::new(),
            list_owed: false,
            watch_health: WatchHealth::Native,
        }
    }

    /// Name of the full-scan strategy in use.
    #[must_use]
    pub fn scanner_name(&self) -> &'static str {
        self.scanner.name()
    }

    /// Use this full-scan strategy from now on.
    pub fn set_scanner(&mut self, kind: ScannerKind) {
        if kind != self.scanner_kind {
            self.scanner = scanner(kind);
            self.scanner_kind = kind;
        }
    }

    /// Work done so far.
    #[must_use]
    pub const fn stats(&self) -> EngineStats {
        self.stats
    }

    /// Record the watcher's work, to report with the engine's own.
    pub const fn note_watching(&mut self, counters: crate::source::WatchCounters) {
        self.stats.watch_events = counters.events;
        self.stats.watch_walks = counters.walks;
    }

    /// Record how changes are watched, to report to clients.
    pub fn note_health(&mut self, health: WatchHealth) {
        self.watch_health = health;
    }

    /// How changes are watched.
    #[must_use]
    pub const fn watch_health(&self) -> &WatchHealth {
        &self.watch_health
    }

    /// Keep what `interests` ask for (all clients' interests together). Worktrees newly
    /// kept, or counted differently, are scanned in the next round. Their `scanner` is
    /// ignored; see [`Self::set_scanner`].
    pub fn set_interests(&mut self, interests: Vec<Interest>) {
        self.interests = interests;
        self.unsynced = true;
    }

    /// Locations to start or stop watching since last asked.
    pub fn take_watch_changes(&mut self) -> Vec<WatchChange> {
        std::mem::take(&mut self.watch_changes)
    }

    /// What git follows whatever ignore rules say, of each scanned worktree where that may
    /// have changed since last asked, by its root; and failures to read it. Reading it
    /// matches every index entry against the rules, so only ask for a source that needs them.
    pub fn take_tracked(&mut self) -> (BTreeMap<PathBuf, Tracked>, Vec<String>) {
        let mut tracked = BTreeMap::new();
        let mut errors = Vec::new();
        for (root, worktree) in &mut self.worktrees {
            if !worktree.loaded {
                continue;
            }
            match worktree.take_tracked() {
                Ok(Some(paths)) => {
                    tracked.insert(root.clone(), paths);
                }
                Ok(None) => {}
                Err(error) => errors.push(error.message()),
            }
        }
        (tracked, errors)
    }

    /// The root (as change events name it) of the worktree containing `repo`.
    #[must_use]
    pub fn root_of(repo: &Repository) -> PathBuf {
        canonical(repo.root())
    }

    /// Status and counts of the worktree at `root`, counted as `counts`; `None` until
    /// scanned. The counts are [`LineCounts::Off`] when interests do not have the worktree
    /// counted that way.
    #[must_use]
    pub fn snapshot(&self, root: &Path, counts: CountsMode) -> Option<WorktreeSnapshot> {
        let worktree = self
            .worktrees
            .get(root)
            .filter(|worktree| worktree.loaded)?;
        Some(WorktreeSnapshot {
            status: worktree.status(),
            counts: worktree.counts(counts),
            head: worktree.head().map(str::to_owned),
        })
    }

    /// Totals of every scanned worktree: the path git lists it under, its root, its `HEAD`
    /// and its total (zero when its lines are not counted).
    pub fn totals(&self) -> impl Iterator<Item = (&Path, &Path, WorktreeTotalAt)> {
        self.worktrees
            .iter()
            .filter(|(_, worktree)| worktree.loaded)
            .map(|(root, worktree)| {
                (
                    worktree.listed.as_deref().unwrap_or(&worktree.root),
                    root.as_path(),
                    (
                        worktree.head().map(str::to_owned),
                        WorktreeTotal {
                            total: worktree.total(),
                        },
                    ),
                )
            })
    }

    /// Record what a change at `path` (as change events name it) needs.
    pub fn route(&mut self, path: &Path, pending: &mut Pending) {
        self.stats.events += 1;
        if let Ok(relative) = path.strip_prefix(&self.common_dir) {
            let mut parts: Vec<String> = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect();
            // git writes `X` by renaming `X.lock` over it, and a filesystem may report only
            // the lock's name for that; either way `X` changed.
            if let Some(last) = parts.last_mut()
                && let Some(base) = last.strip_suffix(".lock")
            {
                *last = base.to_owned();
            }
            self.route_git(&parts, pending);
            return;
        }
        let Some((root, worktree)) = self
            .worktrees
            .iter_mut()
            .filter(|(root, _)| path.starts_with(root))
            .max_by_key(|(root, _)| root.components().count())
        else {
            return;
        };
        let Ok(relative) = path.strip_prefix(root) else {
            return;
        };
        let Some(first) = relative.components().next() else {
            return;
        };
        if first.as_os_str() == ".git" {
            return;
        }
        let text = relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let name = relative.file_name().unwrap_or_default();
        if let Some(submodule) = worktree.submodule_of(&text).map(str::to_owned) {
            // Git tells of a submodule as a whole, never of paths inside.
            if let Some(moved) = worktree.concerns_submodule(&submodule, relative, path.is_dir()) {
                pending.metadata |= moved;
                pending
                    .paths
                    .entry(root.clone())
                    .or_default()
                    .insert(submodule);
            }
            return;
        }
        if name == ".gitignore" {
            let parent = text
                .rsplit_once('/')
                .map_or_default(|(parent, _)| parent.to_owned());
            pending
                .ignore_dirs
                .entry(root.clone())
                .or_default()
                .insert(parent);
        } else if name == ".gitmodules" {
            pending.metadata = true;
        } else if worktree.filter.is_ignored(relative, path.is_dir()) && !worktree.tracks(&text) {
            // Git follows what the index holds whatever the rules say (`git add -f`). An index
            // written but not read yet does no harm: its own event has its paths checked.
            return;
        }
        pending.paths.entry(root.clone()).or_default().insert(text);
    }

    fn route_git(&self, parts: &[String], pending: &mut Pending) {
        let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
        match parts.as_slice() {
            ["worktrees"] | ["worktrees", _] => {
                pending.worktree_list = true;
                pending.metadata = true;
            }
            ["worktrees", name, rest @ ..] => {
                let git_dir = self.common_dir.join("worktrees").join(name);
                if let Some(root) = self.root_of_git_dir(&git_dir) {
                    route_own(&root, &git_dir, rest, pending);
                } else if matches!(rest, ["gitdir" | "commondir" | "HEAD"]) {
                    // A worktree being added.
                    pending.worktree_list = true;
                    pending.metadata = true;
                }
            }
            ["refs", "heads", ..] | ["packed-refs"] => {
                pending.refs = true;
                pending.metadata = true;
            }
            ["refs", "remotes", ..] | ["FETCH_HEAD"] => {
                pending.remote = true;
                pending.metadata = true;
            }
            ["refs", ..] | ["config"] | ["logs", "refs"] | ["logs", "refs", "stash"] => {
                pending.metadata = true;
            }
            ["info", "exclude"] => {
                for root in self.worktrees.keys() {
                    pending
                        .ignore_dirs
                        .entry(root.clone())
                        .or_default()
                        .insert(String::new());
                }
            }
            [] | ["objects" | "logs" | "hooks" | "lfs" | "info", ..] => {}
            rest => {
                if let Some(root) = self.root_of_git_dir(&self.common_dir) {
                    route_own(&root, &self.common_dir, rest, pending);
                } else if matches!(rest, ["HEAD" | "index"]) {
                    pending.metadata = true;
                }
            }
        }
    }

    fn root_of_git_dir(&self, git_dir: &Path) -> Option<PathBuf> {
        self.worktrees
            .iter()
            .find(|(_, worktree)| worktree.git_dir == git_dir)
            .map(|(root, _)| root.clone())
    }

    /// Record that events under `path` (everywhere when `None`) were lost.
    pub fn rescan(&self, path: Option<&Path>, pending: &mut Pending) {
        let Some(path) = path else {
            pending.full = true;
            pending.metadata = true;
            pending.worktree_list = true;
            return;
        };
        if path.starts_with(&self.common_dir) {
            pending.check = true;
            pending.remote = true;
            pending.metadata = true;
            pending.worktree_list = true;
            return;
        }
        match self
            .worktrees
            .keys()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
        {
            Some(root) => {
                pending.full_roots.insert(root.clone());
            }
            None => pending.full = true,
        }
    }

    /// Record that the watch of a location is lost: it may be a worktree that was removed.
    pub const fn lost(pending: &mut Pending) {
        pending.worktree_list = true;
        pending.metadata = true;
    }

    /// Whether `path` is still to be watched, once [`Self::prepare`] has brought the kept
    /// worktrees up to date.
    #[must_use]
    pub fn watches(&self, path: &Path) -> bool {
        path == self.common_dir || self.worktrees.contains_key(path)
    }

    /// Bring the set of kept worktrees up to date before `pending` is applied, so their
    /// watches can start before they are scanned. [`Self::apply`] does this itself when
    /// needed.
    pub fn prepare(&mut self, pending: &mut Pending) {
        if pending.worktree_list || self.unsynced {
            // A shown worktree not scanned yet comes first: listing the others waits for
            // [`Self::prepare_owed`].
            let unscanned = self.interests.iter().any(|interest| {
                self.worktrees
                    .get(&Self::root_of(&interest.repo))
                    .is_none_or(|worktree| !worktree.loaded)
            });
            self.list_owed = unscanned && self.others_wanted().is_some();
            self.sync_worktrees(!self.list_owed);
        }
        pending.worktree_list = false;
    }

    /// Bring the set of kept worktrees fully up to date before [`Self::scan_owed`], so
    /// the watches of other worktrees start before they are scanned.
    pub fn prepare_owed(&mut self) {
        if std::mem::take(&mut self.list_owed) {
            self.sync_worktrees(true);
        }
        let shown: BTreeSet<PathBuf> = self
            .interests
            .iter()
            .map(|interest| Self::root_of(&interest.repo))
            .collect();
        self.owed.extend(
            self.worktrees
                .iter()
                .filter(|(root, worktree)| {
                    // One that failed is scanned again when that is due.
                    !worktree.loaded && worktree.retry_at().is_none() && !shown.contains(*root)
                })
                .map(|(root, _)| root.clone()),
        );
    }

    /// Carry out `pending` for every kept worktree. Where a worktree no client shows is
    /// known beforehand to need a full scan, it is owed instead (see [`Self::scan_owed`]),
    /// so a client's own worktree does not wait for it; a full scan found necessary only
    /// while narrowing runs at once.
    pub fn apply(&mut self, mut pending: Pending) -> Applied {
        self.prepare(&mut pending);
        let mut applied = std::mem::take(&mut self.carried);
        applied.metadata |= pending.metadata;
        applied.files = pending.paths.keys().cloned().collect();
        let shown: BTreeSet<PathBuf> = self
            .interests
            .iter()
            .map(|interest| Self::root_of(&interest.repo))
            .collect();
        let roots: Vec<PathBuf> = self.worktrees.keys().cloned().collect();
        for root in roots {
            if self.waits(&root, &pending) {
                continue;
            }
            if !shown.contains(&root) && self.needs_full(&root, &pending) {
                self.owed.insert(root);
                continue;
            }
            if let Err(error) = self.apply_to(&root, &mut pending) {
                applied.errors.push((Some(root), error.message()));
            }
        }
        applied
    }

    /// Whether [`Self::apply`] left full scans owed.
    #[must_use]
    pub fn owes_scans(&self) -> bool {
        self.list_owed || !self.owed.is_empty()
    }

    /// Carry out the work [`Self::apply`] left owed, scanning several worktrees at once.
    pub fn scan_owed(&mut self) -> Applied {
        self.prepare_owed();
        let owed = std::mem::take(&mut self.owed);
        let mut groups: Vec<Vec<(&PathBuf, &mut WorktreeState)>> = Vec::new();
        for (index, entry) in self
            .worktrees
            .iter_mut()
            .filter(|(root, _)| owed.contains(*root))
            .enumerate()
        {
            match groups.get_mut(index % PARALLEL_SCANS) {
                Some(group) => group.push(entry),
                None => groups.push(vec![entry]),
            }
        }
        let kind = self.scanner_kind;
        let mut applied = std::mem::take(&mut self.carried);
        std::thread::scope(|scope| {
            let handles: Vec<_> = groups
                .into_iter()
                .map(|group| {
                    scope.spawn(move || {
                        let mut scanner = scanner(kind);
                        group
                            .into_iter()
                            .filter_map(|(root, worktree)| {
                                worktree
                                    .full(scanner.as_mut())
                                    .err()
                                    .map(|error| (Some(root.clone()), error.message()))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            for handle in handles {
                if let Ok(errors) = handle.join() {
                    applied.errors.extend(errors);
                }
            }
        });
        self.stats.full_scans += owed.len() as u64;
        applied
    }

    /// Whether `root` needs a full scan for `pending`, before trying to narrow it.
    fn needs_full(&self, root: &PathBuf, pending: &Pending) -> bool {
        pending.full
            || pending.full_roots.contains(root)
            || self
                .worktrees
                .get(root)
                .is_some_and(|worktree| !worktree.loaded || worktree.retry_at().is_some())
    }

    /// Whether git failed for `root` and it is too early to try again. Nothing `pending` says
    /// is lost, as everything is scanned then; only a request for that comes first.
    fn waits(&self, root: &PathBuf, pending: &Pending) -> bool {
        !pending.full
            && !pending.full_roots.contains(root)
            && self
                .worktrees
                .get(root)
                .is_some_and(|worktree| worktree.retry_at().is_some_and(|at| at > Instant::now()))
    }

    /// When the next worktree git failed for is due to be scanned again.
    #[must_use]
    pub fn retry_at(&self) -> Option<Instant> {
        self.worktrees
            .values()
            .filter_map(WorktreeState::retry_at)
            .min()
    }

    /// Have the next round scan every worktree git failed for, whether due or not.
    pub fn retry_now(&mut self) {
        for worktree in self.worktrees.values_mut() {
            worktree.retry_now();
        }
    }

    /// Carry out `pending` for the worktree at `root`. A failed query takes the changes it was
    /// for with it, so everything is scanned again: at once, as git also fails while another
    /// command is halfway (checking out a submodule), and if that fails too, after a while
    /// (see [`Self::retry_at`]).
    fn apply_to(
        &mut self,
        root: &PathBuf,
        pending: &mut Pending,
    ) -> Result<(), bcode_git::GitError> {
        let needs_full = self.needs_full(root, pending);
        let Some(worktree) = self.worktrees.get_mut(root) else {
            return Ok(());
        };
        let failing = worktree.retry_at().is_some();
        let mut done = if needs_full {
            Ok(false)
        } else {
            narrowed(worktree, root, pending, &mut self.stats)
        };
        if matches!(done, Ok(false)) {
            self.stats.full_scans += 1;
            done = worktree.full(self.scanner.as_mut()).map(|()| true);
        }
        if done.is_err() && !failing {
            worktree.await_submodules();
            self.stats.full_scans += 1;
            done = worktree.full(self.scanner.as_mut()).map(|()| true);
        }
        done.map(|_| ())
    }

    /// Largest number of other worktrees any interest wants measured; `None` when none do.
    fn others_wanted(&self) -> Option<usize> {
        self.interests
            .iter()
            .filter(|interest| interest.config.other_worktrees)
            .map(|interest| interest.config.max_other_worktrees)
            .max()
    }

    /// Keep the worktrees interests ask for, and watch them. Without `with_others`, other
    /// worktrees are neither listed nor dropped.
    fn sync_worktrees(&mut self, with_others: bool) {
        self.unsynced = false;
        // Worktrees shown in detail, with how their lines are counted.
        let mut wanted: BTreeMap<PathBuf, (Repository, Modes, UntrackedLimits)> = BTreeMap::new();
        for interest in &self.interests {
            let root = Self::root_of(&interest.repo);
            let entry = wanted
                .entry(root)
                .or_insert_with(|| (interest.repo.clone(), Modes::default(), SHOWN_UNTRACKED));
            entry.1.add(interest.config.counts);
        }
        // The rest of the repository's worktrees, measured for their totals.
        let others = self.others_wanted();
        let mut listed: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
        if let Some(max) = others.filter(|_| with_others) {
            match self.repo.worktrees() {
                Ok(list) => {
                    let mut added = 0;
                    for worktree in list {
                        if worktree.bare || worktree.prunable {
                            continue;
                        }
                        let root = canonical(&worktree.path);
                        listed.insert(root.clone(), worktree.path.clone());
                        if wanted.contains_key(&root) || added >= max {
                            continue;
                        }
                        let repo = match self.worktrees.get(&root) {
                            Some(existing) => existing.repo.clone(),
                            None => match Repository::discover(&worktree.path, self.log.clone()) {
                                Ok(repo) => repo,
                                Err(_) => continue,
                            },
                        };
                        added += 1;
                        wanted.insert(root, (repo, Modes::total(), OTHER_UNTRACKED));
                    }
                }
                Err(error) => self.carried.errors.push((None, error.message())),
            }
        }
        if others.is_some() {
            // Every kept worktree may be another client's "other": measure its total.
            for (_, modes, _) in wanted.values_mut() {
                modes.total = true;
            }
        }
        let stale: Vec<PathBuf> = self
            .worktrees
            .keys()
            .filter(|root| with_others && !wanted.contains_key(*root))
            .cloned()
            .collect();
        for root in stale {
            if let Some(worktree) = self.worktrees.remove(&root) {
                self.watch_changes.push(WatchChange::Unwatch(root));
                self.carried
                    .removed
                    .push(worktree.listed.unwrap_or(worktree.root));
            }
        }
        for (root, (repo, modes, limits)) in wanted {
            let worktree = self.worktrees.entry(root.clone()).or_insert_with(|| {
                self.watch_changes.push(WatchChange::Watch(WatchTarget {
                    path: root.clone(),
                    kind: WatchKind::Worktree {
                        common_dir: self.common_dir.clone(),
                    },
                }));
                WorktreeState::new(repo, &self.common_dir, modes, limits)
            });
            worktree.set_counting(modes, limits);
            if with_others {
                worktree.listed = listed.get(&root).cloned();
            }
        }
    }
}

/// A worktree's `HEAD` and total.
pub type WorktreeTotalAt = (Option<String>, WorktreeTotal);

/// Bring `worktree` up to date with narrowed queries; `false` when it needs a full scan.
fn narrowed(
    worktree: &mut WorktreeState,
    root: &PathBuf,
    pending: &mut Pending,
    stats: &mut EngineStats,
) -> Result<bool, bcode_git::GitError> {
    let mut paths = pending.paths.remove(root).unwrap_or_default();
    if let Some(directories) = pending.ignore_dirs.remove(root) {
        worktree.ignore_rules_changed();
        paths.extend(directories);
    }
    if pending.check || pending.index.contains(root) {
        stats.index_reads += 1;
        worktree.await_unlocked("index");
        match worktree.index_changes()? {
            Some(changed) => paths.extend(changed),
            None => return Ok(false),
        }
    }
    if let Some(changed) = pending.modules.remove(root) {
        paths.extend(worktree.submodules_at(&changed));
    }
    let mut header = pending.remote;
    if pending.check || pending.refs || pending.heads.contains(root) {
        header = true;
        stats.head_reads += 1;
        worktree.await_unlocked("HEAD");
        match worktree.head_move()? {
            HeadMove::Same => {}
            HeadMove::Paths(changed) => paths.extend(changed),
            HeadMove::Unknown => return Ok(false),
        }
    }
    if !paths.is_empty() {
        stats.path_checks += 1;
        stats.paths_checked += paths.len() as u64;
        return worktree.verify(&paths);
    }
    if header {
        stats.header_reads += 1;
        worktree.header()?;
    }
    Ok(true)
}

/// Route a change inside one worktree's own git directory.
fn route_own(root: &Path, git_dir: &Path, parts: &[&str], pending: &mut Pending) {
    match parts {
        ["modules", inside @ ..] => {
            let relative: PathBuf = parts.iter().collect();
            let path = git_dir.join(&relative);
            // A directory is named when its watch started late: anything in it may be new.
            let change = SubmoduleChange::of(inside).or_else(|| {
                (path.is_dir() && wants_git_dir(git_dir, &relative))
                    .then_some(SubmoduleChange::Commit)
            });
            if let Some(change) = change {
                pending.metadata |= change == SubmoduleChange::Commit;
                pending
                    .modules
                    .entry(root.to_owned())
                    .or_default()
                    .insert(path);
            }
        }
        ["index"] => {
            pending.index.insert(root.to_owned());
        }
        ["HEAD"] => {
            pending.heads.insert(root.to_owned());
            pending.metadata = true;
        }
        ["MERGE_HEAD" | "CHERRY_PICK_HEAD" | "REVERT_HEAD" | "REBASE_HEAD" | "BISECT_LOG"]
        | ["rebase-merge" | "rebase-apply" | "sequencer", ..]
        | ["logs", "HEAD"] => pending.metadata = true,
        _ => {}
    }
}
