//! Versioned, shell-owned byte-exact terminal recording format.
//!
//! The format is append-friendly while a command runs and atomically published on completion.
//! Readers reject incomplete files, validate the complete frame stream, and skip unknown frame
//! kinds by their declared payload length for forward compatibility.
//!
//! Read compatibility is deliberate and permanent for every published version:
//!
//! * Version 1 preserves output, resize, legacy finish status flags, and checksum validation.
//! * Version 2 additionally preserves the optional signal name in the finish frame.
//! * Version 3 requires a start frame and supports replay-output frames used after shell-owned
//!   presentation filtering. Active incremental decoding accepts version 3 only.
//!
//! Live asynchronous producers share one recording-owned clock under the same lock that
//! serializes output, resize side effects, and completion admission. Caller offsets on these
//! APIs are retained for source compatibility but are not authoritative. The synchronous writer
//! accepts explicit timing for authored recordings and rejects regressions before writing.
//!
//! Complete readers must continue accepting versions 1 through 3, rejecting malformed,
//! incomplete, checksum-mismatched, non-monotonic, or post-finish frame streams. Unknown frame
//! kinds remain skippable by declared length so newer optional frames do not invalidate otherwise
//! complete recordings.

use sha2::{Digest as _, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

/// One readable committed boundary of an active shell recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellRecordingCommit {
    /// Host-local recording path that contains the committed prefix.
    pub path: PathBuf,
    /// Complete readable bytes at this revision.
    pub committed_bytes: u64,
    /// Whether the recording has been atomically finalized.
    pub finalized: bool,
}

/// Observer invoked after complete frames become readable: for the initial prefix on the thread
/// creating the writer, afterwards from the recording worker.
pub type ShellRecordingCommitObserver = Arc<dyn Fn(ShellRecordingCommit) + Send + Sync>;

const MAGIC: &[u8; 8] = b"BCSHREC\0";
const FORMAT_VERSION: u16 = 3;
const SIGNAL_FORMAT_VERSION: u16 = 2;
const LEGACY_FORMAT_VERSION: u16 = 1;
const FRAME_OUTPUT: u8 = 1;
const FRAME_RESIZE: u8 = 2;
const FRAME_FINISH: u8 = 3;
const FRAME_START: u8 = 4;
const FRAME_REPLAY_OUTPUT: u8 = 5;
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const ASYNC_RECORDING_QUEUE_CAPACITY: usize = 256;
const RECORDING_PUBLICATION_INTERVAL: Duration = Duration::from_millis(16);
const RECORDING_PUBLICATION_BYTES: u64 = 64 * 1024;
const RECORDING_HEADER_BYTES: usize = 14;
const RECORDING_FRAME_HEADER_BYTES: usize = 13;
/// Bytes committed after writing the version-three header and required start frame.
pub const RECORDING_HEADER_AND_START_BYTES: u64 = 27;

/// Incremental decoder for ordered committed prefixes of an active version-three recording.
///
/// The decoder retains only an incomplete header/frame tail. Complete frames are returned once,
/// preserving exact payload bytes and frame order across arbitrary range boundaries. The finish
/// frame's output checksum is not verified; [`read_recording`] verifies it.
#[derive(Debug, Default)]
pub struct IncrementalShellRecordingDecoder {
    buffer: Vec<u8>,
    stream_offset: u64,
    columns: Option<u16>,
    rows: Option<u16>,
    previous_frame_offset: Option<u64>,
    saw_start: bool,
    saw_finish: bool,
}

#[derive(Clone, Copy)]
struct IncrementalDecoderCheckpoint {
    stream_offset: u64,
    columns: Option<u16>,
    rows: Option<u16>,
    previous_frame_offset: Option<u64>,
    saw_start: bool,
    saw_finish: bool,
}

impl From<&IncrementalShellRecordingDecoder> for IncrementalDecoderCheckpoint {
    fn from(decoder: &IncrementalShellRecordingDecoder) -> Self {
        Self {
            stream_offset: decoder.stream_offset,
            columns: decoder.columns,
            rows: decoder.rows,
            previous_frame_offset: decoder.previous_frame_offset,
            saw_start: decoder.saw_start,
            saw_finish: decoder.saw_finish,
        }
    }
}

impl IncrementalDecoderCheckpoint {
    const fn restore(self, decoder: &mut IncrementalShellRecordingDecoder) {
        decoder.stream_offset = self.stream_offset;
        decoder.columns = self.columns;
        decoder.rows = self.rows;
        decoder.previous_frame_offset = self.previous_frame_offset;
        decoder.saw_start = self.saw_start;
        decoder.saw_finish = self.saw_finish;
    }
}

impl IncrementalShellRecordingDecoder {
    /// Append the next contiguous recording range and decode all newly complete frames.
    ///
    /// # Errors
    ///
    /// Returns an error for a non-contiguous range, invalid header, malformed or oversized frame,
    /// non-monotonic frame time, invalid lifecycle ordering, or replay checksum mismatch.
    pub fn push(&mut self, offset: u64, bytes: &[u8]) -> io::Result<Vec<ShellRecordingFrame>> {
        let buffered = u64::try_from(self.buffer.len()).unwrap_or(u64::MAX);
        if offset != self.stream_offset.saturating_add(buffered) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "recording range is not contiguous",
            ));
        }
        let checkpoint = IncrementalDecoderCheckpoint::from(&*self);
        let buffer_len = self.buffer.len();
        self.buffer.extend_from_slice(bytes);
        match self.decode_available() {
            Ok(frames) => Ok(frames),
            Err(error) => {
                self.buffer.truncate(buffer_len);
                checkpoint.restore(self);
                Err(error)
            }
        }
    }

    fn decode_available(&mut self) -> io::Result<Vec<ShellRecordingFrame>> {
        let mut consumed = if self.columns.is_none() {
            if self.buffer.len() < RECORDING_HEADER_BYTES {
                return Ok(Vec::new());
            }
            if &self.buffer[..8] != MAGIC {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid recording magic",
                ));
            }
            let version = u16::from_le_bytes([self.buffer[8], self.buffer[9]]);
            if version != FORMAT_VERSION {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "active recording version is unsupported",
                ));
            }
            self.columns = Some(u16::from_le_bytes([self.buffer[10], self.buffer[11]]));
            self.rows = Some(u16::from_le_bytes([self.buffer[12], self.buffer[13]]));
            RECORDING_HEADER_BYTES
        } else {
            0
        };
        let mut frames = Vec::new();
        loop {
            let remaining = &self.buffer[consumed..];
            if remaining.len() < RECORDING_FRAME_HEADER_BYTES {
                break;
            }
            let kind = remaining[0];
            let frame_offset = u64::from_le_bytes(
                remaining[1..9]
                    .try_into()
                    .map_err(|_| io::Error::other("recording frame offset slice"))?,
            );
            let payload_len = usize::try_from(u32::from_le_bytes(
                remaining[9..13]
                    .try_into()
                    .map_err(|_| io::Error::other("recording frame length slice"))?,
            ))
            .unwrap_or(usize::MAX);
            if payload_len > MAX_FRAME_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "recording frame exceeds limit",
                ));
            }
            let frame_len = RECORDING_FRAME_HEADER_BYTES.saturating_add(payload_len);
            if remaining.len() < frame_len {
                break;
            }
            if self.saw_finish {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "recording contains frames after finish",
                ));
            }
            if self
                .previous_frame_offset
                .is_some_and(|previous| frame_offset < previous)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "recording frame offsets are not monotonic",
                ));
            }
            let payload = remaining[RECORDING_FRAME_HEADER_BYTES..frame_len].to_vec();
            let frame = self.decode_frame(kind, frame_offset, &payload)?;
            self.previous_frame_offset = Some(frame_offset);
            frames.push(frame);
            consumed = consumed.saturating_add(frame_len);
        }
        if consumed > 0 {
            self.buffer.drain(..consumed);
            self.stream_offset = self
                .stream_offset
                .saturating_add(u64::try_from(consumed).unwrap_or(u64::MAX));
        }
        Ok(frames)
    }

    /// Return initial recording dimensions once the header has arrived.
    #[must_use]
    pub const fn dimensions(&self) -> Option<(u16, u16)> {
        match (self.columns, self.rows) {
            (Some(columns), Some(rows)) => Some((columns, rows)),
            _ => None,
        }
    }

    fn decode_frame(
        &mut self,
        kind: u8,
        offset_micros: u64,
        payload: &[u8],
    ) -> io::Result<ShellRecordingFrame> {
        let frame = match kind {
            FRAME_START if !self.saw_start && payload.is_empty() => {
                self.saw_start = true;
                ShellRecordingFrame::Start { offset_micros }
            }
            FRAME_OUTPUT if self.saw_start => ShellRecordingFrame::Output {
                offset_micros,
                bytes: payload.to_vec(),
            },
            FRAME_REPLAY_OUTPUT if self.saw_start && payload.len() >= 32 => {
                let (expected, bytes) = payload.split_at(32);
                if Sha256::digest(bytes).as_slice() != expected {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "recording replay-output checksum mismatch",
                    ));
                }
                ShellRecordingFrame::ReplayOutput {
                    offset_micros,
                    bytes: bytes.to_vec(),
                }
            }
            FRAME_RESIZE if self.saw_start && payload.len() == 4 => ShellRecordingFrame::Resize {
                offset_micros,
                columns: u16::from_le_bytes([payload[0], payload[1]]),
                rows: u16::from_le_bytes([payload[2], payload[3]]),
            },
            FRAME_FINISH if self.saw_start && payload.len() >= 40 => {
                let signal_length = usize::from(u16::from_le_bytes([payload[6], payload[7]]));
                let checksum_start = 8_usize.saturating_add(signal_length);
                if payload.len() != checksum_start.saturating_add(32) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid recording finish frame",
                    ));
                }
                let signal = std::str::from_utf8(&payload[8..checksum_start]).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid signal name")
                })?;
                self.saw_finish = true;
                ShellRecordingFrame::Finish {
                    offset_micros,
                    exit_code: (payload[0] != 0).then(|| {
                        i32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]])
                    }),
                    signal: (!signal.is_empty()).then(|| signal.to_owned()),
                    timed_out: payload[5] & 1 != 0,
                    cancelled: payload[5] & 2 != 0,
                }
            }
            kind if self.saw_start => ShellRecordingFrame::Unknown {
                kind,
                offset_micros,
                payload: payload.to_vec(),
            },
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid active recording lifecycle or frame",
                ));
            }
        };
        Ok(frame)
    }
}

enum AsyncRecordingCommand {
    Output {
        offset_micros: u64,
        bytes: Vec<u8>,
        replay_bytes: Option<Vec<u8>>,
    },
    Resize {
        offset_micros: u64,
        columns: u16,
        rows: u16,
    },
    Shutdown,
    Finish {
        offset_micros: u64,
        exit_code: Option<i32>,
        signal: Option<String>,
        timed_out: bool,
        cancelled: bool,
        response: mpsc::Sender<io::Result<ShellRecordingSummary>>,
        budget: Option<super::ShellExecutionBudget>,
    },
}

/// Cloneable resize producer for an active recording. It never waits for queue capacity, but may
/// wait for the ordering lock while another frame is being queued.
#[derive(Clone)]
pub struct AsyncShellRecordingResizeSender {
    sender: mpsc::SyncSender<AsyncRecordingCommand>,
    sequence: Arc<Mutex<Instant>>,
    failed: Arc<AtomicBool>,
}

impl AsyncShellRecordingResizeSender {
    /// Apply and record a resize as one ordered operation relative to output frames.
    ///
    /// # Errors
    ///
    /// Returns an error when the resize operation fails, ordering state is poisoned, or the
    /// bounded recording queue cannot accept the frame. Any error permanently prevents
    /// publication of the authoritative recording.
    pub fn write_resize_with(
        &self,
        _offset_micros: u64,
        columns: u16,
        rows: u16,
        resize: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let sequence = self.sequence.lock().map_err(|_| {
            self.failed.store(true, Ordering::SeqCst);
            io::Error::other("shell recording sequence lock poisoned")
        })?;
        if let Err(error) = resize() {
            self.failed.store(true, Ordering::SeqCst);
            return Err(error);
        }
        let offset_micros = u64::try_from(sequence.elapsed().as_micros()).unwrap_or(u64::MAX);
        let result = self
            .sender
            .try_send(AsyncRecordingCommand::Resize {
                offset_micros,
                columns,
                rows,
            })
            .map_err(|_| {
                self.failed.store(true, Ordering::SeqCst);
                io::Error::other("shell recording queue overflowed or disconnected")
            });
        drop(sequence);
        result
    }
}

/// Producer for a shell recording writer thread, feeding it through a bounded queue.
pub struct AsyncShellRecordingWriter {
    budget: Option<super::ShellExecutionBudget>,
    sender: mpsc::SyncSender<AsyncRecordingCommand>,
    worker: Option<thread::JoinHandle<()>>,
    sequence: Arc<Mutex<Instant>>,
    failed: Arc<AtomicBool>,
}

impl AsyncShellRecordingWriter {
    /// Start a bounded recording writer thread.
    ///
    /// # Errors
    ///
    /// Returns an error if the partial recording or writer thread cannot be created.
    pub fn create(path: &Path, columns: u16, rows: u16) -> io::Result<Self> {
        Self::create_with_observer(path, columns, rows, None)
    }

    /// Start a bounded recording writer thread with committed-boundary notifications.
    ///
    /// # Errors
    ///
    /// Returns an error if the partial recording or writer thread cannot be created, or the
    /// initial prefix cannot be published to `observer`.
    pub fn create_with_observer(
        path: &Path,
        columns: u16,
        rows: u16,
        observer: Option<ShellRecordingCommitObserver>,
    ) -> io::Result<Self> {
        let mut writer = ShellRecordingWriter::create(path, columns, rows)?;
        let _ = writer.publish_commit(observer.as_ref(), false)?;
        let (sender, receiver) = mpsc::sync_channel(ASYNC_RECORDING_QUEUE_CAPACITY);
        let failed = Arc::new(AtomicBool::new(false));
        let worker_failed = Arc::clone(&failed);
        let worker = thread::Builder::new()
            .name("bcode-shell-recording".to_owned())
            .spawn(move || {
                run_async_recording_writer(writer, &receiver, observer.as_ref(), &worker_failed);
            })?;
        Ok(Self {
            budget: None,
            sender,
            worker: Some(worker),
            sequence: Arc::new(Mutex::new(Instant::now())),
            failed,
        })
    }

    pub(crate) fn set_budget(&mut self, budget: super::ShellExecutionBudget) {
        self.budget = Some(budget);
    }

    /// Return a cloneable resize producer that never waits for queue capacity.
    #[must_use]
    pub fn resize_sender(&self) -> AsyncShellRecordingResizeSender {
        AsyncShellRecordingResizeSender {
            sender: self.sender.clone(),
            sequence: Arc::clone(&self.sequence),
            failed: Arc::clone(&self.failed),
        }
    }

    /// Queue exact PTY bytes with bounded backpressure.
    ///
    /// This is intended for the dedicated PTY reader thread: it may wait for recording queue
    /// capacity, preserving every ordered byte while keeping filesystem I/O on the writer thread.
    ///
    /// # Errors
    ///
    /// Returns an error when the recording has already failed, ordering state is poisoned, or
    /// the writer queue is disconnected.
    pub fn write_output_with(
        &mut self,
        _offset_micros: u64,
        bytes: &[u8],
        replay_bytes: Option<&[u8]>,
        queued: impl FnOnce(),
    ) -> io::Result<()> {
        if self.failed.load(Ordering::SeqCst) {
            return Err(io::Error::other("shell recording writer previously failed"));
        }
        let sequence = self.sequence.lock().map_err(|_| {
            self.failed.store(true, Ordering::SeqCst);
            io::Error::other("shell recording sequence lock poisoned")
        })?;
        let offset_micros = u64::try_from(sequence.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.sender
            .send(AsyncRecordingCommand::Output {
                offset_micros,
                bytes: bytes.to_vec(),
                replay_bytes: replay_bytes.map(<[u8]>::to_vec),
            })
            .map_err(|_| {
                self.failed.store(true, Ordering::SeqCst);
                io::Error::other("shell recording queue disconnected")
            })?;
        queued();
        drop(sequence);
        Ok(())
    }

    /// Queue an exact frame with deadline-bounded backpressure.
    ///
    /// # Errors
    ///
    /// Deadline, ordering, or queue failure invalidates the recording rather than
    /// publishing a lossy complete replay.
    pub(crate) fn write_output_until(
        &self,
        _offset_micros: u64,
        bytes: &[u8],
        replay_bytes: Option<&[u8]>,
        budget: &super::ShellExecutionBudget,
    ) -> io::Result<()> {
        loop {
            if budget.stopped() {
                self.failed.store(true, Ordering::SeqCst);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "shell recording backpressure deadline exceeded",
                ));
            }
            if self.failed.load(Ordering::SeqCst) {
                return Err(io::Error::other("shell recording writer previously failed"));
            }
            match self.sequence.try_lock() {
                Ok(sequence) => {
                    let command = AsyncRecordingCommand::Output {
                        offset_micros: u64::try_from(sequence.elapsed().as_micros())
                            .unwrap_or(u64::MAX),
                        bytes: bytes.to_vec(),
                        replay_bytes: replay_bytes.map(<[u8]>::to_vec),
                    };
                    match self.sender.try_send(command) {
                        Ok(()) => return Ok(()),
                        Err(mpsc::TrySendError::Full(_)) => {}
                        Err(mpsc::TrySendError::Disconnected(_)) => {
                            self.failed.store(true, Ordering::SeqCst);
                            return Err(io::Error::other("shell recording writer disconnected"));
                        }
                    }
                }
                Err(std::sync::TryLockError::WouldBlock) => {}
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    self.failed.store(true, Ordering::SeqCst);
                    return Err(io::Error::other("shell recording ordering poisoned"));
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Queue exact PTY bytes without waiting for filesystem I/O.
    ///
    /// Returns `false` if ordering is contended or the bounded writer queue cannot accept the
    /// frame. This method never waits for recording ordering or filesystem I/O. Once false is
    /// returned, finalization fails explicitly and no authoritative recording is published.
    pub fn try_write_output_with(
        &mut self,
        _offset_micros: u64,
        bytes: &[u8],
        replay_bytes: Option<&[u8]>,
        queued: impl FnOnce(),
    ) -> bool {
        if self.failed.load(Ordering::SeqCst) {
            return false;
        }
        let bytes = bytes.to_vec();
        let replay_bytes = replay_bytes.map(<[u8]>::to_vec);
        let Ok(sequence) = self.sequence.try_lock() else {
            self.failed.store(true, Ordering::SeqCst);
            return false;
        };
        let offset_micros = u64::try_from(sequence.elapsed().as_micros()).unwrap_or(u64::MAX);
        if self
            .sender
            .try_send(AsyncRecordingCommand::Output {
                offset_micros,
                bytes,
                replay_bytes,
            })
            .is_err()
        {
            self.failed.store(true, Ordering::SeqCst);
            return false;
        }
        queued();
        drop(sequence);
        true
    }

    /// Queue exact PTY bytes without waiting for filesystem I/O.
    ///
    /// Returns `false` as [`Self::try_write_output_with`] does, after which no recording is
    /// published.
    pub fn try_write_output(&mut self, offset_micros: u64, bytes: &[u8]) -> bool {
        self.try_write_output_with(offset_micros, bytes, None, || {})
    }

    /// Queue a resize without waiting for filesystem I/O.
    ///
    /// May wait for the recording's ordering lock. Returns `false` on failure, after which no
    /// recording is published.
    pub fn try_write_resize(&mut self, offset_micros: u64, columns: u16, rows: u16) -> bool {
        self.resize_sender()
            .write_resize_with(offset_micros, columns, rows, || Ok(()))
            .is_ok()
    }

    /// Drain queued frames, finalize atomically, and join the writer thread.
    ///
    /// # Errors
    ///
    /// Returns an error after queue overflow/disconnection or another lost frame, on a poisoned
    /// ordering lock, writer I/O failure, a frame or signal name too large to encode, or worker
    /// panic.
    pub fn finish(
        mut self,
        _offset_micros: u64,
        exit_code: Option<i32>,
        signal: Option<String>,
        timed_out: bool,
        cancelled: bool,
    ) -> io::Result<ShellRecordingSummary> {
        if self.failed.load(Ordering::SeqCst) {
            return Err(io::Error::other(
                "shell recording queue overflowed, disconnected, or lost an ordered frame",
            ));
        }
        let sequence = self
            .sequence
            .lock()
            .map_err(|_| io::Error::other("shell recording sequence lock poisoned"))?;
        if self.failed.load(Ordering::SeqCst) {
            return Err(io::Error::other(
                "shell recording queue overflowed, disconnected, or lost an ordered frame",
            ));
        }
        let offset_micros = u64::try_from(sequence.elapsed().as_micros()).unwrap_or(u64::MAX);
        let (response, result) = mpsc::channel();
        self.sender
            .send(AsyncRecordingCommand::Finish {
                offset_micros,
                exit_code,
                signal,
                timed_out,
                cancelled,
                response,
                budget: self.budget.clone(),
            })
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "recording writer stopped"))?;
        drop(sequence);
        let result = result
            .recv()
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "recording writer stopped"))?;
        if self
            .worker
            .take()
            .is_some_and(|worker| worker.join().is_err())
        {
            return Err(io::Error::other("recording writer panicked"));
        }
        result
    }
}

impl Drop for AsyncShellRecordingWriter {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            // A native plugin cannot unload while its writer or observer is still running.
            // Queue shutdown even after failure/cancellation, then retain ownership until
            // the worker has released callbacks and partial-file cleanup is complete.
            self.failed.store(true, Ordering::SeqCst);
            let _ = self.sender.send(AsyncRecordingCommand::Shutdown);
            let _ = worker.join();
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct RecordingPublicationState {
    last_published_bytes: u64,
    last_published_at: Instant,
}

impl RecordingPublicationState {
    const fn new(last_published_bytes: u64, now: Instant) -> Self {
        Self {
            last_published_bytes,
            last_published_at: now,
        }
    }

    fn due(self, encoded_bytes: u64, now: Instant) -> bool {
        encoded_bytes > self.last_published_bytes
            && (encoded_bytes.saturating_sub(self.last_published_bytes)
                >= RECORDING_PUBLICATION_BYTES
                || now.saturating_duration_since(self.last_published_at)
                    >= RECORDING_PUBLICATION_INTERVAL)
    }

    fn timeout(self, now: Instant) -> Duration {
        RECORDING_PUBLICATION_INTERVAL
            .saturating_sub(now.saturating_duration_since(self.last_published_at))
    }

    const fn published(&mut self, committed_bytes: u64, now: Instant) {
        self.last_published_bytes = committed_bytes;
        self.last_published_at = now;
    }
}

fn receive_recording_command(
    receiver: &mpsc::Receiver<AsyncRecordingCommand>,
    observer_enabled: bool,
    has_unpublished_bytes: bool,
    publication: RecordingPublicationState,
) -> Result<AsyncRecordingCommand, mpsc::RecvTimeoutError> {
    if observer_enabled && has_unpublished_bytes {
        receiver.recv_timeout(publication.timeout(Instant::now()))
    } else {
        receiver
            .recv()
            .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
    }
}

fn publish_pending_recording(
    writer: &mut ShellRecordingWriter,
    observer: Option<&ShellRecordingCommitObserver>,
    publication: &mut RecordingPublicationState,
) -> io::Result<()> {
    let committed_bytes = writer.publish_commit(observer, false)?;
    publication.published(committed_bytes, Instant::now());
    Ok(())
}

fn run_async_recording_writer(
    mut writer: ShellRecordingWriter,
    receiver: &mpsc::Receiver<AsyncRecordingCommand>,
    observer: Option<&ShellRecordingCommitObserver>,
    failed: &AtomicBool,
) {
    let mut failure = None;
    let mut publication = RecordingPublicationState::new(writer.encoded_bytes(), Instant::now());
    // Discard queued work after failure; any current callback must settle first.
    while !failed.load(Ordering::SeqCst) {
        let command_result = receive_recording_command(
            receiver,
            observer.is_some(),
            writer.encoded_bytes() > publication.last_published_bytes,
            publication,
        );
        let command = match command_result {
            Ok(command) => command,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if failure.is_none() && writer.encoded_bytes() > publication.last_published_bytes {
                    if let Err(error) =
                        publish_pending_recording(&mut writer, observer, &mut publication)
                    {
                        failure = Some(error);
                    }
                } else {
                    continue;
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match command {
            AsyncRecordingCommand::Output {
                offset_micros,
                bytes,
                replay_bytes,
            } => {
                if failure.is_none() {
                    let write_result = (|| {
                        writer.write_output(offset_micros, &bytes)?;
                        if let Some(replay_bytes) = replay_bytes.filter(|bytes| !bytes.is_empty()) {
                            writer.write_replay_output(offset_micros, &replay_bytes)?;
                        }
                        Ok(())
                    })();
                    if let Err(error) = write_result {
                        failure = Some(error);
                    }
                }
            }
            AsyncRecordingCommand::Resize {
                offset_micros,
                columns,
                rows,
            } => {
                if failure.is_none()
                    && let Err(error) = writer.write_resize(offset_micros, columns, rows)
                {
                    failure = Some(error);
                }
            }
            AsyncRecordingCommand::Shutdown => break,
            AsyncRecordingCommand::Finish {
                offset_micros,
                exit_code,
                signal,
                timed_out,
                cancelled,
                response,
                budget,
            } => {
                let result = failure.map_or_else(
                    || {
                        let final_path = writer.final_path.clone();
                        let summary = writer.finish_with_budget(
                            offset_micros,
                            exit_code,
                            signal.as_deref(),
                            timed_out,
                            cancelled,
                            budget.as_ref(),
                        )?;
                        if let Some(observer) = observer {
                            observer(ShellRecordingCommit {
                                committed_bytes: fs::metadata(&final_path)?.len(),
                                path: final_path,
                                finalized: true,
                            });
                        }
                        Ok(summary)
                    },
                    Err,
                );
                let _ = response.send(result);
                break;
            }
        }
        if failure.is_none()
            && observer.is_some()
            && publication.due(writer.encoded_bytes(), Instant::now())
            && let Err(error) = publish_pending_recording(&mut writer, observer, &mut publication)
        {
            failure = Some(error);
        }
    }
}

/// One decoded shell recording frame. `offset_micros` is the frame's time on the recording's
/// timeline, in microseconds from its start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellRecordingFrame {
    /// Invocation recording began. Version 3 and later require this as the first frame.
    Start { offset_micros: u64 },
    /// Exact PTY bytes emitted at the given monotonic offset.
    Output { offset_micros: u64, bytes: Vec<u8> },
    /// Bytes from the presentation stream consumed by live rendering.
    ReplayOutput { offset_micros: u64, bytes: Vec<u8> },
    /// Terminal dimensions changed at the given monotonic offset.
    Resize {
        offset_micros: u64,
        columns: u16,
        rows: u16,
    },
    /// Invocation reached a terminal lifecycle state.
    Finish {
        offset_micros: u64,
        exit_code: Option<i32>,
        signal: Option<String>,
        timed_out: bool,
        cancelled: bool,
    },
    /// A future frame kind not interpreted by this reader.
    Unknown {
        kind: u8,
        offset_micros: u64,
        payload: Vec<u8>,
    },
}

/// Validated recording metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellRecordingSummary {
    /// Initial terminal columns.
    pub columns: u16,
    /// Initial terminal rows.
    pub rows: u16,
    /// Number of encoded frames.
    pub frame_count: u64,
    /// Total exact PTY output bytes.
    pub output_bytes: u64,
    /// SHA-256 digest of concatenated output-frame bytes.
    pub checksum_sha256: String,
}

/// Atomically finalized shell recording writer.
pub struct ShellRecordingWriter {
    final_path: PathBuf,
    partial_path: PathBuf,
    writer: BufWriter<File>,
    columns: u16,
    rows: u16,
    frame_count: u64,
    encoded_bytes: u64,
    output_bytes: u64,
    checksum: Sha256,
    last_offset_micros: u64,
    finished: bool,
}

impl ShellRecordingWriter {
    /// Create an incomplete recording beside its final path.
    ///
    /// # Errors
    ///
    /// Returns an error if the parent directory or partial recording cannot be created or written.
    pub fn create(path: &Path, columns: u16, rows: u16) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let partial_path = path.with_extension("shell-recording.partial");
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&partial_path)?;
        let mut writer = BufWriter::new(file);
        writer.write_all(MAGIC)?;
        writer.write_all(&FORMAT_VERSION.to_le_bytes())?;
        writer.write_all(&columns.to_le_bytes())?;
        writer.write_all(&rows.to_le_bytes())?;
        let mut recording = Self {
            final_path: path.to_path_buf(),
            partial_path,
            writer,
            columns,
            rows,
            frame_count: 0,
            encoded_bytes: RECORDING_HEADER_BYTES as u64,
            output_bytes: 0,
            checksum: Sha256::new(),
            last_offset_micros: 0,
            finished: false,
        };
        recording.write_frame(FRAME_START, 0, &[])?;
        recording.writer.flush()?;
        recording.writer.get_ref().sync_data()?;
        Ok(recording)
    }

    /// Append exact PTY bytes.
    ///
    /// # Errors
    ///
    /// Returns an error if the frame cannot be encoded or written.
    pub fn write_output(&mut self, offset_micros: u64, bytes: &[u8]) -> io::Result<()> {
        self.write_frame(FRAME_OUTPUT, offset_micros, bytes)?;
        self.output_bytes = self
            .output_bytes
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        self.checksum.update(bytes);
        Ok(())
    }

    /// Append bytes from the presentation stream consumed by live rendering.
    ///
    /// # Errors
    ///
    /// Returns an error if the frame cannot be encoded or written.
    pub fn write_replay_output(&mut self, offset_micros: u64, bytes: &[u8]) -> io::Result<()> {
        let mut payload = Vec::with_capacity(32_usize.saturating_add(bytes.len()));
        payload.extend_from_slice(&Sha256::digest(bytes));
        payload.extend_from_slice(bytes);
        self.write_frame(FRAME_REPLAY_OUTPUT, offset_micros, &payload)
    }

    /// Append a resize frame.
    ///
    /// # Errors
    ///
    /// Returns an error if the frame cannot be encoded or written.
    pub fn write_resize(&mut self, offset_micros: u64, columns: u16, rows: u16) -> io::Result<()> {
        let mut payload = [0_u8; 4];
        payload[..2].copy_from_slice(&columns.to_le_bytes());
        payload[2..].copy_from_slice(&rows.to_le_bytes());
        self.write_frame(FRAME_RESIZE, offset_micros, &payload)
    }

    /// Write the terminal state, sync bytes, and atomically publish the final path.
    ///
    /// # Errors
    ///
    /// Returns an error if final framing, flushing, syncing, or atomic publication fails.
    pub fn finish(
        self,
        offset_micros: u64,
        exit_code: Option<i32>,
        signal: Option<&str>,
        timed_out: bool,
        cancelled: bool,
    ) -> io::Result<ShellRecordingSummary> {
        self.finish_with_budget(offset_micros, exit_code, signal, timed_out, cancelled, None)
    }

    fn finish_with_budget(
        mut self,
        offset_micros: u64,
        exit_code: Option<i32>,
        signal: Option<&str>,
        timed_out: bool,
        cancelled: bool,
        budget: Option<&super::ShellExecutionBudget>,
    ) -> io::Result<ShellRecordingSummary> {
        if let Some(budget) = budget {
            budget.check().map_err(io::Error::other)?;
        }
        let signal = signal.unwrap_or_default().as_bytes();
        let signal_length = u16::try_from(signal.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "recording signal name too long",
            )
        })?;
        let mut payload = Vec::with_capacity(40_usize.saturating_add(signal.len()));
        payload.push(u8::from(exit_code.is_some()));
        payload.extend_from_slice(&exit_code.unwrap_or_default().to_le_bytes());
        payload.push(u8::from(timed_out) | (u8::from(cancelled) << 1));
        payload.extend_from_slice(&signal_length.to_le_bytes());
        payload.extend_from_slice(signal);
        payload.extend_from_slice(&self.checksum.clone().finalize());
        self.write_frame(FRAME_FINISH, offset_micros, &payload)?;
        self.writer.flush()?;
        self.writer.get_ref().sync_all()?;
        if let Some(budget) = budget {
            budget.check().map_err(io::Error::other)?;
        }
        fs::rename(&self.partial_path, &self.final_path)?;
        self.finished = true;
        Ok(ShellRecordingSummary {
            columns: self.columns,
            rows: self.rows,
            frame_count: self.frame_count,
            output_bytes: self.output_bytes,
            checksum_sha256: hex::encode(self.checksum.clone().finalize()),
        })
    }

    const fn encoded_bytes(&self) -> u64 {
        self.encoded_bytes
    }

    fn publish_commit(
        &mut self,
        observer: Option<&ShellRecordingCommitObserver>,
        finalized: bool,
    ) -> io::Result<u64> {
        let Some(observer) = observer else {
            return Ok(0);
        };
        if !finalized {
            self.writer.flush()?;
        }
        let path = if finalized {
            self.final_path.clone()
        } else {
            self.partial_path.clone()
        };
        let committed_bytes = fs::metadata(&path)?.len();
        observer(ShellRecordingCommit {
            path,
            committed_bytes,
            finalized,
        });
        Ok(committed_bytes)
    }

    fn write_frame(&mut self, kind: u8, offset_micros: u64, payload: &[u8]) -> io::Result<()> {
        if offset_micros < self.last_offset_micros || payload.len() > MAX_FRAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "recording frame violates timing or size contract",
            ));
        }
        self.last_offset_micros = offset_micros;
        let length = u32::try_from(payload.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "recording frame too large")
        })?;
        self.writer.write_all(&[kind])?;
        self.writer.write_all(&offset_micros.to_le_bytes())?;
        self.writer.write_all(&length.to_le_bytes())?;
        self.writer.write_all(payload)?;
        self.frame_count = self.frame_count.saturating_add(1);
        self.encoded_bytes = self
            .encoded_bytes
            .saturating_add(RECORDING_FRAME_HEADER_BYTES as u64)
            .saturating_add(u64::try_from(payload.len()).unwrap_or(u64::MAX));
        Ok(())
    }
}

impl Drop for ShellRecordingWriter {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.writer.flush();
        }
    }
}

/// Read and validate a complete recording.
///
/// # Errors
///
/// Returns an error for missing, incomplete, malformed, oversized, or unsupported recordings.
#[allow(clippy::too_many_lines)]
pub fn read_recording(
    path: &Path,
) -> io::Result<(ShellRecordingSummary, Vec<ShellRecordingFrame>)> {
    if path
        .extension()
        .is_some_and(|extension| extension == "partial")
    {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "recording is incomplete",
        ));
    }
    let mut reader = BufReader::new(File::open(path)?);
    let mut magic = [0_u8; 8];
    reader.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid recording magic",
        ));
    }
    let version = read_u16(&mut reader)?;
    if version != FORMAT_VERSION
        && version != SIGNAL_FORMAT_VERSION
        && version != LEGACY_FORMAT_VERSION
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported recording version",
        ));
    }
    let columns = read_u16(&mut reader)?;
    let rows = read_u16(&mut reader)?;
    let mut frames = Vec::new();
    let mut checksum = Sha256::new();
    let mut output_bytes = 0_u64;
    let mut saw_finish = false;
    let mut saw_start = false;
    let mut previous_offset = None;
    loop {
        let mut kind = [0_u8; 1];
        match reader.read_exact(&mut kind) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error),
        }
        let offset_micros = read_u64(&mut reader)?;
        if saw_finish {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "recording contains frames after finish",
            ));
        }
        if previous_offset.is_some_and(|previous| offset_micros < previous) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "recording frame offsets are not monotonic",
            ));
        }
        previous_offset = Some(offset_micros);
        let length = usize::try_from(read_u32(&mut reader)?).unwrap_or(usize::MAX);
        if length > MAX_FRAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "recording frame exceeds limit",
            ));
        }
        let mut payload = vec![0_u8; length];
        reader.read_exact(&mut payload)?;
        let frame = match kind[0] {
            FRAME_START if version == FORMAT_VERSION => {
                if saw_start || !frames.is_empty() || !payload.is_empty() || offset_micros != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid recording start frame",
                    ));
                }
                saw_start = true;
                ShellRecordingFrame::Start { offset_micros }
            }
            FRAME_OUTPUT => {
                output_bytes =
                    output_bytes.saturating_add(u64::try_from(payload.len()).unwrap_or(u64::MAX));
                checksum.update(&payload);
                ShellRecordingFrame::Output {
                    offset_micros,
                    bytes: payload,
                }
            }
            FRAME_REPLAY_OUTPUT if version == FORMAT_VERSION => {
                if payload.len() < 32 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid recording replay-output frame length",
                    ));
                }
                let (expected, bytes) = payload.split_at(32);
                if Sha256::digest(bytes).as_slice() != expected {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "recording replay-output checksum mismatch",
                    ));
                }
                ShellRecordingFrame::ReplayOutput {
                    offset_micros,
                    bytes: bytes.to_vec(),
                }
            }
            FRAME_RESIZE => {
                if payload.len() != 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid recording resize frame length",
                    ));
                }
                ShellRecordingFrame::Resize {
                    offset_micros,
                    columns: u16::from_le_bytes([payload[0], payload[1]]),
                    rows: u16::from_le_bytes([payload[2], payload[3]]),
                }
            }
            FRAME_FINISH if version == LEGACY_FORMAT_VERSION && payload.len() == 38 => {
                let actual = checksum.clone().finalize();
                if actual.as_slice() != &payload[6..] {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "recording checksum mismatch",
                    ));
                }
                saw_finish = true;
                ShellRecordingFrame::Finish {
                    offset_micros,
                    exit_code: (payload[0] != 0).then(|| {
                        i32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]])
                    }),
                    signal: None,
                    timed_out: payload[5] & 1 != 0,
                    cancelled: payload[5] & 2 != 0,
                }
            }
            FRAME_FINISH
                if matches!(version, FORMAT_VERSION | SIGNAL_FORMAT_VERSION)
                    && payload.len() >= 40 =>
            {
                let signal_length = usize::from(u16::from_le_bytes([payload[6], payload[7]]));
                let checksum_start = 8_usize.saturating_add(signal_length);
                if payload.len() != checksum_start.saturating_add(32) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid recording finish frame length",
                    ));
                }
                let actual = checksum.clone().finalize();
                if actual.as_slice() != &payload[checksum_start..] {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "recording checksum mismatch",
                    ));
                }
                let signal = std::str::from_utf8(&payload[8..checksum_start]).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid signal name")
                })?;
                saw_finish = true;
                ShellRecordingFrame::Finish {
                    offset_micros,
                    exit_code: (payload[0] != 0).then(|| {
                        i32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]])
                    }),
                    signal: (!signal.is_empty()).then(|| signal.to_owned()),
                    timed_out: payload[5] & 1 != 0,
                    cancelled: payload[5] & 2 != 0,
                }
            }
            FRAME_FINISH => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid recording finish frame",
                ));
            }
            kind => ShellRecordingFrame::Unknown {
                kind,
                offset_micros,
                payload,
            },
        };
        frames.push(frame);
    }
    if version == FORMAT_VERSION && !saw_start {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "recording has no start frame",
        ));
    }
    if !saw_finish {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "recording has no finish frame",
        ));
    }
    Ok((
        ShellRecordingSummary {
            columns,
            rows,
            frame_count: u64::try_from(frames.len()).unwrap_or(u64::MAX),
            output_bytes,
            checksum_sha256: hex::encode(checksum.finalize()),
        },
        frames,
    ))
}

fn read_u16(reader: &mut impl Read) -> io::Result<u16> {
    let mut bytes = [0_u8; 2];
    reader.read_exact(&mut bytes)?;
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32(reader: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0_u8; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(reader: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0_u8; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_decoder_rejects_damage_without_losing_retryable_state() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("retryable.bcsr");
        let mut writer = ShellRecordingWriter::create(&path, 80, 24).expect("writer");
        writer
            .write_replay_output(1, b"before damage\r\n")
            .expect("replay output");
        writer
            .finish(2, Some(0), None, false, false)
            .expect("finish");
        let bytes = std::fs::read(&path).expect("recording bytes");
        let prefix_len = RECORDING_HEADER_BYTES + RECORDING_FRAME_HEADER_BYTES;
        let mut decoder = IncrementalShellRecordingDecoder::default();
        assert_eq!(
            decoder.push(0, &bytes[..prefix_len]).expect("valid prefix"),
            vec![ShellRecordingFrame::Start { offset_micros: 0 }]
        );

        let mut damaged_frame = vec![FRAME_REPLAY_OUTPUT];
        damaged_frame.extend_from_slice(&1_u64.to_le_bytes());
        damaged_frame.extend_from_slice(
            &u32::try_from(MAX_FRAME_BYTES + 1)
                .expect("oversized frame length")
                .to_le_bytes(),
        );
        assert!(
            decoder
                .push(
                    u64::try_from(prefix_len).expect("prefix offset"),
                    &damaged_frame,
                )
                .is_err()
        );

        let recovered = decoder
            .push(
                u64::try_from(prefix_len).expect("prefix offset"),
                &bytes[prefix_len..],
            )
            .expect("valid replacement range");
        assert!(matches!(
            recovered.as_slice(),
            [
                ShellRecordingFrame::ReplayOutput { bytes, .. },
                ShellRecordingFrame::Finish { exit_code: Some(0), .. }
            ] if bytes == b"before damage\r\n"
        ));
    }

    #[test]
    fn incremental_decoder_preserves_exact_frames_across_single_byte_ranges() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("incremental.bcsr");
        let mut writer = ShellRecordingWriter::create(&path, 80, 24).expect("writer");
        let first = b"\xffsplit-utf8:\xe7\x95";
        let second = b"\x8c\0tail";
        writer.write_output(1, first).expect("first output");
        writer.write_resize(2, 132, 40).expect("resize");
        writer.write_output(3, second).expect("second output");
        writer
            .finish(4, Some(0), None, false, false)
            .expect("finish");
        let bytes = std::fs::read(&path).expect("recording bytes");
        let (_, expected) = read_recording(&path).expect("complete recording");
        let mut decoder = IncrementalShellRecordingDecoder::default();
        let mut actual = Vec::new();
        for (offset, byte) in bytes.iter().enumerate() {
            actual.extend(
                decoder
                    .push(
                        u64::try_from(offset).expect("offset"),
                        std::slice::from_ref(byte),
                    )
                    .expect("incremental byte"),
            );
        }
        assert_eq!(decoder.dimensions(), Some((80, 24)));
        assert_eq!(actual, expected);
        assert!(decoder.push(0, b"duplicate").is_err());
    }

    #[test]
    fn round_trip_preserves_exact_bytes_resize_timing_and_finish() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("recording.bcsr");
        let mut writer = ShellRecordingWriter::create(&path, 80, 24).expect("writer");
        let bytes = b"\xffhello\r\x1b[2Kworld\0";
        writer.write_output(17, bytes).expect("output");
        writer.write_resize(29, 132, 40).expect("resize");
        let written = writer
            .finish(41, Some(7), Some("SIGTERM"), true, false)
            .expect("finish");
        let (read, frames) = read_recording(&path).expect("read");
        assert_eq!(read.columns, 80);
        assert_eq!(read.rows, 24);
        assert_eq!(
            read.output_bytes,
            u64::try_from(bytes.len()).expect("length")
        );
        assert_eq!(read.checksum_sha256, written.checksum_sha256);
        assert_eq!(frames[0], ShellRecordingFrame::Start { offset_micros: 0 });
        assert_eq!(
            frames[1],
            ShellRecordingFrame::Output {
                offset_micros: 17,
                bytes: bytes.to_vec()
            }
        );
        assert_eq!(
            frames[2],
            ShellRecordingFrame::Resize {
                offset_micros: 29,
                columns: 132,
                rows: 40
            }
        );
        assert_eq!(
            frames[3],
            ShellRecordingFrame::Finish {
                offset_micros: 41,
                exit_code: Some(7),
                signal: Some("SIGTERM".to_owned()),
                timed_out: true,
                cancelled: false
            }
        );
    }

    #[test]
    fn expired_finalization_never_publishes_complete_recording() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("expired.bcsr");
        let mut writer = ShellRecordingWriter::create(&path, 80, 24).expect("writer");
        writer.write_output(1, b"captured").expect("frame");
        let budget = super::super::ShellExecutionBudget {
            deadline: Instant::now(),
            cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
            clock: crate::wait_clock::WaitClock::default(),
        };
        assert!(
            writer
                .finish_with_budget(2, Some(0), None, false, false, Some(&budget))
                .is_err()
        );
        assert!(!path.exists());
    }

    #[test]
    fn recording_backpressure_deadline_releases_failed_producer() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("blocked-observer.bcsr");
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observer: ShellRecordingCommitObserver = Arc::new(move |_| {
            if calls.fetch_add(1, Ordering::SeqCst) == 1 {
                let _ = started_tx.send(());
                let _ = release_rx.lock().expect("release lock").recv();
            }
        });
        let mut writer =
            AsyncShellRecordingWriter::create_with_observer(&path, 80, 24, Some(observer))
                .expect("writer");
        writer
            .write_output_with(
                0,
                &vec![b'x'; usize::try_from(RECORDING_PUBLICATION_BYTES).expect("size")],
                None,
                || {},
            )
            .expect("first frame");
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("blocked observer");
        let budget = super::super::ShellExecutionBudget {
            deadline: Instant::now() + Duration::from_millis(30),
            cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
            clock: crate::wait_clock::WaitClock::default(),
        };
        for _ in 0..ASYNC_RECORDING_QUEUE_CAPACITY {
            writer
                .write_output_until(0, b"x", None, &budget)
                .expect("fill queue");
        }
        let started = Instant::now();
        assert_eq!(
            writer
                .write_output_until(0, b"x", None, &budget)
                .expect_err("deadline")
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(started.elapsed() < Duration::from_millis(200));
        let (dropped_tx, dropped_rx) = mpsc::channel();
        let drop_thread = thread::spawn(move || {
            drop(writer);
            let _ = dropped_tx.send(());
        });
        assert!(dropped_rx.recv_timeout(Duration::from_millis(25)).is_err());
        assert!(
            !path.exists(),
            "failed capture cannot publish complete replay"
        );
        release_tx.send(()).expect("release observer");
        dropped_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("failed writer joined after callback release");
        drop_thread.join().expect("drop worker");
    }

    #[test]
    fn publication_policy_uses_exact_time_and_byte_boundaries() {
        let started = Instant::now();
        let mut publication = RecordingPublicationState::new(100, started);
        assert!(!publication.due(100, started + RECORDING_PUBLICATION_INTERVAL));
        assert!(!publication.due(101, started + RECORDING_PUBLICATION_INTERVAL / 2));
        assert!(publication.due(101, started + RECORDING_PUBLICATION_INTERVAL));
        assert!(!publication.due(
            100 + RECORDING_PUBLICATION_BYTES - 1,
            started + RECORDING_PUBLICATION_INTERVAL / 2,
        ));
        assert!(publication.due(
            100 + RECORDING_PUBLICATION_BYTES,
            started + RECORDING_PUBLICATION_INTERVAL / 2,
        ));
        assert_eq!(
            publication.timeout(started + RECORDING_PUBLICATION_INTERVAL / 2),
            RECORDING_PUBLICATION_INTERVAL / 2
        );
        publication.published(200, started + RECORDING_PUBLICATION_INTERVAL);
        assert_eq!(publication.last_published_bytes, 200);
        assert_eq!(
            publication.timeout(started + RECORDING_PUBLICATION_INTERVAL),
            RECORDING_PUBLICATION_INTERVAL
        );
    }

    #[test]
    fn dropping_async_writer_waits_for_observer_to_finish() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("drop-joins.bcsr");
        let (observer_started_tx, observer_started_rx) = mpsc::channel();
        let (observer_release_tx, observer_release_rx) = mpsc::channel();
        let observer_release_rx = Arc::new(Mutex::new(observer_release_rx));
        let observer_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observer_call_count = Arc::clone(&observer_calls);
        let observer: ShellRecordingCommitObserver = Arc::new(move |_| {
            if observer_call_count.fetch_add(1, Ordering::SeqCst) == 1 {
                let _ = observer_started_tx.send(());
                let _ = observer_release_rx.lock().expect("observer release").recv();
            }
        });
        let mut writer =
            AsyncShellRecordingWriter::create_with_observer(&path, 80, 24, Some(observer))
                .expect("writer");
        assert!(writer.try_write_output(1, b"pending output"));
        observer_started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("publication started");

        let (drop_finished_tx, drop_finished_rx) = mpsc::channel();
        let drop_thread = thread::spawn(move || {
            drop(writer);
            let _ = drop_finished_tx.send(());
        });
        assert!(
            drop_finished_rx
                .recv_timeout(Duration::from_millis(25))
                .is_err()
        );
        observer_release_tx.send(()).expect("release observer");
        drop_finished_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("drop joined worker");
        drop_thread.join().expect("drop thread");
    }

    #[test]
    fn async_writer_timer_publishes_small_pending_prefix() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("timer.bcsr");
        let (commit_tx, commit_rx) = mpsc::channel();
        let observer: ShellRecordingCommitObserver = Arc::new(move |commit| {
            let _ = commit_tx.send(commit);
        });
        let mut writer =
            AsyncShellRecordingWriter::create_with_observer(&path, 80, 24, Some(observer))
                .expect("writer");
        let initial = commit_rx.recv().expect("initial commit");
        assert!(!initial.finalized);
        assert!(writer.try_write_output(1, b"small pending prefix"));
        let published = commit_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("timer publication");
        assert!(!published.finalized);
        assert!(published.committed_bytes > initial.committed_bytes);
        writer
            .finish(2, Some(0), None, false, false)
            .expect("finish");
        assert!(
            commit_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("final commit")
                .finalized
        );
    }

    #[test]
    fn steady_small_writes_publish_within_bounded_timer_freshness() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("steady-timer.bcsr");
        let (commit_tx, commit_rx) = mpsc::channel();
        let observer: ShellRecordingCommitObserver = Arc::new(move |commit| {
            let _ = commit_tx.send((Instant::now(), commit));
        });
        let mut writer =
            AsyncShellRecordingWriter::create_with_observer(&path, 80, 24, Some(observer))
                .expect("writer");
        let (_, initial) = commit_rx.recv().expect("initial commit");
        assert!(!initial.finalized);
        let started = Instant::now();
        for sequence in 1..=8 {
            assert!(writer.try_write_output(sequence, b"steady"));
            thread::sleep(Duration::from_millis(2));
        }
        let (published_at, published) = commit_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("timer publication");
        assert!(!published.finalized);
        assert!(published_at.saturating_duration_since(started) <= Duration::from_millis(50));
        writer
            .finish(9, Some(0), None, false, false)
            .expect("finish");
    }

    #[test]
    fn async_writer_byte_threshold_publishes_before_timer() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("threshold.bcsr");
        let (commit_tx, commit_rx) = mpsc::channel();
        let observer: ShellRecordingCommitObserver = Arc::new(move |commit| {
            let _ = commit_tx.send(commit);
        });
        let mut writer =
            AsyncShellRecordingWriter::create_with_observer(&path, 80, 24, Some(observer))
                .expect("writer");
        let initial = commit_rx.recv().expect("initial commit");
        let output = vec![b'x'; usize::try_from(RECORDING_PUBLICATION_BYTES).expect("threshold")];
        assert!(writer.try_write_output(1, &output));
        let published = commit_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("threshold publication");
        assert!(!published.finalized);
        assert!(
            published
                .committed_bytes
                .saturating_sub(initial.committed_bytes)
                >= RECORDING_PUBLICATION_BYTES
        );
        writer
            .finish(2, Some(0), None, false, false)
            .expect("finish");
        let (_, frames) = read_recording(&path).expect("recording");
        assert!(frames.iter().any(|frame| matches!(
            frame,
            ShellRecordingFrame::Output { bytes, .. } if bytes == &output
        )));
    }

    #[test]
    fn bounded_recording_queue_rejects_pressure_without_blocking() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        let failed = Arc::new(AtomicBool::new(false));
        let mut writer = AsyncShellRecordingWriter {
            budget: None,
            sender,
            worker: None,
            sequence: Arc::new(Mutex::new(Instant::now())),
            failed: Arc::clone(&failed),
        };
        assert!(writer.try_write_output(1, b"first"));
        assert!(!writer.try_write_output(2, b"overflow"));
        assert!(failed.load(Ordering::SeqCst));
        assert!(writer.finish(3, Some(0), None, false, false).is_err());
    }

    #[test]
    fn contended_recording_sequence_never_blocks_live_output_and_prevents_publication() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("contended.bcsr");
        let mut writer = AsyncShellRecordingWriter::create(&path, 80, 24).expect("writer");
        let sequence = Arc::clone(&writer.sequence);
        let held = sequence.lock().expect("sequence lock");

        assert!(!writer.try_write_output(1, b"must not wait"));
        drop(held);
        assert!(writer.finish(2, Some(0), None, false, false).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn async_writer_publishes_monotonic_complete_boundaries() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("observed.bcsr");
        let commits = Arc::new(Mutex::new(Vec::<ShellRecordingCommit>::new()));
        let observer_commits = Arc::clone(&commits);
        let observer: ShellRecordingCommitObserver = Arc::new(move |commit| {
            observer_commits.lock().expect("commits").push(commit);
        });
        let mut writer =
            AsyncShellRecordingWriter::create_with_observer(&path, 80, 24, Some(observer))
                .expect("writer");
        assert!(writer.try_write_output(1, b"one"));
        assert!(writer.try_write_resize(2, 100, 40));
        writer
            .finish(3, Some(0), None, false, false)
            .expect("finish");

        let commits = commits.lock().expect("commits");
        assert!((2..=4).contains(&commits.len()), "{commits:?}");
        assert!(
            commits
                .windows(2)
                .all(|window| { window[1].committed_bytes >= window[0].committed_bytes })
        );
        assert!(commits.last().expect("final commit").finalized);
        assert_eq!(commits.last().expect("final commit").path, path);
        assert!(
            commits[..commits.len() - 1]
                .iter()
                .all(|commit| !commit.finalized
                    && commit.path.extension().is_some_and(|ext| ext == "partial"))
        );
        drop(commits);
    }

    #[test]
    fn synchronous_writer_rejects_regressing_time_before_encoding() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("timing.bcsr");
        let mut writer = ShellRecordingWriter::create(&path, 80, 24).expect("writer");
        writer.write_output(100, b"kept").expect("output");
        assert!(writer.write_resize(99, 100, 30).is_err());
        writer
            .finish(100, Some(0), None, false, false)
            .expect("finish");
        let (_, frames) = read_recording(&path).expect("valid recording");
        assert_eq!(frames.len(), 3);
    }

    #[test]
    fn concurrent_resize_and_output_ignore_foreign_clock_origins() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("ordered.bcsr");
        let mut writer = AsyncShellRecordingWriter::create(&path, 120, 40).expect("writer");
        let resize = writer.resize_sender();
        let thread = std::thread::spawn(move || {
            for i in 0..32 {
                resize
                    .write_resize_with(u64::MAX, 80 + i, 24, || Ok(()))
                    .expect("resize");
                std::thread::yield_now();
            }
        });
        for _ in 0..32 {
            writer
                .write_output_with(0, b"output\r\n", Some(b"output\r\n"), || {})
                .expect("output");
            std::thread::yield_now();
        }
        thread.join().expect("join");
        writer
            .finish(0, Some(0), None, false, false)
            .expect("finish");
        let (_, frames) = read_recording(&path).expect("complete validation");
        assert_eq!(frames.len(), 98);
        let bytes = std::fs::read(path).expect("bytes");
        for size in [1, 7, 27, bytes.len()] {
            let mut decoder = IncrementalShellRecordingDecoder::default();
            let mut received = Vec::new();
            for (index, chunk) in bytes.chunks(size).enumerate() {
                received.extend(
                    decoder
                        .push(u64::try_from(index * size).expect("offset"), chunk)
                        .expect("decode"),
                );
            }
            assert_eq!(received, frames);
        }
    }

    #[test]
    fn async_writer_preserves_frames_and_finalizes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("recording.bcsr");
        let mut writer = AsyncShellRecordingWriter::create(&path, 80, 24).expect("writer");
        assert!(writer.try_write_output(1, b"first"));
        assert!(writer.try_write_output(2, b"second"));
        assert!(writer.try_write_resize(3, 100, 30));
        writer
            .finish(4, Some(0), None, false, false)
            .expect("finish");
        let (_, mut frames) = read_recording(&path).expect("recording");
        for (index, frame) in frames.iter_mut().enumerate() {
            let offset = match frame {
                ShellRecordingFrame::Start { offset_micros }
                | ShellRecordingFrame::Output { offset_micros, .. }
                | ShellRecordingFrame::ReplayOutput { offset_micros, .. }
                | ShellRecordingFrame::Resize { offset_micros, .. }
                | ShellRecordingFrame::Finish { offset_micros, .. }
                | ShellRecordingFrame::Unknown { offset_micros, .. } => offset_micros,
            };
            *offset = u64::try_from(index).expect("index");
        }
        assert_eq!(
            frames,
            vec![
                ShellRecordingFrame::Start { offset_micros: 0 },
                ShellRecordingFrame::Output {
                    offset_micros: 1,
                    bytes: b"first".to_vec(),
                },
                ShellRecordingFrame::Output {
                    offset_micros: 2,
                    bytes: b"second".to_vec(),
                },
                ShellRecordingFrame::Resize {
                    offset_micros: 3,
                    columns: 100,
                    rows: 30,
                },
                ShellRecordingFrame::Finish {
                    offset_micros: 4,
                    exit_code: Some(0),
                    signal: None,
                    timed_out: false,
                    cancelled: false,
                },
            ]
        );
    }

    #[test]
    fn complete_reader_preserves_unknown_frames_for_forward_compatibility() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("unknown-frame.bcsr");
        let mut writer = ShellRecordingWriter::create(&path, 80, 24).expect("writer");
        writer.write_output(1, b"before").expect("output");
        writer
            .write_frame(99, 2, b"future-payload")
            .expect("unknown frame");
        writer
            .finish(3, Some(0), None, false, false)
            .expect("finish");

        let (_, frames) = read_recording(&path).expect("recording with unknown frame");
        assert!(frames.iter().any(|frame| matches!(
            frame,
            ShellRecordingFrame::Unknown {
                kind: 99,
                offset_micros: 2,
                payload,
            } if payload == b"future-payload"
        )));
    }

    #[test]
    fn legacy_version_one_recording_remains_readable() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("legacy.bcsr");
        let output = b"legacy bytes";
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&LEGACY_FORMAT_VERSION.to_le_bytes());
        bytes.extend_from_slice(&80_u16.to_le_bytes());
        bytes.extend_from_slice(&24_u16.to_le_bytes());
        bytes.push(FRAME_OUTPUT);
        bytes.extend_from_slice(&1_u64.to_le_bytes());
        bytes.extend_from_slice(&u32::try_from(output.len()).expect("length").to_le_bytes());
        bytes.extend_from_slice(output);
        let mut finish = [0_u8; 38];
        finish[0] = 1;
        finish[1..5].copy_from_slice(&0_i32.to_le_bytes());
        finish[6..].copy_from_slice(&Sha256::digest(output));
        bytes.push(FRAME_FINISH);
        bytes.extend_from_slice(&2_u64.to_le_bytes());
        bytes.extend_from_slice(&38_u32.to_le_bytes());
        bytes.extend_from_slice(&finish);
        fs::write(&path, bytes).expect("legacy recording");

        let (_, frames) = read_recording(&path).expect("legacy recording readable");
        assert!(matches!(
            frames.last(),
            Some(ShellRecordingFrame::Finish {
                exit_code: Some(0),
                signal: None,
                timed_out: false,
                cancelled: false,
                ..
            })
        ));
    }

    #[test]
    fn version_two_signal_recording_remains_readable() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("version-two.bcsr");
        let output = b"version two bytes";
        let signal = b"SIGTERM";
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&SIGNAL_FORMAT_VERSION.to_le_bytes());
        bytes.extend_from_slice(&80_u16.to_le_bytes());
        bytes.extend_from_slice(&24_u16.to_le_bytes());
        bytes.push(FRAME_OUTPUT);
        bytes.extend_from_slice(&1_u64.to_le_bytes());
        bytes.extend_from_slice(&u32::try_from(output.len()).expect("length").to_le_bytes());
        bytes.extend_from_slice(output);
        let mut finish = Vec::new();
        finish.push(1);
        finish.extend_from_slice(&1_i32.to_le_bytes());
        finish.push(0);
        finish.extend_from_slice(
            &u16::try_from(signal.len())
                .expect("signal length")
                .to_le_bytes(),
        );
        finish.extend_from_slice(signal);
        finish.extend_from_slice(&Sha256::digest(output));
        bytes.push(FRAME_FINISH);
        bytes.extend_from_slice(&2_u64.to_le_bytes());
        bytes.extend_from_slice(&u32::try_from(finish.len()).expect("length").to_le_bytes());
        bytes.extend_from_slice(&finish);
        fs::write(&path, bytes).expect("version two recording");

        let (_, frames) = read_recording(&path).expect("version two recording readable");
        assert!(matches!(
            frames.last(),
            Some(ShellRecordingFrame::Finish {
                exit_code: Some(1),
                signal: Some(signal),
                timed_out: false,
                cancelled: false,
                ..
            }) if signal == "SIGTERM"
        ));
    }

    #[test]
    #[allow(clippy::too_many_lines)] // Builds all three published wire formats in one session fixture.
    fn mixed_recording_versions_in_one_session_remain_replayable() {
        let session_dir = tempfile::tempdir().expect("session dir");
        let output = b"mixed version output";

        let version_one = session_dir.path().join("version-one.bcsr");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&LEGACY_FORMAT_VERSION.to_le_bytes());
        bytes.extend_from_slice(&80_u16.to_le_bytes());
        bytes.extend_from_slice(&24_u16.to_le_bytes());
        bytes.push(FRAME_OUTPUT);
        bytes.extend_from_slice(&1_u64.to_le_bytes());
        bytes.extend_from_slice(&u32::try_from(output.len()).expect("length").to_le_bytes());
        bytes.extend_from_slice(output);
        let mut legacy_finish = [0_u8; 38];
        legacy_finish[0] = 1;
        legacy_finish[1..5].copy_from_slice(&0_i32.to_le_bytes());
        legacy_finish[6..].copy_from_slice(&Sha256::digest(output));
        bytes.push(FRAME_FINISH);
        bytes.extend_from_slice(&2_u64.to_le_bytes());
        bytes.extend_from_slice(&38_u32.to_le_bytes());
        bytes.extend_from_slice(&legacy_finish);
        fs::write(&version_one, bytes).expect("version one");

        let version_two = session_dir.path().join("version-two.bcsr");
        let signal = b"SIGTERM";
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&SIGNAL_FORMAT_VERSION.to_le_bytes());
        bytes.extend_from_slice(&80_u16.to_le_bytes());
        bytes.extend_from_slice(&24_u16.to_le_bytes());
        bytes.push(FRAME_OUTPUT);
        bytes.extend_from_slice(&1_u64.to_le_bytes());
        bytes.extend_from_slice(&u32::try_from(output.len()).expect("length").to_le_bytes());
        bytes.extend_from_slice(output);
        let mut signal_finish = Vec::new();
        signal_finish.push(1);
        signal_finish.extend_from_slice(&1_i32.to_le_bytes());
        signal_finish.push(0);
        signal_finish.extend_from_slice(
            &u16::try_from(signal.len())
                .expect("signal length")
                .to_le_bytes(),
        );
        signal_finish.extend_from_slice(signal);
        signal_finish.extend_from_slice(&Sha256::digest(output));
        bytes.push(FRAME_FINISH);
        bytes.extend_from_slice(&2_u64.to_le_bytes());
        bytes.extend_from_slice(
            &u32::try_from(signal_finish.len())
                .expect("length")
                .to_le_bytes(),
        );
        bytes.extend_from_slice(&signal_finish);
        fs::write(&version_two, bytes).expect("version two");

        let version_three = session_dir.path().join("version-three.bcsr");
        let mut writer = ShellRecordingWriter::create(&version_three, 80, 24).expect("writer");
        writer.write_output(1, output).expect("output");
        writer
            .finish(2, Some(0), None, false, false)
            .expect("finish");

        for path in [&version_one, &version_two, &version_three] {
            let (_, frames) = read_recording(path).expect("supported recording");
            assert!(frames.iter().any(|frame| matches!(
                frame,
                ShellRecordingFrame::Output { bytes, .. } if bytes == output
            )));
            assert!(matches!(
                frames.last(),
                Some(ShellRecordingFrame::Finish { .. })
            ));
        }
    }

    #[test]
    fn malformed_lifecycle_frames_are_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        for (name, mutation, expected) in [
            ("non_monotonic", 1_usize, "offsets are not monotonic"),
            ("frame_after_finish", 2_usize, "frames after finish"),
        ] {
            let path = dir.path().join(format!("{name}.bcsr"));
            let mut writer = ShellRecordingWriter::create(&path, 80, 24).expect("writer");
            writer.write_output(2, b"hello").expect("output");
            writer
                .finish(3, Some(0), None, false, false)
                .expect("finish");
            let mut bytes = fs::read(&path).expect("recording bytes");
            match mutation {
                1 => {
                    let finish_offset_field = 14 + 13 + 13 + 5 + 1;
                    bytes[finish_offset_field..finish_offset_field + 8]
                        .copy_from_slice(&1_u64.to_le_bytes());
                }
                2 => {
                    bytes.push(99);
                    bytes.extend_from_slice(&4_u64.to_le_bytes());
                    bytes.extend_from_slice(&0_u32.to_le_bytes());
                }
                _ => unreachable!(),
            }
            fs::write(&path, bytes).expect("mutated recording");
            let error = read_recording(&path).expect_err("malformed lifecycle must fail");
            assert!(error.to_string().contains(expected), "{name}: {error}");
        }
    }

    #[test]
    fn replay_output_checksum_mismatch_is_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("replay-checksum.bcsr");
        let mut writer = ShellRecordingWriter::create(&path, 80, 24).expect("writer");
        writer.write_output(1, b"raw").expect("raw output");
        writer
            .write_replay_output(1, b"visible")
            .expect("replay output");
        writer
            .finish(2, Some(0), None, false, false)
            .expect("finish");
        let mut bytes = fs::read(&path).expect("recording bytes");
        let frame_offset = 8 + 2 + 2 + 2 + (1 + 8 + 4) + (1 + 8 + 4 + 3);
        let replay_payload_offset = frame_offset + 1 + 8 + 4;
        bytes[replay_payload_offset + 32] ^= 0xff;
        fs::write(&path, bytes).expect("corrupt replay output");

        let error = read_recording(&path).expect_err("replay corruption should fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error
                .to_string()
                .contains("replay-output checksum mismatch")
        );
    }

    #[test]
    fn checksum_mismatch_is_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("recording.bcsr");
        let mut writer = ShellRecordingWriter::create(&path, 80, 24).expect("writer");
        writer.write_output(1, b"hello").expect("output");
        writer
            .finish(2, Some(0), None, false, false)
            .expect("finish");
        let mut bytes = fs::read(&path).expect("recording bytes");
        let output_offset = 8 + 2 + 2 + 2 + (1 + 8 + 4) + (1 + 8 + 4);
        bytes[output_offset] ^= 0xff;
        fs::write(&path, bytes).expect("corrupt recording");
        let error = read_recording(&path).expect_err("corruption should fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("checksum mismatch"));
    }

    #[test]
    fn incomplete_recording_retains_durable_start_and_never_publishes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("recording.bcsr");
        let partial = path.with_extension("shell-recording.partial");
        {
            let mut writer = ShellRecordingWriter::create(&path, 80, 24).expect("writer");
            writer.write_output(1, b"partial").expect("output");
        }
        assert!(!path.exists());
        assert!(partial.exists());
        let bytes = fs::read(&partial).expect("partial bytes");
        assert!(bytes.len() >= 8 + 2 + 2 + 2 + 1 + 8 + 4);
        assert_eq!(&bytes[..8], MAGIC);
        assert_eq!(u16::from_le_bytes([bytes[8], bytes[9]]), FORMAT_VERSION);
        assert_eq!(bytes[14], FRAME_START);
        assert_eq!(
            u64::from_le_bytes(bytes[15..23].try_into().expect("start offset")),
            0
        );
        assert_eq!(
            u32::from_le_bytes(bytes[23..27].try_into().expect("start length")),
            0
        );
        let error = read_recording(&partial).expect_err("partial recording must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert!(error.to_string().contains("incomplete"));
    }
}
