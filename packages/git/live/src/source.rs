//! Where change events come from.
//!
//! Every backend implements [`ChangeSource`] and reports [`SourceEvent`]s through one sink,
//! so the engine never depends on how an operating system watches files:
//!
//! * [`RecursiveSource`]: one native recursive watch per tree (`FSEvents` on macOS,
//!   `ReadDirectoryChangesW` on Windows); the engine filters out ignored paths as events
//!   arrive.
//! * [`PrunedSource`]: one watch per directory that git does not ignore (inotify on Linux,
//!   where recursive watching would watch ignored trees such as `target/` and exhaust the
//!   per-user watch limit), following directories as they appear. [`PrunedSource::polling`]
//!   compares those directories' entries on an interval instead, for when native events fail.
//! * [`GuardedSource`]: a native source checked for liveness, falling back to polling while
//!   the operating system delivers no events and returning to native events once they flow
//!   again. On macOS recursive watching goes through it: `fseventsd` can stop delivering
//!   events without any error.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use notify::{RecursiveMode, Watcher};

use crate::filter::{IgnoreFilter, leads_to};

mod guard;

pub use guard::{GuardTiming, GuardedSource, NativeFactory};

/// What a watched location is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchKind {
    /// A worktree; ignored directories inside it need no watching.
    Worktree {
        /// Common git directory of its repository (for `info/exclude`).
        common_dir: PathBuf,
    },
    /// A git directory; object storage and most logs inside it need no watching.
    GitDir,
}

/// A location to watch, everything beneath it included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchTarget {
    /// Path, symbolic links resolved.
    pub path: PathBuf,
    /// What it is.
    pub kind: WatchKind,
}

/// What git follows in a worktree although ignore rules may say otherwise.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tracked {
    /// Tracked paths that ignore rules match, those in submodules included (relative).
    pub ignored: BTreeSet<PathBuf>,
    /// Submodules checked out, by path (relative), with their git directories. Inside them
    /// their own ignore rules apply.
    pub submodules: BTreeMap<PathBuf, PathBuf>,
}

/// What a change source reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceEvent {
    /// These paths (files or directories) changed.
    Changed(Vec<PathBuf>),
    /// Events were lost under this path (everywhere when `None`); check it all again.
    Rescan(Option<PathBuf>),
    /// Watching is incomplete (for example a system watch limit was reached), until
    /// [`ChangeSource::restore`] succeeds.
    Degraded(String),
    /// The watch of this location is gone (the location was removed or moved away, say) or
    /// misses some of it, until [`ChangeSource::restore`] succeeds. Common when a worktree is
    /// removed, and no failure unless the location is still wanted.
    Lost(PathBuf),
    /// Whether native events are being delivered changed.
    Health(WatchHealth),
}

/// Whether changes are seen through the operating system's native events.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WatchHealth {
    /// Native events are delivered.
    #[default]
    Native,
    /// Native events stopped arriving; changes are found by polling until they flow again.
    Polling {
        /// The native mechanism that stopped, such as `FSEvents`.
        native: String,
        /// How often directories are compared.
        interval_ms: u64,
    },
}

impl WatchHealth {
    /// Whether changes are found by polling instead of native events.
    #[must_use]
    pub const fn is_polling(&self) -> bool {
        matches!(self, Self::Polling { .. })
    }
}

impl std::fmt::Display for WatchHealth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Native => formatter.write_str("watching native file events"),
            Self::Polling {
                native,
                interval_ms,
            } => write!(
                formatter,
                "{native} is not delivering file events; polling every {}",
                guard::format_interval(Duration::from_millis(*interval_ms))
            ),
        }
    }
}

/// Receives a change source's events, from any thread.
pub type EventSink = Arc<dyn Fn(SourceEvent) + Send + Sync>;

/// Failure to start watching.
#[derive(Debug, thiserror::Error)]
#[error("watching files failed: {0}")]
pub struct SourceError(String);

impl From<notify::Error> for SourceError {
    fn from(error: notify::Error) -> Self {
        Self(error.to_string())
    }
}

/// Reports changes under watched locations.
///
/// A source remembers what it was asked to watch and cannot, and says so: with an error, or
/// with [`SourceEvent::Degraded`] or [`SourceEvent::Lost`] when that happens later. [`Self::restore`] tries again.
pub trait ChangeSource: Send {
    /// Short name for diagnostics.
    fn name(&self) -> &'static str;

    /// Start watching `target`.
    ///
    /// # Errors
    /// * [`SourceError`] when the location cannot be watched. It is missing until
    ///   [`Self::restore`] succeeds or it is unwatched.
    fn watch(&mut self, target: &WatchTarget) -> Result<(), SourceError>;

    /// Stop watching a location given to [`Self::watch`].
    ///
    /// # Errors
    /// * [`SourceError`] when another location was watched through this one's watch and cannot
    ///   get its own. The other one is missing then, as in [`Self::watch`].
    fn unwatch(&mut self, path: &Path) -> Result<(), SourceError>;

    /// Start the watches that are missing, if any. What changed while they were went unseen.
    ///
    /// # Errors
    /// * [`SourceError`] when something still cannot be watched.
    fn restore(&mut self) -> Result<(), SourceError>;

    /// Watch what git follows in the watched worktree at `root` even where it is ignored.
    /// Replaces what was given before. Directories watched anew are reported as changed, since what happened in them
    /// until then went unseen. Only for a source that [prunes](Self::prunes) now.
    fn track(&mut self, _root: &Path, _tracked: &Tracked) {}

    /// Whether ignored directories go unwatched now, except for what [`Self::track`] names.
    /// When that starts later, a [`SourceEvent::Rescan`] of everything follows.
    fn prunes(&self) -> bool {
        false
    }

    /// Work done so far.
    fn counters(&self) -> WatchCounters;
}

/// Work a change source has done since it started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WatchCounters {
    /// Native events that described changes (reads and opens are not counted).
    pub events: u64,
    /// Directory trees walked to start watching them.
    pub walks: u64,
}

/// [`WatchCounters`] shared with the threads that do the work.
#[derive(Debug, Default)]
struct Counters {
    events: AtomicU64,
    walks: AtomicU64,
}

impl Counters {
    fn read(&self) -> WatchCounters {
        WatchCounters {
            events: self.events.load(Ordering::Relaxed),
            walks: self.walks.load(Ordering::Relaxed),
        }
    }
}

/// Which [`ChangeSource`] to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// The best backend for this operating system.
    #[default]
    Auto,
    /// [`RecursiveSource`].
    Recursive,
    /// [`PrunedSource`].
    Pruned,
}

/// A change source of `kind`, reporting to `sink`.
///
/// # Errors
/// * [`SourceError`] when a pruned source cannot start its watcher or thread, or a guarded
///   one (recursive watching on macOS) cannot start (see [`GuardedSource::new`]). Other
///   recursive sources start their watchers only in [`ChangeSource::watch`].
pub fn open(kind: SourceKind, sink: EventSink) -> Result<Box<dyn ChangeSource>, SourceError> {
    let recursive = match kind {
        SourceKind::Auto => cfg!(any(target_os = "macos", target_os = "windows")),
        SourceKind::Recursive => true,
        SourceKind::Pruned => false,
    };
    Ok(if recursive && cfg!(target_os = "macos") {
        Box::new(GuardedSource::new(
            "FSEvents",
            std::sync::Arc::new(|sink| {
                Ok(Box::new(RecursiveSource::new(sink)?) as Box<dyn ChangeSource>)
            }),
            sink,
            GuardTiming::default(),
        )?)
    } else if recursive {
        Box::new(RecursiveSource::new(sink)?)
    } else {
        Box::new(PrunedSource::new(sink)?)
    })
}

/// Turn a native event into source events. Opening, reading or listing is no change.
fn forward(result: notify::Result<notify::Event>, sink: &EventSink, counters: &Counters) {
    match result {
        Ok(event) => {
            if matches!(event.kind, notify::EventKind::Access(_)) {
                return;
            }
            counters.events.fetch_add(1, Ordering::Relaxed);
            if event.need_rescan() {
                sink(SourceEvent::Rescan(event.paths.into_iter().next()));
            } else if !event.paths.is_empty() {
                sink(SourceEvent::Changed(event.paths));
            }
        }
        Err(error) => {
            sink(SourceEvent::Degraded(error.to_string()));
            sink(SourceEvent::Rescan(error.paths.into_iter().next()));
        }
    }
}

/// Whether a native recursive watch is one watch per directory underneath (inotify): when
/// events are lost, so are the directories they told of.
const RECURSIVE_BY_DIRECTORY: bool = cfg!(any(target_os = "linux", target_os = "android"));

/// Longest wait for the operating system to take back a native watcher.
const RELEASE_WAIT: Duration = Duration::from_secs(1);

/// A native watcher of one tree.
struct Native {
    watcher: notify::RecommendedWatcher,
    /// Disconnected once the watcher's event handler is gone, the last thing it lets go.
    released: mpsc::Receiver<()>,
    /// The watcher reported an error: it may miss changes from then on.
    failing: Arc<AtomicBool>,
}

/// How a [`RecursiveSource`] watches one location.
enum Watch {
    /// With a native watcher of its own.
    Own(Native),
    /// Through the watcher of a location containing it.
    Covered,
    /// Not at all: its watcher could not start.
    Missing,
}

impl Native {
    /// Stop watching, returning once the operating system has its resources back (at most
    /// [`RELEASE_WAIT`] later).
    ///
    /// notify's inotify backend stops on a thread of its own some time after the watcher is
    /// dropped. A user has only 128 inotify instances by default, so letting trees go and
    /// watching others faster than those threads ran used them all up, and watching failed.
    fn release(self) {
        drop(self.watcher);
        let _ = self.released.recv_timeout(RELEASE_WAIT);
    }
}

/// One native recursive watch per tree. A tree asked for while a tree containing it is
/// watched shares that watch.
///
/// Each tree's watch is a watcher of its own: a single watcher of several trees restarts its
/// stream whenever a tree is added or removed (notify's `FSEvents` backend stops the stream and
/// starts a new one from "now"), losing every event in the other trees meanwhile.
pub struct RecursiveSource {
    sink: EventSink,
    /// Locations asked for, each with its own native watcher unless another location's
    /// covered it when it was asked for.
    targets: BTreeMap<PathBuf, Watch>,
    counters: Arc<Counters>,
}

impl RecursiveSource {
    /// A source reporting to `sink`.
    ///
    /// # Errors
    /// * None at present: native watchers start in [`ChangeSource::watch`].
    pub fn new(sink: EventSink) -> Result<Self, SourceError> {
        Ok(Self {
            sink,
            targets: BTreeMap::new(),
            counters: Arc::new(Counters::default()),
        })
    }

    fn covered(&self, path: &Path) -> bool {
        self.targets.iter().any(|(target, watch)| {
            matches!(watch, Watch::Own(_)) && target != path && path.starts_with(target)
        })
    }

    /// Watch `path`, or remember that it is missing.
    fn start(&mut self, path: &Path) -> Result<(), SourceError> {
        let (watch, result) = if self.covered(path) {
            (Watch::Covered, Ok(()))
        } else {
            match self.native(path) {
                Ok(native) => (Watch::Own(native), Ok(())),
                Err(error) => (Watch::Missing, Err(error)),
            }
        };
        self.targets.insert(path.to_owned(), watch);
        result
    }

    /// [`Self::start`] each of `paths`; the first failure.
    fn start_all(&mut self, paths: &[PathBuf]) -> Result<(), SourceError> {
        let mut result = Ok(());
        for path in paths {
            let started = self.start(path);
            result = result.and(started);
        }
        result
    }

    /// Locations watched as `wanted` says.
    fn targets_where(&self, wanted: impl Fn(&Path, &Watch) -> bool) -> Vec<PathBuf> {
        self.targets
            .iter()
            .filter(|(target, watch)| wanted(target, watch))
            .map(|(target, _)| target.clone())
            .collect()
    }

    /// A native watcher of `path` and everything beneath it.
    fn native(&self, path: &Path) -> Result<Native, SourceError> {
        let sink = self.sink.clone();
        let counting = self.counters.clone();
        let (held, released) = mpsc::channel::<()>();
        let failing = Arc::new(AtomicBool::new(false));
        let failed = failing.clone();
        let root = path.to_owned();
        let mut watcher =
            notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
                let _held = &held;
                let lost = result.as_ref().is_ok_and(|event| {
                    (RECURSIVE_BY_DIRECTORY && event.need_rescan())
                        || (names_departed(event.kind) && event.paths.contains(&root))
                });
                if lost || result.is_err() {
                    failed.store(true, Ordering::Release);
                }
                forward(result, &sink, &counting);
                if lost {
                    sink(SourceEvent::Lost(root.clone()));
                }
            })?;
        watcher.watch(path, RecursiveMode::Recursive)?;
        Ok(Native {
            watcher,
            released,
            failing,
        })
    }
}

impl ChangeSource for RecursiveSource {
    fn name(&self) -> &'static str {
        "recursive"
    }

    fn counters(&self) -> WatchCounters {
        self.counters.read()
    }

    fn watch(&mut self, target: &WatchTarget) -> Result<(), SourceError> {
        match self.targets.get(&target.path) {
            Some(Watch::Own(_) | Watch::Covered) => Ok(()),
            Some(Watch::Missing) | None => self.start(&target.path),
        }
    }

    fn unwatch(&mut self, path: &Path) -> Result<(), SourceError> {
        let removed = match self.targets.remove(path) {
            None | Some(Watch::Covered) => return Ok(()),
            Some(Watch::Own(removed)) => Some(removed),
            Some(Watch::Missing) => None,
        };
        // Trees it covered need their own watch now, started before its watch stops so none
        // of their changes falls between.
        let uncovered = self.targets_where(|target, watch| {
            matches!(watch, Watch::Covered) && target.starts_with(path)
        });
        let result = self.start_all(&uncovered);
        if let Some(removed) = removed {
            removed.release();
        }
        result
    }

    fn restore(&mut self) -> Result<(), SourceError> {
        let missing = self.targets_where(|_, watch| match watch {
            Watch::Own(native) => native.failing.load(Ordering::Acquire),
            Watch::Covered => false,
            Watch::Missing => true,
        });
        for path in &missing {
            if let Some(Watch::Own(failing)) = self.targets.insert(path.clone(), Watch::Missing) {
                failing.release();
            }
        }
        self.start_all(&missing)
    }
}

/// Git directories whose contents never matter to live state.
const GIT_DIR_SKIPPED: &[&str] = &["objects", "hooks", "lfs"];

/// Directories of a submodule's git directory where nothing says what is checked out.
const SUBMODULE_SKIPPED: &[&str] = &["objects", "hooks", "lfs", "logs", "info", "branches"];

/// Whether a directory inside the git directory at `git_dir` needs watching. Of the logs only
/// the stash's matters, `logs/refs/stash`: it alone changes when an entry below the top is
/// dropped.
pub(crate) fn wants_git_dir(git_dir: &Path, relative: &Path) -> bool {
    let parts: Vec<&std::ffi::OsStr> = relative.iter().take(3).collect();
    let is = |index: usize, name: &str| parts.get(index).is_some_and(|part| *part == name);
    // Submodules' git directories, a linked worktree's own ones in its git directory.
    if is(0, "modules") || (is(0, "worktrees") && is(2, "modules")) {
        return wants_nested_git_dir(git_dir, relative);
    }
    if relative.starts_with("logs") {
        return relative == Path::new("logs") || relative == Path::new("logs/refs");
    }
    !GIT_DIR_SKIPPED
        .iter()
        .any(|skipped| relative.starts_with(skipped))
}

/// Whether a directory in or above git directories of submodules, somewhere beneath `base`,
/// needs watching: only what says which commit is checked out and what is staged.
fn wants_nested_git_dir(base: &Path, relative: &Path) -> bool {
    !relative.ancestors().any(|ancestor| {
        let (Some(name), Some(parent)) = (ancestor.file_name(), ancestor.parent()) else {
            return false;
        };
        // A submodule may be called like one of these, so look where it is.
        (SUBMODULE_SKIPPED.iter().any(|skipped| name == *skipped)
            && base.join(parent).join("HEAD").is_file())
            || (parent.ends_with("refs") && (name == "remotes" || name == "tags"))
    })
}

/// Whether watching failed because the directory may not be read.
fn is_denied(error: &notify::Error) -> bool {
    matches!(&error.kind, notify::ErrorKind::Io(error)
        if error.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Whether `result` says that events were lost without saying where.
fn lost_everywhere(result: &notify::Result<notify::Event>) -> bool {
    match result {
        Ok(event) => event.need_rescan() && event.paths.is_empty(),
        Err(error) => error.paths.is_empty(),
    }
}

/// Whether an event of `kind` names something that was removed or moved away.
const fn names_departed(kind: notify::EventKind) -> bool {
    use notify::event::{ModifyKind, RenameMode};
    matches!(
        kind,
        notify::EventKind::Remove(_)
            | notify::EventKind::Modify(ModifyKind::Name(RenameMode::From))
    )
}

enum Command {
    Watch(WatchTarget, mpsc::Sender<Result<(), SourceError>>),
    Unwatch(PathBuf),
    Track(PathBuf, Tracked),
    Restore(mpsc::Sender<Result<(), SourceError>>),
    Native(notify::Result<notify::Event>),
    Stop,
}

/// One watch per directory git does not ignore, maintained by a worker thread as
/// directories appear, disappear, or stop being ignored. Directories that become ignored stay
/// watched.
///
/// Ignored directories that hold something git tracks all the same are watched too (see
/// [`ChangeSource::track`]).
pub struct PrunedSource {
    commands: mpsc::Sender<Command>,
    counters: Arc<Counters>,
}

/// A notify watcher of any backend.
type AnyWatcher = Box<dyn Watcher + Send>;

impl PrunedSource {
    /// A source reporting to `sink`, using the operating system's native events.
    ///
    /// # Errors
    /// * [`SourceError`] when the operating system's watcher or the source's thread cannot
    ///   start.
    pub fn new(sink: EventSink) -> Result<Self, SourceError> {
        Self::start(sink, |handler| {
            Ok(Box::new(notify::recommended_watcher(handler)?) as AnyWatcher)
        })
    }

    /// A source reporting to `sink` that compares watched directories' entries (names and
    /// modification times in whole seconds) every `interval` instead of using native events.
    ///
    /// # Errors
    /// * [`SourceError`] when its polling thread cannot start.
    pub fn polling(sink: EventSink, interval: Duration) -> Result<Self, SourceError> {
        Self::start(sink, move |handler| {
            let config = notify::Config::default().with_poll_interval(interval);
            Ok(Box::new(notify::PollWatcher::new(handler, config)?) as AnyWatcher)
        })
    }

    fn start(
        sink: EventSink,
        make: impl FnOnce(
            Box<dyn FnMut(notify::Result<notify::Event>) + Send>,
        ) -> notify::Result<AnyWatcher>,
    ) -> Result<Self, SourceError> {
        let (commands, receiver) = mpsc::channel();
        let native = commands.clone();
        let watcher = make(Box::new(move |result| {
            let _ = native.send(Command::Native(result));
        }))?;
        let counters = Arc::new(Counters::default());
        let counting = counters.clone();
        std::thread::Builder::new()
            .name("bcode-git-watch".into())
            .spawn(move || {
                Pruner {
                    watcher,
                    sink,
                    targets: Vec::new(),
                    tracked: BTreeMap::new(),
                    watched: BTreeSet::new(),
                    missing: None,
                    restoring: false,
                    counters: counting,
                }
                .run(&receiver);
            })
            .map_err(|error| SourceError(error.to_string()))?;
        Ok(Self { commands, counters })
    }
}

impl PrunedSource {
    /// Have the worker thread carry out a command and wait for its answer.
    fn ask(
        &self,
        command: impl FnOnce(mpsc::Sender<Result<(), SourceError>>) -> Command,
    ) -> Result<(), SourceError> {
        let stopped = || SourceError("the watcher stopped".into());
        let (reply, answer) = mpsc::channel();
        self.commands.send(command(reply)).map_err(|_| stopped())?;
        answer.recv().map_err(|_| stopped())?
    }
}

impl Drop for PrunedSource {
    fn drop(&mut self) {
        // The native watcher's callback keeps the channel open, so stop explicitly.
        let _ = self.commands.send(Command::Stop);
    }
}

impl ChangeSource for PrunedSource {
    fn name(&self) -> &'static str {
        "pruned"
    }

    fn counters(&self) -> WatchCounters {
        self.counters.read()
    }

    fn watch(&mut self, target: &WatchTarget) -> Result<(), SourceError> {
        self.ask(|reply| Command::Watch(target.clone(), reply))
    }

    fn unwatch(&mut self, path: &Path) -> Result<(), SourceError> {
        // No other target loses a watch by it: `Pruner::unwatch` keeps those still wanted.
        self.commands
            .send(Command::Unwatch(path.to_owned()))
            .map_err(|_| SourceError("the watcher stopped".into()))
    }

    fn restore(&mut self) -> Result<(), SourceError> {
        self.ask(Command::Restore)
    }

    fn track(&mut self, root: &Path, tracked: &Tracked) {
        let _ = self
            .commands
            .send(Command::Track(root.to_owned(), tracked.clone()));
    }

    fn prunes(&self) -> bool {
        true
    }
}

/// Longest time queued events are passed on before the watches they may be about start anew.
const DRAIN: Duration = Duration::from_secs(1);

struct Pruner {
    watcher: AnyWatcher,
    sink: EventSink,
    targets: Vec<(WatchTarget, Option<IgnoreFilter>)>,
    /// What [`ChangeSource::track`] was last given, by target.
    tracked: BTreeMap<PathBuf, Tracked>,
    watched: BTreeSet<PathBuf>,
    /// Why not every directory wanted is watched, when that is so.
    missing: Option<String>,
    /// Missing watches are being tried again: whoever asked is told, nobody else.
    restoring: bool,
    counters: Arc<Counters>,
}

impl Pruner {
    fn run(mut self, commands: &mpsc::Receiver<Command>) {
        let mut next = None;
        while let Some(command) = next.take().or_else(|| commands.recv().ok()) {
            match command {
                Command::Stop => return,
                Command::Watch(target, reply) => {
                    let result = self.watch(target);
                    let _ = reply.send(result);
                }
                Command::Unwatch(path) => self.unwatch(&path),
                Command::Track(root, tracked) => self.track(&root, &tracked),
                Command::Restore(reply) => {
                    let result = self.restore();
                    let _ = reply.send(result);
                }
                Command::Native(result) if lost_everywhere(&result) => {
                    next = self.overflowed(result, commands);
                }
                Command::Native(result) => self.native(result),
            }
        }
    }

    /// Events everywhere were lost, as `first` says. Every watch starts anew, once for all
    /// such reports queued by now, since each time takes a walk through every directory.
    /// Returns the command that ended the queue of events, if one did.
    fn overflowed(
        &mut self,
        first: notify::Result<notify::Event>,
        commands: &mpsc::Receiver<Command>,
    ) -> Option<Command> {
        let mut losses = vec![first];
        let mut next = None;
        let deadline = Instant::now() + DRAIN;
        while Instant::now() < deadline {
            match commands.try_recv() {
                Ok(Command::Native(result)) => {
                    if result.as_ref().map_or(true, notify::Event::need_rescan) {
                        losses.push(result);
                    } else {
                        // What it means for watches shows when they start.
                        forward(result, &self.sink, &self.counters);
                    }
                }
                Ok(command) => {
                    next = Some(command);
                    break;
                }
                Err(_) => break,
            }
        }
        if let Some(error) = losses.iter().find_map(|loss| loss.as_ref().err()) {
            self.missing.get_or_insert_with(|| error.to_string());
        }
        // Watched first, so what changes after the rescan is seen.
        self.watch_again(None);
        for loss in losses {
            forward(loss, &self.sink, &self.counters);
        }
        next
    }

    fn watch(&mut self, target: WatchTarget) -> Result<(), SourceError> {
        if self
            .targets
            .iter()
            .any(|(existing, _)| existing.path == target.path)
        {
            return Ok(());
        }
        let path = target.path.clone();
        let filter = match &target.kind {
            WatchKind::Worktree { common_dir } => Some(IgnoreFilter::new(&path, common_dir)),
            WatchKind::GitDir => None,
        };
        self.targets.push((target, filter));
        self.add_tree(self.targets.len() - 1, &path)
            .map_err(|error| {
                // Kept as a target, for `restore` to try again.
                self.missing.get_or_insert_with(|| error.to_string());
                error.into()
            })
    }

    /// Watch every directory wanted that is not watched yet.
    fn restore(&mut self) -> Result<(), SourceError> {
        let complete = self
            .targets
            .iter()
            .all(|(target, _)| self.watched.contains(&target.path));
        if self.missing.take().is_none() && complete {
            return Ok(());
        }
        self.restoring = true;
        // Starts a stream again that did not start with its latest paths.
        if let Err(error) = self.watcher.paths_mut().commit() {
            self.degrade(&error);
        }
        for index in 0..self.targets.len() {
            let path = self.targets[index].0.path.clone();
            if let Err(error) = self.add_tree(index, &path) {
                self.degrade(&error);
            }
        }
        self.restoring = false;
        self.missing
            .clone()
            .map_or(Ok(()), |reason| Err(SourceError(reason)))
    }

    fn unwatch(&mut self, path: &Path) {
        self.targets.retain(|(target, _)| target.path != path);
        self.tracked.remove(path);
        let gone: Vec<PathBuf> = self
            .watched
            .iter()
            .filter(|watched| watched.starts_with(path) && !self.wanted(watched))
            .cloned()
            .collect();
        self.remove_watches(&gone);
    }

    /// Follow what git does in the target at `root`, as `tracked` says, instead of what was
    /// followed there before.
    fn track(&mut self, root: &Path, tracked: &Tracked) {
        let Some(index) = self
            .targets
            .iter()
            .position(|(target, _)| target.path == root)
        else {
            return;
        };
        let before = self.tracked.insert(root.to_owned(), tracked.clone());
        let before = before.unwrap_or_default();
        if before == *tracked {
            return;
        }
        if before.submodules != tracked.submodules
            && let Some(filter) = &mut self.targets[index].1
        {
            filter.set_submodules(&tracked.submodules);
        }
        // Directories watched for what was followed before, or by the rules that applied.
        let affected: Vec<PathBuf> = self
            .watched
            .iter()
            .filter(|watched| {
                watched.strip_prefix(root).is_ok_and(|relative| {
                    leads_to(&before.ignored, relative)
                        || relative.ancestors().any(|ancestor| {
                            before.submodules.contains_key(ancestor)
                                || tracked.submodules.contains_key(ancestor)
                        })
                })
            })
            .cloned()
            .collect();
        let mut unwanted = Vec::new();
        for directory in affected {
            if self.target_of(&directory) == Some(index) && !self.wants(index, &directory) {
                unwanted.push(directory);
            }
        }
        self.remove_watches(&unwanted);
        let mut appeared = BTreeSet::new();
        for path in &tracked.ignored {
            // The topmost directory not watched yet brings those beneath it. The path itself
            // is a directory when it is a submodule.
            let mut ancestors: Vec<&Path> = path.ancestors().collect();
            ancestors.reverse();
            let topmost = ancestors
                .into_iter()
                .map(|relative| root.join(relative))
                .find(|directory| !self.watched.contains(directory));
            if let Some(directory) = topmost
                && self.watch_more(index, &directory)
            {
                appeared.insert(directory);
            }
        }
        for path in tracked.submodules.keys() {
            let directory = root.join(path);
            if before.submodules.get(path) != tracked.submodules.get(path)
                && self.watch_more(index, &directory)
            {
                appeared.insert(directory);
            }
        }
        if !appeared.is_empty() {
            (self.sink)(SourceEvent::Changed(appeared.into_iter().collect()));
        }
    }

    /// Watch what target `index` wants at and beneath `directory`; whether that is more than
    /// was watched.
    fn watch_more(&mut self, index: usize, directory: &Path) -> bool {
        if !directory.is_dir() || self.target_of(directory) != Some(index) {
            return false;
        }
        let watched = self.watched.len();
        if let Err(error) = self.add_tree(index, directory) {
            self.degrade(&error);
        }
        self.watched.len() > watched
    }

    /// Stop watching `directories`, all at once (see [`Self::add_tree`]).
    fn remove_watches(&mut self, directories: &[PathBuf]) {
        if directories.is_empty() {
            return;
        }
        let mut paths = self.watcher.paths_mut();
        for directory in directories {
            let _ = paths.remove(directory);
            self.watched.remove(directory);
        }
        if let Err(error) = paths.commit() {
            self.degrade(&error);
        }
    }

    /// Report that watching is incomplete, once until it is restored.
    fn degrade(&mut self, error: &notify::Error) {
        if self.missing.is_none() {
            let reason = format!("not every directory can be watched: {error}");
            self.missing = Some(reason.clone());
            if !self.restoring {
                (self.sink)(SourceEvent::Degraded(reason));
            }
        }
    }

    /// Whether some remaining target still wants `directory` watched.
    fn wanted(&self, directory: &Path) -> bool {
        self.targets
            .iter()
            .any(|(target, _)| directory.starts_with(&target.path))
    }

    /// The target `path` belongs to: the deepest containing one.
    fn target_of(&self, path: &Path) -> Option<usize> {
        self.targets
            .iter()
            .enumerate()
            .filter(|(_, (target, _))| path.starts_with(&target.path))
            .max_by_key(|(_, (target, _))| target.path.components().count())
            .map(|(index, _)| index)
    }

    /// Whether `directory` inside target `index` needs a watch.
    fn wants(&mut self, index: usize, directory: &Path) -> bool {
        let tracked = self.tracked.get(&self.targets[index].0.path);
        let (target, filter) = &mut self.targets[index];
        let Ok(relative) = directory.strip_prefix(&target.path) else {
            return false;
        };
        let Some(first) = relative.components().next() else {
            return true;
        };
        filter.as_mut().map_or_else(
            || wants_git_dir(&target.path, relative),
            // The worktree's own git directory is watched as a git directory.
            |filter| {
                first.as_os_str() != ".git"
                    && (!filter.is_ignored(relative, true)
                        || tracked.is_some_and(|tracked| leads_to(&tracked.ignored, relative)))
                    // A repository inside may keep its git directory within.
                    && (!relative.iter().any(|part| part == ".git")
                        || wants_nested_git_dir(&target.path, relative))
            },
        )
    }

    /// Watch `directory` and every directory beneath it that target `index` wants.
    ///
    /// All new watches start in one change of the watcher's paths: notify's `FSEvents` backend
    /// restarts its stream for each change, and a restart per directory made watching even a
    /// fresh repository take seconds whenever the machine was busy.
    ///
    /// # Errors
    /// * When `directory` itself cannot be watched (nothing beneath it is then watched) or
    ///   the watcher cannot start again with the new paths. A directory that is no target may
    ///   be gone or unreadable: that is no error.
    fn add_tree(&mut self, index: usize, directory: &Path) -> Result<(), notify::Error> {
        self.counters.walks.fetch_add(1, Ordering::Relaxed);
        let mut unwatched = self.unwatched(index, vec![directory.to_owned()], true);
        while !unwatched.is_empty() {
            let watched = self.add_watches(directory, unwatched)?;
            // Nothing tells of a directory made after its parent was listed and before that
            // was watched, so each new watch has its directory listed once more.
            unwatched = self.unwatched(index, watched, false);
        }
        Ok(())
    }

    /// Directories target `index` wants that are not watched, among `directories` and all
    /// beneath them. Without `everywhere`, watched directories beneath are not looked into.
    fn unwatched(
        &mut self,
        index: usize,
        directories: Vec<PathBuf>,
        everywhere: bool,
    ) -> Vec<PathBuf> {
        let mut unwatched = Vec::new();
        let mut stack = directories;
        while let Some(current) = stack.pop() {
            if !self.watched.contains(&current) {
                unwatched.push(current.clone());
            }
            let Ok(entries) = std::fs::read_dir(&current) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                // Directories that belong to a deeper target are left to it.
                if entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && (everywhere || !self.watched.contains(&path))
                    && self.target_of(&path) == Some(index)
                    && self.wants(index, &path)
                {
                    stack.push(path);
                }
            }
        }
        unwatched
    }

    /// Watch `directories`, found at and beneath `top`, all at once; those now watched.
    ///
    /// # Errors
    /// * As for [`Self::add_tree`].
    fn add_watches(
        &mut self,
        top: &Path,
        directories: Vec<PathBuf>,
    ) -> Result<Vec<PathBuf>, notify::Error> {
        let mut paths = self.watcher.paths_mut();
        let mut added = Vec::new();
        let mut failed = None;
        let mut root = Ok(());
        for current in directories {
            let is_target = self
                .targets
                .iter()
                .any(|(target, _)| target.path == current);
            match paths.add(&current, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    self.watched.insert(current.clone());
                    added.push(current);
                }
                // A directory gone again needs no watch. One that may not be read has nothing
                // git could tell of either, and trying again would not change that; allowing
                // it is a change seen from above.
                Err(error) if !is_target && (is_denied(&error) || !current.is_dir()) => {}
                Err(error) if current == top => {
                    root = Err(error);
                    break;
                }
                Err(error) => {
                    failed.get_or_insert(error);
                }
            }
        }
        // Every change of paths is committed, even after a failure: `FSEvents` stops its
        // stream until then.
        let committed = paths.commit();
        if let Some(error) = failed {
            self.degrade(&error);
        }
        root.and(committed)?;
        Ok(added)
    }

    fn native(&mut self, result: notify::Result<notify::Event>) {
        // Opening, reading or listing is no change. inotify reports all of them, and acting
        // on them feeds back on itself: walking directories and loading ignore files (ours,
        // or git's own reads) read them again.
        let (paths, left) = match &result {
            Ok(event) if matches!(event.kind, notify::EventKind::Access(_)) => return,
            Ok(event) if event.need_rescan() => {
                // Watched first, so what changes after the rescan is seen.
                self.watch_again(event.paths.first().map(PathBuf::as_path));
                forward(result, &self.sink, &self.counters);
                return;
            }
            Ok(event) => (event.paths.clone(), names_departed(event.kind)),
            Err(error) => {
                self.missing.get_or_insert_with(|| error.to_string());
                self.watch_again(error.paths.first().map(PathBuf::as_path));
                (Vec::new(), false)
            }
        };
        forward(result, &self.sink, &self.counters);
        for path in paths {
            // A directory's watch goes with it, also when another of the same name has
            // already taken its place: that one needs a watch of its own.
            if left {
                self.departed(&path);
            }
            if path.file_name().is_some_and(|name| name == ".gitignore") {
                self.ignore_changed(&path);
            } else if path.is_dir() {
                self.directory_appeared(&path);
            } else {
                self.departed(&path);
            }
        }
    }

    /// Events under `path` (everywhere when `None`) were lost, and directories may have come,
    /// gone or been replaced without a word: start every watch there anew.
    fn watch_again(&mut self, path: Option<&Path>) {
        self.forget(path);
        for (target, filter) in &mut self.targets {
            if let Some(filter) = filter
                && path.is_none_or(|path| {
                    path.starts_with(&target.path) || target.path.starts_with(path)
                })
            {
                filter.reset();
            }
        }
        if let Some(path) = path
            && path.is_dir()
            && let Some(index) = self.target_of(path)
            && self.targets[index].0.path != path
            && self.wants(index, path)
            && let Err(error) = self.add_tree(index, path)
        {
            self.degrade(&error);
        }
        for target in self.targets_at(path) {
            self.watch_target_again(&target);
        }
    }

    /// `path` is gone: forget the watches of the directories that were there, if any.
    fn departed(&mut self, path: &Path) {
        if !self.watched.contains(path) {
            return;
        }
        self.forget(Some(path));
        for target in self.targets_at(Some(path)) {
            // Another may have taken its place already.
            if self.watch_target_again(&target) {
                (self.sink)(SourceEvent::Rescan(Some(target)));
            }
        }
    }

    /// Stop watching everything at and beneath `path` (everywhere when `None`).
    fn forget(&mut self, path: Option<&Path>) {
        let gone: Vec<PathBuf> = self
            .watched
            .iter()
            .filter(|watched| path.is_none_or(|path| watched.starts_with(path)))
            .cloned()
            .collect();
        self.remove_watches(&gone);
    }

    /// The targets at and beneath `path` (all when `None`).
    fn targets_at(&self, path: Option<&Path>) -> Vec<PathBuf> {
        self.targets
            .iter()
            .map(|(target, _)| &target.path)
            .filter(|target| path.is_none_or(|path| target.starts_with(path)))
            .cloned()
            .collect()
    }

    /// Watch the target at `path` after its watches ended; when that fails, it is reported as
    /// lost. Whether it is watched.
    fn watch_target_again(&mut self, path: &Path) -> bool {
        let Some(index) = self
            .targets
            .iter()
            .position(|(target, _)| target.path == path)
        else {
            return false;
        };
        let started = self.add_tree(index, path).is_ok();
        if !started {
            (self.sink)(SourceEvent::Lost(path.to_owned()));
        }
        started
    }

    /// A directory was created or moved in: watch it, then report it again so files made
    /// before its watch started are seen.
    fn directory_appeared(&mut self, directory: &Path) {
        if self.watched.contains(directory) {
            return;
        }
        let Some(index) = self.target_of(directory) else {
            return;
        };
        if !self.wants(index, directory) {
            return;
        }
        if let Err(error) = self.add_tree(index, directory) {
            self.degrade(&error);
        }
        (self.sink)(SourceEvent::Changed(vec![directory.to_owned()]));
    }

    /// Rules changed: directories they no longer ignore need watching.
    fn ignore_changed(&mut self, file: &Path) {
        let Some(index) = self.target_of(file) else {
            return;
        };
        if let Some(filter) = &mut self.targets[index].1 {
            filter.reset();
        }
        if let Some(directory) = file.parent() {
            let directory = directory.to_owned();
            if let Err(error) = self.add_tree(index, &directory) {
                self.degrade(&error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// What a [`Restarting`] watcher was asked to do.
    #[derive(Default)]
    struct Restarts {
        /// Times its native stream would have restarted.
        count: usize,
        watched: BTreeSet<PathBuf>,
        /// Every watch started, in order.
        started: Vec<PathBuf>,
        /// Refused, as when the system's watch limit is reached.
        refused: BTreeSet<PathBuf>,
        /// Directories made just before the watch of their parent starts.
        appearing: BTreeSet<PathBuf>,
    }

    /// A watcher that, like notify's `FSEvents` backend, restarts its native stream on every
    /// `watch` and `unwatch`, and once per [`notify::Watcher::paths_mut`] commit.
    struct Restarting(Arc<Mutex<Restarts>>);

    struct RestartingPaths<'a>(&'a Restarting);

    impl notify::PathsMut for RestartingPaths<'_> {
        fn add(&mut self, path: &Path, _mode: RecursiveMode) -> notify::Result<()> {
            let mut restarts = self.0.0.lock().unwrap();
            if restarts.refused.contains(path) {
                return Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch));
            }
            for directory in &restarts.appearing {
                if directory.parent() == Some(path) {
                    std::fs::create_dir(directory)?;
                }
            }
            restarts.watched.insert(path.to_owned());
            restarts.started.push(path.to_owned());
            drop(restarts);
            Ok(())
        }

        fn remove(&mut self, path: &Path) -> notify::Result<()> {
            self.0.0.lock().unwrap().watched.remove(path);
            Ok(())
        }

        fn commit(self: Box<Self>) -> notify::Result<()> {
            self.0.0.lock().unwrap().count += 1;
            Ok(())
        }
    }

    impl Watcher for Restarting {
        fn new<F: notify::EventHandler>(
            _handler: F,
            _config: notify::Config,
        ) -> notify::Result<Self> {
            Ok(Self(Arc::default()))
        }

        fn watch(&mut self, path: &Path, _mode: RecursiveMode) -> notify::Result<()> {
            let mut restarts = self.0.lock().unwrap();
            restarts.count += 1;
            restarts.watched.insert(path.to_owned());
            drop(restarts);
            Ok(())
        }

        fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
            let mut restarts = self.0.lock().unwrap();
            restarts.count += 1;
            restarts.watched.remove(path);
            drop(restarts);
            Ok(())
        }

        fn paths_mut<'me>(&'me mut self) -> Box<dyn notify::PathsMut + 'me> {
            Box::new(RestartingPaths(self))
        }

        fn kind() -> notify::WatcherKind {
            notify::WatcherKind::Fsevent
        }
    }

    /// Watching a tree, or letting it go, restarts a native stream once, not once per
    /// directory: under load each restart took about a second, so a fresh repository's git
    /// directory (five directories) took longer to watch than clients waited for its first
    /// scan.
    #[test]
    fn a_tree_is_watched_and_let_go_with_one_restart() {
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        for index in 0..10 {
            std::fs::create_dir_all(root.join(format!("refs/{index}/nested"))).unwrap();
        }
        let restarts = Arc::new(Mutex::new(Restarts::default()));
        let shared = restarts.clone();
        let mut source = PrunedSource::start(Arc::new(|_| {}), move |_| {
            Ok(Box::new(Restarting(shared)) as AnyWatcher)
        })
        .unwrap();

        source
            .watch(&WatchTarget {
                path: root.clone(),
                kind: WatchKind::GitDir,
            })
            .unwrap();
        {
            let restarts = restarts.lock().unwrap();
            assert_eq!(restarts.watched.len(), 22);
            assert_eq!(restarts.count, 1);
        }

        source.unwatch(&root).unwrap();
        // Commands run in order, so the reply to this watch means the unwatch is done.
        let other = tempfile::tempdir().unwrap();
        source
            .watch(&WatchTarget {
                path: std::fs::canonicalize(other.path()).unwrap(),
                kind: WatchKind::GitDir,
            })
            .unwrap();
        let restarts = restarts.lock().unwrap();
        assert_eq!(restarts.watched.len(), 1);
        assert_eq!(restarts.count, 3);
    }

    /// Directories refused a watch are reported once, and watched when tried again later.
    #[test]
    fn refused_directories_are_watched_once_that_works() {
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let (inner, late) = (root.join("refs/inner"), root.join("refs/late"));
        std::fs::create_dir_all(&inner).unwrap();
        let restarts = Arc::new(Mutex::new(Restarts::default()));
        restarts.lock().unwrap().refused.insert(inner.clone());
        let shared = restarts.clone();
        let (sender, events) = mpsc::channel();
        let sink: EventSink = Arc::new(move |event| {
            let _ = sender.send(event);
        });
        let mut source =
            PrunedSource::start(
                sink,
                move |_| Ok(Box::new(Restarting(shared)) as AnyWatcher),
            )
            .unwrap();
        let target = |path: &Path| WatchTarget {
            path: path.to_owned(),
            kind: WatchKind::GitDir,
        };

        source.watch(&target(&root)).unwrap();
        assert!(matches!(events.try_recv(), Ok(SourceEvent::Degraded(_))));
        assert!(source.restore().is_err());
        assert!(source.restore().is_err());
        assert!(events.try_recv().is_err(), "reported again");

        // Another one made while something was missing is found by the same walk.
        std::fs::create_dir(&late).unwrap();
        restarts.lock().unwrap().refused.clear();
        source.restore().unwrap();
        let watched = restarts.lock().unwrap().watched.clone();
        assert!(watched.contains(&inner) && watched.contains(&late));

        // A target refused altogether is remembered too.
        let other = tempfile::tempdir().unwrap();
        let other = std::fs::canonicalize(other.path()).unwrap();
        restarts.lock().unwrap().refused.insert(other.clone());
        assert!(source.watch(&target(&other)).is_err());
        assert!(source.restore().is_err());
        restarts.lock().unwrap().refused.clear();
        source.restore().unwrap();
        assert!(restarts.lock().unwrap().watched.contains(&other));
    }

    /// A burst of overflows takes one walk through the directories, not one each, and commands
    /// queued behind it are still carried out.
    #[test]
    fn queued_losses_start_watches_anew_once() {
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let other = tempfile::tempdir().unwrap();
        let other = std::fs::canonicalize(other.path()).unwrap();
        let restarts = Arc::new(Mutex::new(Restarts::default()));
        let shared = restarts.clone();
        let (sender, events) = mpsc::channel();
        let sink: EventSink = Arc::new(move |event| {
            let _ = sender.send(event);
        });
        let (hand_over, handlers) = mpsc::channel();
        let mut source = PrunedSource::start(sink, move |handler| {
            let _ = hand_over.send(handler);
            Ok(Box::new(Restarting(shared)) as AnyWatcher)
        })
        .unwrap();
        let mut native = handlers.recv().unwrap();
        let target = |path: &Path| WatchTarget {
            path: path.to_owned(),
            kind: WatchKind::GitDir,
        };
        source.watch(&target(&root)).unwrap();

        // The first may be under way already; the others queue up while it cannot go on.
        let mut held = restarts.lock().unwrap();
        held.started.clear();
        let changed = root.join("changed");
        for _ in 0..20 {
            let event = notify::Event::new(notify::EventKind::Other);
            native(Ok(event.set_flag(notify::event::Flag::Rescan)));
            let event = notify::Event::new(notify::EventKind::Any);
            native(Ok(event.add_path(changed.clone())));
        }
        drop(held);
        source.watch(&target(&other)).unwrap();

        let restarts = restarts.lock().unwrap();
        let walks = restarts.started.iter().filter(|path| **path == root);
        assert!((1..=2).contains(&walks.count()), "{:?}", restarts.started);
        assert_eq!(restarts.watched, BTreeSet::from([root, other]));
        drop(restarts);
        let events: Vec<_> = events.try_iter().collect();
        let count = |wanted: &SourceEvent| events.iter().filter(|event| *event == wanted).count();
        assert_eq!(count(&SourceEvent::Rescan(None)), 20);
        assert_eq!(count(&SourceEvent::Changed(vec![changed])), 20);
    }

    /// Nobody tells of a directory made after its parent was listed and before that was watched.
    #[test]
    fn directories_made_while_watches_start_are_watched() {
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let refs = root.join("refs");
        std::fs::create_dir(&refs).unwrap();
        let (made, inside) = (refs.join("made"), refs.join("made/inside"));
        let restarts = Arc::new(Mutex::new(Restarts::default()));
        restarts.lock().unwrap().appearing = BTreeSet::from([made.clone(), inside.clone()]);
        let shared = restarts.clone();
        let mut source = PrunedSource::start(Arc::new(|_| {}), move |_| {
            Ok(Box::new(Restarting(shared)) as AnyWatcher)
        })
        .unwrap();
        source
            .watch(&WatchTarget {
                path: root.clone(),
                kind: WatchKind::GitDir,
            })
            .unwrap();
        assert_eq!(
            restarts.lock().unwrap().watched,
            BTreeSet::from([root, refs, made, inside])
        );
    }

    /// When the system lost events, directories came, went and were replaced without a word.
    /// All are watched as they are now before the loss is passed on.
    #[test]
    fn lost_events_start_every_watch_anew() {
        for error in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(root.path()).unwrap();
            let [created, replaced, removed] =
                ["created", "replaced", "removed"].map(|name| root.join("refs").join(name));
            std::fs::create_dir_all(&replaced).unwrap();
            std::fs::create_dir_all(&removed).unwrap();
            let restarts = Arc::new(Mutex::new(Restarts::default()));
            let shared = restarts.clone();
            let (sender, events) = mpsc::channel();
            // With each event, what was watched when it came.
            let at_event = restarts.clone();
            let sink: EventSink = Arc::new(move |event| {
                let watched = at_event.lock().unwrap().watched.clone();
                let _ = sender.send((event, watched));
            });
            let (hand_over, handlers) = mpsc::channel();
            let mut source = PrunedSource::start(sink, move |handler| {
                let _ = hand_over.send(handler);
                Ok(Box::new(Restarting(shared)) as AnyWatcher)
            })
            .unwrap();
            let mut native = handlers.recv().unwrap();
            source
                .watch(&WatchTarget {
                    path: root.clone(),
                    kind: WatchKind::GitDir,
                })
                .unwrap();

            std::fs::create_dir(&created).unwrap();
            std::fs::remove_dir(&replaced).unwrap();
            std::fs::create_dir(&replaced).unwrap();
            std::fs::remove_dir(&removed).unwrap();
            restarts.lock().unwrap().started.clear();
            native(if error {
                Err(notify::Error::generic("lost"))
            } else {
                let event = notify::Event::new(notify::EventKind::Other);
                Ok(event.set_flag(notify::event::Flag::Rescan))
            });
            let watched = loop {
                let (event, watched) = events.recv_timeout(Duration::from_secs(10)).unwrap();
                if event == SourceEvent::Rescan(None) {
                    break watched;
                }
            };
            let expected = [root.clone(), root.join("refs"), created, replaced.clone()];
            assert_eq!(watched, BTreeSet::from(expected));
            // The new directory at a known path got a watch of its own.
            assert!(restarts.lock().unwrap().started.contains(&replaced));
        }
    }
}
