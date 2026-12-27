#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Neovim RPC backed Vim editing for Bcode.
//!
//! This crate owns reusable Vim edit behavior. It starts isolated headless
//! Neovim processes, drives them through RPC, records state after each edit
//! step, and optionally writes the final buffer back to the requested file.
//! Diff rendering intentionally reuses `bcode_tui_components::diff_viewer`, so
//! this crate does not need a dedicated diff dependency. Neovim is controlled
//! through the embedded msgpack-RPC transport provided by `nvim --embed`.
//!
//! Each step reaches Neovim as one unit, and observers only see the state after
//! it, so observing an edit never changes its result. Buffers are read back with
//! their own byte order mark, line endings, and final line break, so text that no
//! step touched stays byte for byte the same.

use bcode_plugin_sdk::path::display_from_current_dir;
use bcode_tui_components::diff_viewer::{DiffLineKind, diff_from_text};
use nvim_rs::compat::tokio::Compat;
use nvim_rs::create::tokio as nvim_create;
use nvim_rs::rpc::handler::Dummy;
use nvim_rs::{Neovim, Value};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;
use thiserror::Error;
use tokio::process::{Child, ChildStdin, Command};
use tokio::runtime::Builder;
use tokio::task::JoinHandle;
use tokio::time;

const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_CONTEXT_RADIUS: usize = 3;
const NVIM_EXECUTABLE: &str = "nvim";
const NVIM_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(100);
const CHILD_EXIT_TIMEOUT: Duration = Duration::from_millis(100);

/// Request to run Vim edit steps against a single file.
#[derive(Debug, Clone)]
pub struct VimEditRequest {
    /// File to edit.
    pub path: PathBuf,
    /// Optional Neovim executable override.
    pub nvim_executable: Option<PathBuf>,
    /// Ordered Vim edit steps.
    ///
    /// Interactive sessions do not run these; pass each step to
    /// [`VimEditSession::input`].
    pub steps: Vec<VimEditStep>,
    /// Preview or apply behavior.
    ///
    /// Interactive sessions ignore this; the argument to
    /// [`VimEditSession::finish`] decides.
    pub mode: VimEditMode,
    /// Sandbox policy used while executing steps.
    pub sandbox: VimEditSandbox,
    /// Time limit for the Neovim work after startup. Neovim startup has its own
    /// limit. An interactive session applies this limit separately to its
    /// initial setup and to each later call.
    pub timeout: Duration,
}

/// Whether to preview edits or write the final buffer back to disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VimEditMode {
    /// Return a diff without changing the requested file.
    Preview,
    /// Write the final edited buffer back to the requested file.
    Apply,
}

/// Sandbox policy for Neovim command execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VimEditSandbox {
    /// Safer mode that allows only the `s`, `substitute`, and `nohlsearch` Ex
    /// commands, both in Ex steps and after any `:` in key steps, even in typed
    /// text.
    ///
    /// Only the leading command name is checked, and other key input and the
    /// text of insert steps are not checked, so this is not a security boundary.
    Default,
    /// Explicit dangerous bypass for users who intentionally opt out of checks.
    DangerouslyDisabled,
}

/// One Vim edit step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VimEditStep {
    /// Type Vim key notation such as `/foo<CR>` or `ciw`.
    ///
    /// The whole input runs as one unit. A `<` that does not start a known key
    /// name stands for itself.
    ///
    /// As with `:normal`, Insert mode, pending operators, and unfinished command
    /// lines end with the step; a later step does not continue them.
    ///
    /// The step fails as soon as a command in it fails, even one that only beeps
    /// in Vim: a motion that cannot move, an `f` that finds nothing, an undo with
    /// nothing left to undo, or a macro that a count runs past the last line. It
    /// also fails if the input ends while a command such as `r` still waits for a
    /// character.
    ///
    /// Recording a macro must be a step of its own, `q{register}...q`, that is
    /// back in Normal or Visual mode before the last `q`. Later steps can run it
    /// with `@{register}`. Any other step that starts a recording fails.
    Keys { input: String },
    /// Insert literal text at the current Neovim cursor/mode. In Normal mode,
    /// such as after a `ciw` key step, it goes after the cursor character.
    /// In a buffer with CRLF line endings, a CRLF in the text is one line break.
    Insert { text: String },
    /// Execute an Ex command through Neovim RPC.
    Ex { command: String },
}

/// Result of a Vim edit operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VimEditResult {
    /// Whether the final buffer differs from the original file text.
    pub changed: bool,
    /// Unified-ish textual diff generated from existing Bcode diff infrastructure.
    pub diff: String,
    /// Final cursor position.
    pub cursor: CursorPosition,
    /// Final Neovim mode.
    pub nvim_mode: String,
    /// Final context window around the cursor.
    pub final_context: TextContext,
    /// Stepwise observations captured after executing each step.
    pub events: Vec<VimEditEvent>,
}

/// One-indexed cursor position reported to callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CursorPosition {
    /// One-indexed line number.
    pub line: usize,
    /// One-indexed column number, counted in bytes.
    pub column: usize,
}

/// Bounded line context around a cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TextContext {
    /// One-indexed line number corresponding to `lines[0]`.
    pub start_line: usize,
    /// Context lines.
    pub lines: Vec<String>,
}

/// Result for one edited file in a multi-file Vim edit request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VimEditMultiFileResult {
    /// Edited file path, as spelled by the first entry for this file.
    pub path: PathBuf,
    /// Whether this file changed.
    pub changed: bool,
    /// File-specific diff.
    pub diff: String,
    /// Cursor position read after switching back to this file once all entries
    /// have run.
    pub cursor: CursorPosition,
    /// Neovim mode read at that same point, after all entries have run.
    pub nvim_mode: String,
    /// Bounded context of the edited text, read at that same point.
    pub final_context: TextContext,
    /// Events recorded while this file's entries were active.
    pub events: Vec<VimEditEvent>,
}

/// One ordered file entry inside a multi-file Vim edit operation.
#[derive(Debug, Clone)]
pub struct VimEditMultiFileEntry {
    /// File to switch to for this entry.
    pub path: PathBuf,
    /// Steps to run after switching to this file.
    pub steps: Vec<VimEditStep>,
}

/// Explicit ordered multi-file Vim edit request.
#[derive(Debug, Clone)]
pub struct VimEditMultiFileRequest {
    /// Ordered file operations. Entries execute strictly in array order; repeated
    /// paths are allowed and continue in the same Neovim buffer, with its earlier
    /// edits and cursor. Registers and other Neovim state persist across file
    /// switches. Paths that resolve to the same file, for example through `..` or
    /// a symbolic link, count as repeated.
    pub files: Vec<VimEditMultiFileEntry>,
    /// Optional Neovim executable override.
    pub nvim_executable: Option<PathBuf>,
    /// Whether to preview or apply after every ordered operation succeeds.
    pub mode: VimEditMode,
    /// Sandbox policy for every step.
    pub sandbox: VimEditSandbox,
    /// Time limit for the Neovim work of the whole ordered workflow, not
    /// counting Neovim startup, which has its own limit.
    pub timeout: Duration,
}

/// Result of a multi-file Vim edit request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VimEditMultiFileEditResult {
    /// Per-file results, one for each distinct file, sorted by path.
    pub files: Vec<VimEditMultiFileResult>,
    /// Combined diff containing every changed file.
    pub diff: String,
    /// Whether any file changed.
    pub changed: bool,
}

/// One distinct requested file and its editing state in the shared Neovim process.
struct EditedFile {
    /// Path as spelled by the first entry for this file.
    path: PathBuf,
    original: String,
    temp_file: NamedTempFile,
    /// Buffer of this file, once an entry has opened it.
    buffer: Option<BufferId>,
    events: Vec<VimEditEvent>,
}

impl EditedFile {
    fn read(path: &Path) -> Result<Self, VimEditError> {
        let original = read_text_file(path)?;
        let temp_file = temp_file_with_contents(&original)?;
        Ok(Self {
            path: path.to_path_buf(),
            original,
            temp_file,
            buffer: None,
            events: Vec::new(),
        })
    }
}

/// Requested files, with every entry mapped to the distinct file it edits.
struct RequestedFiles {
    files: Vec<EditedFile>,
    /// Index into `files` for each request entry.
    entry_files: Vec<usize>,
}

impl RequestedFiles {
    fn read(entries: &[VimEditMultiFileEntry]) -> Result<Self, VimEditError> {
        let mut files = Vec::new();
        let mut entry_files = Vec::with_capacity(entries.len());
        let mut index_by_identity = BTreeMap::<PathBuf, usize>::new();
        for entry in entries {
            let identity =
                fs::canonicalize(&entry.path).map_err(|source| VimEditError::Metadata {
                    path: entry.path.clone(),
                    source,
                })?;
            let index = if let Some(index) = index_by_identity.get(&identity) {
                *index
            } else {
                files.push(EditedFile::read(&entry.path)?);
                index_by_identity.insert(identity, files.len() - 1);
                files.len() - 1
            };
            entry_files.push(index);
        }
        Ok(Self { files, entry_files })
    }
}

/// Neovim buffer handle.
type BufferId = i64;

/// State of an edited buffer, read in one RPC call.
#[derive(Debug, Clone)]
struct BufferState {
    /// Exact file content that the buffer stands for.
    text: String,
    cursor: CursorPosition,
    nvim_mode: String,
    context: TextContext,
}

struct MultiFileExecution {
    files: Vec<MultiFileExecutionFile>,
}

struct MultiFileExecutionFile {
    path: PathBuf,
    original: String,
    state: BufferState,
    events: Vec<VimEditEvent>,
}

impl MultiFileExecution {
    fn write_changed_files(&self) -> Result<(), VimEditError> {
        for file in &self.files {
            if file.original != file.state.text {
                write_text_file(&file.path, &file.state.text)?;
            }
        }
        Ok(())
    }

    fn into_result(self) -> VimEditMultiFileEditResult {
        let files = self
            .files
            .into_iter()
            .map(|file| VimEditMultiFileResult {
                changed: file.original != file.state.text,
                diff: render_diff(&file.path, &file.original, &file.state.text),
                path: file.path,
                cursor: file.state.cursor,
                nvim_mode: file.state.nvim_mode,
                final_context: file.state.context,
                events: file.events,
            })
            .collect::<Vec<_>>();
        let mut diff = String::new();
        for file in &files {
            if file.changed {
                diff.push_str(&file.diff);
            }
        }
        let changed = files.iter().any(|file| file.changed);
        VimEditMultiFileEditResult {
            files,
            diff,
            changed,
        }
    }
}

/// Snapshot for an interactive Vim edit session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VimEditSessionSnapshot {
    /// Cursor at snapshot time.
    pub cursor: CursorPosition,
    /// Neovim mode at snapshot time.
    pub nvim_mode: String,
    /// Bounded context around the cursor.
    pub context: TextContext,
    /// Diff between original file text and current session buffer.
    pub diff: String,
    /// Whether the session buffer differs from the original text.
    pub changed: bool,
}

/// Result of applying one step to an interactive Vim edit session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VimEditSessionInputResult {
    /// Event captured for the applied step.
    pub event: VimEditEvent,
    /// Snapshot after the step.
    pub snapshot: VimEditSessionSnapshot,
}

/// Result of finishing an interactive Vim edit session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VimEditSessionFinishResult {
    /// Whether the final buffer differs from the original file text.
    pub changed: bool,
    /// Final diff.
    pub diff: String,
    /// Final cursor position.
    pub cursor: CursorPosition,
    /// Final Neovim mode.
    pub nvim_mode: String,
    /// Final bounded context around the cursor.
    pub final_context: TextContext,
    /// Stepwise observations captured by the session.
    pub events: Vec<VimEditEvent>,
    /// Whether the final text was written to the requested file.
    pub applied: bool,
}

/// Long-lived RPC-backed Vim edit session.
///
/// Dropping an open session shuts Neovim down without writing to the requested
/// file. Dropping any session, even a closed one, from within a Tokio runtime
/// panics.
pub struct VimEditSession {
    runtime: tokio::runtime::Runtime,
    session: Option<NeovimSession>,
    _temp_file: NamedTempFile,
    path: PathBuf,
    original: String,
    buffer: BufferId,
    sandbox: VimEditSandbox,
    timeout: Duration,
    events: Vec<VimEditEvent>,
    next_step_index: usize,
    started_at: Instant,
    last_accessed_at: Instant,
}

/// State captured for one Vim edit step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VimEditEvent {
    /// Zero-indexed step number.
    pub step_index: usize,
    /// Executed step.
    pub step: VimEditStep,
    /// Cursor before this step.
    pub before_cursor: CursorPosition,
    /// Cursor after this step.
    pub after_cursor: CursorPosition,
    /// Neovim mode after this step.
    pub nvim_mode: String,
    /// Context after this step.
    pub context: TextContext,
    /// Whether this step changed the buffer.
    pub changed: bool,
    /// Optional step message.
    pub message: Option<String>,
}

/// Compact live frame emitted while Vim edit execution progresses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VimEditFrame {
    /// Current file index in the request.
    pub file_index: usize,
    /// Total file entries in the request.
    pub file_total: usize,
    /// Current edited file path.
    pub path: PathBuf,
    /// Zero-indexed global step number.
    pub step_index: usize,
    /// Total ordered steps.
    pub step_total: usize,
    /// Step that produced this frame.
    pub step: VimEditStep,
    /// Cursor before this step.
    pub before_cursor: CursorPosition,
    /// Cursor after this step.
    pub after_cursor: CursorPosition,
    /// Neovim mode after this step.
    pub nvim_mode: String,
    /// Bounded context after this step.
    pub context: TextContext,
    /// Whether this step changed the buffer.
    pub changed: bool,
    /// Optional status message.
    pub message: Option<String>,
}

/// Sink for compact live Vim edit frames.
pub type VimEditFrameSink<'a> = &'a mut (dyn FnMut(VimEditFrame) + Send);

/// State captured when one Vim edit step fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VimEditFailureState {
    /// Zero-indexed failing step number, counted across all file entries.
    pub step_index: usize,
    /// Cursor at failure, when Neovim is still observable.
    pub cursor: Option<CursorPosition>,
    /// Neovim mode at failure, when Neovim is still observable.
    pub nvim_mode: Option<String>,
    /// Bounded context at failure, when Neovim is still observable.
    pub context: Option<TextContext>,
}

/// Error returned while running a Vim edit operation.
#[derive(Debug, Error)]
pub enum VimEditError {
    /// The requested file could not be inspected.
    #[error("failed to inspect {path:?}: {source}")]
    Metadata { path: PathBuf, source: io::Error },
    /// The requested file could not be read.
    #[error("failed to read {path:?}: {source}")]
    ReadFile { path: PathBuf, source: io::Error },
    /// The requested file is larger than 4 MiB.
    #[error("file {path:?} is {bytes} bytes, which exceeds the {max_bytes} byte limit")]
    FileTooLarge {
        /// File path.
        path: PathBuf,
        /// Observed byte size.
        bytes: u64,
        /// Maximum supported byte size.
        max_bytes: u64,
    },
    /// The requested file is not UTF-8 text.
    #[error("file {path:?} is not valid UTF-8 text")]
    NonUtf8 { path: PathBuf },
    /// Neovim could not load the requested file without altering its content.
    #[error("Neovim cannot load {path:?} without changing its content")]
    NotRepresentable { path: PathBuf },
    /// A temporary edit file could not be created or written.
    #[error("failed to create temporary edit file: {0}")]
    TempFile(io::Error),
    /// Neovim, or the Tokio runtime that drives it, could not be started.
    #[error("failed to start `{executable}`: {source}")]
    StartNeovim {
        /// Neovim executable.
        executable: String,
        /// Source error.
        source: io::Error,
    },
    /// Neovim RPC failed.
    #[error("Neovim RPC error: {0}")]
    Rpc(String),
    /// Neovim exited unexpectedly before or during RPC editing, or an
    /// interactive session was already closed.
    #[error("Neovim exited unexpectedly: {0}")]
    UnexpectedExit(String),
    /// A Vim edit step failed, or was rejected before it ran, for example by
    /// sandbox policy.
    #[error("step {state_step} failed: {message}", state_step = state.step_index)]
    StepFailed {
        /// Observable state at the failing step.
        state: VimEditFailureState,
        /// Model-readable failure message.
        message: String,
    },
    /// A Vim edit step was rejected by sandbox policy.
    ///
    /// Public functions report this as the message of
    /// [`VimEditError::StepFailed`], not as this variant.
    #[error("step {step_index} rejected by sandbox: {reason}")]
    UnsafeCommand {
        /// Rejected step index.
        step_index: usize,
        /// Rejection reason.
        reason: String,
    },
    /// Neovim did not complete its embedded RPC startup handshake in time.
    #[error("Neovim startup timed out after {timeout_ms} ms")]
    StartupTimeout { timeout_ms: u128 },
    /// The operation timed out.
    #[error("Vim edit operation timed out after {timeout_ms} ms")]
    Timeout { timeout_ms: u128 },
    /// Failed to terminate and reap the Neovim child process.
    #[error("failed to terminate Neovim child: {source}")]
    Shutdown { source: io::Error },
    /// Failed to write the final buffer back to the requested path.
    #[error("failed to write {path:?}: {source}")]
    WriteFile { path: PathBuf, source: io::Error },
}

/// Run explicit ordered multi-file Vim edit steps.
///
/// In apply mode, every declared file is edited against a temporary copy in one
/// shared Neovim process first, and changed requested files are written only
/// after the full ordered workflow succeeds. The writes happen one at a time, so
/// a failed write leaves earlier files modified.
///
/// # Errors
///
/// Returns an error if any file validation, temporary copy, Neovim startup or
/// shutdown, sandbox check, Neovim step, timeout, or final write fails.
///
/// # Panics
///
/// Panics if called from within a Tokio runtime.
pub fn run_vim_multi_file_edit(
    request: &VimEditMultiFileRequest,
) -> Result<VimEditMultiFileEditResult, VimEditError> {
    run_vim_multi_file_edit_observed(request, None)
}

/// Run multi-file Vim edit steps and emit compact live frames after each completed step.
///
/// The observer does not affect the edits, but the time it takes counts towards
/// the time limit of the request.
///
/// # Errors
///
/// Returns the same errors as [`run_vim_multi_file_edit`].
///
/// # Panics
///
/// Panics if called from within a Tokio runtime.
pub fn run_vim_multi_file_edit_observed(
    request: &VimEditMultiFileRequest,
    observer: Option<VimEditFrameSink<'_>>,
) -> Result<VimEditMultiFileEditResult, VimEditError> {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| VimEditError::StartNeovim {
            executable: "tokio runtime".to_string(),
            source,
        })?
        .block_on(run_vim_multi_file_edit_inner(request, observer))
}

async fn run_vim_multi_file_edit_inner(
    request: &VimEditMultiFileRequest,
    observer: Option<VimEditFrameSink<'_>>,
) -> Result<VimEditMultiFileEditResult, VimEditError> {
    let execution = run_vim_multi_file_edit_prepare(request, observer).await?;
    if request.mode == VimEditMode::Apply {
        execution.write_changed_files()?;
    }
    Ok(execution.into_result())
}

/// Start a long-lived interactive Vim edit session.
///
/// # Errors
///
/// Returns an error for the same file validation, Neovim startup, timeout, and
/// RPC failures as [`run_vim_edit`].
///
/// # Panics
///
/// Panics if called from within a Tokio runtime.
pub fn start_vim_edit_session(request: VimEditRequest) -> Result<VimEditSession, VimEditError> {
    VimEditSession::start(request)
}

impl VimEditSession {
    /// Start a long-lived interactive Vim edit session.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read, the file is unsupported,
    /// the temporary copy cannot be created, Neovim cannot be started, or the
    /// initial Neovim setup fails or times out.
    ///
    /// # Panics
    ///
    /// Panics if called from within a Tokio runtime.
    pub fn start(request: VimEditRequest) -> Result<Self, VimEditError> {
        let original = read_text_file(&request.path)?;
        let temp_file = temp_file_with_contents(&original)?;
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|source| VimEditError::StartNeovim {
                executable: "tokio runtime".to_string(),
                source,
            })?;
        let executable = request
            .nvim_executable
            .as_deref()
            .unwrap_or_else(|| Path::new(NVIM_EXECUTABLE));
        let session = runtime.block_on(start_neovim(executable))?;
        let (buffer, _) = runtime.block_on(timeout_result(request.timeout, async {
            session.configure_isolation().await?;
            session
                .open_file(temp_file.path(), &request.path, &original)
                .await
        }))?;
        let now = Instant::now();
        Ok(Self {
            runtime,
            session: Some(session),
            _temp_file: temp_file,
            path: request.path,
            original,
            buffer,
            sandbox: request.sandbox,
            timeout: request.timeout,
            events: Vec::with_capacity(request.steps.len()),
            next_step_index: 0,
            started_at: now,
            last_accessed_at: now,
        })
    }

    /// Apply one step to the session.
    ///
    /// # Errors
    ///
    /// Returns an error when sandbox policy rejects the step, Neovim reports a
    /// step failure, Neovim cannot be queried, the session times out, or the
    /// session has already ended. A [`VimEditError::Timeout`] or
    /// [`VimEditError::UnexpectedExit`] error closes the session. After other
    /// errors it stays open, keeping any edits the failed step already made.
    ///
    /// # Panics
    ///
    /// Panics if called on an open session from within a Tokio runtime.
    pub fn input(&mut self, step: VimEditStep) -> Result<VimEditSessionInputResult, VimEditError> {
        self.touch();
        let step_index = self.next_step_index;
        let timeout = self.timeout;
        let sandbox = self.sandbox;
        let result = {
            let session = self.session_ref()?;
            self.runtime.block_on(timeout_result(timeout, async {
                // A failed step can leave edits behind, so read the state again.
                let before = session.buffer_state(self.buffer).await?;
                run_step(session, self.buffer, step, step_index, sandbox, &before).await
            }))
        };
        let (event, state) = match result {
            Ok(result) => result,
            Err(error) => {
                if matches!(
                    error,
                    VimEditError::Timeout { .. } | VimEditError::UnexpectedExit(_)
                ) {
                    let _ = self.shutdown_session();
                }
                return Err(error);
            }
        };
        let snapshot = session_snapshot(&state, &self.original, &self.path);
        self.next_step_index = self.next_step_index.saturating_add(1);
        self.events.push(event.clone());
        Ok(VimEditSessionInputResult { event, snapshot })
    }

    /// Return current session state.
    ///
    /// # Errors
    ///
    /// Returns an error when the session has ended, timed out, or cannot query Neovim.
    ///
    /// # Panics
    ///
    /// Panics if called on an open session from within a Tokio runtime.
    pub fn snapshot(&mut self) -> Result<VimEditSessionSnapshot, VimEditError> {
        self.touch();
        let timeout = self.timeout;
        let result = {
            let session = self.session_ref()?;
            self.runtime
                .block_on(timeout_result(timeout, session.buffer_state(self.buffer)))
        };
        match result {
            Ok(state) => Ok(session_snapshot(&state, &self.original, &self.path)),
            Err(error) => {
                if matches!(
                    error,
                    VimEditError::Timeout { .. } | VimEditError::UnexpectedExit(_)
                ) {
                    let _ = self.shutdown_session();
                }
                Err(error)
            }
        }
    }

    /// Finish the session and optionally apply the final buffer to the requested file.
    ///
    /// Applying a changed buffer overwrites any changes made to the file since
    /// the session started.
    ///
    /// # Errors
    ///
    /// Returns an error when the final state cannot be read, Neovim cannot be
    /// shut down, or the requested file cannot be written in apply mode.
    ///
    /// # Panics
    ///
    /// Panics if called from within a Tokio runtime.
    pub fn finish(mut self, apply: bool) -> Result<VimEditSessionFinishResult, VimEditError> {
        self.touch();
        let timeout = self.timeout;
        let result = {
            let session = self.session_ref()?;
            self.runtime.block_on(timeout_result(timeout, async {
                session.select_buffer(self.buffer).await?;
                session.buffer_state(self.buffer).await
            }))
        };
        let state = match result {
            Ok(state) => state,
            Err(error) => {
                let _ = self.shutdown_session();
                return Err(error);
            }
        };
        self.shutdown_session()?;
        let changed = self.original != state.text;
        if apply && changed {
            write_text_file(&self.path, &state.text)?;
        }
        Ok(VimEditSessionFinishResult {
            changed,
            diff: render_diff(&self.path, &self.original, &state.text),
            cursor: state.cursor,
            nvim_mode: state.nvim_mode,
            final_context: state.context,
            events: std::mem::take(&mut self.events),
            applied: apply && changed,
        })
    }

    /// Cancel the session without writing to the requested file.
    ///
    /// # Panics
    ///
    /// Panics if called from within a Tokio runtime.
    pub fn cancel(mut self) {
        let _ = self.shutdown_session();
    }

    /// Return when the session started.
    #[must_use]
    pub const fn started_at(&self) -> Instant {
        self.started_at
    }

    /// Return when the session was last accessed.
    #[must_use]
    pub const fn last_accessed_at(&self) -> Instant {
        self.last_accessed_at
    }

    fn touch(&mut self) {
        self.last_accessed_at = Instant::now();
    }

    fn session_ref(&self) -> Result<&NeovimSession, VimEditError> {
        self.session
            .as_ref()
            .ok_or_else(|| VimEditError::UnexpectedExit("session is already closed".to_string()))
    }

    fn shutdown_session(&mut self) -> Result<(), VimEditError> {
        if let Some(session) = self.session.take() {
            self.runtime
                .block_on(session.shutdown())
                .map_err(|source| VimEditError::Shutdown { source })?;
        }
        Ok(())
    }
}

impl Drop for VimEditSession {
    fn drop(&mut self) {
        let _ = self.shutdown_session();
    }
}

async fn start_neovim(executable: &Path) -> Result<NeovimSession, VimEditError> {
    time::timeout(NVIM_STARTUP_TIMEOUT, NeovimSession::start(executable))
        .await
        .unwrap_or(Err(VimEditError::StartupTimeout {
            timeout_ms: NVIM_STARTUP_TIMEOUT.as_millis(),
        }))
}

async fn timeout_result<T>(
    timeout: Duration,
    future: impl std::future::Future<Output = Result<T, VimEditError>>,
) -> Result<T, VimEditError> {
    time::timeout(timeout, future)
        .await
        .unwrap_or(Err(VimEditError::Timeout {
            timeout_ms: timeout.as_millis(),
        }))
}

/// Run one step and observe the buffer it edits.
async fn run_step(
    session: &NeovimSession,
    buffer: BufferId,
    step: VimEditStep,
    step_index: usize,
    sandbox: VimEditSandbox,
    before: &BufferState,
) -> Result<(VimEditEvent, BufferState), VimEditError> {
    let failure = match reject_unsafe_step(&step, step_index, sandbox) {
        Err(error) => Some(error.to_string()),
        Ok(()) => session
            .apply_step(&step)
            .await
            .err()
            .map(|error| classify_step_error(&step, &error.to_string())),
    };
    if let Some(message) = failure {
        let state = session.failure_state(buffer, step_index).await;
        return Err(VimEditError::StepFailed { state, message });
    }
    let after = session.buffer_state(buffer).await?;
    let event = VimEditEvent {
        step_index,
        step,
        before_cursor: before.cursor,
        after_cursor: after.cursor,
        nvim_mode: after.nvim_mode.clone(),
        context: after.context.clone(),
        changed: after.text != before.text,
        message: Some("step completed successfully".to_string()),
    };
    Ok((event, after))
}

fn session_snapshot(state: &BufferState, original: &str, path: &Path) -> VimEditSessionSnapshot {
    VimEditSessionSnapshot {
        cursor: state.cursor,
        nvim_mode: state.nvim_mode.clone(),
        context: state.context.clone(),
        diff: render_diff(path, original, &state.text),
        changed: original != state.text,
    }
}

/// Run Vim edit steps against a single file.
///
/// # Errors
///
/// Returns an error if:
///
/// * the requested file cannot be read or written
/// * the file is too large or not UTF-8 text
/// * the temporary copy cannot be created
/// * Neovim cannot be started, controlled through RPC, or shut down
/// * a step fails
/// * default sandbox mode rejects a step
/// * the operation times out
///
/// # Panics
///
/// Panics if called from within a Tokio runtime.
pub fn run_vim_edit(request: VimEditRequest) -> Result<VimEditResult, VimEditError> {
    run_vim_edit_observed(request, None)
}

/// Run Vim edit steps and emit compact live frames after each completed step.
///
/// The observer does not affect the edits, but the time it takes counts towards
/// the time limit of the request.
///
/// # Errors
///
/// Returns the same errors as [`run_vim_edit`].
///
/// # Panics
///
/// Panics if called from within a Tokio runtime.
pub fn run_vim_edit_observed(
    request: VimEditRequest,
    observer: Option<VimEditFrameSink<'_>>,
) -> Result<VimEditResult, VimEditError> {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| VimEditError::StartNeovim {
            executable: "tokio runtime".to_string(),
            source,
        })?
        .block_on(run_vim_edit_inner(request, observer))
}

async fn run_vim_edit_inner(
    request: VimEditRequest,
    observer: Option<VimEditFrameSink<'_>>,
) -> Result<VimEditResult, VimEditError> {
    let request = VimEditMultiFileRequest {
        files: vec![VimEditMultiFileEntry {
            path: request.path,
            steps: request.steps,
        }],
        nvim_executable: request.nvim_executable,
        mode: request.mode,
        sandbox: request.sandbox,
        timeout: request.timeout,
    };
    let result = run_vim_multi_file_edit_inner(&request, observer).await?;
    result
        .files
        .into_iter()
        .next()
        .map(|file| VimEditResult {
            changed: file.changed,
            diff: file.diff,
            cursor: file.cursor,
            nvim_mode: file.nvim_mode,
            final_context: file.final_context,
            events: file.events,
        })
        .ok_or_else(|| VimEditError::Rpc("single-file edit returned no result".to_string()))
}

async fn run_vim_multi_file_edit_prepare(
    request: &VimEditMultiFileRequest,
    observer: Option<VimEditFrameSink<'_>>,
) -> Result<MultiFileExecution, VimEditError> {
    let files = RequestedFiles::read(&request.files)?;

    let session = start_neovim(
        request
            .nvim_executable
            .as_deref()
            .unwrap_or_else(|| Path::new(NVIM_EXECUTABLE)),
    )
    .await?;
    let operation = run_vim_multi_file_session(&session, request, files, observer);
    let session_result = time::timeout(request.timeout, operation)
        .await
        .unwrap_or(Err(VimEditError::Timeout {
            timeout_ms: request.timeout.as_millis(),
        }));
    let shutdown_result = session
        .shutdown()
        .await
        .map_err(|source| VimEditError::Shutdown { source });
    shutdown_result?;
    session_result
}

async fn run_vim_multi_file_session(
    session: &NeovimSession,
    request: &VimEditMultiFileRequest,
    requested: RequestedFiles,
    mut observer: Option<VimEditFrameSink<'_>>,
) -> Result<MultiFileExecution, VimEditError> {
    let RequestedFiles {
        mut files,
        entry_files,
    } = requested;
    session.configure_isolation().await?;
    let mut step_index = 0usize;
    let step_total = request
        .files
        .iter()
        .map(|entry| entry.steps.len())
        .sum::<usize>();

    for (file_index, (entry, edited_index)) in request.files.iter().zip(entry_files).enumerate() {
        let file = &mut files[edited_index];
        let (buffer, mut state) = if let Some(buffer) = file.buffer {
            session.select_buffer(buffer).await?;
            (buffer, session.buffer_state(buffer).await?)
        } else {
            session
                .open_file(file.temp_file.path(), &file.path, &file.original)
                .await?
        };
        file.buffer = Some(buffer);
        for step in &entry.steps {
            let (event, after) = run_step(
                session,
                buffer,
                step.clone(),
                step_index,
                request.sandbox,
                &state,
            )
            .await?;
            state = after;
            if let Some(observer) = observer.as_deref_mut() {
                observer(VimEditFrame {
                    file_index,
                    file_total: request.files.len(),
                    path: entry.path.clone(),
                    step_index,
                    step_total,
                    step: event.step.clone(),
                    before_cursor: event.before_cursor,
                    after_cursor: event.after_cursor,
                    nvim_mode: event.nvim_mode.clone(),
                    context: event.context.clone(),
                    changed: event.changed,
                    message: event.message.clone(),
                });
            }
            file.events.push(event);
            step_index = step_index.saturating_add(1);
        }
    }

    // Read every buffer again: keys such as `<C-^>` can edit another file's buffer.
    files.sort_by(|left, right| left.path.cmp(&right.path));
    let mut output_files = Vec::with_capacity(files.len());
    for file in files {
        let Some(buffer) = file.buffer else {
            continue;
        };
        session.select_buffer(buffer).await?;
        output_files.push(MultiFileExecutionFile {
            path: file.path,
            original: file.original,
            state: session.buffer_state(buffer).await?,
            events: file.events,
        });
    }
    Ok(MultiFileExecution {
        files: output_files,
    })
}

fn read_text_file(path: &Path) -> Result<String, VimEditError> {
    let metadata = fs::metadata(path).map_err(|source| VimEditError::Metadata {
        path: path.to_path_buf(),
        source,
    })?;
    if metadata.len() > MAX_FILE_BYTES {
        return Err(VimEditError::FileTooLarge {
            path: path.to_path_buf(),
            bytes: metadata.len(),
            max_bytes: MAX_FILE_BYTES,
        });
    }
    let bytes = fs::read(path).map_err(|source| VimEditError::ReadFile {
        path: path.to_path_buf(),
        source,
    })?;
    String::from_utf8(bytes).map_err(|_| VimEditError::NonUtf8 {
        path: path.to_path_buf(),
    })
}

fn write_text_file(path: &Path, text: &str) -> Result<(), VimEditError> {
    fs::write(path, text.as_bytes()).map_err(|source| VimEditError::WriteFile {
        path: path.to_path_buf(),
        source,
    })
}

fn temp_file_with_contents(contents: &str) -> Result<NamedTempFile, VimEditError> {
    let file = NamedTempFile::new().map_err(VimEditError::TempFile)?;
    fs::write(file.path(), contents).map_err(VimEditError::TempFile)?;
    Ok(file)
}

struct ProcessTermination {
    pid: Option<u32>,
    graceful: bool,
    forced: bool,
    exit_status: ExitStatus,
}

impl ProcessTermination {
    fn verified(self) -> Self {
        debug_assert!(!(self.graceful && self.forced));
        let _ = (self.pid, self.exit_status);
        self
    }
}

async fn wait_for_child_exit(
    child: &mut Child,
    timeout: Duration,
) -> io::Result<Option<ExitStatus>> {
    time::timeout(timeout, child.wait())
        .await
        .map_or(Ok(None), |status| status.map(Some))
}

async fn terminate_child(
    child: &mut Child,
    graceful_requested: bool,
) -> io::Result<ProcessTermination> {
    let pid = child.id();
    if let Some(exit_status) = wait_for_child_exit(child, CHILD_EXIT_TIMEOUT).await? {
        return Ok(ProcessTermination {
            pid,
            graceful: graceful_requested,
            forced: false,
            exit_status,
        }
        .verified());
    }

    child.start_kill()?;
    let exit_status = wait_for_child_exit(child, CHILD_EXIT_TIMEOUT)
        .await?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("child process {pid:?} did not exit after forced termination"),
            )
        })?;
    Ok(ProcessTermination {
        pid,
        graceful: false,
        forced: true,
        exit_status,
    }
    .verified())
}

struct NeovimSession {
    nvim: Neovim<Compat<ChildStdin>>,
    io_handle: JoinHandle<Result<(), Box<nvim_rs::error::LoopError>>>,
    child: Child,
}

impl NeovimSession {
    async fn start(executable: &Path) -> Result<Self, VimEditError> {
        let mut command = Command::new(executable);
        command
            .arg("--headless")
            .arg("--clean")
            .arg("-n")
            .arg("--noplugin")
            .arg("--embed")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let (nvim, io_handle, child) =
            nvim_create::new_child_cmd(&mut command, Dummy::<Compat<ChildStdin>>::new())
                .await
                .map_err(|source| VimEditError::StartNeovim {
                    executable: display_from_current_dir(executable).to_string(),
                    source,
                })?;
        Ok(Self {
            nvim,
            io_handle,
            child,
        })
    }

    async fn configure_isolation(&self) -> Result<(), VimEditError> {
        for command in [
            // These options are supported by Neovim and intentionally set after
            // startup to make the embedded RPC edit process deterministic.
            "set nomodeline",
            "set noexrc",
            "set noswapfile",
            "set hidden",
            "set encoding=utf-8",
            "set fileencoding=utf-8",
        ] {
            self.nvim_command(command).await?;
        }
        Ok(())
    }

    /// Load the temporary copy of a file into a new buffer and make it current.
    ///
    /// Detecting CRLF can drop content, such as a final Ctrl-Z. Such a file is
    /// loaded with LF line breaks instead, which keeps every other byte as text.
    async fn open_file(
        &self,
        temp_path: &Path,
        path: &Path,
        original: &str,
    ) -> Result<(BufferId, BufferState), VimEditError> {
        // Loading again into the same buffer would keep the first content in the
        // undo history, so it is wiped first.
        for command in ["edit", "bwipeout! | edit ++ff=unix"] {
            let buffer = self
                .nvim
                .exec_lua(
                    "local command, path = ...
                    vim.cmd(command .. ' ' .. vim.fn.fnameescape(path))
                    return vim.api.nvim_get_current_buf()",
                    vec![
                        Value::from(command),
                        Value::from(temp_path.display().to_string()),
                    ],
                )
                .await
                .map_err(rpc_call_error)?
                .as_i64()
                .ok_or_else(|| VimEditError::Rpc("Neovim returned no buffer".to_string()))?;
            let state = self.buffer_state(buffer).await?;
            if state.text == original {
                return Ok((buffer, state));
            }
        }
        Err(VimEditError::NotRepresentable {
            path: path.to_path_buf(),
        })
    }

    /// Make an open buffer current without reloading it.
    async fn select_buffer(&self, buffer: BufferId) -> Result<(), VimEditError> {
        self.nvim
            .exec_lua(
                "local buffer = ...
                if vim.api.nvim_get_current_buf() ~= buffer then
                    vim.api.nvim_set_current_buf(buffer)
                end",
                vec![Value::from(buffer)],
            )
            .await
            .map(|_| ())
            .map_err(rpc_call_error)
    }

    async fn apply_step(&self, step: &VimEditStep) -> Result<(), VimEditError> {
        self.clear_vim_error().await?;
        match step {
            VimEditStep::Keys { input } => self.apply_key_input(input).await?,
            VimEditStep::Insert { text } => {
                self.nvim
                    .exec_lua(
                        r"local text = ...
                        if vim.bo.fileformat == 'dos' then
                            text = text:gsub('\r\n', '\n')
                        end
                        vim.api.nvim_paste(text, false, -1)",
                        vec![Value::from(text.as_str())],
                    )
                    .await
                    .map(|_| ())
                    .map_err(rpc_call_error)?;
            }
            VimEditStep::Ex { command } => self.nvim_command(command).await?,
        }
        self.fail_on_vim_error().await
    }

    /// Run one whole key input, or fail if Neovim dropped the rest of it.
    async fn apply_key_input(&self, input: &str) -> Result<(), VimEditError> {
        let failure = self
            .nvim
            .exec_lua(RUN_KEYS_LUA, vec![Value::from(input)])
            .await
            .map_err(rpc_call_error)?;
        value_to_string(&failure).map_or(Ok(()), |message| Err(VimEditError::Rpc(message)))
    }

    async fn clear_vim_error(&self) -> Result<(), VimEditError> {
        self.nvim
            .command("let v:errmsg = ''")
            .await
            .map_err(rpc_call_error)
    }

    async fn fail_on_vim_error(&self) -> Result<(), VimEditError> {
        let error = self.nvim.eval("v:errmsg").await.map_err(rpc_call_error)?;
        let Some(message) = value_to_string(&error) else {
            return Ok(());
        };
        if message.trim().is_empty() {
            Ok(())
        } else {
            Err(VimEditError::Rpc(message))
        }
    }

    async fn nvim_command(&self, command: &str) -> Result<(), VimEditError> {
        self.nvim.command(command).await.map_err(rpc_call_error)
    }

    /// Read a buffer as file content, with cursor, mode, and context of the
    /// current window.
    async fn buffer_state(&self, buffer: BufferId) -> Result<BufferState, VimEditError> {
        let value = self
            .nvim
            .exec_lua(
                BUFFER_STATE_LUA,
                vec![
                    Value::from(buffer),
                    Value::from(usize_to_i64(DEFAULT_CONTEXT_RADIUS)),
                ],
            )
            .await
            .map_err(rpc_call_error)?;
        parse_buffer_state(&value).ok_or_else(|| {
            VimEditError::Rpc("Neovim returned buffer state that is not UTF-8 text".to_string())
        })
    }

    async fn failure_state(&self, buffer: BufferId, step_index: usize) -> VimEditFailureState {
        let state = self.buffer_state(buffer).await.ok();
        VimEditFailureState {
            step_index,
            cursor: state.as_ref().map(|state| state.cursor),
            nvim_mode: state.as_ref().map(|state| state.nvim_mode.clone()),
            context: state.map(|state| state.context),
        }
    }

    async fn shutdown(mut self) -> io::Result<ProcessTermination> {
        let graceful = matches!(
            time::timeout(GRACEFUL_SHUTDOWN_TIMEOUT, self.nvim.command("qa!")).await,
            Ok(Ok(()))
        );
        let termination = terminate_child(&mut self.child, graceful).await;
        if time::timeout(GRACEFUL_SHUTDOWN_TIMEOUT, &mut self.io_handle)
            .await
            .is_err()
        {
            self.io_handle.abort();
        }
        termination
    }
}

/// Run key input as `:normal` would, and return why it failed, if it did.
///
/// A failed command drops all input after it, often without an error message. So
/// an otherwise unused key follows the input, and its mapping reports whether it
/// was reached. It is mapped for each mode, because running anything in
/// operator-pending mode would act as the motion.
///
/// Keys that do not count as typed are not recorded, and typed ones survive a
/// failed command. So a recording step runs like any other, and then its register
/// is set to the key codes that Vim would have recorded. Checking the state before
/// the last `q` ensures that this `q` ends the recording and is not text.
///
/// The key codes stay inside Neovim because they are not valid UTF-8 for keys
/// like `<Up>`.
const RUN_KEYS_LUA: &str = r#"
local input = ...
local end_key = '<F63>'
local reached, operator_pending, recordings

local function key_codes(keys)
    return vim.api.nvim_replace_termcodes(keys, true, true, true)
end

local function run(keys)
    reached, operator_pending = nil, false
    vim.api.nvim_feedkeys(key_codes(keys) .. key_codes(end_key), 'x', false)
end

vim.keymap.set({ 'n', 'x', 's', 'i', 'c' }, end_key, function()
    reached = vim.api.nvim_get_mode().mode
end)
vim.keymap.set('o', end_key, function()
    operator_pending = true
    return '<Esc>' .. end_key
end, { expr = true, remap = true })
recordings = 0
vim.api.nvim_create_autocmd('RecordingEnter', {
    group = vim.api.nvim_create_augroup('bcode_vim_edit_keys', { clear = true }),
    callback = function() recordings = recordings + 1 end,
})

local register, body = input:match('^q([%w"])(.*)q$')
run(register and 'q' .. register .. body or input)

local own_recording = register and recordings == 1 and vim.fn.reg_recording() == register
local refused = recordings > 0 and not own_recording
    or own_recording and reached and (operator_pending or not reached:find('^[nvV\22]$'))
if own_recording and reached and not refused then
    run('q')
    vim.fn.setreg(register, (key_codes(body):gsub('\128\254X', '\128')), 'c')
elseif vim.fn.reg_recording() ~= '' then
    vim.api.nvim_feedkeys(key_codes('<Esc>q'), 'nx', false)
end
if refused then
    return 'recording a macro must be a step of its own, `q{register}...q`, that is back in '
        .. 'Normal or Visual mode before the last `q`; run it with `@{register}` in a later step'
end
if vim.v.errmsg ~= '' then
    return vim.v.errmsg
end
if not reached then
    return 'a motion or command failed or was left incomplete, so the rest of the step did not run'
end
"#;

/// Render a buffer to the content that Vim would write for it, but without adding
/// a missing final line break.
///
/// An empty buffer and one with a single empty line have the same lines; only the
/// byte count tells them apart.
const BUFFER_STATE_LUA: &str = r"
local buffer, radius = ...
local options = vim.bo[buffer]
local lines = vim.api.nvim_buf_get_lines(buffer, 0, -1, false)
local separator = ({ dos = '\r\n', mac = '\r' })[options.fileformat] or '\n'
local empty = #lines == 1 and lines[1] == ''
    and vim.api.nvim_buf_call(buffer, vim.fn.wordcount).bytes == 0
local text = table.concat(lines, separator)
if options.endofline and not empty then
    text = text .. separator
end
if options.bomb then
    text = '\239\187\191' .. text
end
local cursor = vim.api.nvim_win_get_cursor(0)
local start = math.max(cursor[1] - radius, 1)
local context = vim.api.nvim_buf_get_lines(0, start - 1, cursor[1] + radius, false)
return { text, cursor[1], cursor[2], vim.api.nvim_get_mode().mode, start, context }
";

fn parse_buffer_state(value: &Value) -> Option<BufferState> {
    let [text, line, column, nvim_mode, start_line, lines] = value.as_array()?.as_slice() else {
        return None;
    };
    Some(BufferState {
        text: value_to_string(text)?,
        cursor: CursorPosition {
            line: nonnegative_i64_to_usize(line.as_i64()?),
            column: nonnegative_i64_to_usize(column.as_i64()?).saturating_add(1),
        },
        nvim_mode: value_to_string(nvim_mode)?,
        context: TextContext {
            start_line: nonnegative_i64_to_usize(start_line.as_i64()?),
            lines: lines
                .as_array()?
                .iter()
                .map(value_to_string)
                .collect::<Option<_>>()?,
        },
    })
}

fn rpc_call_error(error: impl std::fmt::Display) -> VimEditError {
    let message = error.to_string();
    let lower = message.to_ascii_lowercase();
    if lower.contains("channel closed") || lower.contains("broken pipe") || lower.contains("eof") {
        VimEditError::UnexpectedExit(message)
    } else {
        VimEditError::Rpc(message)
    }
}

fn classify_step_error(step: &VimEditStep, raw_error: &str) -> String {
    let lower = raw_error.to_ascii_lowercase();
    match step {
        VimEditStep::Keys { input } if lower.contains("pattern not found") => {
            format!(
                "search pattern in key input `{input}` was not found; adjust the search text or move the cursor before retrying"
            )
        }
        VimEditStep::Keys { input } if lower.contains("invalid") || lower.contains("key") => {
            format!(
                "key input `{input}` failed; verify the Vim key notation and retry: {raw_error}"
            )
        }
        VimEditStep::Ex { command } => {
            format!(
                "Ex command `{command}` failed in Neovim; adjust or split the command before retrying: {raw_error}"
            )
        }
        VimEditStep::Insert { .. } => {
            format!("literal insert failed in Neovim; check buffer state and retry: {raw_error}")
        }
        VimEditStep::Keys { input } => {
            format!(
                "key input `{input}` failed in Neovim; inspect returned cursor/mode/context before retrying: {raw_error}"
            )
        }
    }
}

fn reject_unsafe_step(
    step: &VimEditStep,
    step_index: usize,
    sandbox: VimEditSandbox,
) -> Result<(), VimEditError> {
    if sandbox == VimEditSandbox::DangerouslyDisabled {
        return Ok(());
    }

    match step {
        VimEditStep::Ex { command } => reject_unsafe_ex(command, step_index),
        VimEditStep::Keys { input } => reject_unsafe_keys(input, step_index),
        VimEditStep::Insert { .. } => Ok(()),
    }
}

fn reject_unsafe_ex(command: &str, step_index: usize) -> Result<(), VimEditError> {
    let command_name = sandbox_command_name(command);
    if command_name
        .as_deref()
        .is_some_and(|name| SAFE_EX_COMMANDS.contains(&name))
    {
        return Ok(());
    }

    let display_name = command_name.unwrap_or_else(|| "<empty>".to_string());
    Err(VimEditError::UnsafeCommand {
        step_index,
        reason: format!("Ex command `{display_name}` is not allowlisted in default sandbox mode"),
    })
}

fn reject_unsafe_keys(input: &str, step_index: usize) -> Result<(), VimEditError> {
    for command in command_line_key_segments(input) {
        reject_unsafe_ex(&command, step_index)?;
    }
    Ok(())
}

fn command_line_key_segments(input: &str) -> Vec<String> {
    let lower = input.to_ascii_lowercase();
    let mut segments = Vec::new();
    let mut offset = 0;
    while let Some(relative_start) = lower[offset..].find(':') {
        let start = offset.saturating_add(relative_start).saturating_add(1);
        let rest = &lower[start..];
        let end = [rest.find("<cr>"), rest.find('\n'), rest.find('\r')]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(rest.len());
        segments.push(rest[..end].to_string());
        offset = start.saturating_add(end);
    }
    segments
}

fn sandbox_command_name(command: &str) -> Option<String> {
    let mut rest = command.trim_start();
    rest = rest.strip_prefix(':').unwrap_or(rest).trim_start();
    loop {
        rest = strip_ex_range_prefix(rest).trim_start();
        if rest.is_empty() {
            return None;
        }
        if rest.starts_with('!') {
            return Some("!".to_string());
        }
        let name_end = rest
            .find(|character: char| !character.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        if name_end == 0 {
            return None;
        }
        let name = rest[..name_end].to_ascii_lowercase();
        if EX_COMMAND_MODIFIERS.contains(&name.as_str()) {
            rest = &rest[name_end..];
            continue;
        }
        return Some(name);
    }
}

fn strip_ex_range_prefix(command: &str) -> &str {
    command.trim_start_matches(|character: char| {
        character.is_ascii_digit()
            || matches!(
                character,
                '%' | '.' | '$' | '\'' | '<' | '>' | ',' | ';' | '+' | '-' | '/' | '?' | '*'
            )
    })
}

const SAFE_EX_COMMANDS: &[&str] = &["s", "substitute", "nohlsearch"];

const EX_COMMAND_MODIFIERS: &[&str] = &[
    "aboveleft",
    "abo",
    "belowright",
    "bel",
    "botright",
    "bo",
    "browse",
    "confirm",
    "conf",
    "hide",
    "hid",
    "keepalt",
    "keepjumps",
    "keeppatterns",
    "leftabove",
    "lefta",
    "lockmarks",
    "noautocmd",
    "noa",
    "rightbelow",
    "rightb",
    "silent",
    "sil",
    "tab",
    "topleft",
    "to",
    "vertical",
    "vert",
];

fn render_diff(path: &Path, old_text: &str, new_text: &str) -> String {
    let document = diff_from_text(
        &display_from_current_dir(path).to_string(),
        old_text,
        new_text,
    );
    let mut rendered = String::new();
    for line in document.lines {
        let prefix = match line.kind {
            DiffLineKind::FileHeader | DiffLineKind::HunkHeader => "",
            DiffLineKind::Context => " ",
            DiffLineKind::Added => "+",
            DiffLineKind::Removed => "-",
        };
        rendered.push_str(prefix);
        rendered.push_str(&line.content);
        rendered.push('\n');
    }
    rendered
}

fn value_to_string(value: &Value) -> Option<String> {
    value.as_str().map(ToOwned::to_owned)
}

fn nonnegative_i64_to_usize(value: i64) -> usize {
    usize::try_from(value.max(0)).unwrap_or(usize::MAX)
}

fn usize_to_i64(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn interactive_session_snapshot_input_finish_apply_when_nvim_is_available() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo bar baz").expect("write original");
        let mut session = start_vim_edit_session(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: Vec::new(),
            mode: VimEditMode::Preview,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(5),
        })
        .expect("start session");
        let initial = session.snapshot().expect("initial snapshot");
        assert_eq!(initial.cursor.line, 1);
        assert_eq!(initial.nvim_mode, "n");
        assert_eq!(initial.context.start_line, 1);
        assert!(!initial.changed);

        session
            .input(VimEditStep::Keys {
                input: "w".to_string(),
            })
            .expect("move word");
        session
            .input(VimEditStep::Keys {
                input: "ciw".to_string(),
            })
            .expect("change word");
        let input = session
            .input(VimEditStep::Insert {
                text: "qux".to_string(),
            })
            .expect("insert word");
        assert_eq!(input.event.step_index, 2);
        assert!(input.snapshot.changed);
        session
            .input(VimEditStep::Keys {
                input: "<Esc>".to_string(),
            })
            .expect("escape");

        let finish = session.finish(true).expect("finish apply");
        assert!(finish.changed);
        assert!(finish.applied);
        assert_eq!(finish.events.len(), 4);
        assert_eq!(
            fs::read_to_string(file.path()).expect("read edited"),
            "foo qux baz"
        );
    }

    #[test]
    fn interactive_session_finish_without_apply_leaves_file_unchanged_when_nvim_is_available() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo").expect("write original");
        let mut session = start_vim_edit_session(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: Vec::new(),
            mode: VimEditMode::Preview,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(5),
        })
        .expect("start session");
        session
            .input(VimEditStep::Ex {
                command: "%s/foo/bar/".to_string(),
            })
            .expect("substitute");
        let finish = session.finish(false).expect("finish without apply");
        assert!(finish.changed);
        assert!(!finish.applied);
        assert_eq!(
            fs::read_to_string(file.path()).expect("read original"),
            "foo"
        );
    }

    #[test]
    fn interactive_session_input_returns_clear_step_error_when_nvim_is_available() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo").expect("write original");
        let mut session = start_vim_edit_session(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: Vec::new(),
            mode: VimEditMode::Preview,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(5),
        })
        .expect("start session");
        let error = session
            .input(VimEditStep::Keys {
                input: "/missing<CR>".to_string(),
            })
            .expect_err("missing search should fail");
        let VimEditError::StepFailed { state, message } = error else {
            panic!("expected step failure");
        };
        assert_eq!(state.step_index, 0);
        assert!(state.cursor.is_some());
        assert!(message.contains("search pattern"));
    }

    #[test]
    fn interactive_session_cancel_leaves_file_unchanged_when_nvim_is_available() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo").expect("write original");
        let mut session = start_vim_edit_session(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: Vec::new(),
            mode: VimEditMode::Preview,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(5),
        })
        .expect("start session");
        session
            .input(VimEditStep::Ex {
                command: "%s/foo/bar/".to_string(),
            })
            .expect("substitute");
        session.cancel();
        assert_eq!(
            fs::read_to_string(file.path()).expect("read original"),
            "foo"
        );
    }

    #[test]
    fn interactive_session_sandbox_is_fixed_for_life_when_nvim_is_available() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo").expect("write original");
        let mut session = start_vim_edit_session(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: Vec::new(),
            mode: VimEditMode::Preview,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(5),
        })
        .expect("start session");
        let error = session
            .input(VimEditStep::Ex {
                command: "write /tmp/bcode-vim-edit-session-escape".to_string(),
            })
            .expect_err("write should remain blocked");
        assert!(matches!(error, VimEditError::StepFailed { .. }));
        session.cancel();
    }

    #[test]
    fn interactive_session_start_missing_nvim_returns_clear_error() {
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo").expect("write original");
        let Err(error) = start_vim_edit_session(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: Some(PathBuf::from("definitely-missing-session-nvim")),
            steps: Vec::new(),
            mode: VimEditMode::Preview,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(1),
        }) else {
            panic!("missing nvim should fail");
        };
        assert!(matches!(error, VimEditError::StartNeovim { .. }));
    }

    #[test]
    fn default_sandbox_rejects_unsafe_ex_commands() {
        let result = reject_unsafe_step(
            &VimEditStep::Ex {
                command: "write /tmp/other".to_string(),
            },
            0,
            VimEditSandbox::Default,
        );
        assert!(matches!(result, Err(VimEditError::UnsafeCommand { .. })));
    }

    #[test]
    fn default_sandbox_rejects_all_blocked_ex_families() {
        for command in [
            "!echo unsafe",
            "read /tmp/file",
            "r /tmp/file",
            "write /tmp/file",
            "w /tmp/file",
            "edit /tmp/file",
            "e /tmp/file",
            "source /tmp/file",
            "so /tmp/file",
            "lua print('unsafe')",
            "python print('unsafe')",
            "python3 print('unsafe')",
            "perl print 'unsafe'",
            "ruby puts 'unsafe'",
            "terminal",
            "term",
            "make",
            "grep unsafe *",
            "vimgrep unsafe *",
            "cexpr system('unsafe')",
            "cgetexpr system('unsafe')",
        ] {
            let result = reject_unsafe_step(
                &VimEditStep::Ex {
                    command: command.to_string(),
                },
                0,
                VimEditSandbox::Default,
            );
            assert!(
                matches!(result, Err(VimEditError::UnsafeCommand { .. })),
                "expected `{command}` to be rejected"
            );
        }
    }

    #[test]
    fn default_sandbox_allows_substitution_ex_commands() {
        for command in ["s/foo/bar/", "%s/foo/bar/g", "1,3s/foo/bar/g"] {
            let result = reject_unsafe_step(
                &VimEditStep::Ex {
                    command: command.to_string(),
                },
                0,
                VimEditSandbox::Default,
            );
            assert!(result.is_ok(), "expected `{command}` to be allowed");
        }
    }

    #[test]
    fn default_sandbox_rejects_unsafe_command_line_key_segments() {
        let result = reject_unsafe_step(
            &VimEditStep::Keys {
                input: ":write /tmp/other<CR>".to_string(),
            },
            0,
            VimEditSandbox::Default,
        );
        assert!(matches!(result, Err(VimEditError::UnsafeCommand { .. })));
    }

    #[test]
    fn default_sandbox_allows_search_key_segments() {
        let result = reject_unsafe_step(
            &VimEditStep::Keys {
                input: "/needle<CR>ciw".to_string(),
            },
            0,
            VimEditSandbox::Default,
        );
        assert!(result.is_ok());
    }

    #[test]
    fn dangerous_sandbox_allows_unsafe_key_segments() {
        let result = reject_unsafe_step(
            &VimEditStep::Keys {
                input: ":write /tmp/other<CR>".to_string(),
            },
            0,
            VimEditSandbox::DangerouslyDisabled,
        );
        assert!(result.is_ok());
    }

    #[test]
    fn dangerous_sandbox_allows_unsafe_ex_commands() {
        let result = reject_unsafe_step(
            &VimEditStep::Ex {
                command: "write /tmp/other".to_string(),
            },
            0,
            VimEditSandbox::DangerouslyDisabled,
        );
        assert!(result.is_ok());
    }

    #[test]
    fn failed_step_returns_recovery_state_and_stops_later_steps() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo bar").expect("write original");
        let error = run_vim_edit(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: vec![
                VimEditStep::Keys {
                    input: "/missing-pattern<CR>".to_string(),
                },
                VimEditStep::Ex {
                    command: "%s/foo/SHOULD_NOT_RUN/".to_string(),
                },
            ],
            mode: VimEditMode::Apply,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(5),
        })
        .expect_err("missing search pattern should fail");
        let VimEditError::StepFailed { state, message } = error else {
            panic!("expected step failure");
        };
        assert_eq!(state.step_index, 0);
        assert!(state.cursor.is_some());
        assert!(state.nvim_mode.is_some());
        assert!(state.context.is_some());
        assert!(message.contains("search pattern"));
        assert_eq!(
            fs::read_to_string(file.path()).expect("read original"),
            "foo bar"
        );
    }

    #[test]
    fn successful_events_include_recovery_observations_and_messages() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo bar").expect("write original");
        let result = run_vim_edit(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: vec![VimEditStep::Ex {
                command: "%s/foo/baz/".to_string(),
            }],
            mode: VimEditMode::Preview,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(5),
        })
        .expect("run vim edit");
        let event = result.events.first().expect("event captured");
        assert_eq!(event.step_index, 0);
        assert_eq!(event.before_cursor.line, 1);
        assert_eq!(event.after_cursor.line, 1);
        assert_ne!(event.nvim_mode, "");
        assert_eq!(event.context.start_line, 1);
        assert_ne!(event.context.lines, [] as [std::string::String; 0]);
        assert!(event.changed);
        assert_eq!(
            event.message.as_deref(),
            Some("step completed successfully")
        );
    }

    #[test]
    fn invalid_ex_command_reports_unsupported_command_clearly() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo").expect("write original");
        let error = run_vim_edit(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: vec![VimEditStep::Ex {
                command: "definitelynotavimcommand".to_string(),
            }],
            mode: VimEditMode::Preview,
            sandbox: VimEditSandbox::DangerouslyDisabled,
            timeout: Duration::from_secs(5),
        })
        .expect_err("invalid Ex command should fail");
        let VimEditError::StepFailed { message, .. } = error else {
            panic!("expected step failure");
        };
        assert!(message.contains("Ex command `definitelynotavimcommand` failed"));
        assert!(message.contains("Not an editor command") || message.contains("E492"));
    }

    #[test]
    fn timeout_error_is_clear() {
        let error = VimEditError::Timeout { timeout_ms: 25 }.to_string();
        assert!(error.contains("timed out"));
        assert!(error.contains("25"));
    }

    #[test]
    fn file_size_and_encoding_errors_are_clear() {
        let too_large = VimEditError::FileTooLarge {
            path: PathBuf::from("large.txt"),
            bytes: MAX_FILE_BYTES + 1,
            max_bytes: MAX_FILE_BYTES,
        }
        .to_string();
        assert!(too_large.contains("large.txt"));
        assert!(too_large.contains("exceeds"));

        let non_utf8 = VimEditError::NonUtf8 {
            path: PathBuf::from("binary.bin"),
        }
        .to_string();
        assert!(non_utf8.contains("binary.bin"));
        assert!(non_utf8.contains("UTF-8"));
    }

    #[test]
    fn unexpected_exit_error_is_clear() {
        let error = VimEditError::UnexpectedExit("channel closed".to_string()).to_string();
        assert!(error.contains("unexpectedly"));
        assert!(error.contains("channel closed"));
    }

    #[test]
    fn invalid_key_notation_message_is_actionable() {
        let message = classify_step_error(
            &VimEditStep::Keys {
                input: "<DefinitelyNotAKey>".to_string(),
            },
            "Invalid key notation",
        );
        assert!(message.contains("key input `<DefinitelyNotAKey>` failed"));
        assert!(message.contains("verify the Vim key notation"));
    }

    #[test]
    fn default_sandbox_rejects_write_to_other_path_without_creating_file() {
        let other_path =
            std::env::temp_dir().join(format!("bcode-vim-edit-other-{}", std::process::id()));
        let _ = fs::remove_file(&other_path);
        let command = format!("write {}", other_path.display());
        let result = reject_unsafe_step(&VimEditStep::Ex { command }, 0, VimEditSandbox::Default);
        assert!(matches!(result, Err(VimEditError::UnsafeCommand { .. })));
        assert!(!other_path.exists());
    }

    #[test]
    fn default_sandbox_rejects_edit_escape_command() {
        let result = reject_unsafe_step(
            &VimEditStep::Ex {
                command: "edit /tmp/other".to_string(),
            },
            0,
            VimEditSandbox::Default,
        );
        assert!(matches!(result, Err(VimEditError::UnsafeCommand { .. })));
    }

    #[test]
    fn default_sandbox_rejects_shell_escape_command() {
        let result = reject_unsafe_step(
            &VimEditStep::Ex {
                command: "!echo unsafe".to_string(),
            },
            0,
            VimEditSandbox::Default,
        );
        assert!(matches!(result, Err(VimEditError::UnsafeCommand { .. })));
    }

    #[test]
    fn dangerous_bypass_is_not_default_for_requests() {
        let request = VimEditRequest {
            path: PathBuf::from("example.txt"),
            nvim_executable: None,
            steps: Vec::new(),
            mode: VimEditMode::Preview,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(1),
        };
        assert_eq!(request.sandbox, VimEditSandbox::Default);
    }

    #[test]
    fn large_file_is_rejected_before_spawning_nvim() {
        let file = NamedTempFile::new().expect("temp file");
        file.as_file()
            .set_len(MAX_FILE_BYTES.saturating_add(1))
            .expect("extend file");
        let error = run_vim_edit(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: Some(PathBuf::from("definitely-missing-bcode-nvim")),
            steps: Vec::new(),
            mode: VimEditMode::Preview,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(1),
        })
        .expect_err("large file should fail before nvim spawn");
        assert!(matches!(error, VimEditError::FileTooLarge { .. }));
    }

    #[test]
    fn non_utf8_file_is_rejected_before_spawning_nvim() {
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), [0xff, 0xfe, 0xfd]).expect("write non-utf8");
        let error = run_vim_edit(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: Some(PathBuf::from("definitely-missing-bcode-nvim")),
            steps: Vec::new(),
            mode: VimEditMode::Preview,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(1),
        })
        .expect_err("non-utf8 file should fail before nvim spawn");
        assert!(matches!(error, VimEditError::NonUtf8 { .. }));
    }

    #[test]
    fn dangerous_bypass_preview_still_does_not_write_real_file_when_nvim_is_available() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo").expect("write original");
        let result = run_vim_edit(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: vec![VimEditStep::Ex {
                command: "s/foo/bar/".to_string(),
            }],
            mode: VimEditMode::Preview,
            sandbox: VimEditSandbox::DangerouslyDisabled,
            timeout: Duration::from_secs(5),
        })
        .expect("run vim edit");
        assert!(result.changed);
        assert_ne!(result.diff, "");
        assert_ne!(result.events, [] as [VimEditEvent; 0]);
        assert_eq!(
            fs::read_to_string(file.path()).expect("read original"),
            "foo"
        );
    }

    #[test]
    fn modeline_does_not_execute_when_nvim_is_available() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "# vim: set nomodifiable:\nfoo bar").expect("write original");
        let result = run_vim_edit(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: vec![VimEditStep::Ex {
                command: "%s/foo/baz/".to_string(),
            }],
            mode: VimEditMode::Apply,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(5),
        })
        .expect("modeline should not make buffer unmodifiable");
        assert!(result.changed);
        assert_eq!(
            fs::read_to_string(file.path()).expect("read edited"),
            "# vim: set nomodifiable:\nbaz bar"
        );
    }

    #[test]
    fn render_diff_uses_existing_diff_document() {
        let diff = render_diff(Path::new("sample.txt"), "foo\n", "bar\n");
        assert!(diff.contains("sample.txt"));
        assert!(diff.contains("-foo"));
        assert!(diff.contains("+bar"));
    }

    #[test]
    fn missing_nvim_returns_clear_error() {
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo").expect("write original");
        let error = run_vim_edit(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: Some(PathBuf::from("definitely-missing-bcode-nvim")),
            steps: Vec::new(),
            mode: VimEditMode::Preview,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(1),
        })
        .expect_err("missing nvim should error");
        assert!(matches!(error, VimEditError::StartNeovim { .. }));
        assert!(error.to_string().contains("definitely-missing-bcode-nvim"));
    }

    #[test]
    fn search_edit_works_when_nvim_is_available() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "alpha beta gamma").expect("write original");
        let result = run_vim_edit(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: vec![
                VimEditStep::Keys {
                    input: "/beta<CR>".to_string(),
                },
                VimEditStep::Keys {
                    input: "ciw".to_string(),
                },
                VimEditStep::Insert {
                    text: "delta".to_string(),
                },
                VimEditStep::Keys {
                    input: "<Esc>".to_string(),
                },
            ],
            mode: VimEditMode::Apply,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(5),
        })
        .expect("run vim edit");

        assert!(result.changed);
        assert_eq!(
            fs::read_to_string(file.path()).expect("read edited"),
            "alpha delta gamma"
        );
    }

    #[test]
    fn substitution_ex_command_works_when_nvim_is_available() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo foo\nfoo").expect("write original");
        let result = run_vim_edit(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: vec![VimEditStep::Ex {
                command: "%s/foo/bar/g".to_string(),
            }],
            mode: VimEditMode::Apply,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(5),
        })
        .expect("run vim edit");

        assert!(result.changed);
        assert_eq!(
            fs::read_to_string(file.path()).expect("read edited"),
            "bar bar\nbar"
        );
    }

    #[test]
    fn failed_apply_does_not_modify_original_file_when_nvim_is_available() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo").expect("write original");
        let error = run_vim_edit(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: vec![VimEditStep::Ex {
                command: "write /tmp/bcode-vim-edit-should-not-exist".to_string(),
            }],
            mode: VimEditMode::Apply,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(5),
        })
        .expect_err("unsafe apply should fail");
        assert!(matches!(
            error,
            VimEditError::StepFailed {
                message,
                ..
            } if message.contains("rejected by sandbox")
        ));
        assert_eq!(
            fs::read_to_string(file.path()).expect("read original"),
            "foo"
        );
    }

    #[test]
    fn timeout_returns_error_when_nvim_is_available() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo").expect("write original");
        let error = run_vim_edit(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: Vec::new(),
            mode: VimEditMode::Preview,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_nanos(1),
        })
        .expect_err("timeout should error");
        assert!(matches!(error, VimEditError::Timeout { .. }));
        assert_eq!(
            fs::read_to_string(file.path()).expect("read original"),
            "foo"
        );
    }

    #[test]
    #[cfg(unix)]
    fn forced_termination_fixture() {
        if std::env::var_os("BCODE_VIM_EDIT_TERMINATION_FIXTURE").is_none() {
            return;
        }
        loop {
            std::thread::park();
        }
    }

    #[test]
    #[cfg(unix)]
    fn forced_termination_reaps_running_child() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let mut child = Command::new(std::env::current_exe().expect("current test executable"))
                .arg("--exact")
                .arg("tests::forced_termination_fixture")
                .env("BCODE_VIM_EDIT_TERMINATION_FIXTURE", "1")
                .kill_on_drop(true)
                .spawn()
                .expect("spawn fixture");
            let fixture_pid = child.id().expect("fixture pid");

            let termination = terminate_child(&mut child, false)
                .await
                .expect("terminate fixture");
            assert_eq!(termination.pid, Some(fixture_pid));
            assert!(!termination.graceful);
            assert!(termination.forced);
            assert!(!termination.exit_status.success());
            assert!(child.try_wait().expect("inspect reaped child").is_some());
        });
    }

    #[test]
    fn operation_timeout_reaps_rpc_ready_neovim() {
        if !nvim_available() {
            return;
        }
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let session = NeovimSession::start(Path::new(NVIM_EXECUTABLE))
                .await
                .expect("start Neovim");
            session
                .configure_isolation()
                .await
                .expect("configure Neovim");
            let pid = session.child.id();
            let timed_out =
                time::timeout(Duration::from_millis(10), session.nvim.command("sleep 10")).await;
            assert!(timed_out.is_err(), "RPC operation should time out");

            let termination = session.shutdown().await.expect("shutdown Neovim");
            assert_eq!(termination.pid, pid);
            assert!(termination.exit_status.success() || termination.forced);
        });
    }

    #[test]
    fn preview_does_not_modify_original_file_when_nvim_is_available() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo bar baz").expect("write original");
        let result = run_vim_edit(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: vec![
                VimEditStep::Keys {
                    input: "w".to_string(),
                },
                VimEditStep::Keys {
                    input: "ciw".to_string(),
                },
                VimEditStep::Insert {
                    text: "qux".to_string(),
                },
                VimEditStep::Keys {
                    input: "<Esc>".to_string(),
                },
            ],
            mode: VimEditMode::Preview,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(5),
        })
        .expect("run vim edit");

        assert!(result.changed);
        assert_eq!(
            fs::read_to_string(file.path()).expect("read original"),
            "foo bar baz"
        );
    }

    #[test]
    fn apply_modifies_original_file_when_nvim_is_available() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo bar baz").expect("write original");
        let result = run_vim_edit(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: vec![
                VimEditStep::Keys {
                    input: "w".to_string(),
                },
                VimEditStep::Keys {
                    input: "ciw".to_string(),
                },
                VimEditStep::Insert {
                    text: "qux".to_string(),
                },
                VimEditStep::Keys {
                    input: "<Esc>".to_string(),
                },
            ],
            mode: VimEditMode::Apply,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(5),
        })
        .expect("run vim edit");

        assert!(result.changed);
        assert_eq!(
            fs::read_to_string(file.path()).expect("read original"),
            "foo qux baz"
        );
    }

    #[test]
    fn apply_preserves_final_newline_when_nvim_is_available() {
        if !nvim_available() {
            return;
        }
        let file = NamedTempFile::new().expect("temp file");
        fs::write(file.path(), "foo bar baz\n").expect("write original");
        let result = run_vim_edit(VimEditRequest {
            path: file.path().to_path_buf(),
            nvim_executable: None,
            steps: vec![
                VimEditStep::Keys {
                    input: "w".to_string(),
                },
                VimEditStep::Keys {
                    input: "ciw".to_string(),
                },
                VimEditStep::Insert {
                    text: "qux".to_string(),
                },
                VimEditStep::Keys {
                    input: "<Esc>".to_string(),
                },
            ],
            mode: VimEditMode::Apply,
            sandbox: VimEditSandbox::Default,
            timeout: Duration::from_secs(5),
        })
        .expect("run vim edit");

        assert!(result.changed);
        assert_eq!(
            fs::read_to_string(file.path()).expect("read original"),
            "foo qux baz\n"
        );
    }

    /// Whether `nvim` runs. If not, the report bypasses the capture of test output,
    /// so that a skipped test does not look like a passed one.
    fn nvim_available() -> bool {
        let available = std::process::Command::new(NVIM_EXECUTABLE)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !available {
            let thread = std::thread::current();
            let test = thread.name().unwrap_or("test");
            let _ = writeln!(io::stderr(), "SKIPPED {test}: `nvim` is not available");
        }
        available
    }
}
