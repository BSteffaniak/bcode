//! A guide written by child agents, on the review screen (see `docs/code-review-guide.md`).
//!
//! * **Starting.** `f` in the guide panel (or "Guide: fan out the walkthrough" in the palette)
//!   starts a fan-out the reviewer asked for, so it is not a tool call and does not prompt; the
//!   assistant starts one with `bcode.code-review.guide_fan_out`, which Bcode's permission rules
//!   ask about unless allowed. The app plans the review, and above `confirm_above_tokens` asks
//!   the reviewer to confirm the estimate (children × tokens × the model's price) first.
//! * **Running.** The app starts the guide version (for a stack split by layer, a stack guide
//!   and one layer guide per layer), records the areas in the
//!   version's fan-out progress, and creates one child session of the assistant's conversation
//!   per area with the conversation's model and effort, bound to the review with an `Area`
//!   grant (`Generate` on its own layer guide), at most `max_parallel` at once; the rest wait.
//!   Children are followed like AI cards, so their tokens and permission requests show in the
//!   panel and the guide card (the feed keys answer a child's request from the guide).
//! * **Finishing.** When every area is written, the conversation is asked to synthesize the
//!   guide from the areas (reusing their citation ids); at `deep` depth a verifier child then
//!   records claim checks, and sections with unsupported claims are handed back for a refresh.
//!   When an area ends unwritten the run stops short of synthesis and the version is marked
//!   incomplete, naming what is missing: Resume writes the missing areas, and the reviewer may
//!   instead continue without them, which synthesizes from what exists and keeps the version
//!   incomplete.
//! * **Token cap.** There is none unless `budget_tokens` is configured. A configured cap counts
//!   the children's uncached input and output; once reached, no new area (or synthesis) starts,
//!   queued areas stay queued, and the run pauses with the version incomplete until it is
//!   resumed, which raises the cap by the configured amount.
//! * **Stopping and resuming.** Stopping the conversation's turn (or `shift+x`) stops the
//!   conversation and every child, keeping what was written. The progress lives in the stored
//!   version, so after a stop or the app closing the panel offers "4/5 areas ready · Resume":
//!   children recorded running are adopted (followed until they end; an area one ends without
//!   writing gets a new child), missing areas are written again by new children, and then the
//!   guide is synthesized. A synthesis message that cannot be sent marks the run failed; the
//!   guide key retries it.

use super::ReviewSurface;
use super::guide::Prefer;
use crate::action::Action;
use crate::assistant::LinkRequest;
use crate::context::UiContext;
use crate::guide::fanout::{self, Estimate, FanOutView};
use crate::host::{ClientToolReply, ContextBlock, TurnRequest};
use crate::loader::Message;
use crate::services::ReviewServices;
use bcode_code_review::assistant::guide::{DeclaredContext, GuideStart, ScopeInput};
use bcode_code_review::assistant::{OpenReview, ReviewRef, ReviewTools};
use bcode_code_review::guide::config::StrategyChoice;
use bcode_code_review::guide::plan::GuidePlan;
use bcode_code_review::guide::write::OutlineInput;
use bcode_code_review_models::{
    BindReviewAssistantRequest, GenerationArea, GenerationState, GetGuideVersionRequest, GrantMode,
    GuideAreaStatus, GuideDepth, GuideGrant, GuideStatus, GuideStrategy, GuideVersion,
    ListGuideAreasRequest, ResolvedSource, ReviewAssistantBinding, ReviewSourceKind, Section,
    SectionKind, SectionState,
};
use bmux_tui_components::status_bar::StatusSeverity;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

/// Id of the stack guide's section that links each layer guide.
const LAYERS_SECTION: &str = "layers";

/// What a fan-out is asked to do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FanOutRequest {
    /// `None` follows the plan; otherwise the split forced.
    pub strategy: Option<GuideStrategy>,
    /// How deep; the configured depth when `None`.
    pub depth: Option<GuideDepth>,
    /// The reviewer's directions.
    pub directions: Option<String>,
    /// The guide's title.
    pub title: Option<String>,
    /// The template the guide, its layer guides and areas are written with (the configured
    /// one when `None`).
    pub template: Option<String>,
    /// Whether the reviewer started it (from the panel or the palette).
    pub user_started: bool,
}

/// A planned fan-out, before it starts.
#[derive(Debug, Clone)]
pub struct Prepared {
    stack_layers: Vec<ResolvedSource>,
    request: FanOutRequest,
    plan: GuidePlan,
    estimate: Estimate,
}

/// Where synthesis stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Synthesis {
    /// Not asked for: areas are still being written.
    Waiting,
    /// Asked for with the guide message of this ticket, whose turn has not ended.
    Asked { ticket: u64 },
    /// The synthesis message could not be sent ([`FanOutRun::synthesis_error`] says why); the
    /// guide key (or Resume) asks again.
    Failed,
    /// Done.
    Done,
}

/// Where the verifier pass stands.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verifier {
    /// None runs (or none is wanted yet).
    Idle,
    /// A verifier child is checking claims.
    Running(String),
    /// Done.
    Done,
}

/// A fan-out the app is running.
#[derive(Debug, Clone)]
pub struct FanOutRun {
    guide_id: String,
    version: u32,
    parent: String,
    strategy: GuideStrategy,
    depth: GuideDepth,
    directions: Option<String>,
    /// The template every child and the synthesis write with.
    template: Option<String>,
    generation: GenerationState,
    status: GuideStatus,
    synthesis: Synthesis,
    /// Why the synthesis message could not be sent, while [`Synthesis::Failed`].
    synthesis_error: Option<String>,
    verifier: Verifier,
    /// Whether the reviewer chose to synthesize without the areas not written.
    without_missing: bool,
}

/// Fan-out work that finished off the screen's thread.
#[derive(Debug)]
pub enum FanOutDone {
    /// The review was planned.
    Prepared(Result<Box<Prepared>, String>),
    /// The version was started and its areas recorded.
    Begun(Result<Box<FanOutRun>, String>),
    /// A child was created for `area_id` and its progress recorded.
    Spawned {
        /// The area.
        area_id: String,
        /// The progress after it, or why the child could not start.
        result: Result<(GenerationState, GuideStatus), String>,
    },
    /// The version's progress was written.
    Updated(Result<(GenerationState, GuideStatus), String>),
    /// The verifier child started, or why not.
    VerifierStarted(Result<String, String>),
    /// The verifier finished: the sections with unsupported claims.
    Verified(Result<Vec<String>, String>),
    /// Running areas were read from durable state: whether each one's result is written and
    /// whether its child is idle.
    Reconciled(Result<Vec<Durable>, String>),
}

/// What the live view says of running children: their tokens (by session), the areas whose
/// child was seen ending, and those of them that a rate limit or overload ended.
type Observed = (
    BTreeMap<String, fanout::LiveUsage>,
    Vec<(String, fanout::LiveUsage)>,
    BTreeSet<String>,
);

/// What durable state says of one running area.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Durable {
    /// The area.
    pub area_id: String,
    /// Its child session.
    pub session: String,
    /// Whether its result is written: its area row, or its layer guide, is complete.
    pub written: bool,
    /// Whether Bcode observes its child idle (`None` when that cannot be verified).
    pub idle: Option<bool>,
}

/// How often running areas are read from durable state, so an area whose child finished is
/// finished even when the live view of the child missed its turn ending.
pub const RECONCILE_EVERY: std::time::Duration = std::time::Duration::from_secs(10);
/// Idle observations in a row after which a child is taken to have ended (one could fall
/// between a turn being submitted and admitted).
const IDLE_OBSERVATIONS: u32 = 2;

/// The fan-out state of the review screen.
#[derive(Debug, Default)]
pub(super) struct FanOutUi {
    /// The fan-out running.
    run: Option<FanOutRun>,
    /// A planned fan-out waiting for the reviewer's confirmation.
    confirm: Option<Prepared>,
    /// Fan-out tasks in flight; the next step (and Resume) waits for every one.
    busy: usize,
    /// The assistant's conversation (the children's parent), once it has one.
    assistant: Option<String>,
    /// Whether the conversation's turn runs.
    assistant_working: bool,
    /// A `guide_fan_out` call waiting for its plan.
    reply: Option<oneshot::Sender<ClientToolReply>>,
    /// Children seen working, so an idle child counts as finished only after its turn ran.
    seen_working: BTreeSet<String>,
    /// Children a resumed fan-out adopted from the run the app closed on: one seen idle once
    /// observed has finished, and an area it did not write is queued for a new child.
    adopted: BTreeSet<String>,
    /// Tickets of guide messages whose turn ended, not looked at yet.
    settled: BTreeSet<u64>,
    /// When running areas are next read from durable state.
    reconcile_at: Option<std::time::Instant>,
    /// How often running areas are read from durable state ([`RECONCILE_EVERY`] unless set).
    reconcile_every: Option<std::time::Duration>,
    /// Idle observations in a row, by child session.
    idle_streak: BTreeMap<String, u32>,
    /// How the run backs off while the model provider is rate limited or overloaded.
    backoff: fanout::Backoff,
    /// Changes whenever what the fan-out shows changes.
    pub(super) revision: u64,
}

impl ReviewSurface {
    /// Tell the screen the assistant's conversation and whether its turn runs.
    pub fn set_assistant(&mut self, session: Option<&str>, working: bool, host: &UiContext) {
        let fan = &mut self.guide.fan_out;
        let ended = fan.assistant_working
            && !working
            && fan.assistant.as_deref() == session
            && session.is_some();
        if fan.assistant.as_deref() != session {
            fan.assistant = session.map(str::to_owned);
        }
        fan.assistant_working = working;
        if ended && let Some(session) = session {
            self.complete_pages(session, host);
        }
    }

    /// Tell the screen the guide messages (by ticket) whose turn ended.
    pub fn guide_messages_settled(&mut self, tickets: Vec<u64>) {
        let fan = &mut self.guide.fan_out;
        fan.settled.extend(tickets);
        // Only the synthesis asked now is waited on.
        let waited = match fan.run.as_ref().map(|run| &run.synthesis) {
            Some(Synthesis::Asked { ticket }) => Some(*ticket),
            _ => None,
        };
        fan.settled.retain(|ticket| Some(*ticket) == waited);
    }

    /// Tell the screen the guide messages (by ticket) that could not be sent, with why: a
    /// synthesis message among them marks the run's synthesis failed, to retry.
    pub fn guide_messages_failed(&mut self, failed: Vec<(u64, String)>) {
        let Some(run) = self.guide.fan_out.run.as_mut() else {
            return;
        };
        let Synthesis::Asked { ticket } = run.synthesis else {
            return;
        };
        let Some((_, error)) = failed.into_iter().find(|(failed, _)| *failed == ticket) else {
            return;
        };
        run.synthesis = Synthesis::Failed;
        run.synthesis_error = Some(error.clone());
        let key = self
            .action_keys
            .get("guide_fan_out")
            .cloned()
            .unwrap_or_else(|| "the guide's fan-out key".to_owned());
        self.set_status(
            format!("could not ask the assistant to synthesize the guide: {error}; {key} retries"),
            StatusSeverity::Error,
        );
        self.bump_fan_out();
    }

    /// The children of the fan-out running (to follow like AI cards).
    pub(super) fn fan_out_sessions(&self) -> Vec<String> {
        let Some(run) = self.guide.fan_out.run.as_ref() else {
            return Vec::new();
        };
        run.generation
            .areas
            .iter()
            .filter(|area| area.status == GuideAreaStatus::Running)
            .filter_map(|area| area.session_id.clone())
            .chain(match &run.verifier {
                Verifier::Running(session) => Some(session.clone()),
                _ => None,
            })
            .collect()
    }

    /// What the fan-out shows it does now (`combining areas`, a failed synthesis), if any.
    #[must_use]
    pub fn fan_out_phase(&self) -> Option<String> {
        self.fan_out_view()?.phase
    }

    /// Whether a fan-out runs.
    #[must_use]
    pub const fn fan_out_running(&self) -> bool {
        self.guide.fan_out.run.is_some()
    }

    const fn bump_fan_out(&mut self) {
        self.guide.fan_out.revision = self.guide.fan_out.revision.wrapping_add(1);
        self.guide.state.bump();
    }

    // ----------------------------------------------------------------------------------------
    // Starting
    // ----------------------------------------------------------------------------------------

    /// `f` in the guide panel or the palette: confirm a fan-out waiting for it, resume the
    /// guide's unfinished fan-out, or start one.
    pub(super) fn guide_fan_out_key(&mut self, host: &UiContext) -> Action {
        if self.guide.fan_out.confirm.is_some() {
            self.confirm_fan_out(host);
        } else if let Some(run) = self
            .guide
            .fan_out
            .run
            .clone()
            .filter(|run| run.synthesis == Synthesis::Failed)
        {
            self.retry_synthesis(&run, host);
        } else if self.fan_out_resumable() {
            self.resume_fan_out(host);
        } else if self.guide.fan_out.run.is_some() {
            self.set_status("child agents are writing the guide", StatusSeverity::Info);
        } else {
            // The reviewer asked for child agents: fan out even where one writer would do.
            self.start_fan_out(
                FanOutRequest {
                    strategy: None,
                    user_started: true,
                    ..FanOutRequest::default()
                },
                None,
                host,
            );
        }
        Action::Redraw
    }

    /// `guide_fan_out`: start a fan-out for the assistant; `reply` is answered once it starts
    /// or the reviewer is asked to confirm it.
    pub fn assistant_guide_fan_out(
        &mut self,
        arguments: &crate::assistant::actions::GuideFanOutArguments,
        reply: oneshot::Sender<ClientToolReply>,
        host: &UiContext,
    ) {
        let strategy = match arguments.strategy.as_deref().map(str::trim) {
            None | Some("" | "auto") => None,
            Some("per_layer") => Some(GuideStrategy::PerLayer),
            Some("areas") => Some(GuideStrategy::Areas),
            Some(other) => {
                let _ = reply.send(ClientToolReply::Failed {
                    code: "invalid_arguments".to_owned(),
                    message: format!("unknown strategy {other:?}; use auto, per_layer or areas"),
                });
                return;
            }
        };
        self.start_fan_out(
            FanOutRequest {
                strategy,
                depth: arguments.depth,
                directions: arguments.directions.clone(),
                title: arguments.title.clone(),
                template: arguments
                    .template
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned),
                user_started: false,
            },
            Some(reply),
            host,
        );
    }

    /// Plan a fan-out of the review (off the screen's thread).
    fn start_fan_out(
        &mut self,
        request: FanOutRequest,
        reply: Option<oneshot::Sender<ClientToolReply>>,
        host: &UiContext,
    ) {
        let refuse = |reply: Option<oneshot::Sender<ClientToolReply>>, message: &str| {
            if let Some(reply) = reply {
                let _ = reply.send(ClientToolReply::Failed {
                    code: "not_available".to_owned(),
                    message: message.to_owned(),
                });
            }
        };
        if self.guide.fan_out.run.is_some() || self.guide.fan_out.busy > 0 {
            let message = "child agents are already writing the guide";
            self.set_status(message, StatusSeverity::Info);
            refuse(reply, message);
            return;
        }
        let Some(parent) = self.guide.fan_out.assistant.clone() else {
            let message =
                "open the review assistant first: child agents are children of its conversation";
            self.set_status(message, StatusSeverity::Warning);
            refuse(reply, message);
            return;
        };
        if let Some(earlier) = self.guide.fan_out.reply.take() {
            refuse(Some(earlier), "a later fan-out replaced this one");
        }
        self.guide.fan_out.reply = reply;
        self.guide.fan_out.confirm = None;
        self.guide.fan_out.busy += 1;
        // The conversation starts and synthesizes the versions it fans out, not what an earlier
        // request granted it.
        self.set_guide_grant(None);
        let repo = self.note_scope().repo_path;
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        // A stack walkthrough plans over every layer, with the revision pairs the document
        // holds, in stack order, whichever layer is on screen. A combined view and a
        // selected-commit series are not expanded.
        let stack_layers: Vec<_> = self
            .review
            .iter()
            .flat_map(|r| r.doc.groups())
            .filter(|g| {
                !g.alternate
                    && !g.loading
                    && self.sources.iter().any(|s| {
                        s.included
                            && s.id == g.source.source_id
                            && matches!(s.kind, ReviewSourceKind::StackLayer { .. })
                    })
            })
            .map(|g| g.source.clone())
            .collect();
        host.spawn(Box::pin(async move {
            let result = prepare(&services, repo, parent, request, stack_layers)
                .await
                .map(Box::new);
            inbox.push(Message::GuideFanOut(Box::new(FanOutDone::Prepared(result))));
        }));
        self.set_status("planning the fan-out…", StatusSeverity::Info);
    }

    /// The reviewer confirmed the fan-out waiting for it.
    fn confirm_fan_out(&mut self, host: &UiContext) {
        if let Some(prepared) = self.guide.fan_out.confirm.take() {
            self.bump_fan_out();
            self.begin_fan_out(prepared, host);
        }
    }

    /// `esc` on a fan-out waiting for confirmation: drop it. Returns whether one waited.
    pub(super) fn decline_fan_out(&mut self) -> bool {
        if self.guide.fan_out.confirm.take().is_none() {
            return false;
        }
        self.bump_fan_out();
        self.set_status("fan-out not started", StatusSeverity::Info);
        true
    }

    /// Start the version of a planned fan-out and record its areas.
    fn begin_fan_out(&mut self, prepared: Prepared, host: &UiContext) {
        let Some(parent) = self.guide.fan_out.assistant.clone() else {
            return;
        };
        self.guide.fan_out.busy += 1;
        let repo = self.note_scope().repo_path;
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        host.spawn(Box::pin(async move {
            let result = begin(&services, repo, parent, prepared).await.map(Box::new);
            inbox.push(Message::GuideFanOut(Box::new(FanOutDone::Begun(result))));
        }));
    }

    // ----------------------------------------------------------------------------------------
    // Finished work
    // ----------------------------------------------------------------------------------------

    /// Apply finished fan-out work.
    pub(super) fn fan_out_done(&mut self, done: FanOutDone, host: &UiContext) {
        self.guide.fan_out.busy = self.guide.fan_out.busy.saturating_sub(1);
        match done {
            FanOutDone::Prepared(result) => self.fan_out_prepared(result, host),
            FanOutDone::Begun(result) => match result {
                Ok(run) => {
                    let count = run.generation.areas.len();
                    self.guide.prefer = Some(Prefer::Guide(run.guide_id.clone()));
                    self.guide.view = None;
                    self.guide.reveal = true;
                    self.guide.state.engaged = true;
                    self.guide.fan_out.reset_driving();
                    self.guide.fan_out.run = Some(*run);
                    self.reload_guide();
                    if self.panels.guide_fits() && !self.panels.guide_open() {
                        self.panels.show_guide();
                        self.persist_panels();
                    }
                    self.answer_fan_out(Ok(format!(
                        "started: {count} child agents write the guide's areas; you will be asked \
                         to synthesize it when they are done"
                    )));
                    self.set_status(
                        format!("fanning out to {count} child agents"),
                        StatusSeverity::Info,
                    );
                }
                Err(error) => {
                    self.answer_fan_out(Err(error.clone()));
                    self.set_status(
                        format!("could not fan out: {error}"),
                        StatusSeverity::Warning,
                    );
                }
            },
            FanOutDone::Spawned { area_id, result } => {
                if let Err(error) = &result {
                    self.set_status(
                        format!("could not start the child for {area_id}: {error}"),
                        StatusSeverity::Warning,
                    );
                }
                self.fan_out_updated(result.map_err(|error| (area_id, error)));
            }
            FanOutDone::Updated(result) => {
                self.fan_out_updated(result.map_err(|error| (String::new(), error)));
            }
            FanOutDone::VerifierStarted(result) => {
                if let Some(run) = self.guide.fan_out.run.as_mut() {
                    match result {
                        Ok(session) => run.verifier = Verifier::Running(session),
                        Err(error) => {
                            run.verifier = Verifier::Done;
                            self.set_status(
                                format!("could not start the verifier: {error}"),
                                StatusSeverity::Warning,
                            );
                        }
                    }
                }
                self.reload_guide();
            }
            FanOutDone::Verified(result) => self.fan_out_verified(result),
            FanOutDone::Reconciled(result) => self.fan_out_reconciled(result, host),
        }
        self.bump_fan_out();
    }

    fn fan_out_prepared(&mut self, result: Result<Box<Prepared>, String>, host: &UiContext) {
        let prepared = match result {
            Ok(prepared) => *prepared,
            Err(error) => {
                self.answer_fan_out(Err(error.clone()));
                self.set_status(
                    format!("could not plan the fan-out: {error}"),
                    StatusSeverity::Warning,
                );
                return;
            }
        };
        if prepared.plan.areas.is_empty() {
            let message = format!(
                "the plan needs one writer, not a fan-out ({}); write the guide directly",
                prepared.plan.reason
            );
            self.answer_fan_out(Err(message.clone()));
            self.set_status(message, StatusSeverity::Info);
            if prepared.request.user_started {
                self.walk_me_through(true);
            }
            return;
        }
        if prepared.plan.estimate.needs_confirmation {
            let text = prepared.estimate.text();
            self.answer_fan_out(Ok(format!(
                "the user is asked to confirm the fan-out ({text}); it starts once they do"
            )));
            self.guide.fan_out.confirm = Some(prepared);
            if !self.panels.guide_open() && self.panels.guide_fits() {
                self.panels.show_guide();
                self.persist_panels();
            }
            self.set_status(
                format!("{text}: confirm in the guide"),
                StatusSeverity::Info,
            );
            return;
        }
        self.begin_fan_out(prepared, host);
    }

    /// Answer the waiting `guide_fan_out` call, when one waits.
    fn answer_fan_out(&mut self, result: Result<String, String>) {
        if let Some(reply) = self.guide.fan_out.reply.take() {
            let _ = reply.send(match result {
                Ok(done) => {
                    ClientToolReply::Completed(serde_json::json!({"done": done}).to_string())
                }
                Err(message) => ClientToolReply::Failed {
                    code: "fan_out_failed".to_owned(),
                    message,
                },
            });
        }
    }

    fn fan_out_updated(
        &mut self,
        result: Result<(GenerationState, GuideStatus), (String, String)>,
    ) {
        let Some(run) = self.guide.fan_out.run.as_mut() else {
            // A run that ended (stopped, or incomplete) still shows what it wrote last.
            if let Err((_, error)) = result {
                self.set_status(
                    format!("could not record the fan-out's progress: {error}"),
                    StatusSeverity::Warning,
                );
            }
            self.reload_guide();
            return;
        };
        match result {
            Ok((generation, status)) => {
                let written = generation
                    .complete()
                    .saturating_sub(run.generation.complete());
                for _ in 0..written {
                    self.guide.fan_out.backoff.written();
                }
                run.generation = generation;
                run.status = status;
            }
            Err((area_id, error)) => {
                if let Some(area) = run.generation.area_mut(&area_id) {
                    area.status = GuideAreaStatus::Failed;
                    area.message = Some(error);
                } else {
                    self.set_status(
                        format!("could not record the fan-out's progress: {error}"),
                        StatusSeverity::Warning,
                    );
                }
            }
        }
        self.reload_guide();
    }

    fn fan_out_verified(&mut self, result: Result<Vec<String>, String>) {
        let Some(run) = self.guide.fan_out.run.take() else {
            return;
        };
        match result {
            Ok(sections) if sections.is_empty() => {
                self.set_status(
                    "the verifier found every claim supported",
                    StatusSeverity::Success,
                );
            }
            Ok(sections) => {
                let grant = GuideGrant {
                    guide_id: run.guide_id.clone(),
                    version: Some(run.version),
                    mode: GrantMode::Refresh {
                        section_ids: sections.clone(),
                    },
                };
                self.link.requests.push(LinkRequest::GuideMessage {
                    text: fanout::refresh_prompt(&sections),
                    grant: Some(grant),
                    context: Vec::new(),
                    ticket: Some(crate::assistant::next_guide_ticket()),
                });
                self.set_status(
                    format!(
                        "the verifier found unsupported claims in {} section{}: asked the \
                         assistant to fix them",
                        sections.len(),
                        if sections.len() == 1 { "" } else { "s" }
                    ),
                    StatusSeverity::Info,
                );
            }
            Err(error) => self.set_status(
                format!("could not read the verifier's checks: {error}"),
                StatusSeverity::Warning,
            ),
        }
        self.reload_guide();
    }

    // ----------------------------------------------------------------------------------------
    // Driving
    // ----------------------------------------------------------------------------------------

    /// Take the fan-out's next step: finish areas whose child ended, pause at a token cap, start
    /// queued areas, end incomplete when an area is missing, synthesize, verify. One step at a
    /// time; each writes the version.
    pub(super) fn pump_fan_out(&mut self, host: &UiContext) {
        if self.guide.fan_out.busy > 0 {
            return;
        }
        let Some(run) = self.guide.fan_out.run.clone() else {
            return;
        };
        let (live, finished, throttled) = self.observe_children(&run.generation);
        let tokens_changed = run.generation.areas.iter().any(|area| {
            area.session_id
                .as_ref()
                .and_then(|session| live.get(session))
                .is_some_and(|(tokens, usage)| {
                    let mut observed = area.clone();
                    fanout::observe_usage(&mut observed, *tokens, *usage);
                    observed != *area
                })
        });
        if tokens_changed && let Some(run) = self.guide.fan_out.run.as_mut() {
            for area in &mut run.generation.areas {
                if let Some((tokens, usage)) = area
                    .session_id
                    .as_ref()
                    .and_then(|session| live.get(session))
                    .copied()
                {
                    fanout::observe_usage(area, tokens, usage);
                }
            }
            fanout::total_tokens(&mut run.generation);
            self.bump_fan_out();
        }
        let Some(run) = self.guide.fan_out.run.clone() else {
            return;
        };
        if !finished.is_empty() {
            self.finish_areas(&run, finished, &throttled, host);
            return;
        }
        if self.held_at_cap(&run, host) {
            return;
        }
        let now = std::time::Instant::now();
        let fan = &mut self.guide.fan_out;
        fan.backoff.settle(run.generation.areas.len());
        let start = fanout::to_start_with(&run.generation, &fan.backoff, now);
        if !start.is_empty() {
            // Every area that may start starts now: writing is bound by the model provider,
            // not by this app.
            for area_id in &start {
                self.spawn_area(&run, area_id, host);
            }
            return;
        }
        if let Some(wait) = fan.backoff.remaining(now) {
            host.host().request_redraw_after(wait);
        }
        if self.reconcile_due(&run, now, host) {
            return;
        }
        if !run.generation.all_terminal() {
            return;
        }
        match run.synthesis {
            Synthesis::Waiting if !run.without_missing => {
                // Synthesis never runs over missing areas unless the reviewer chose to.
                if let Some(missing) = run.generation.missing_message() {
                    self.end_incomplete(&run, &missing, host);
                } else {
                    self.ask_synthesis(&run, host);
                }
            }
            Synthesis::Waiting => self.ask_synthesis(&run, host),
            Synthesis::Asked { ticket } => {
                // Only the synthesis message's own turn ending counts: another turn of the
                // conversation (the reviewer's) may end first.
                if self.guide.fan_out.settled.remove(&ticket)
                    || matches!(
                        run.status,
                        GuideStatus::Complete | GuideStatus::Incomplete { .. }
                    )
                {
                    self.synthesized(&run, host);
                }
            }
            // Waits for the guide key to retry.
            Synthesis::Failed => {}
            Synthesis::Done => self.after_synthesis(&run, host),
        }
    }

    /// Read the running areas from durable state when it is time to, so an area whose child
    /// finished is finished even when the live view missed the child's turn ending. Returns
    /// whether a read started.
    fn reconcile_due(
        &mut self,
        run: &FanOutRun,
        now: std::time::Instant,
        host: &UiContext,
    ) -> bool {
        let running: Vec<(String, String, Option<String>)> = run
            .generation
            .areas
            .iter()
            .filter(|area| area.status == GuideAreaStatus::Running)
            .filter_map(|area| {
                Some((
                    area.area_id.clone(),
                    area.session_id.clone()?,
                    area.guide_id.clone(),
                ))
            })
            .collect();
        if running.is_empty() {
            self.guide.fan_out.reconcile_at = None;
            return false;
        }
        // Scripted scenarios deliver every turn's end themselves; they read durable state only
        // when they ask to.
        let every = self.guide.fan_out.reconcile_every.unwrap_or(if cfg!(test) {
            std::time::Duration::from_hours(24)
        } else {
            RECONCILE_EVERY
        });
        let due = *self
            .guide
            .fan_out
            .reconcile_at
            .get_or_insert_with(|| now + every);
        if now < due {
            host.host().request_redraw_after(due - now);
            return false;
        }
        self.guide.fan_out.reconcile_at = Some(now + every);
        host.host().request_redraw_after(every);
        self.guide.fan_out.busy += 1;
        let repo = self.note_scope().repo_path;
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        let (guide_id, version) = (run.guide_id.clone(), run.version);
        host.spawn(Box::pin(async move {
            let result = durable_areas(&services, &repo, &guide_id, version, running).await;
            inbox.push(Message::GuideFanOut(Box::new(FanOutDone::Reconciled(
                result,
            ))));
        }));
        true
    }

    /// Running areas read from durable state: finish those whose result is written, and those
    /// whose child was seen idle [`IDLE_OBSERVATIONS`] times in a row (their result, or its
    /// absence, decides how they end).
    fn fan_out_reconciled(&mut self, result: Result<Vec<Durable>, String>, host: &UiContext) {
        let durable = match result {
            Ok(durable) => durable,
            Err(error) => {
                self.set_status(
                    format!("could not read the fan-out's progress: {error}"),
                    StatusSeverity::Warning,
                );
                return;
            }
        };
        let Some(run) = self.guide.fan_out.run.clone() else {
            return;
        };
        let mut finished = Vec::new();
        for area in durable {
            let Some(recorded) = run.generation.area(&area.area_id) else {
                continue;
            };
            if recorded.status != GuideAreaStatus::Running
                || recorded.session_id.as_deref() != Some(area.session.as_str())
            {
                continue;
            }
            let streak = self
                .guide
                .fan_out
                .idle_streak
                .entry(area.session.clone())
                .or_default();
            *streak = if area.idle == Some(true) {
                streak.saturating_add(1)
            } else {
                0
            };
            if area.written || *streak >= IDLE_OBSERVATIONS {
                let usage = self
                    .agents
                    .state(&area.session)
                    .map_or((recorded.tokens, None), |state| {
                        (state.feed.tokens, state.feed.usage)
                    });
                finished.push((area.area_id, usage));
            }
        }
        if !finished.is_empty() {
            self.finish_areas(&run, finished, &BTreeSet::new(), host);
        }
    }

    /// The running children's live tokens, the areas whose child was seen ending, and those
    /// of them that ended because the model provider was rate limited or overloaded.
    fn observe_children(&mut self, generation: &GenerationState) -> Observed {
        let mut live = BTreeMap::new();
        let mut finished = Vec::new();
        let mut throttled = BTreeSet::new();
        for area in &generation.areas {
            let (Some(session), GuideAreaStatus::Running) = (&area.session_id, area.status) else {
                continue;
            };
            let Some(state) = self.agents.state(session) else {
                continue;
            };
            live.insert(session.clone(), (state.feed.tokens, state.feed.usage));
            let adopted_and_ended = self.guide.fan_out.adopted.contains(session)
                && state.phase == crate::agent::AgentPhase::Answered;
            if state.working {
                self.guide.fan_out.seen_working.insert(session.clone());
            } else if self.guide.fan_out.seen_working.contains(session)
                || adopted_and_ended
                || state.phase == crate::agent::AgentPhase::Failed
            {
                if state.phase == crate::agent::AgentPhase::Failed
                    && fanout::rate_limited(&state.status)
                {
                    throttled.insert(area.area_id.clone());
                }
                finished.push((area.area_id.clone(), (state.feed.tokens, state.feed.usage)));
            }
        }
        (live, finished, throttled)
    }

    /// Hold the run at a reached token cap: pause it before any new work (children already
    /// running finish), and once a paused run has nothing running, end it incomplete. Returns
    /// whether the run is held.
    fn held_at_cap(&mut self, run: &FanOutRun, host: &UiContext) -> bool {
        let generation = &run.generation;
        let waiting = generation
            .areas
            .iter()
            .any(|area| area.status == GuideAreaStatus::Queued)
            || (run.synthesis == Synthesis::Waiting
                && generation.all_terminal()
                && (run.without_missing || generation.missing().is_empty()));
        if generation.paused.is_none() && waiting && fanout::over_cap(generation) {
            let before = fanout::waiting_work(generation);
            self.write_fan_out(run, host, move |version| {
                if let Some(generation) = version.generation.as_mut() {
                    fanout::pause_at_cap(generation, &before);
                }
            });
            return true;
        }
        let Some(paused) = generation.paused.clone() else {
            return false;
        };
        let running = generation
            .areas
            .iter()
            .any(|area| area.status == GuideAreaStatus::Running);
        if !running {
            self.end_incomplete(run, &paused, host);
        }
        true
    }

    /// Ask the conversation to synthesize the guide again after its message failed.
    fn retry_synthesis(&mut self, run: &FanOutRun, host: &UiContext) {
        if self.guide.fan_out.busy > 0 {
            self.set_status(
                "the fan-out is still settling; retry in a moment",
                StatusSeverity::Info,
            );
            return;
        }
        if let Some(stored) = self.guide.fan_out.run.as_mut() {
            stored.synthesis_error = None;
        }
        self.ask_synthesis(run, host);
        self.bump_fan_out();
    }

    /// Record the areas whose child ended: written (its area row, or its layer guide) or not.
    /// An adopted child's area it did not write is queued for a new child instead, and the
    /// child's turn is stopped in case it still runs.
    ///
    /// An area whose child ended because the model provider was rate limited or overloaded
    /// (`throttled`) and did not write it is queued again, and the run backs off.
    fn finish_areas(
        &mut self,
        run: &FanOutRun,
        finished: Vec<(String, fanout::LiveUsage)>,
        throttled: &BTreeSet<String>,
        host: &UiContext,
    ) {
        let mut adopted = BTreeMap::new();
        for (area_id, _) in &finished {
            if let Some(area) = run.generation.area(area_id)
                && let Some(session) = &area.session_id
            {
                self.guide.fan_out.seen_working.remove(session);
                self.guide.fan_out.idle_streak.remove(session);
                if self.guide.fan_out.adopted.remove(session) {
                    adopted.insert(area_id.clone(), session.clone());
                }
            }
        }
        if !throttled.is_empty() {
            let running = run
                .generation
                .areas
                .iter()
                .filter(|area| area.status == GuideAreaStatus::Running)
                .count();
            self.guide
                .fan_out
                .backoff
                .rate_limited(running, std::time::Instant::now());
            self.set_status(
                "the model provider is rate limited or overloaded: the fan-out backs off and \
                 writes those areas again",
                StatusSeverity::Warning,
            );
        }
        let throttled = throttled.clone();
        self.guide.fan_out.busy += 1;
        let repo = self.note_scope().repo_path;
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        let (guide_id, version) = (run.guide_id.clone(), run.version);
        let areas = run.generation.areas.clone();
        host.spawn(Box::pin(async move {
            let result = async {
                let outcomes =
                    area_outcomes(&services, &repo, &guide_id, version, &areas, &finished).await?;
                for (area_id, session) in &adopted {
                    if outcomes
                        .get(area_id)
                        .is_some_and(|(status, _, _)| *status != GuideAreaStatus::Complete)
                    {
                        drop(services.host().cancel_turn(session.clone()).await);
                    }
                }
                update(&services, repo, guide_id, version, move |stored| {
                    let Some(generation) = stored.generation.as_mut() else {
                        return;
                    };
                    for (area_id, (status, tokens, message)) in &outcomes {
                        let unwritten = *status != GuideAreaStatus::Complete;
                        let rewrite = unwritten
                            && (adopted.contains_key(area_id) || throttled.contains(area_id));
                        if let Some(area) = generation.area_mut(area_id)
                            && !area.status.is_terminal()
                        {
                            fanout::observe_usage(area, tokens.0, tokens.1);
                            if rewrite {
                                // Written again by a new child.
                                area.status = GuideAreaStatus::Queued;
                                area.session_id = None;
                                area.message = throttled.contains(area_id).then(|| {
                                    "the model provider was overloaded; written again".to_owned()
                                });
                            } else {
                                area.status = *status;
                                area.message.clone_from(message);
                            }
                        }
                    }
                    fanout::total_tokens(generation);
                })
                .await
            }
            .await;
            inbox.push(Message::GuideFanOut(Box::new(FanOutDone::Updated(result))));
        }));
    }

    /// Write `change` to the run's version.
    fn write_fan_out(
        &mut self,
        run: &FanOutRun,
        host: &UiContext,
        change: impl FnMut(&mut GuideVersion) + Send + 'static,
    ) {
        self.guide.fan_out.busy += 1;
        let repo = self.note_scope().repo_path;
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        let (guide_id, version) = (run.guide_id.clone(), run.version);
        host.spawn(Box::pin(async move {
            let result = update(&services, repo, guide_id, version, change).await;
            inbox.push(Message::GuideFanOut(Box::new(FanOutDone::Updated(result))));
        }));
    }

    /// The review's binding for a child, with `grant`.
    fn child_binding(&mut self, grant: GuideGrant) -> ReviewAssistantBinding {
        let mut binding = self.assistant_binding(String::new());
        binding.guide_grant = Some(grant);
        binding
    }

    /// The template `run` writes with, resolved (the built-in default when it no longer
    /// resolves).
    fn fan_out_template(
        &self,
        run: &FanOutRun,
    ) -> bcode_code_review::guide::template::ResolvedTemplate {
        let config = self.services.guide_config();
        bcode_code_review::guide::template::resolve_template(
            &config,
            run.template.as_deref(),
            false,
        )
        .or_else(|_| {
            bcode_code_review::guide::template::resolve_template(
                &bcode_code_review::guide::config::GuideConfig::default(),
                Some("default"),
                false,
            )
        })
        .unwrap_or_else(|_| unreachable!("the default template always resolves"))
    }

    /// What the child of `area` may write and is asked: its own layer guide, or its area of
    /// the fan-out's version, written with the fan-out's template.
    fn area_assignment(&self, run: &FanOutRun, area: &GenerationArea) -> (GuideGrant, String) {
        let depth = depth_name(run.depth);
        let template = self.fan_out_template(run);
        match (&area.guide_id, run.strategy) {
            (Some(layer_guide), GuideStrategy::PerLayer) => (
                GuideGrant {
                    guide_id: layer_guide.clone(),
                    version: None,
                    mode: GrantMode::Generate,
                },
                fanout::layer_prompt(
                    layer_guide,
                    area,
                    (run.directions.as_deref(), depth),
                    &template,
                ),
            ),
            _ => (
                GuideGrant {
                    guide_id: run.guide_id.clone(),
                    version: Some(run.version),
                    mode: GrantMode::Area {
                        area_id: area.area_id.clone(),
                    },
                },
                fanout::area_prompt(
                    &run.guide_id,
                    run.version,
                    area,
                    (run.directions.as_deref(), depth),
                    &template,
                ),
            ),
        }
    }

    /// Create the child of `area_id` and record it running.
    fn spawn_area(&mut self, run: &FanOutRun, area_id: &str, host: &UiContext) {
        let Some(area) = run.generation.area(area_id).cloned() else {
            return;
        };
        let (grant, prompt) = self.area_assignment(run, &area);
        let binding = self.child_binding(grant);
        let neighbours = neighbours(&run.generation, &area.area_id);
        self.guide.fan_out.busy += 1;
        let repo = self.note_scope().repo_path;
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        let (guide_id, version, parent) = (run.guide_id.clone(), run.version, run.parent.clone());
        let title = format!("Guide: {}", area.title);
        let area_id = area.area_id.clone();
        host.spawn(Box::pin(async move {
            let result = async {
                let context = writer_context(
                    &services,
                    (&repo, &parent),
                    &area,
                    neighbours,
                    (&guide_id, version),
                )
                .await;
                let session = spawn_child(
                    &services,
                    &repo,
                    &parent,
                    binding,
                    (
                        title,
                        prompt,
                        crate::assistant::profile::GUIDE_WRITER_PROFILE_ID,
                    ),
                    context,
                )
                .await;
                let recorded_area = area_id.clone();
                let child = session.as_ref().ok().cloned();
                let (status, session, message) = match session {
                    Ok(session) => (GuideAreaStatus::Running, Some(session), None),
                    Err(error) => (GuideAreaStatus::Failed, None, Some(error)),
                };
                let stopped = Arc::new(AtomicBool::new(false));
                let seen = Arc::clone(&stopped);
                let updated = update(&services, repo, guide_id, version, move |stored| {
                    let terminal = stored.status.is_terminal();
                    if let Some(area) = stored
                        .generation
                        .as_mut()
                        .and_then(|generation| generation.area_mut(&recorded_area))
                    {
                        // Stopped while the child was being created: it is not recorded
                        // running, and its turn is cancelled below.
                        if terminal || area.status != GuideAreaStatus::Queued {
                            seen.store(true, Ordering::Relaxed);
                            return;
                        }
                        area.status = status;
                        area.session_id.clone_from(&session);
                        area.message.clone_from(&message);
                    }
                })
                .await;
                if stopped.load(Ordering::Relaxed)
                    && let Some(child) = child
                {
                    drop(services.host().cancel_turn(child).await);
                }
                updated
            }
            .await;
            inbox.push(Message::GuideFanOut(Box::new(FanOutDone::Spawned {
                area_id,
                result,
            })));
        }));
    }

    /// Every area is done: link the layer guides (a stack guide), mark the version
    /// synthesizing, and ask the conversation to write the guide from the areas.
    fn ask_synthesis(&mut self, run: &FanOutRun, host: &UiContext) {
        let ticket = crate::assistant::next_guide_ticket();
        if let Some(stored) = self.guide.fan_out.run.as_mut() {
            stored.synthesis = Synthesis::Asked { ticket };
        }
        let layers: Vec<GenerationArea> = if run.strategy == GuideStrategy::PerLayer {
            run.generation
                .areas
                .iter()
                .filter(|area| area.status == GuideAreaStatus::Complete)
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        self.write_fan_out(run, host, move |version| {
            version.status = GuideStatus::Synthesizing;
            if !layers.is_empty() {
                link_layers(version, &layers);
            }
        });
        let grant = GuideGrant {
            guide_id: run.guide_id.clone(),
            version: Some(run.version),
            mode: GrantMode::Generate,
        };
        self.link.requests.push(LinkRequest::GuideMessage {
            text: fanout::synthesis_prompt(
                &run.guide_id,
                run.version,
                (run.strategy, &self.fan_out_template(run)),
                &run.generation,
            ),
            grant: Some(grant),
            context: Vec::<ContextBlock>::new(),
            ticket: Some(ticket),
        });
        self.set_status(
            "every area is written: asked the assistant to synthesize the guide",
            StatusSeverity::Info,
        );
    }

    /// The conversation's synthesis turn ended: mark the version complete (when it did not),
    /// or incomplete when it was synthesized without areas that are missing.
    fn synthesized(&mut self, run: &FanOutRun, host: &UiContext) {
        if let Some(stored) = self.guide.fan_out.run.as_mut() {
            stored.synthesis = Synthesis::Done;
        }
        if !run.status.is_terminal() {
            self.write_fan_out(run, host, |version| {
                if !version.status.is_terminal() {
                    version.status = finished_status(version.generation.as_ref());
                }
            });
        }
    }

    /// End the run short of a finished guide: the version is marked incomplete with `reason`,
    /// keeping its queued areas, and the panel offers to resume it (or to continue without
    /// what is missing).
    fn end_incomplete(&mut self, run: &FanOutRun, reason: &str, host: &UiContext) {
        let message = reason.to_owned();
        self.write_fan_out(run, host, move |version| {
            if !matches!(
                version.status,
                GuideStatus::Complete | GuideStatus::Superseded | GuideStatus::Cancelled
            ) {
                version.status = GuideStatus::Incomplete {
                    message: message.clone(),
                };
            }
        });
        self.guide.fan_out.run = None;
        self.bump_fan_out();
        let key = |action: &str| self.action_keys.get(action).cloned().unwrap_or_default();
        let hint = fanout::resume_label(
            &run.generation,
            &key("guide_fan_out"),
            &key("guide_fan_out_continue"),
        );
        self.set_status(
            format!("the guide is incomplete: {reason} · {hint}"),
            StatusSeverity::Warning,
        );
    }

    /// After synthesis: run the verifier when wanted, else the fan-out is done.
    fn after_synthesis(&mut self, run: &FanOutRun, host: &UiContext) {
        match &run.verifier {
            Verifier::Idle if run.generation.verify && run.status == GuideStatus::Complete => {
                self.spawn_verifier(run, host);
            }
            Verifier::Running(session) => {
                let session = session.clone();
                let Some(state) = self.agents.state(&session) else {
                    return;
                };
                if state.working {
                    self.guide.fan_out.seen_working.insert(session);
                } else if self.guide.fan_out.seen_working.remove(&session)
                    || state.phase == crate::agent::AgentPhase::Failed
                {
                    self.read_checks(run, host);
                }
            }
            Verifier::Idle if run.generation.verify && !run.status.is_terminal() => {}
            _ => {
                self.guide.fan_out.run = None;
                self.bump_fan_out();
                match &run.status {
                    GuideStatus::Incomplete { message } => self.set_status(
                        format!("child agents finished an incomplete guide: {message}"),
                        StatusSeverity::Warning,
                    ),
                    _ => {
                        self.set_status("child agents finished the guide", StatusSeverity::Success);
                    }
                }
            }
        }
    }

    /// Start the verifier child, bound with `Verify`.
    fn spawn_verifier(&mut self, run: &FanOutRun, host: &UiContext) {
        let binding = self.child_binding(GuideGrant {
            guide_id: run.guide_id.clone(),
            version: Some(run.version),
            mode: GrantMode::Verify,
        });
        self.guide.fan_out.busy += 1;
        let repo = self.note_scope().repo_path;
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        let (guide_id, version, parent) = (run.guide_id.clone(), run.version, run.parent.clone());
        host.spawn(Box::pin(async move {
            let prompt = fanout::verifier_prompt(&guide_id, version);
            let result = spawn_child(
                &services,
                &repo,
                &parent,
                binding,
                (
                    "Guide: verify claims".to_owned(),
                    prompt,
                    crate::assistant::profile::GUIDE_VERIFIER_PROFILE_ID,
                ),
                Vec::new(),
            )
            .await;
            if let Ok(session) = &result {
                let session = session.clone();
                drop(
                    update(&services, repo, guide_id, version, move |stored| {
                        if let Some(generation) = stored.generation.as_mut() {
                            generation.verifier_session = Some(session.clone());
                        }
                    })
                    .await,
                );
            }
            inbox.push(Message::GuideFanOut(Box::new(FanOutDone::VerifierStarted(
                result,
            ))));
        }));
    }

    /// The verifier ended: read which sections have unsupported claims.
    fn read_checks(&mut self, run: &FanOutRun, host: &UiContext) {
        self.guide.fan_out.busy += 1;
        let repo = self.note_scope().repo_path;
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        let (guide_id, version) = (run.guide_id.clone(), run.version);
        host.spawn(Box::pin(async move {
            let result = services
                .call(GetGuideVersionRequest {
                    repo_path: repo,
                    guide_id,
                    version: Some(version),
                })
                .await
                .map_err(|error| error.message)
                .map(|response| {
                    response
                        .version
                        .map_or_default(|record| fanout::unsupported_sections(&record.version))
                });
            inbox.push(Message::GuideFanOut(Box::new(FanOutDone::Verified(result))));
        }));
    }

    // ----------------------------------------------------------------------------------------
    // Stopping and resuming
    // ----------------------------------------------------------------------------------------

    /// Stop the fan-out: the conversation's turn and every child, keeping what was written.
    pub(super) fn stop_fan_out(&mut self, host: &UiContext) -> Action {
        let Some(run) = self.guide.fan_out.run.take() else {
            self.set_status("no fan-out is running", StatusSeverity::Info);
            return Action::Redraw;
        };
        let mut sessions: Vec<String> = run
            .generation
            .areas
            .iter()
            .filter(|area| area.status == GuideAreaStatus::Running)
            .filter_map(|area| area.session_id.clone())
            .collect();
        if let Verifier::Running(session) = &run.verifier {
            sessions.push(session.clone());
        }
        sessions.push(run.parent.clone());
        let repo = self.note_scope().repo_path;
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        self.guide.fan_out.busy += 1;
        host.spawn(Box::pin(async move {
            // Children recorded running by a spawn that finished after the run was read are
            // stopped too.
            let recorded = Arc::new(Mutex::new(Vec::new()));
            let found = Arc::clone(&recorded);
            let result = update(&services, repo, run.guide_id, run.version, move |version| {
                if let Some(generation) = version.generation.as_mut() {
                    if let Ok(mut found) = found.lock() {
                        found.extend(
                            generation
                                .areas
                                .iter()
                                .filter(|area| area.status == GuideAreaStatus::Running)
                                .filter_map(|area| area.session_id.clone()),
                        );
                    }
                    fanout::cancel(generation);
                }
                if !version.status.is_terminal() {
                    version.status = GuideStatus::Cancelled;
                }
            })
            .await;
            if let Ok(found) = recorded.lock() {
                for session in found.iter() {
                    if !sessions.contains(session) {
                        sessions.push(session.clone());
                    }
                }
            }
            for session in sessions {
                drop(services.host().cancel_turn(session).await);
            }
            inbox.push(Message::GuideFanOut(Box::new(FanOutDone::Updated(result))));
        }));
        self.bump_fan_out();
        self.set_status(
            "stopped the fan-out and its child agents; written areas stay",
            StatusSeverity::Info,
        );
        Action::Redraw
    }

    /// The assistant's turn in `session` was stopped: stop the fan-out it runs too.
    pub(super) fn fan_out_turn_stopped(&mut self, session: &str, host: &UiContext) {
        if self
            .guide
            .fan_out
            .run
            .as_ref()
            .is_some_and(|run| run.parent == session)
        {
            self.stop_fan_out(host);
        }
    }

    /// Whether the guide on screen is a fan-out this app is not running that did not finish.
    pub(super) fn fan_out_resumable(&self) -> bool {
        self.guide.fan_out.run.is_none()
            && self.guide.state.active.as_ref().is_some_and(|active| {
                !active.is_old_version() && fanout::resumable(&active.version)
            })
    }

    /// Resume the guide's unfinished fan-out: missing areas get new children, or synthesis runs.
    /// A cap the run paused at is raised by the configured cap (or lifted when none is).
    fn resume_fan_out(&mut self, host: &UiContext) {
        self.reopen_fan_out(false, host);
    }

    /// Finish the guide's unfinished fan-out without its missing areas, as the reviewer chose:
    /// children still recorded running are followed, the other missing areas are left out, and
    /// the guide is synthesized from what exists and stays incomplete.
    pub(super) fn continue_fan_out(&mut self, host: &UiContext) -> Action {
        if self.guide.fan_out.run.is_some() {
            self.set_status(
                "child agents are writing the guide; stop them first to continue without the rest",
                StatusSeverity::Info,
            );
        } else if self.fan_out_resumable() {
            self.reopen_fan_out(true, host);
        } else {
            self.set_status(
                "the guide has no unfinished fan-out to continue",
                StatusSeverity::Info,
            );
        }
        Action::Redraw
    }

    /// Run the guide's unfinished fan-out again: resume it, or (`without_missing`) finish it
    /// without the areas not written.
    fn reopen_fan_out(&mut self, without_missing: bool, host: &UiContext) {
        if self.guide.fan_out.busy > 0 {
            self.set_status(
                "the fan-out is still settling; resume it in a moment",
                StatusSeverity::Info,
            );
            return;
        }
        let Some(active) = self.guide.state.active.as_ref() else {
            return;
        };
        let Some(parent) = self.guide.fan_out.assistant.clone() else {
            self.set_status(
                "open the review assistant first: child agents are children of its conversation",
                StatusSeverity::Warning,
            );
            return;
        };
        let version = &active.version;
        let mut generation = version.generation.clone().unwrap_or_default();
        // Children recorded running may still run (the app closed while they did), or have
        // finished: they are adopted and followed, and their areas are written by them; only
        // an area an adopted child ends without writing gets a new child. Areas recorded
        // without a running child are written again by new children.
        let adopted = if without_missing {
            fanout::leave_out_missing(&mut generation)
        } else {
            fanout::raise_cap(&mut generation, self.services.guide_config().budget_tokens);
            fanout::requeue_adopting(&mut generation)
        };
        self.guide.fan_out.adopted = adopted.into_iter().collect();
        self.guide.fan_out.seen_working.clear();
        self.guide.fan_out.reset_driving();
        let strategy = version.origin.strategy.unwrap_or(GuideStrategy::Areas);
        let run = FanOutRun {
            guide_id: active.guide.guide_id.clone(),
            version: version.version,
            parent,
            strategy,
            depth: version.origin.depth,
            directions: version.origin.directions.clone(),
            template: version.origin.template.clone(),
            generation: generation.clone(),
            status: GuideStatus::Generating,
            synthesis: Synthesis::Waiting,
            synthesis_error: None,
            verifier: Verifier::Idle,
            without_missing,
        };
        self.guide.fan_out.busy += 1;
        let repo = self.note_scope().repo_path;
        let (services, inbox) = (self.services.clone(), self.inbox.clone());
        let (guide_id, number) = (run.guide_id.clone(), run.version);
        host.spawn(Box::pin(async move {
            let result = update(&services, repo, guide_id, number, move |stored| {
                stored.generation = Some(generation.clone());
                stored.status = GuideStatus::Generating;
            })
            .await;
            inbox.push(Message::GuideFanOut(Box::new(FanOutDone::Updated(result))));
        }));
        self.guide.fan_out.run = Some(run);
        self.bump_fan_out();
        self.set_status(
            if without_missing {
                "finishing the guide without its missing areas"
            } else {
                "resuming the fan-out"
            },
            StatusSeverity::Info,
        );
    }

    // ----------------------------------------------------------------------------------------
    // What shows
    // ----------------------------------------------------------------------------------------

    /// The fan-out as the panel and the card show it: one waiting for confirmation, the one
    /// running, or the guide's last one, to resume when unfinished.
    pub(super) fn fan_out_view(&self) -> Option<FanOutView> {
        let fan = &self.guide.fan_out;
        let key = |action: &str| self.action_keys.get(action).cloned().unwrap_or_default();
        if let Some(prepared) = &fan.confirm {
            let confirm = key("guide_fan_out");
            return Some(FanOutView {
                confirm: Some(format!(
                    "{} · {} start · esc cancel",
                    prepared.estimate.text(),
                    if confirm.is_empty() {
                        "enter".to_owned()
                    } else {
                        confirm
                    },
                )),
                ..FanOutView::default()
            });
        }
        let live = |generation: &GenerationState| {
            generation
                .areas
                .iter()
                .filter_map(|area| {
                    let session = area.session_id.as_ref()?;
                    let feed = &self.agents.state(session)?.feed;
                    Some((session.clone(), (feed.tokens, feed.usage)))
                })
                .collect::<BTreeMap<_, _>>()
        };
        let labels = self.layer_labels();
        let labelled = |generation: &GenerationState| {
            let mut generation = generation.clone();
            for area in &mut generation.areas {
                if let Some(label) = area.layer.as_ref().and_then(|layer| labels.get(layer)) {
                    area.title = label.display();
                }
            }
            generation
        };
        if let Some(run) = &fan.run {
            let mut view = FanOutView::of(&labelled(&run.generation), &live(&run.generation));
            view.phase = match (&run.synthesis, &run.verifier) {
                (_, Verifier::Running(_)) => Some("checking claims".to_owned()),
                (Synthesis::Asked { .. }, _) => Some("combining areas".to_owned()),
                (Synthesis::Failed, _) => Some(format!(
                    "synthesis not sent: {}",
                    run.synthesis_error
                        .as_deref()
                        .unwrap_or("the message failed")
                )),
                _ => run.generation.note.clone(),
            };
            if run.synthesis == Synthesis::Failed {
                let key = key("guide_fan_out");
                view.resume = Some(if key.is_empty() {
                    "Retry synthesis".to_owned()
                } else {
                    format!("{key} Retry synthesis")
                });
            }
            view.permission = self
                .fan_out_permission()
                .map(|(area, tool)| format!("{area} wants {tool}"));
            return Some(view);
        }
        let active = self.guide.state.active.as_ref()?;
        let generation = active.version.generation.as_ref()?;
        let mut view = FanOutView::of(&labelled(generation), &BTreeMap::new());
        if self.fan_out_resumable() {
            view.resume = Some(fanout::resume_label(
                generation,
                &key("guide_fan_out"),
                &key("guide_fan_out_continue"),
            ));
        }
        Some(view)
    }

    /// The panel's fan-out rows.
    pub(super) fn fan_out_rows(&self) -> Vec<(bmux_tui::text::Line, bmux_tui::text::Line)> {
        let Some(view) = self.fan_out_view() else {
            return Vec::new();
        };
        let keys = self.agents.keys();
        let feed: Vec<&str> = [&keys.allow, &keys.always, &keys.decline, &keys.never]
            .into_iter()
            .map(String::as_str)
            .filter(|key| !key.is_empty())
            .collect();
        fanout::progress_rows(&view, &self.theme, &feed.join("/"))
    }

    /// The first child waiting for a permission answer: its area's title and the tool.
    fn fan_out_permission(&self) -> Option<(String, String)> {
        let run = self.guide.fan_out.run.as_ref()?;
        run.generation.areas.iter().find_map(|area| {
            let session = area.session_id.as_ref()?;
            let permission = self.agents.state(session)?.feed.permission.as_ref()?;
            Some((area.title.clone(), permission.tool.clone()))
        })
    }

    /// A feed key (allow, always, decline, never) answering a child's permission request from
    /// the guide. `None` when no child asks or the key is not a feed key.
    pub(super) fn fan_out_permission_key(
        &mut self,
        stroke: bmux_keyboard::KeyStroke,
        host: &UiContext,
    ) -> Option<Action> {
        let run = self.guide.fan_out.run.as_ref()?;
        let session = run.generation.areas.iter().find_map(|area| {
            let session = area.session_id.as_ref()?;
            self.agents
                .state(session)?
                .feed
                .permission
                .as_ref()
                .filter(|permission| !self.agents.is_answering(&permission.permission_id))
                .map(|_| session.clone())
        })?;
        let action = host.keymap_action(super::FEED_SCOPE, stroke)?;
        let action = match action.strip_prefix("bcode.code_review.").unwrap_or(&action) {
            "feed_allow" => crate::rows::AgentAction::Allow,
            "feed_always" => crate::rows::AgentAction::Always,
            "feed_always_hosts" => crate::rows::AgentAction::AlwaysHosts,
            "feed_decline" => crate::rows::AgentAction::Decline,
            "feed_never" => crate::rows::AgentAction::Never,
            _ => return None,
        };
        self.answer_permission(&session, action);
        Some(Action::Redraw)
    }
}

/// The depth's name, as prompts say it.
const fn depth_name(depth: GuideDepth) -> &'static str {
    match depth {
        GuideDepth::Brief => "brief",
        GuideDepth::Standard => "standard",
        GuideDepth::Deep => "deep",
    }
}

/// Expand just the bound stack layers for guide planning and pinning. Leave all other
/// active groups (including commit selectors and their exact revision pairs) alone.
fn include_stack_layers(review: &mut OpenReview, layers: &[ResolvedSource]) {
    if layers.len() < 2 {
        return;
    }
    // Opening the session binding resolves layers it did not pin (for example a bottom
    // layer reconciliation added) on its own. Use the document's pinned layers instead, in
    // stack order, but only for canonical members of this bound workspace.
    let layers: Vec<_> = layers
        .iter()
        .filter(|layer| {
            review.workspace.sources.iter().any(|s| {
                s.included
                    && s.id == layer.source_id
                    && matches!(s.kind, ReviewSourceKind::StackLayer { .. })
            })
        })
        .collect();
    let first = review
        .resolved
        .iter()
        .position(|r| layers.iter().any(|l| l.source_id == r.source_id))
        .unwrap_or(review.resolved.len());
    review
        .resolved
        .retain(|r| !layers.iter().any(|l| l.source_id == r.source_id));
    review
        .resolved
        .splice(first..first, layers.into_iter().cloned());
}

/// Plan a fan-out of the review `parent` is bound to, and estimate its cost on `parent`'s model.
async fn prepare(
    services: &ReviewServices,
    repo: PathBuf,
    parent: String,
    request: FanOutRequest,
    stack_layers: Vec<ResolvedSource>,
) -> Result<Prepared, String> {
    let host = services.host();
    let model = host.session_model(parent.clone()).await.ok();
    let price = match &model {
        Some(model) => host.model_catalog().await.ok().and_then(|catalog| {
            catalog
                .find_account(
                    model.model.provider.as_deref(),
                    &model.model.model_id,
                    model.model.account_reference.as_deref(),
                )
                .and_then(|option| option.price.clone())
                .or_else(|| model.model.price.clone())
        }),
        None => None,
    };
    let data = services.data();
    let store = services.store().clone();
    let config = services.guide_config();
    let strategy = request.strategy;
    let depth = request.depth;
    let user_started = request.user_started;
    let layers = stack_layers.clone();
    let mut plan = services
        .blocking(move || {
            let mut tools = ReviewTools::new(&data, &store);
            let mut review = tools
                .open(&repo, &ReviewRef::Session(parent))
                .map_err(|error| failure(&error.to_string()))?;
            include_stack_layers(&mut review, &layers);
            let choice = if strategy.is_some() || user_started {
                StrategyChoice::FanOut
            } else {
                StrategyChoice::Auto
            };
            tools
                .guide_plan_of(&review, &config, Some(choice), depth)
                .map_err(|error| failure(&error.to_string()))
        })
        .await
        .map_err(|error| error.message)?;
    if let Some(forced) = request.strategy
        && plan.strategy != forced
        && forced == GuideStrategy::Areas
    {
        plan.areas.retain(|area| area.kind != "layer");
    }
    let estimate = Estimate {
        children: plan.estimate.children,
        tokens: plan.estimate.estimated_tokens,
        uncached_tokens: plan.estimate.estimated_uncached_tokens,
        cost: price
            .as_ref()
            .and_then(|(input, _)| fanout::cost_of(plan.estimate.estimated_tokens, input)),
        model: model.map_or_default(|model| model.model.display_name),
        cap: plan.estimate.budget_tokens,
    };
    Ok(Prepared {
        stack_layers,
        request,
        plan,
        estimate,
    })
}

fn failure(message: &str) -> bcode_code_review::provider::ProviderCallError {
    bcode_code_review::provider::ProviderCallError::new(
        bcode_code_review_models::REVIEW_SOURCE_ERROR_FAILED,
        message,
    )
}

/// The planned outline of a guide written from areas with `template`: the default template's
/// explainer sections ([`core_outline`]), or another template's required sections in order (a
/// guide written as one page has its one page section).
fn template_outline(
    template: &bcode_code_review::guide::template::ResolvedTemplate,
    stack: bool,
) -> Vec<OutlineInput> {
    use bcode_code_review::guide::template::{
        HOW_IT_WORKS, LAYER_MAP, PURPOSE, READING_ORDER, SCOPE,
    };
    if template.name == "default" {
        return core_outline(stack);
    }
    let mut keys: Vec<&str> = template
        .required_sections
        .iter()
        .map(String::as_str)
        .collect();
    let maps_layers = template
        .sections
        .iter()
        .any(|section| section.key == LAYER_MAP);
    if stack && maps_layers && !keys.contains(&LAYER_MAP) {
        let at = keys
            .iter()
            .position(|key| *key == HOW_IT_WORKS)
            .map_or_else(|| keys.len().min(1), |index| index + 1);
        keys.insert(at, LAYER_MAP);
    }
    keys.into_iter()
        .enumerate()
        .map(|(index, key)| {
            let core = matches!(key, PURPOSE | SCOPE | READING_ORDER);
            let title = template
                .sections
                .iter()
                .find(|section| section.key == key)
                .map_or_else(
                    || {
                        match key {
                            PURPOSE => "What this does",
                            SCOPE => "Scope",
                            READING_ORDER => "Reading order",
                            other => other,
                        }
                        .to_owned()
                    },
                    |section| section.title.clone(),
                );
            OutlineInput {
                id: format!("s{}", index + 1),
                kind: Some(if core { key } else { "topic" }.to_owned()),
                key: (!core).then(|| key.to_owned()),
                title: Some(title),
                children: Vec::new(),
            }
        })
        .collect()
}

/// The planned outline of a guide written from areas: the explainer sections (a layer map for
/// a stack guide), then scope and the reading order.
fn core_outline(stack: bool) -> Vec<OutlineInput> {
    use bcode_code_review::guide::template::{
        BEFORE_AFTER, HOW_IT_WORKS, KEY_CONCEPTS, LAYER_MAP, PURPOSE, READING_ORDER, SCOPE,
    };
    [
        ("s1", PURPOSE, "What this does"),
        ("s2", BEFORE_AFTER, "Before → after"),
        ("s3", HOW_IT_WORKS, "How it works"),
        ("s4", LAYER_MAP, "Layer map"),
        ("s5", KEY_CONCEPTS, "Key concepts"),
        ("s6", SCOPE, "Scope"),
        ("s7", READING_ORDER, "Reading order"),
    ]
    .into_iter()
    .filter(|(_, key, _)| stack || *key != LAYER_MAP)
    .map(|(id, key, title)| {
        let core = matches!(key, PURPOSE | SCOPE | READING_ORDER);
        OutlineInput {
            id: id.to_owned(),
            kind: Some(if core { key } else { "topic" }.to_owned()),
            key: (!core).then(|| key.to_owned()),
            title: Some(title.to_owned()),
            children: Vec::new(),
        }
    })
    .collect()
}

/// The status a fan-out version ends with once synthesized: complete, or incomplete when an
/// area is missing.
fn finished_status(generation: Option<&GenerationState>) -> GuideStatus {
    generation
        .and_then(GenerationState::missing_message)
        .map_or(GuideStatus::Complete, |message| GuideStatus::Incomplete {
            message,
        })
}

/// Start the fan-out's version (and the layer guides of a fan-out by layer), and record its
/// areas queued.
async fn begin(
    services: &ReviewServices,
    repo: PathBuf,
    parent: String,
    prepared: Prepared,
) -> Result<FanOutRun, String> {
    let data = services.data();
    let store = services.store().clone();
    let config = services.guide_config();
    let Prepared {
        request,
        plan,
        stack_layers,
        ..
    } = prepared;
    let strategy = plan.strategy;
    let depth = plan.depth;
    let directions = request.directions.clone();
    let session = parent.clone();
    let budget = plan.estimate.budget_tokens;
    let max_parallel = plan.max_parallel;
    let verify = plan.verifier;
    let written_in = repo.clone();
    let title = request.title.clone();
    let template = request.template.clone();
    let (guide_id, version, areas) = services
        .blocking(move || {
            start_versions(
                &data,
                &store,
                &config,
                (&repo, &session),
                (title, directions, depth, strategy),
                (&plan, &stack_layers, template.as_deref()),
            )
        })
        .await
        .map_err(|error| error.message)?;
    let generation = GenerationState {
        areas,
        tokens_used: 0,
        budget_tokens: budget,
        max_parallel,
        verifier_session: None,
        verify,
        note: None,
        paused: None,
    };
    let recorded = generation.clone();
    let (generation, status) = update(
        services,
        written_in,
        guide_id.clone(),
        version,
        move |stored| {
            stored.generation = Some(recorded.clone());
            stored.status = GuideStatus::Generating;
        },
    )
    .await?;
    Ok(FanOutRun {
        guide_id,
        version,
        parent,
        strategy,
        depth,
        directions: request.directions,
        template: request.template,
        generation,
        status,
        synthesis: Synthesis::Waiting,
        synthesis_error: None,
        verifier: Verifier::Idle,
        without_missing: false,
    })
}

/// Start a fan-out's version as `session` (and, by layer, one layer guide per planned layer,
/// under the stack guide); the guide, its version, and the areas to record queued.
fn start_versions(
    data: &bcode_code_review::ReviewData,
    store: &bcode_code_review::ReviewStore,
    config: &bcode_code_review::guide::config::GuideConfig,
    (repo, session): (&std::path::Path, &str),
    (title, directions, depth, strategy): (
        Option<String>,
        Option<String>,
        GuideDepth,
        GuideStrategy,
    ),
    (plan, stack_layers, template): (&GuidePlan, &[ResolvedSource], Option<&str>),
) -> Result<(String, u32, Vec<GenerationArea>), bcode_code_review::provider::ProviderCallError> {
    let fail = |error: bcode_code_review::assistant::AssistantError| failure(&error.to_string());
    let resolved = bcode_code_review::guide::template::resolve_template(config, template, false)
        .map_err(|error| failure(&error))?;
    let mut tools = ReviewTools::new(data, store);
    let mut review = tools
        .open(repo, &ReviewRef::Session(session.to_owned()))
        .map_err(fail)?;
    if strategy == GuideStrategy::PerLayer {
        include_stack_layers(&mut review, stack_layers);
    }
    review.guide_grant = None;
    let start = |scope: Option<ScopeInput>,
                 title: Option<String>,
                 outline: Vec<OutlineInput>,
                 parent_guide_id: Option<String>| GuideStart {
        scope,
        title,
        depth: Some(depth),
        strategy: Some(strategy),
        directions: directions.clone(),
        outline,
        parent_guide_id,
        template: Some(resolved.name.clone()),
        ..GuideStart::default()
    };
    let per_layer = strategy == GuideStrategy::PerLayer;
    let started = tools
        .guide_start(
            &review,
            Some(session),
            &start(
                per_layer.then(|| ScopeInput {
                    kind: Some("stack".to_owned()),
                    layer: None,
                    baseline: None,
                }),
                title,
                template_outline(&resolved, per_layer),
                None,
            ),
            config,
            &DeclaredContext::default(),
        )
        .map_err(fail)?;
    let guide_id = started["guide_id"].as_str().unwrap_or_default().to_owned();
    let version = started["version"]
        .as_u64()
        .and_then(|version| u32::try_from(version).ok())
        .unwrap_or(1);
    let mut areas = Vec::new();
    for planned in &plan.areas {
        let layer = planned
            .layer
            .clone()
            .unwrap_or_else(|| planned.area_id.clone());
        // A layer whose guide is already written for the heads it has now is linked as it is.
        let reused = if per_layer {
            let wanted = start(None, None, Vec::new(), None);
            tools
                .reusable_layer_guide(
                    &review,
                    (&guide_id, &layer),
                    depth,
                    (config, wanted.template.as_deref()),
                    directions.as_deref(),
                )
                .map_err(fail)?
        } else {
            None
        };
        let layer_guide = if let Some(reused) = &reused {
            Some(reused.clone())
        } else if per_layer {
            let started = tools
                .guide_start(
                    &review,
                    Some(session),
                    &start(
                        Some(ScopeInput {
                            kind: Some("layer".to_owned()),
                            layer: Some(layer),
                            baseline: None,
                        }),
                        Some(planned.title.clone()),
                        Vec::new(),
                        Some(guide_id.clone()),
                    ),
                    config,
                    &DeclaredContext::default(),
                )
                .map_err(fail)?;
            started["guide_id"].as_str().map(str::to_owned)
        } else {
            None
        };
        areas.push(planned_area(planned, layer_guide, reused.is_some()));
    }
    Ok((guide_id, version, areas))
}

/// A planned area as its version records it: queued with its layer guide, or complete when that
/// guide is `reused` as it is.
fn planned_area(
    planned: &bcode_code_review::guide::plan::PlanArea,
    guide_id: Option<String>,
    reused: bool,
) -> GenerationArea {
    GenerationArea {
        area_id: planned.area_id.clone(),
        title: planned.title.clone(),
        session_id: None,
        status: if reused {
            GuideAreaStatus::Complete
        } else {
            GuideAreaStatus::Queued
        },
        paths: planned.paths.clone(),
        layer: planned.layer.clone(),
        guide_id,
        tokens: 0,
        uncached_input_tokens: 0,
        cached_input_tokens: 0,
        output_tokens: 0,
        message: None,
        reused,
    }
}

/// Apply `change` to version `version` of `guide_id` in one store turn; the progress and status
/// after it.
async fn update(
    services: &ReviewServices,
    repo: PathBuf,
    guide_id: String,
    version: u32,
    mut change: impl FnMut(&mut GuideVersion) + Send + 'static,
) -> Result<(GenerationState, GuideStatus), String> {
    let store = services.store().clone();
    services
        .blocking(move || {
            store
                .update_guide_version(
                    &repo,
                    guide_id,
                    Some(version),
                    None,
                    move |stored: &mut GuideVersion| -> Result<(GenerationState, GuideStatus), ()> {
                        change(stored);
                        Ok((
                            stored.generation.clone().unwrap_or_default(),
                            stored.status.clone(),
                        ))
                    },
                )
                .map_err(|error| failure(&error.to_string()))?
                .map(|(_, after)| after)
                .map_err(|()| failure("the version could not be changed"))
        })
        .await
        .map_err(|error| error.message)
}

/// How each finished area ended: written (its area row complete, or its layer guide written)
/// or not, with its tokens.
async fn area_outcomes(
    services: &ReviewServices,
    repo: &std::path::Path,
    guide_id: &str,
    version: u32,
    areas: &[GenerationArea],
    finished: &[(String, fanout::LiveUsage)],
) -> Result<BTreeMap<String, (GuideAreaStatus, fanout::LiveUsage, Option<String>)>, String> {
    let rows = services
        .call(ListGuideAreasRequest {
            repo_path: repo.to_path_buf(),
            guide_id: guide_id.to_owned(),
            version,
        })
        .await
        .map_err(|error| error.message)?
        .areas;
    let mut outcomes = BTreeMap::new();
    for (area_id, tokens) in finished {
        let Some(area) = areas.iter().find(|area| &area.area_id == area_id) else {
            continue;
        };
        let written = if let Some(layer_guide) = &area.guide_id {
            services
                .call(GetGuideVersionRequest {
                    repo_path: repo.to_path_buf(),
                    guide_id: layer_guide.clone(),
                    version: None,
                })
                .await
                .map_err(|error| error.message)?
                .version
                .map_or_else(
                    || Err("the layer guide is gone".to_owned()),
                    |record| {
                        if record.version.status == GuideStatus::Complete
                            || record
                                .version
                                .outline
                                .iter()
                                .any(|section| section.state == SectionState::Written)
                        {
                            Ok(())
                        } else {
                            Err("the child ended without writing its layer guide".to_owned())
                        }
                    },
                )
        } else {
            match rows.iter().find(|row| &row.area.area_id == area_id) {
                Some(row) if row.area.status == GuideAreaStatus::Complete => Ok(()),
                Some(row) if row.area.status == GuideAreaStatus::Failed => Err(row
                    .area
                    .message
                    .clone()
                    .unwrap_or_else(|| "the child reported the area failed".to_owned())),
                _ => Err("the child ended without writing its area".to_owned()),
            }
        };
        outcomes.insert(
            area_id.clone(),
            match written {
                Ok(()) => (GuideAreaStatus::Complete, *tokens, None),
                Err(message) => (GuideAreaStatus::Failed, *tokens, Some(message)),
            },
        );
    }
    Ok(outcomes)
}

/// The titles of the areas before and after `area_id`, in plan (stack) order.
fn neighbours(generation: &GenerationState, area_id: &str) -> (Option<String>, Option<String>) {
    let position = generation
        .areas
        .iter()
        .position(|candidate| candidate.area_id == area_id);
    let neighbour = |offset: isize| {
        position
            .and_then(|position| position.checked_add_signed(offset))
            .and_then(|index| generation.areas.get(index))
            .map(|area| area.title.clone())
    };
    (neighbour(-1), neighbour(1))
}

/// The context block a child writing `area` starts with (see [`fanout::writer_context`]),
/// read from the review as `parent` (the conversation) sees it. Stored with the child's message,
/// so every round re-sends the same prefix. None when the review cannot be read: the child then
/// starts from its prompt alone.
async fn writer_context(
    services: &ReviewServices,
    (repo, parent): (&std::path::Path, &str),
    area: &GenerationArea,
    (below, above): (Option<String>, Option<String>),
    (guide_id, version): (&str, u32),
) -> Vec<ContextBlock> {
    let data = services.data();
    let store = services.store().clone();
    let (repo, parent) = (repo.to_path_buf(), parent.to_owned());
    let (layer, paths) = (area.layer.clone(), area.paths.clone());
    let brief = services
        .blocking(move || {
            let mut tools = ReviewTools::new(&data, &store);
            let review = tools
                .open(&repo, &ReviewRef::Session(parent))
                .map_err(|error| failure(&error.to_string()))?;
            tools
                .group_brief(
                    &review,
                    layer.as_deref(),
                    if layer.is_some() { &[] } else { &paths },
                    (fanout::MAX_CONTEXT_FILES, fanout::MAX_CONTEXT_HUNKS),
                )
                .map_err(|error| failure(&error.to_string()))
        })
        .await;
    let Ok(brief) = brief else {
        return Vec::new();
    };
    let target = area.guide_id.as_deref().map_or(
        fanout::WriteTarget::Area { guide_id, version },
        fanout::WriteTarget::LayerGuide,
    );
    vec![ContextBlock {
        label: fanout::WRITER_CONTEXT_LABEL.to_owned(),
        text: fanout::writer_context(area, &brief, (below.as_deref(), above.as_deref()), target),
        request_only: false,
    }]
}

/// What durable state says of each running area (`(area, child session, layer guide)`):
/// whether its result is written (its layer guide's current version, or its area row, is
/// complete) and whether Bcode observes its child idle.
async fn durable_areas(
    services: &ReviewServices,
    repo: &std::path::Path,
    guide_id: &str,
    version: u32,
    running: Vec<(String, String, Option<String>)>,
) -> Result<Vec<Durable>, String> {
    let rows = if running.iter().any(|(_, _, layer)| layer.is_none()) {
        services
            .call(ListGuideAreasRequest {
                repo_path: repo.to_path_buf(),
                guide_id: guide_id.to_owned(),
                version,
            })
            .await
            .map_err(|error| error.message)?
            .areas
    } else {
        Vec::new()
    };
    let mut durable = Vec::with_capacity(running.len());
    for (area_id, session, layer_guide) in running {
        let written = match &layer_guide {
            Some(layer_guide) => services
                .call(GetGuideVersionRequest {
                    repo_path: repo.to_path_buf(),
                    guide_id: layer_guide.clone(),
                    version: None,
                })
                .await
                .map_err(|error| error.message)?
                .version
                .is_some_and(|record| record.version.status == GuideStatus::Complete),
            None => rows.iter().any(|row| {
                row.area.area_id == area_id && row.area.status == GuideAreaStatus::Complete
            }),
        };
        // An unknown answer is never read as idle.
        let idle = services
            .host()
            .session_idle(session.clone())
            .await
            .ok()
            .flatten();
        durable.push(Durable {
            area_id,
            session,
            written,
            idle,
        });
    }
    Ok(durable)
}

/// Create a child of `parent` with `parent`'s model and effort, bind it to the review with
/// `binding`, and send it `prompt` under `profile`; returns the child's id.
async fn spawn_child(
    services: &ReviewServices,
    repo: &std::path::Path,
    parent: &str,
    binding: ReviewAssistantBinding,
    (title, prompt, profile): (String, String, &str),
    context: Vec<ContextBlock>,
) -> Result<String, String> {
    let host = services.host();
    let model = host
        .session_model(parent.to_owned())
        .await
        .map_err(|error| error.message)?;
    if model.model.model_id.is_empty() {
        return Err("parent model unavailable for fan-out".into());
    }
    let child = host
        .create_child_session(parent.to_owned(), title, repo.to_path_buf())
        .await
        .map_err(|error| error.message)?;
    crate::bypass::start_session(services, &child, crate::bypass::AgentKind::Guide).await;
    host.set_session_model(
        child.clone(),
        model.model.provider,
        model.model.model_id,
        model.model.account_reference,
    )
    .await
    .map_err(|error| error.message)?;
    if model.effort.is_some() {
        host.set_session_reasoning(child.clone(), model.effort)
            .await
            .map_err(|error| error.message)?;
    }
    services
        .call(BindReviewAssistantRequest {
            repo_path: repo.to_path_buf(),
            binding: ReviewAssistantBinding {
                session_id: child.clone(),
                ..binding
            },
        })
        .await
        .map_err(|error| error.message)?;
    host.submit_turn(
        child.clone(),
        TurnRequest {
            text: prompt,
            context,
            agent: Some(profile.to_owned()),
            correlation_id: Some(child.clone()),
            ..TurnRequest::default()
        },
    )
    .await
    .map_err(|error| error.message)?;
    Ok(child)
}

/// Add the stack guide's Layers section: one link per written layer guide (kept when present).
fn link_layers(version: &mut GuideVersion, layers: &[GenerationArea]) {
    if version.section(LAYERS_SECTION).is_some()
        || version
            .retired_sections
            .iter()
            .any(|id| id == LAYERS_SECTION)
    {
        return;
    }
    let children = layers
        .iter()
        .enumerate()
        .filter_map(|(index, area)| {
            Some(Section {
                id: format!("{LAYERS_SECTION}.{}", index + 1),
                kind: SectionKind::LayerLink {
                    guide_id: area.guide_id.clone()?,
                    source_id: area.layer.clone().unwrap_or_else(|| area.area_id.clone()),
                },
                title: area.title.clone(),
                body: "This layer has its own guide: open it here, or step to the layer."
                    .to_owned(),
                findings: Vec::new(),
                citations: Vec::new(),
                children: Vec::new(),
                state: SectionState::Written,
                refreshed_from: None,
                body_format: bcode_code_review_models::BodyFormat::Markdown,
                parts: Vec::new(),
                checks: Vec::new(),
            })
        })
        .collect();
    version.outline.push(Section {
        id: LAYERS_SECTION.to_owned(),
        kind: SectionKind::Note,
        title: "Layers".to_owned(),
        body: "Each layer's own guide, bottom first.".to_owned(),
        findings: Vec::new(),
        citations: Vec::new(),
        children,
        state: SectionState::Written,
        refreshed_from: None,
        body_format: bcode_code_review_models::BodyFormat::Markdown,
        parts: Vec::new(),
        checks: Vec::new(),
    });
}

impl FanOutUi {
    /// Forget how the last run was driven: when its areas were read last, idle observations,
    /// and backing off.
    fn reset_driving(&mut self) {
        self.reconcile_at = None;
        self.idle_streak.clear();
        self.backoff = fanout::Backoff::default();
    }
}

impl ReviewSurface {
    /// Read running areas from durable state every `every` (the default when `None`).
    pub const fn set_fan_out_reconcile_every(&mut self, every: Option<std::time::Duration>) {
        self.guide.fan_out.reconcile_every = every;
        self.guide.fan_out.reconcile_at = None;
    }
}

impl super::guide::GuideUi {
    /// Whether a planned fan-out waits for the reviewer's confirmation.
    pub(super) const fn fan_out_confirming(&self) -> bool {
        self.fan_out.confirm.is_some()
    }
}

impl ReviewSurface {
    /// `enter` on a stack guide's layer link: show that layer's guide. Returns whether the
    /// current section is one.
    pub(super) fn open_layer_link(&mut self) -> bool {
        let Some(guide_id) = self
            .guide
            .state
            .active
            .as_ref()
            .and_then(|active| active.current())
            .and_then(|entry| match &entry.kind {
                SectionKind::LayerLink { guide_id, .. } => Some(guide_id.clone()),
                _ => None,
            })
        else {
            return false;
        };
        self.guide.prefer = Some(Prefer::Guide(guide_id));
        self.guide.view = None;
        self.reload_guide();
        self.set_status("showing the layer's guide", StatusSeverity::Info);
        true
    }

    /// While stepping through a stack (`guide.follow_layer`), show the guide of what is on
    /// screen: in one-layer view the shown layer's guide (its stack guide when it has none),
    /// and with the whole stack on screen the stack guide.
    ///
    /// The view followed is only remembered once a guide shows, so a guide still loading when
    /// the view changes is followed once it is in. A fan-out's guide stays while it is written.
    pub(super) fn follow_layer_guide(&mut self) {
        use bcode_code_review_models::GuideScope;
        if !self.services.guide_config().follow_layer {
            return;
        }
        let Some(view) = self.shown_stack_view() else {
            return;
        };
        let shown = if view == super::stack::StackView::OneLayer {
            let Some(source) = self.shown_layer_source() else {
                return;
            };
            Some(source)
        } else {
            None
        };
        let followed = shown.clone().unwrap_or_default();
        if self.guide.followed_layer.as_deref() == Some(followed.as_str()) {
            return;
        }
        let Some(active) = self.guide.state.active.as_ref() else {
            return;
        };
        self.guide.followed_layer = Some(followed);
        // While child agents write the guide, it stays on screen; later steps follow again.
        if self.guide.fan_out.run.is_some() {
            return;
        }
        let live =
            |record: &&bcode_code_review_models::GuideRecord| record.guide.archived_at_ms.is_none();
        let stack_guide = || {
            active
                .guide
                .parent_guide_id
                .clone()
                .filter(|_| matches!(active.guide.scope, GuideScope::Layer { .. }))
                .or_else(|| {
                    self.guide
                        .state
                        .guides
                        .iter()
                        .filter(live)
                        .find(|record| matches!(record.guide.scope, GuideScope::Stack { .. }))
                        .map(|record| record.guide.guide_id.clone())
                })
        };
        let target = match &shown {
            Some(source) => self
                .guide
                .state
                .guides
                .iter()
                .filter(live)
                .find(|record| {
                    matches!(&record.guide.scope, GuideScope::Layer { source_id } if source_id == source)
                })
                .map(|record| record.guide.guide_id.clone())
                .or_else(|| {
                    // Off a layer guide onto a layer without one: back to its stack guide.
                    matches!(active.guide.scope, GuideScope::Layer { .. })
                        .then(stack_guide)
                        .flatten()
                }),
            None => matches!(active.guide.scope, GuideScope::Layer { .. })
                .then(stack_guide)
                .flatten(),
        };
        if let Some(target) = target
            && target != active.guide.guide_id
        {
            self.guide.prefer = Some(Prefer::Guide(target));
            self.guide.view = None;
            self.reload_guide();
        }
    }
}

#[cfg(test)]
mod outline_tests {
    use super::*;

    fn template(name: &str) -> bcode_code_review::guide::template::ResolvedTemplate {
        bcode_code_review::guide::template::resolve_template(
            &bcode_code_review::guide::config::GuideConfig::default(),
            Some(name),
            false,
        )
        .expect("template")
    }

    fn keys(outline: &[OutlineInput]) -> Vec<String> {
        outline
            .iter()
            .map(|section| {
                section
                    .key
                    .clone()
                    .or_else(|| section.kind.clone())
                    .unwrap_or_default()
            })
            .collect()
    }

    #[test]
    fn a_fan_out_plans_the_outline_of_its_template() {
        assert_eq!(
            keys(&template_outline(&template("page"), true)),
            ["page"],
            "a guide written as a page has its one page section"
        );
        let stack = keys(&template_outline(&template("default"), true));
        assert_eq!(
            stack,
            [
                "purpose",
                "before_after",
                "how_it_works",
                "layer_map",
                "key_concepts",
                "scope",
                "reading_order"
            ]
        );
        assert!(
            !keys(&template_outline(&template("default"), false)).contains(&"layer_map".to_owned())
        );
        assert_eq!(
            keys(&template_outline(&template("freeform"), false)),
            ["purpose"]
        );
    }
}
