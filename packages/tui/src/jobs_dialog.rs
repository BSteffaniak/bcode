//! State of the background jobs view: the session's jobs, the followed log and the stop question.
//!
//! The view asks the daemon for a bounded list and a bounded part of one log at a time, and keeps
//! a bounded tail of that log. Every answer names the request it belongs to, so answers for an
//! earlier selection, session or view change nothing.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bcode_client::ClientError;
use bcode_session_models::{
    BackgroundJob, BackgroundJobList, BackgroundJobOutput, BackgroundJobRef, BackgroundJobStop,
    BackgroundJobStopCause, SessionId,
};
use bmux_keyboard::KeyStroke;
use bmux_tui::component::LayoutNode;
use bmux_tui::event::Event;
use bmux_tui::geometry::Rect;
use bmux_tui::prelude::Line;
use bmux_tui_components::scroll_view::{
    ScrollExtent, ScrollView, ScrollViewOutcome, ScrollViewState,
};

/// Key scope of the view.
pub const KEYMAP_SCOPE: &str = "jobs";
/// Hit region of the status text while the turn waits for background jobs.
pub const STATUS_HIT_ID: &str = "background-jobs";
/// Most bytes of a log the view keeps.
pub const MAX_LOG_BYTES: usize = 2 * READ_BYTES as usize;
/// Most bytes of a log one request reads.
pub const READ_BYTES: u32 = 32 * 1024;
/// Time between reads while a listed job runs.
const RUNNING_INTERVAL: Duration = Duration::from_secs(1);
/// Time between reads while none runs, or after a failure.
const IDLE_INTERVAL: Duration = Duration::from_secs(3);
const ROW_HIT_PREFIX: &str = "jobs-row:";

/// Tells requests of every view of this process apart.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// One read of the list and, perhaps, of a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobsRequest {
    /// Session whose jobs are read.
    pub session_id: SessionId,
    /// Unique number of this request.
    pub generation: u64,
    /// Job whose log to read, and where from; no offset reads its end.
    pub read: Option<(BackgroundJobRef, Option<u64>)>,
}

/// Answer to a [`JobsRequest`].
#[derive(Debug)]
pub struct JobsSnapshot {
    /// The session's jobs.
    pub list: BackgroundJobList,
    /// The requested part of the log.
    pub output: Option<Result<BackgroundJobOutput, ClientError>>,
}

/// A job that a request is about, with its command to name it to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedJob {
    /// The job.
    pub job: BackgroundJobRef,
    /// Its command.
    pub command: String,
}

impl From<&BackgroundJob> for NamedJob {
    fn from(job: &BackgroundJob) -> Self {
        Self {
            job: job.job.clone(),
            command: job.command.clone(),
        }
    }
}

/// What a key or click asks of the owner of the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobsOutcome {
    /// Nothing more; the view may have changed.
    Handled,
    /// Close the view.
    Close,
    /// Stop this job; the question was answered.
    Stop(NamedJob),
    /// Let the turn end while this job runs on.
    Leave(NamedJob),
    /// Not a key of the view.
    Ignored,
}

/// The kept tail of one job's output.
#[derive(Debug)]
pub struct JobLog {
    job: BackgroundJobRef,
    /// Whether earlier output is not kept here.
    omits_start: bool,
    /// Offset to read on from.
    next_offset: u64,
    text: String,
    lines: Vec<Line>,
    complete: bool,
}

impl JobLog {
    fn new(output: BackgroundJobOutput) -> Self {
        let mut log = Self {
            job: output.job.job.clone(),
            omits_start: output.offset > 0,
            next_offset: output.next_offset,
            complete: output.is_complete(),
            text: output.text,
            lines: Vec::new(),
        };
        log.bound();
        log
    }

    fn append(&mut self, output: &BackgroundJobOutput) {
        self.complete = output.is_complete();
        self.next_offset = output.next_offset;
        if !output.text.is_empty() {
            self.text.push_str(&output.text);
            self.bound();
        }
    }

    /// Drop whole lines from the front beyond the bound, and lay the text out in lines.
    fn bound(&mut self) {
        let excess = self.text.len().saturating_sub(MAX_LOG_BYTES);
        if excess > 0 {
            let mut cut = excess;
            while !self.text.is_char_boundary(cut) {
                cut += 1;
            }
            // A last line longer than the bound is cut in its middle; there is no other text.
            let cut = self.text[cut..]
                .find('\n')
                .map(|line_end| cut + line_end + 1)
                .filter(|next_line| !self.text[*next_line..].trim().is_empty())
                .unwrap_or(cut);
            self.text.drain(..cut);
            self.omits_start = true;
        }
        self.lines = self
            .text
            .lines()
            .map(|line| Line::from(line.replace('\t', "    ")))
            .collect();
    }

    /// Whether the next read may push out the front of the text.
    const fn is_full(&self) -> bool {
        self.text.len() + READ_BYTES as usize > MAX_LOG_BYTES
    }

    /// The text as lines.
    #[must_use]
    pub fn lines(&self) -> &[Line] {
        &self.lines
    }

    /// Whether earlier output is not kept here.
    #[must_use]
    pub const fn omits_start(&self) -> bool {
        self.omits_start
    }
}

/// The log's text view as last painted, which scrolling is measured against.
#[derive(Debug)]
pub struct PaintedLog {
    /// Where it was painted.
    pub area: Rect,
    /// The text view's layout.
    pub layout: LayoutNode,
    /// The scrolled viewport within it.
    pub viewport: LayoutNode,
}

/// The background jobs view.
#[derive(Debug)]
pub struct JobsDialogState {
    session_id: SessionId,
    list: BackgroundJobList,
    loaded: bool,
    selected: Option<BackgroundJobRef>,
    first_row: usize,
    log: Option<JobLog>,
    scroll: Cell<ScrollViewState>,
    painted: Option<PaintedLog>,
    question: Option<BackgroundJobRef>,
    /// Jobs whose stop was requested and not answered yet.
    stopping: BTreeSet<BackgroundJobRef>,
    notice: Option<String>,
    pending: Option<JobsRequest>,
    next_poll_at: Option<Instant>,
}

impl JobsDialogState {
    /// Open the view of `session_id`; its first read is due at once.
    #[must_use]
    pub fn new(session_id: SessionId, now: Instant) -> Self {
        Self {
            session_id,
            list: BackgroundJobList::default(),
            loaded: false,
            selected: None,
            first_row: 0,
            log: None,
            scroll: Cell::new(following()),
            painted: None,
            question: None,
            stopping: BTreeSet::new(),
            notice: None,
            pending: None,
            next_poll_at: Some(now),
        }
    }

    /// Session whose jobs the view shows.
    #[must_use]
    pub const fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// The listed jobs.
    #[must_use]
    pub fn jobs(&self) -> &[BackgroundJob] {
        &self.list.jobs
    }

    /// Whether the list was read.
    #[must_use]
    pub const fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// The selected job.
    #[must_use]
    pub fn selected(&self) -> Option<&BackgroundJob> {
        self.find(self.selected.as_ref()?)
    }

    /// The followed log of the selected job, once read.
    #[must_use]
    pub const fn log(&self) -> Option<&JobLog> {
        self.log.as_ref()
    }

    /// Scroll state of the log.
    #[must_use]
    pub const fn scroll(&self) -> &Cell<ScrollViewState> {
        &self.scroll
    }

    /// Remember where the log was painted.
    pub fn set_painted_log(&mut self, painted: Option<PaintedLog>) {
        self.painted = painted;
    }

    /// The job that the open question asks to stop.
    #[must_use]
    pub fn question(&self) -> Option<&BackgroundJob> {
        self.find(self.question.as_ref()?)
    }

    /// One line on what the view does or what went wrong.
    #[must_use]
    pub fn notice(&self) -> Option<String> {
        if let Some(notice) = &self.notice {
            return Some(notice.clone());
        }
        match self.stopping.len() {
            0 => {}
            1 => {
                let job = self.stopping.first().and_then(|job| self.find(job));
                return Some(job.map_or_else(
                    || "Stopping…".to_owned(),
                    |job| format!("Stopping: {}", job.command),
                ));
            }
            count => return Some(format!("Stopping {count} jobs")),
        }
        if !self.list.unavailable_plugins.is_empty() {
            return Some(format!(
                "Jobs of {} are missing: the plugin does not answer",
                self.list.unavailable_plugins.join(", ")
            ));
        }
        if self.reads_back() {
            return Some("The log waits while you read back".to_owned());
        }
        self.list
            .more
            .then(|| "Only the latest jobs are listed".to_owned())
    }

    /// First job of a list of `rows` rows that shows the selected one.
    pub fn first_visible_job(&mut self, rows: usize) -> usize {
        let rows = rows.max(1);
        let selected = self.selected_index().unwrap_or(0);
        self.first_row = self
            .first_row
            .min(selected)
            .max(selected.saturating_add(1).saturating_sub(rows))
            .min(self.list.jobs.len().saturating_sub(rows));
        self.first_row
    }

    /// When the next read is due; `None` while one is under way.
    #[must_use]
    pub const fn next_poll_at(&self) -> Option<Instant> {
        self.next_poll_at
    }

    /// Start the read that is due.
    pub fn begin_request(&mut self) -> JobsRequest {
        let request = JobsRequest {
            session_id: self.session_id,
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            read: self.next_read(),
        };
        self.next_poll_at = None;
        self.pending = Some(request.clone());
        request
    }

    fn next_read(&self) -> Option<(BackgroundJobRef, Option<u64>)> {
        let job = self.selected.clone()?;
        let Some(log) = self.log.as_ref().filter(|log| log.job == job) else {
            return Some((job, None));
        };
        if log.complete || self.reads_back() {
            return None;
        }
        let written = self.find(&job).map_or(0, |job| job.output_bytes);
        let far_behind = written.saturating_sub(log.next_offset)
            > u64::try_from(MAX_LOG_BYTES).unwrap_or(u64::MAX);
        // Far behind, the end of the log says more than what was passed over.
        Some((
            job,
            (!far_behind || !self.scroll.get().follows_bottom()).then_some(log.next_offset),
        ))
    }

    /// Whether appending would take away what the user reads.
    fn reads_back(&self) -> bool {
        !self.scroll.get().follows_bottom()
            && self
                .log
                .as_ref()
                .is_some_and(|log| log.is_full() && !log.complete)
    }

    /// Take the answer to `request`; returns whether it belongs to what the view shows.
    pub fn accept(
        &mut self,
        request: &JobsRequest,
        result: Result<JobsSnapshot, ClientError>,
        now: Instant,
    ) -> bool {
        if self.pending.as_ref() != Some(request) {
            return false;
        }
        self.pending = None;
        let snapshot = match result {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.notice = Some(format!("Jobs unavailable: {error}"));
                self.next_poll_at = Some(now + IDLE_INTERVAL);
                return true;
            }
        };
        self.loaded = true;
        self.notice = None;
        self.list = snapshot.list;
        let mut behind = false;
        match snapshot.output {
            Some(Ok(output)) => behind = self.take_output(output),
            Some(Err(error)) => self.notice = Some(format!("Log unavailable: {error}")),
            None => {}
        }
        if self.selected().is_none() {
            let first = self.list.jobs.first().map(|job| job.job.clone());
            self.select(first, now);
        }
        if self
            .question
            .as_ref()
            .is_some_and(|job| !self.find(job).is_some_and(BackgroundJob::can_stop))
        {
            self.question = None;
            self.notice = Some("The job has ended".to_owned());
        }
        let unread = self.selected.is_some() && self.log.is_none() && self.notice.is_none();
        self.next_poll_at = Some(if behind || unread {
            now
        } else if self.list.any_running() {
            now + RUNNING_INTERVAL
        } else {
            now + IDLE_INTERVAL
        });
        true
    }

    /// Add `output` to the log; returns whether more is waiting.
    fn take_output(&mut self, output: BackgroundJobOutput) -> bool {
        if self.selected.as_ref() != Some(&output.job.job) {
            return false;
        }
        // The read is newer than the list.
        self.update(output.job.clone());
        let advanced = output.next_offset > output.offset;
        let behind = advanced && output.next_offset < output.job.output_bytes;
        match &mut self.log {
            Some(log) if log.job == output.job.job && log.next_offset == output.offset => {
                log.append(&output);
            }
            log => *log = Some(JobLog::new(output)),
        }
        behind && !self.reads_back()
    }

    /// Take the answer to a request to stop `job`, as a line for the user.
    pub fn accept_stop(
        &mut self,
        job: &NamedJob,
        result: &Result<BackgroundJobStop, ClientError>,
        now: Instant,
    ) -> String {
        self.stopping.remove(&job.job);
        if let Ok(stop) = result {
            self.update(stop.job.clone());
        }
        let text = stop_text(job, result);
        self.notice = Some(text.clone());
        self.poll_soon(now);
        text
    }

    /// Take the answer to a request to let the turn end beside `job`, as a line for the user.
    pub fn accept_leave(
        &mut self,
        job: &NamedJob,
        result: &Result<(), ClientError>,
        now: Instant,
    ) -> String {
        let text = leave_text(job, result);
        self.notice = Some(text.clone());
        self.poll_soon(now);
        text
    }

    /// Read again shortly, so that the notice stays readable until then.
    fn poll_soon(&mut self, now: Instant) {
        self.pending = None;
        self.next_poll_at = Some(now + RUNNING_INTERVAL);
    }

    fn update(&mut self, job: BackgroundJob) {
        if let Some(listed) = self
            .list
            .jobs
            .iter_mut()
            .find(|listed| listed.job == job.job)
        {
            *listed = job;
        }
    }

    fn find(&self, job: &BackgroundJobRef) -> Option<&BackgroundJob> {
        self.list.jobs.iter().find(|listed| listed.job == *job)
    }

    fn selected_index(&self) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        self.list.jobs.iter().position(|job| job.job == *selected)
    }

    fn select(&mut self, job: Option<BackgroundJobRef>, now: Instant) {
        if self.selected == job {
            return;
        }
        self.selected = job;
        self.log = None;
        self.painted = None;
        self.notice = None;
        self.scroll.set(following());
        self.pending = None;
        self.next_poll_at = Some(now);
    }

    fn select_by(&mut self, step: isize, now: Instant) {
        let last = self.list.jobs.len().saturating_sub(1);
        let index = self
            .selected_index()
            .unwrap_or(0)
            .saturating_add_signed(step)
            .min(last);
        let job = self.list.jobs.get(index).map(|job| job.job.clone());
        self.select(job, now);
    }

    fn scroll_pages(&mut self, pages: i64, now: Instant) {
        let Some(painted) = &self.painted else {
            return;
        };
        let page = i64::try_from(painted.viewport.size.height.saturating_sub(1).max(1))
            .unwrap_or(i64::MAX);
        let mut state = self.scroll.get();
        ScrollExtent::of(&painted.viewport).scroll_by(&mut state, page.saturating_mul(pages));
        self.scroll.set(state);
        self.resume_following(now);
    }

    fn follow(&mut self, now: Instant) {
        self.scroll.set(following());
        self.resume_following(now);
    }

    /// Read on at once when the user returned to the end of a log that waited.
    const fn resume_following(&mut self, now: Instant) {
        if self.scroll.get().follows_bottom() && self.pending.is_none() {
            self.next_poll_at = Some(now);
        }
    }

    fn ask_to_stop(&mut self) {
        match self.selected() {
            Some(job) if self.stopping.contains(&job.job) => {
                self.notice = Some("The job is already being stopped".to_owned());
            }
            Some(job) if job.can_stop() => self.question = Some(job.job.clone()),
            Some(_) => self.notice = Some("The job has already ended".to_owned()),
            None => {}
        }
    }

    fn leave_running(&mut self) -> JobsOutcome {
        match self.selected() {
            Some(job) if job.is_running() && job.holds_turn => {
                return JobsOutcome::Leave(job.into());
            }
            Some(job) if job.is_running() => {
                self.notice = Some("The turn does not wait for this job".to_owned());
            }
            Some(_) => self.notice = Some("The job has already ended".to_owned()),
            None => {}
        }
        JobsOutcome::Handled
    }

    fn answer(&mut self, stop: bool) -> JobsOutcome {
        let job = self.question().filter(|_| stop).map(NamedJob::from);
        self.question = None;
        let Some(job) = job else {
            return JobsOutcome::Handled;
        };
        self.stopping.insert(job.job.clone());
        self.notice = None;
        JobsOutcome::Stop(job)
    }

    /// Handle one key. While the question is open, only its answers do anything.
    pub fn handle_key(
        &mut self,
        stroke: KeyStroke,
        keymap: &super::keymap::BmuxKeyMap,
        now: Instant,
    ) -> JobsOutcome {
        let Some(action) = keymap.action(KEYMAP_SCOPE, stroke) else {
            return JobsOutcome::Ignored;
        };
        self.act(action, now)
    }

    fn act(&mut self, action: &str, now: Instant) -> JobsOutcome {
        if self.question.is_some() {
            return match action {
                "tui.control.submit" => self.answer(true),
                "tui.control.cancel" => self.answer(false),
                _ => JobsOutcome::Handled,
            };
        }
        match action {
            "tui.control.cancel" => return JobsOutcome::Close,
            "tui.jobs.stop" => self.ask_to_stop(),
            "tui.jobs.leaveRunning" => return self.leave_running(),
            "tui.control.up" => self.select_by(-1, now),
            "tui.control.down" => self.select_by(1, now),
            "tui.control.page_up" => self.scroll_pages(-1, now),
            "tui.control.page_down" => self.scroll_pages(1, now),
            "tui.control.home" => {
                let mut state = self.scroll.get();
                ScrollView::new().scroll_to_top(&mut state);
                self.scroll.set(state);
            }
            "tui.control.end" => self.follow(now),
            _ => return JobsOutcome::Ignored,
        }
        JobsOutcome::Handled
    }

    /// Handle one click on a painted region of the view.
    pub fn handle_click(&mut self, hit_id: &str, now: Instant) -> JobsOutcome {
        if let Some(action) = hit_id
            .strip_prefix(super::jobs_dialog_render::ACTIONS_ID)
            .and_then(|id| id.strip_prefix('.'))
        {
            return self.act(action, now);
        }
        if self.question.is_none()
            && let Some(job) = self
                .list
                .jobs
                .iter()
                .find(|job| row_hit_id(&job.job) == hit_id)
        {
            let job = job.job.clone();
            self.select(Some(job), now);
            return JobsOutcome::Handled;
        }
        JobsOutcome::Ignored
    }

    /// Scroll the log by a wheel or scrollbar event, against its painted layout.
    pub fn handle_log_mouse(&mut self, event: &Event, now: Instant) -> bool {
        let (Some(painted), Some(log)) = (&self.painted, &self.log) else {
            return false;
        };
        let outcome = super::jobs_dialog_render::log_view(log.lines(), &self.scroll).handle_event(
            painted.area,
            &painted.layout,
            event,
        );
        if outcome == ScrollViewOutcome::Ignored {
            return false;
        }
        self.resume_following(now);
        true
    }
}

const fn following() -> ScrollViewState {
    let mut state = ScrollViewState::new();
    state.set_follow_bottom(true);
    state
}

/// Hit region of a job's row.
#[must_use]
pub fn row_hit_id(job: &BackgroundJobRef) -> String {
    format!("{ROW_HIT_PREFIX}{}/{}", job.plugin_id, job.job_id)
}

/// What a request to stop `job` came to, in words that name it.
#[must_use]
pub fn stop_text(job: &NamedJob, result: &Result<BackgroundJobStop, ClientError>) -> String {
    let command = &job.command;
    match result {
        Ok(stop) if stop.job.can_stop() => format!(
            "Not stopped completely ({}); try again: {command}",
            stop.job.state_text()
        ),
        Ok(stop) if stop.stopped && stop.job.stop_cause == Some(BackgroundJobStopCause::User) => {
            format!("Stopped; the agent is told that you did it: {command}")
        }
        // Something else had ended the job itself.
        Ok(stop) if stop.stopped => format!("Ended what still ran of it: {command}"),
        Ok(_) => format!("Had already ended: {command}"),
        Err(error) => format!("May still run: {command}: {error}"),
    }
}

/// What a request to let the turn end beside `job` came to, in words that name it.
#[must_use]
pub fn leave_text(job: &NamedJob, result: &Result<(), ClientError>) -> String {
    let command = &job.command;
    match result {
        Ok(()) => format!("Runs on, and the turn no longer waits for it: {command}"),
        Err(error) => format!("The turn may still wait for {command}: {error}"),
    }
}

#[cfg(test)]
#[path = "jobs_dialog_tests.rs"]
mod tests;
