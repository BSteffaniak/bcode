//! What came of a session's work last, from a bounded window of its newest events.
//!
//! Bcode's own turns and those of a harness are recorded as different events. Here they become one
//! answer: when the session last did something, what its agent said, and how its last turn ended.
//! The window is read newest first and only as far as needed. Nothing is replayed.

use crate::db::{SessionDb, SessionDbResult};
use crate::db_row::{optional_string, required_non_negative_u64};
use bcode_harness_models::{
    HARNESS_USAGE_LIMIT_DIAGNOSTIC, HarnessExecutionEvent, HarnessObservation,
    HarnessObservationKind, HarnessTerminalDisposition, HarnessToolWait, HarnessUsageLimit,
};
use bcode_session_models::{
    ExternalHarnessOperationRecord, ExternalHarnessRequestKind, MAX_SESSION_GLANCE_PREVIEW_BYTES,
    ModelTurnOutcome, SessionEvent, SessionEventKind, SessionGlanceOutcome, SessionGlanceWork,
    bounded_preview_text, persisted_session_event_kind_name,
};
use switchy::database::query::{FilterableQuery as _, SortDirection};

/// The newest events whose kinds are looked at.
const WINDOW: usize = 512;
/// How many of them are read at a time.
const PAGE: usize = 16;
/// How many of them are read at most.
const MOST_READ: usize = 160;

/// Events that record no work. A session on which only these happen is silent.
const NO_WORK: [&str; 16] = [
    // What a harness operation is about tells only its content.
    "external_harness_operation",
    "external_backend_bound",
    "client_attached",
    "client_detached",
    "trace_event",
    "session_renamed",
    "automatic_title_updated",
    "milestone_evaluation_requested",
    "milestone_publication_requested",
    "milestone_published",
    "milestone_evaluation_completed",
    "request_context_observed",
    "model_changed",
    "agent_changed",
    "plugin_status_note",
    "working_directory_changed",
];

/// Events that tell what came of the work.
const TELLING: [&str; 8] = [
    "external_harness_operation",
    "model_turn_finished",
    "model_turn_started",
    "external_submission_accepted",
    "external_observation_recorded",
    "assistant_message",
    "assistant_response_segment",
    "positioned_assistant_response_segment",
];

fn bounded(text: &str) -> Option<String> {
    let (text, _) = bounded_preview_text(text, MAX_SESSION_GLANCE_PREVIEW_BYTES);
    (!text.is_empty()).then_some(text)
}

/// Scanning backwards must not revive an older wait after a clear.
#[derive(Default)]
enum ToolWait {
    #[default]
    Unseen,
    Cleared,
    Pending(HarnessToolWait),
}

/// What the events seen so far tell, newest first.
#[derive(Default)]
struct Scan {
    work: SessionGlanceWork,
    tool_wait: ToolWait,
    model: Option<String>,
    /// A harness said something as a turn's result, which alone does not tell how it ended.
    has_result: bool,
    /// The newest diagnostic that a harness gave after its turn ended, which may say why it failed.
    diagnostic: Option<(bool, String)>,
    /// A usage limit that a harness reported in the last turn, with its end.
    limit: Option<HarnessUsageLimit>,
    /// The beginning of the last turn was reached.
    turn_began: bool,
    /// A harness does the work here.
    external: bool,
}

impl Scan {
    /// Whether older events could still add something.
    const fn is_done(&self) -> bool {
        let explained = !matches!(
            self.work.outcome,
            None | Some(
                SessionGlanceOutcome::Failed { reason: None }
                    | SessionGlanceOutcome::UsageLimit { reason: None, .. }
            )
        );
        (explained || self.turn_began)
            && (self.work.last_text.is_some() || (self.external && self.turn_began))
            && (self.model.is_some() || !self.external)
    }

    fn active_at(&mut self, at_ms: u64) {
        self.work.last_activity_ms = self.work.last_activity_ms.max(Some(at_ms));
    }

    fn say(&mut self, text: &str) {
        if !(self.external && self.turn_began) && self.work.last_text.is_none() {
            self.work.last_text = bounded(text);
        }
    }

    fn end(&mut self, outcome: SessionGlanceOutcome) {
        if self.work.outcome.is_none() && !self.turn_began {
            self.work.outcome = Some(outcome);
        }
    }

    fn begin(&mut self) {
        self.end(if self.has_result {
            SessionGlanceOutcome::Completed
        } else {
            SessionGlanceOutcome::Unfinished
        });
        self.turn_began = true;
    }

    /// Take in one event. Returns whether it tells of work.
    fn see(&mut self, kind: &SessionEventKind) -> bool {
        match kind {
            SessionEventKind::ModelTurnFinished {
                outcome, message, ..
            } => self.end(match outcome {
                ModelTurnOutcome::Completed => SessionGlanceOutcome::Completed,
                ModelTurnOutcome::Cancelled => SessionGlanceOutcome::Interrupted,
                ModelTurnOutcome::Error
                | ModelTurnOutcome::IdleTimeout
                | ModelTurnOutcome::ToolRoundLimitReached
                | ModelTurnOutcome::ProviderUnavailable => SessionGlanceOutcome::Failed {
                    reason: message.as_deref().and_then(bounded),
                },
            }),
            // What the user says begins no turn by itself: it may steer one that runs, or be
            // imported from elsewhere.
            SessionEventKind::ModelTurnStarted { .. } => self.begin(),
            SessionEventKind::ExternalSubmissionAccepted { .. } => {
                self.external = true;
                self.begin();
            }
            SessionEventKind::AssistantMessage { text }
            | SessionEventKind::AssistantResponseSegment { text, .. }
            | SessionEventKind::PositionedAssistantResponseSegment { text, .. } => self.say(text),
            SessionEventKind::ExternalObservationRecorded { observation, .. } => {
                self.external = true;
                self.see_external(observation);
            }
            SessionEventKind::ExternalHarnessOperation { operation } => {
                self.external = true;
                match &operation.record {
                    ExternalHarnessOperationRecord::DeliveryClaimed { request } => {
                        match &request.kind {
                            ExternalHarnessRequestKind::Submit { .. } => self.begin(),
                            ExternalHarnessRequestKind::Respond { .. } => {}
                            _ => return false,
                        }
                    }
                    ExternalHarnessOperationRecord::ObservationPage { page, .. }
                        if !page.observations.is_empty() =>
                    {
                        for observation in page.observations.iter().rev() {
                            self.see_external(observation);
                        }
                    }
                    _ => return false,
                }
            }
            _ => return false,
        }
        true
    }

    fn see_external(&mut self, observation: &HarnessObservation) {
        match &observation.kind {
            HarnessObservationKind::Text { text, .. } => self.say(text),
            // A newer tool step supersedes commentary while the harness is working.
            // Neither its arguments nor its output belong in a public preview.
            HarnessObservationKind::Tool { name, .. }
                if self.work.outcome.is_none() && !self.has_result =>
            {
                self.say(&format!("Tool: {name}"));
            }
            HarnessObservationKind::Result { text } => {
                self.has_result = true;
                self.say(text);
                self.explain(text);
            }
            HarnessObservationKind::Usage { model, .. } if self.model.is_none() => {
                self.model.clone_from(model);
            }
            HarnessObservationKind::Execution {
                event:
                    HarnessExecutionEvent::SubmissionTerminal {
                        disposition,
                        output,
                        ..
                    },
            } => {
                self.dispose(*disposition);
                if let Some(output) = output {
                    self.explain(output);
                }
            }
            HarnessObservationKind::NativeTurnTerminal { disposition, .. } => {
                self.dispose(*disposition);
            }
            HarnessObservationKind::SubmissionResultObserved { is_error: true, .. } => {
                self.dispose(HarnessTerminalDisposition::Failed);
            }
            HarnessObservationKind::Diagnostic { code, message } if !self.turn_began => {
                let limited = code == HARNESS_USAGE_LIMIT_DIAGNOSTIC;
                if self.work.outcome.is_some() {
                    self.diagnose(limited, message);
                } else if limited || self.diagnostic.is_none() {
                    self.diagnostic = Some((limited, message.clone()));
                }
            }
            kind @ HarnessObservationKind::Vendor { namespace, detail } if !self.turn_began => {
                if matches!(self.tool_wait, ToolWait::Unseen)
                    && self.work.outcome.is_none()
                    && namespace == bcode_harness_models::NATIVE_TOOL_WAIT_NAMESPACE
                {
                    self.tool_wait = serde_json::from_value::<HarnessToolWait>(detail.clone())
                        .ok()
                        .filter(|wait| {
                            !wait.tool.is_empty()
                                && wait.tool.len() <= bcode_harness_models::MAX_HARNESS_ID_BYTES
                                && !wait.tool.chars().any(char::is_control)
                        })
                        .map_or(ToolWait::Cleared, ToolWait::Pending);
                }
                if let Some(limit) = HarnessUsageLimit::from_observation(kind) {
                    self.limit = Some(limit);
                    self.limited();
                }
            }
            _ => {}
        }
    }

    /// Take a failed turn for one that a reported usage limit ended.
    fn limited(&mut self) {
        let Some(limit) = self.limit.as_ref().map(|limit| limit.resets_at_ms) else {
            return;
        };
        match &mut self.work.outcome {
            Some(SessionGlanceOutcome::Failed { reason }) => {
                let reason = reason.take();
                self.work.outcome = Some(SessionGlanceOutcome::UsageLimit {
                    reason,
                    until_ms: limit,
                    goes_on: false,
                });
            }
            Some(SessionGlanceOutcome::UsageLimit { until_ms, .. }) => {
                *until_ms = until_ms.or(limit);
            }
            _ => {}
        }
    }

    fn dispose(&mut self, disposition: HarnessTerminalDisposition) {
        self.end(match disposition {
            HarnessTerminalDisposition::Completed => SessionGlanceOutcome::Completed,
            HarnessTerminalDisposition::Interrupted => SessionGlanceOutcome::Interrupted,
            HarnessTerminalDisposition::Failed => SessionGlanceOutcome::Failed { reason: None },
        });
        if let Some((limited, message)) = self.diagnostic.take() {
            self.diagnose(limited, &message);
        }
        self.limited();
    }

    /// Say with a harness's diagnostic why the turn failed, if it did.
    fn diagnose(&mut self, limited: bool, message: &str) {
        if limited
            && !self.turn_began
            && matches!(self.work.outcome, Some(SessionGlanceOutcome::Failed { .. }))
        {
            self.work.outcome = Some(SessionGlanceOutcome::UsageLimit {
                reason: bounded(message),
                until_ms: None,
                goes_on: false,
            });
        }
        self.explain(message);
    }

    /// Say why the turn failed, unless that is known already.
    fn explain(&mut self, text: &str) {
        if !self.turn_began
            && let Some(
                SessionGlanceOutcome::Failed {
                    reason: reason @ None,
                }
                | SessionGlanceOutcome::UsageLimit {
                    reason: reason @ None,
                    ..
                },
            ) = &mut self.work.outcome
        {
            *reason = bounded(text);
        }
    }

    /// What it all comes to, when no older event is read. `whole` when there is none.
    fn finish(mut self, whole: bool) -> (SessionGlanceWork, Option<String>) {
        let spoke = self.external || self.work.last_text.is_some();
        if self.has_result || (spoke && !whole) {
            // The turn began before the events that were read.
            self.begin();
        }
        if let ToolWait::Pending(wait) = self.tool_wait {
            self.work.tool_wait = Some(wait);
        }
        (self.work, self.model)
    }
}

/// The harness instance that a recorded operation belongs to.
fn instance_of(record: &ExternalHarnessOperationRecord) -> Option<String> {
    match record {
        ExternalHarnessOperationRecord::Configured { instance, .. }
        | ExternalHarnessOperationRecord::ObservationPage { instance, .. } => {
            Some(instance.instance_id.clone())
        }
        ExternalHarnessOperationRecord::DeliveryClaimed { request }
        | ExternalHarnessOperationRecord::DeliveryCompleted { request, .. } => {
            Some(request.instance.instance_id.clone())
        }
        _ => None,
    }
}

/// The work of a session whose events are all in memory.
pub fn from_events(events: &[SessionEvent]) -> SessionGlanceWork {
    let mut scan = Scan::default();
    for event in events.iter().rev().take(WINDOW) {
        if scan.work.last_activity_ms.is_none()
            && !NO_WORK.contains(&persisted_session_event_kind_name(&event.kind))
        {
            scan.work.last_activity_ms = Some(event.timestamp_ms);
        }
        if !scan.is_done() && scan.see(&event.kind) {
            scan.active_at(event.timestamp_ms);
        }
    }
    scan.finish(events.len() <= WINDOW).0
}

impl SessionDb {
    /// Read what came of the session's work last, and the model that its harness reported.
    ///
    /// # Errors
    /// Fails when the newest events cannot be read.
    pub(crate) async fn glance_work(&self) -> SessionDbResult<(SessionGlanceWork, Option<String>)> {
        let database = self.database();
        let newest = database
            .select("events")
            .columns(&["event_seq", "event_type", "created_at_ms"])
            .sort("event_seq", SortDirection::Desc)
            .limit(WINDOW)
            .execute(database)
            .await?;
        let mut scan = Scan::default();
        let mut telling = Vec::new();
        for row in &newest {
            let Some(kind) = optional_string(row, "event_type") else {
                continue;
            };
            if scan.work.last_activity_ms.is_none() && !NO_WORK.contains(&&*kind) {
                scan.work.last_activity_ms = required_non_negative_u64(row, "created_at_ms").ok();
            }
            if telling.len() < MOST_READ && TELLING.contains(&&*kind) {
                telling.push(required_non_negative_u64(row, "event_seq")?);
            }
        }
        for page in telling.chunks(PAGE) {
            if scan.is_done() {
                break;
            }
            let (Some(&last), Some(&first)) = (page.first(), page.last()) else {
                break;
            };
            let sequences: Vec<_> = page
                .iter()
                .map(|sequence| crate::db_event_store::seq_to_value(*sequence))
                .collect();
            let rows = database
                .select("events")
                .columns(&["event_seq", "payload"])
                .where_gte("event_seq", crate::db_event_store::seq_to_value(first))
                .where_lte("event_seq", crate::db_event_store::seq_to_value(last))
                .where_in("event_seq", sequences)
                .sort("event_seq", SortDirection::Desc)
                .execute(database)
                .await?;
            for row in &rows {
                let event = crate::db_event_store::strict_event_from_row(row, self.session_id())?;
                if scan.see(&event.kind) {
                    scan.active_at(event.timestamp_ms);
                }
            }
        }
        if scan.external
            && let Some(event) = self.external_backend_binding().await?
        {
            scan.work.harness = match event.kind {
                SessionEventKind::ExternalBackendBound { binding, .. } => Some(binding.instance_id),
                SessionEventKind::ExternalHarnessOperation { operation } => {
                    instance_of(&operation.record)
                }
                _ => None,
            };
        }
        Ok(scan.finish(newest.len() < WINDOW && telling.len() < MOST_READ))
    }
}

#[cfg(test)]
#[path = "glance_work_tests.rs"]
mod tests;
