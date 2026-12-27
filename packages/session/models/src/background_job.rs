//! Background jobs of a session as a person sees them, and the application operations on them.
//!
//! Tool plugins own the jobs (a background shell command, for example). These types are the
//! renderer-neutral view every client shares; the host fills them from the owning plugins.

use crate::{SessionApplicationFailure, SessionId};
use serde::{Deserialize, Serialize};
use std::future::Future;

/// Most jobs one list answers.
pub const MAX_LISTED_BACKGROUND_JOBS: usize = 64;
/// Most bytes of output one read answers.
pub const MAX_BACKGROUND_JOB_READ_BYTES: u32 = 64 * 1024;

/// How the status of a turn that waits for running work starts.
pub const TURN_WAITING_PREFIX: &str = "waiting for ";
const JOB_NOUN: &str = "background job";

/// `count` background jobs in words, as the status of a waiting turn names them.
#[must_use]
pub fn background_jobs_text(count: usize) -> String {
    format!("{count} {JOB_NOUN}{}", if count == 1 { "" } else { "s" })
}

/// Whether `status` is that of a turn that waits for background jobs, perhaps among other work.
#[must_use]
pub fn waits_for_background_jobs(status: &str) -> bool {
    status
        .strip_prefix(TURN_WAITING_PREFIX)
        .is_some_and(names_background_jobs)
}

/// Whether `text` names background jobs as [`background_jobs_text`] does.
#[must_use]
pub fn names_background_jobs(text: &str) -> bool {
    text.contains(JOB_NOUN)
}

/// One background job: the plugin that owns it and that plugin's identifier for it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BackgroundJobRef {
    /// Plugin that owns the job.
    pub plugin_id: String,
    /// The plugin's identifier of the job.
    pub job_id: String,
}

/// Whether a background job runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundJobState {
    /// It runs.
    Running,
    /// It ended and its end was recorded.
    Exited,
    /// It ended without a record, for example because the computer restarted.
    Lost,
}

/// What stopped a background job, other than itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundJobStopCause {
    /// A person asked for it.
    User,
    /// Its own time limit passed.
    TimeLimit,
}

/// One background job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundJob {
    /// The job's identity.
    pub job: BackgroundJobRef,
    /// What it runs, on one bounded line.
    pub command: String,
    /// Whether it runs.
    pub state: BackgroundJobState,
    /// Whether the session's turn waits for it before it ends.
    pub holds_turn: bool,
    /// Start, in milliseconds since the Unix epoch.
    pub started_at_ms: u64,
    /// How long it had run when it was read, or ran; `None` when its end is unknown.
    pub runtime_ms: Option<u64>,
    /// Exit code, when it exited normally.
    pub exit_code: Option<i32>,
    /// Signal that ended it.
    pub signal: Option<i32>,
    /// What stopped it. While it runs, it is stopping; `None` afterwards means that it ended by
    /// itself or by something else, such as the agent.
    pub stop_cause: Option<BackgroundJobStopCause>,
    /// Processes of it that run although it was stopped and ended: they are being ended, or could
    /// not be.
    pub remaining_processes: u32,
    /// Why it could not start.
    pub error: Option<String>,
    /// Bytes of output kept.
    pub output_bytes: u64,
    /// Later output was discarded.
    pub output_truncated: bool,
}

impl BackgroundJob {
    /// Whether the job still runs.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        matches!(self.state, BackgroundJobState::Running)
    }

    /// Whether there is something of it to stop.
    #[must_use]
    pub const fn can_stop(&self) -> bool {
        self.is_running() || self.remaining_processes > 0
    }

    /// Its state in a few words, with the exit code or signal, and what still runs of it after its
    /// end: `running`, `exited 0`, `stopped by user, 2 processes still run`.
    #[must_use]
    pub fn state_text(&self) -> String {
        let state = self.own_state_text();
        match self.remaining_processes {
            0 => state,
            1 => format!("{state}, 1 process still runs"),
            left => format!("{state}, {left} processes still run"),
        }
    }

    fn own_state_text(&self) -> String {
        let by_user = matches!(self.stop_cause, Some(BackgroundJobStopCause::User));
        match self.state {
            BackgroundJobState::Running if by_user => "stopping".to_owned(),
            BackgroundJobState::Running if self.holds_turn => "running".to_owned(),
            BackgroundJobState::Running => "running beside the turn".to_owned(),
            BackgroundJobState::Exited | BackgroundJobState::Lost if by_user => {
                "stopped by user".to_owned()
            }
            BackgroundJobState::Lost => "lost".to_owned(),
            BackgroundJobState::Exited if self.stop_cause.is_some() => "timed out".to_owned(),
            BackgroundJobState::Exited if self.error.is_some() => "could not start".to_owned(),
            BackgroundJobState::Exited => match (self.exit_code, self.signal) {
                (Some(code), _) => format!("exited {code}"),
                (None, Some(signal)) => format!("killed by signal {signal}"),
                (None, None) => "exited".to_owned(),
            },
        }
    }

    /// Its run time in words, such as `1h 02m`, `3m 07s` or `12s`.
    #[must_use]
    pub fn runtime_text(&self) -> Option<String> {
        let seconds = self.runtime_ms? / 1000;
        let (hours, minutes) = (seconds / 3600, seconds / 60 % 60);
        Some(if hours > 0 {
            format!("{hours}h {minutes:02}m")
        } else if minutes > 0 {
            format!("{minutes}m {:02}s", seconds % 60)
        } else {
            format!("{seconds}s")
        })
    }
}

/// The background jobs of a session: first those that run or of which
/// [something still runs](BackgroundJob::can_stop), then the most recently ended, newest first in
/// each group.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundJobList {
    /// At most [`MAX_LISTED_BACKGROUND_JOBS`] jobs.
    pub jobs: Vec<BackgroundJob>,
    /// Whether jobs were left out.
    pub more: bool,
    /// Plugins that did not answer, whose jobs are missing from the list.
    pub unavailable_plugins: Vec<String>,
}

impl BackgroundJobList {
    /// Whether any listed job, or something left of one, runs.
    #[must_use]
    pub fn any_running(&self) -> bool {
        self.jobs.iter().any(BackgroundJob::can_stop)
    }

    /// Whether `self` and `other` tell the same apart from how far running jobs have come (their
    /// run time and output size).
    #[must_use]
    pub fn same_states(&self, other: &Self) -> bool {
        let still = |job: &BackgroundJob| {
            let mut job = job.clone();
            if job.is_running() {
                job.runtime_ms = None;
                job.output_bytes = 0;
                job.output_truncated = false;
            }
            job
        };
        self.more == other.more
            && self.unavailable_plugins == other.unavailable_plugins
            && self.jobs.iter().map(still).eq(other.jobs.iter().map(still))
    }
}

/// Which part of a job's output to read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundJobReadRequest {
    /// Session that owns the job.
    pub session_id: SessionId,
    /// The job.
    pub job: BackgroundJobRef,
    /// Where to start; `None` reads the end of the output.
    pub offset: Option<u64>,
    /// Most bytes to read, at most [`MAX_BACKGROUND_JOB_READ_BYTES`].
    pub max_bytes: u32,
}

/// Part of a job's output. It is untrusted text of the job, without escape sequences or control
/// characters other than tabs and line breaks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundJobOutput {
    /// The job when the output was read.
    pub job: BackgroundJob,
    /// Where the text starts in the output.
    pub offset: u64,
    /// Offset to read on from.
    pub next_offset: u64,
    /// The text.
    pub text: String,
}

impl BackgroundJobOutput {
    /// Whether the job ended and all its output was read.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        !self.job.is_running() && self.next_offset >= self.job.output_bytes
    }
}

/// Result of asking to stop a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundJobStop {
    /// The job afterwards.
    pub job: BackgroundJob,
    /// Whether a person's request ended it, or what was left of it, and all its processes; `false`
    /// when it had already ended without leaving any, or
    /// [something of it still runs](BackgroundJob::can_stop).
    pub stopped: bool,
}

/// Seeing and stopping a session's background jobs.
///
/// Every operation is bounded, and none counts as the session's agent having seen a job: its
/// exit is still reported to the session.
pub trait BackgroundJobApplication: Sync {
    /// List the session's running and recently ended jobs.
    /// # Errors
    /// Rejects unavailable sessions or incompatible caller authority. A plugin that does not
    /// answer is named in the list instead.
    fn list_background_jobs(
        &self,
        session_id: SessionId,
    ) -> impl Future<Output = Result<BackgroundJobList, SessionApplicationFailure>> + Send;

    /// Read part of a job's output.
    /// # Errors
    /// Rejects unavailable sessions, incompatible caller authority, and jobs the session does
    /// not have; fails when the owning plugin does not answer.
    fn read_background_job(
        &self,
        request: BackgroundJobReadRequest,
    ) -> impl Future<Output = Result<BackgroundJobOutput, SessionApplicationFailure>> + Send;

    /// Stop a job for the user. The session's agent is told that the user did it. Dropping the
    /// operation does not take the request back.
    /// # Errors
    /// As [`read_background_job`](Self::read_background_job). A failure does not prove that the
    /// job still runs.
    fn stop_background_job(
        &self,
        session_id: SessionId,
        job: BackgroundJobRef,
    ) -> impl Future<Output = Result<BackgroundJobStop, SessionApplicationFailure>> + Send;

    /// Let the session's turn end while the job runs on.
    /// # Errors
    /// Rejects unavailable sessions, incompatible caller authority, and jobs that no longer run
    /// or that this daemon does not follow.
    fn leave_background_job_running(
        &self,
        session_id: SessionId,
        job: BackgroundJobRef,
    ) -> impl Future<Output = Result<(), SessionApplicationFailure>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(state: BackgroundJobState) -> BackgroundJob {
        BackgroundJob {
            job: BackgroundJobRef {
                plugin_id: "bcode.shell".to_owned(),
                job_id: "job-1".to_owned(),
            },
            command: "cargo build".to_owned(),
            state,
            holds_turn: true,
            started_at_ms: 1,
            runtime_ms: None,
            exit_code: None,
            signal: None,
            stop_cause: None,
            remaining_processes: 0,
            error: None,
            output_bytes: 10,
            output_truncated: false,
        }
    }

    #[test]
    fn states_say_who_or_what_ended_the_job() {
        let mut running = job(BackgroundJobState::Running);
        assert_eq!(running.state_text(), "running");
        running.holds_turn = false;
        assert_eq!(running.state_text(), "running beside the turn");
        running.stop_cause = Some(BackgroundJobStopCause::User);
        assert_eq!(running.state_text(), "stopping");
        let mut ended = job(BackgroundJobState::Exited);
        ended.signal = Some(15);
        assert_eq!(ended.state_text(), "killed by signal 15");
        ended.stop_cause = Some(BackgroundJobStopCause::User);
        assert_eq!(ended.state_text(), "stopped by user");
        assert!(!ended.can_stop());
        ended.remaining_processes = 2;
        assert_eq!(ended.state_text(), "stopped by user, 2 processes still run");
        assert!(ended.can_stop());
        ended.stop_cause = None;
        ended.remaining_processes = 1;
        assert_eq!(
            ended.state_text(),
            "killed by signal 15, 1 process still runs"
        );
        let mut failed = job(BackgroundJobState::Exited);
        failed.exit_code = Some(101);
        assert_eq!(failed.state_text(), "exited 101");
        failed.stop_cause = Some(BackgroundJobStopCause::TimeLimit);
        assert_eq!(failed.state_text(), "timed out");
    }

    #[test]
    fn run_times_are_short() {
        let mut job = job(BackgroundJobState::Running);
        assert_eq!(job.runtime_text(), None);
        for (seconds, text) in [(0, "0s"), (59, "59s"), (187, "3m 07s"), (3_725, "1h 02m")] {
            job.runtime_ms = Some(seconds * 1000);
            assert_eq!(job.runtime_text().as_deref(), Some(text));
        }
    }

    #[test]
    fn progress_of_a_running_job_is_not_a_change_of_state() {
        let list = |job: BackgroundJob| BackgroundJobList {
            jobs: vec![job],
            ..BackgroundJobList::default()
        };
        let before = list(job(BackgroundJobState::Running));
        let mut later = job(BackgroundJobState::Running);
        later.runtime_ms = Some(5);
        later.output_bytes = 99;
        assert!(before.same_states(&list(later.clone())));
        later.holds_turn = false;
        assert!(!before.same_states(&list(later)));
        assert!(!before.same_states(&list(job(BackgroundJobState::Exited))));
    }

    #[test]
    fn a_waiting_status_names_background_jobs() {
        for count in [1, 2] {
            let status = format!("{TURN_WAITING_PREFIX}{}", background_jobs_text(count));
            assert!(waits_for_background_jobs(&status), "{status}");
        }
        assert!(waits_for_background_jobs(
            "waiting for 1 delegated child, 2 background jobs"
        ));
        assert!(!waits_for_background_jobs("waiting for 1 delegated child"));
        assert!(!waits_for_background_jobs("running tool: background job"));
    }

    #[test]
    fn output_is_complete_only_after_the_end() {
        let mut output = BackgroundJobOutput {
            job: job(BackgroundJobState::Running),
            offset: 0,
            next_offset: 10,
            text: String::new(),
        };
        assert!(!output.is_complete());
        output.job.state = BackgroundJobState::Exited;
        assert!(output.is_complete());
        output.next_offset = 9;
        assert!(!output.is_complete());
    }
}
