//! The `agent` step: a child bcode session.
//!
//! The engine dispatches `kind = "agent"` steps (and scripts' `wf.agent(...)`) to the task
//! kind [`AGENT_KIND`] with the input `{ "step": <AgentStep>, "input": <step input> }`.
//!
//! # Lifecycle
//!
//! The kind is `reconcilable`. Each phase:
//!
//! 1. finds or creates the session and turn, committing their identities as memos before
//!    anything can depend on them. Where the turn runs follows the step's `context`:
//!    * `fresh`: when the run belongs to a session, the agent's session is that session's
//!      child. Its id is chosen and committed first, and the child is then spawned with it,
//!      so a phase cut off anywhere reattaches to the same child and turn. Otherwise a
//!      top-level session is created and its id committed right after. A crash between the
//!      two leaves at most one empty session behind;
//!    * `fork`: the run's session is forked as it is when the step starts. The fork's source
//!      is committed before forking, so a repeated fork presents the identical request and
//!      finds the same session;
//!    * `shared`: the turn runs in the run's session itself, next to work that is not the
//!      step's.
//!
//!    Every turn is admitted under an idempotency key derived from the task, so it never
//!    runs twice;
//! 2. reads the turn's result. While the turn runs, the task parks on a durable sleep and
//!    polls again when woken, so no phase stays open for the length of an agent turn.
//!
//! # Where its prompts appear
//!
//! A `fresh` child of the run's session is spawned with an interaction route to that session,
//! and every later turn in it (resumes) carries the same route. The daemon retains the route in
//! the child's canonical creation and admits it only toward that creation parent, so the
//! agent's permission requests and questions show in the launching chat, like a native
//! sub-agent's, while deciding them stays with the child. `shared` turns run in the launching
//! session itself. A `fork` has no creation record the daemon can check cheaply against the
//! run's session, and a top-level `fresh` session has no launching session, so neither is
//! routed: their prompts reach a person through the inbox and its notifications.
//!
//! # Blocked on a person
//!
//! When a poll finds the session waiting for a permission decision or for an answer, the
//! park's checkpoint records it as `waiting_on` (`"permission"` or `"input"`); the next poll
//! that finds no such wait parks without it. [`waiting_on`] reads it back for the run views.
//! It is an observation only: the step keeps polling exactly as for any running turn, and
//! the task's status does not change. Checkpoints written before this field existed simply
//! lack it, and builds that do not know it ignore it.
//!
//! # Lost turns and failures
//!
//! When the daemon running a turn dies, the next daemon recovers the session on its own and
//! ends the turn with an error saying it was interrupted. The step then admits a
//! continuation turn in the same session (under its own idempotency key, memoed like the
//! first) and follows that one instead, a bounded number of times.
//!
//! The step continues a turn only when it counts as lost: it ended as interrupted, or this
//! daemon has shown the session idle for `LOST_TURN_IDLE_MS` with the turn unfinished, whether
//! or not it schedules the session. A session whose activity it cannot tell may be running in
//! another daemon, so the step waits; one another live daemon owns (`session_active_elsewhere`)
//! is waited on too.
//!
//! # Passing problems
//!
//! A session operation that fails for a reason that passes (the daemon cannot be reached or is
//! restarting, the account a child inherits is busy, the session's database is locked, another
//! daemon still owns the session) is repeated after a durable sleep, at most `MAX_RETRIES` times
//! in a row. The repeated operation presents the committed identities, so it finds the child,
//! fork or turn an unanswered earlier one made. Only creating a top-level session has no such identity: a creation whose answer
//! was lost can leave an empty session behind, never a second turn.
//!
//! When the problem outlasts that, the attempt fails as `transient`. An attempt the step's
//! retry policy then starts continues with the same session and turn instead of making others.
//!
//! # Failed turns
//!
//! A turn that failed on its own is not repeated in the session. An unavailable provider and
//! an idle provider stream fail the step as `transient`, so its retry policy decides; any
//! other failure is `terminal`.
//!
//! # Aborts and time-outs
//!
//! An abort or time-out cancels the step's own turn, running or still queued, and then ends the
//! task. The answer to an admission may not have arrived, so a turn that is not memoed is looked
//! up in the session by its idempotency key, once more after `SETTLE_MS` when it is not there,
//! as the admission may still be under way. In a session of the step's own, whatever runs is
//! cancelled when the turn cannot be found; in the run's session (`shared`) nothing is, as that
//! work is someone else's. A lookup or cancellation that fails for a reason that passes is
//! repeated like any other session operation.
//!
//! Detaching the run from its session changes nothing for a step whose turn was admitted. A step
//! that starts after another daemon took the detached run over has no session to use: `fork` and
//! `shared` then fail (`agent_context_requires_session`), and `fresh` creates a top-level
//! session.
//!
//! # Pre-approved tools
//!
//! Every turn the step admits (the first and each continuation) carries the run's
//! [`pre_approved_tools`](bcode_workflow::models::RunRecord::pre_approved_tools), which only the
//! person launching the run sets. The daemon answers with them only prompts its agent policy
//! itself would show for those exact tools in that turn; denials and every other check stand.
//! The run record is durable, so turns admitted after a restart carry the same list.
//!
//! The step's `tools.allow` list limits the agent's tools. Sessions have no deny list, so
//! `tools.deny` is refused (`agent_tools_deny_unsupported`) rather than ignored.
//!
//! # Output
//!
//! | `response` | Output |
//! |---|---|
//! | `text` | `{ "text", "session_id", "turn_id" }` |
//! | `schema` | the structured value the turn produced |
//! | `contribute` | the step input object with `field` set to the value the agent produced |
//!
//! `text` holds all the assistant text of the turn, including what preceded tool calls. The
//! structured value is read from the turn's final answer only, by the same rules the daemon
//! checks it with: the answer may wrap the JSON in a code fence or a sentence. The daemon gives
//! an answer that does not match the schema its correction rounds before the turn ends. With
//! `contribute`, a step input that is not an object is dropped from the output.
//!
//! A turn that ends in error (other than a lost one, see above), or whose structured answer
//! cannot be read, fails the step (`agent_failed`, or `agent_provider_unavailable` and
//! `agent_idle_timeout` for the transient failures; `agent_output_invalid`); the error detail
//! names the session and turn.

pub mod sessions;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use bcode_workflow::models::{
    AgentContext, AgentResponse, AgentStep, EffectClass, TaskError, TaskOutcome, Timestamp,
};
use bcode_workflow::steps::AGENT_KIND;
use bcode_workflow::{PhaseError, PhaseResult, TaskKind, TaskRuntime};
use serde_json::{Value, json};

use bcode_workflow_ui_models::PersonWait;

use self::sessions::{
    Activity, AgentExecution, AgentSessions, AgentTurnRequest, SESSION_ACTIVE_ELSEWHERE,
    SessionError, TurnEnd, TurnResult,
};

/// First poll delay while a turn runs, in milliseconds.
const FIRST_POLL_MS: u64 = 250;

/// Longest poll delay while a turn runs, in milliseconds.
const MAX_POLL_MS: u64 = 5_000;

/// Memo holding the session (and, for a child, its parent).
const SESSION_MEMO: &str = "session";

/// Memo holding the admitted turn.
const TURN_MEMO: &str = "turn";

/// How long the session must show no work, with the turn unfinished, before the turn counts
/// as lost, in milliseconds.
const LOST_TURN_IDLE_MS: u64 = 5_000;

/// Turn outcomes worth trying again later, as the provider's own retries were spent: an
/// unavailable provider and a stalled provider stream.
const TRANSIENT_FAILURES: [&str; 2] = ["provider_unavailable", "idle_timeout"];

/// Checkpoint field recording what the session waited on a person for at the last poll.
const WAITING_ON: &str = "waiting_on";

/// Session memo field naming the session the agent's interactions are routed to.
const ROUTE_FIELD: &str = "route";

/// Memo holding a fork's source.
const FORK_MEMO: &str = "fork";

/// The failure code of a step with a tool deny list.
pub const TOOLS_DENY_UNSUPPORTED: &str = "agent_tools_deny_unsupported";

/// How often in a row a session operation is repeated after a passing problem.
const MAX_RETRIES: u64 = 12;

/// Checkpoint field counting the repeats: `{ "attempt", "count", "code" }`.
const RETRY_FIELD: &str = "retry";

/// Checkpoint field of a step being aborted: `{ "tries", "missed" }`, how often its turn could
/// not be looked up or cancelled in a row, and whether it was not found.
const ABORT_FIELD: &str = "abort";

/// How long an admission that was under way when the step was aborted has to show up in its
/// session, in milliseconds.
const SETTLE_MS: u64 = 2_000;

/// Memo marking an attempt that ended because a passing problem outlasted its retries. The
/// next attempt continues with the identities of the marked one.
const UNANSWERED_MEMO: &str = "unanswered";

/// Continuation turns admitted for lost turns before the step fails.
const MAX_RESUMES: u32 = 3;

/// The text of a continuation turn.
const RESUME_PROMPT: &str = "Your previous turn was interrupted before it finished. Continue \
                             the task and give your final answer.";

/// The `agent` task kind.
pub struct AgentKind {
    sessions: Arc<dyn AgentSessions>,
}

impl std::fmt::Debug for AgentKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("AgentKind").finish_non_exhaustive()
    }
}

impl AgentKind {
    /// An agent kind that runs its sessions through `sessions`.
    #[must_use]
    pub fn new(sessions: Arc<dyn AgentSessions>) -> Self {
        Self { sessions }
    }
}

/// The session a task's agent runs in, as memoed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSession {
    /// The session.
    pub session: String,
    /// The current turn, once admitted.
    pub turn: Option<String>,
    /// How many times a lost turn was resumed with a continuation turn.
    pub resumes: u32,
    /// Whether the session is the run's own (`context = "shared"`).
    pub shared: bool,
    /// The session whose view shows this session's permission requests and questions: the
    /// run's session, for a child spawned with that route. Every turn admitted in the session
    /// carries it, so resumes surface there too.
    pub interaction_destination: Option<String>,
}

/// The attempt whose session and turn the current attempt uses: its own, unless the attempts
/// before it ended without learning what became of theirs.
fn identity_attempt(record: &bcode_workflow::models::TaskRecord) -> u32 {
    let mut attempt = record.attempt;
    while attempt > 0
        && record
            .memos
            .contains_key(&memo_name(UNANSWERED_MEMO, attempt - 1))
    {
        attempt -= 1;
    }
    attempt
}

/// The session and turn memoed on a running agent task, keyed per attempt.
#[must_use]
pub fn memoed_session(record: &bcode_workflow::models::TaskRecord) -> Option<AgentSession> {
    let attempt = identity_attempt(record);
    let memo = record.memos.get(&memo_name(SESSION_MEMO, attempt))?;
    let session = memo.get("id")?.as_str()?.to_owned();
    let shared = memo.get("shared").and_then(Value::as_bool).unwrap_or(false);
    // Memos written before routing existed lack it: their children were spawned without a
    // route, and a route the daemon never retained would be refused.
    let interaction_destination = memo
        .get(ROUTE_FIELD)
        .and_then(Value::as_str)
        .map(str::to_owned);
    let turn_memo = |resume: u32| {
        record
            .memos
            .get(&turn_memo(attempt, resume))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let mut resumes = 0;
    while turn_memo(resumes + 1).is_some() {
        resumes += 1;
    }
    Some(AgentSession {
        session,
        turn: turn_memo(resumes),
        resumes,
        shared,
        interaction_destination,
    })
}

/// The memo of the turn admitted for `attempt`: the first, or resume number `resume`.
fn turn_memo(attempt: u32, resume: u32) -> String {
    let base = memo_name(TURN_MEMO, attempt);
    if resume == 0 {
        base
    } else {
        format!("{base}#{resume}")
    }
}

/// The idempotency key of the turn admitted for `attempt`: the first, or resume number `resume`.
fn turn_key(runtime: &TaskRuntime, attempt: u32, resume: u32) -> String {
    let base = format!(
        "workflow/{}/{}/{attempt}",
        runtime.run_id(),
        runtime.task_id()
    );
    if resume == 0 {
        base
    } else {
        format!("{base}/resume-{resume}")
    }
}

/// What a live agent task's session waited on a person for at its last poll, as its
/// checkpoint records it. `None` for other kinds, ended tasks and unknown values.
#[must_use]
pub fn waiting_on(record: &bcode_workflow::models::TaskRecord) -> Option<PersonWait> {
    if record.kind != AGENT_KIND || !record.is_live() {
        return None;
    }
    let value = record.state.checkpoint()?.get(WAITING_ON)?;
    serde_json::from_value(value.clone()).ok()
}

/// The session named by an ended agent task's output or error detail.
#[must_use]
pub fn recorded_session(value: &Value) -> Option<String> {
    value.get("session_id")?.as_str().map(str::to_owned)
}

fn memo_name(base: &str, attempt: u32) -> String {
    format!("{base}@{attempt}")
}

fn session_error(error: &SessionError) -> TaskError {
    if error.transient {
        TaskError::transient(error.code.clone(), error.message.clone())
    } else {
        TaskError::terminal(error.code.clone(), error.message.clone())
    }
}

/// Why a phase of the step did not go on.
enum StepError {
    /// A session operation failed; a passing problem is tried again.
    Session(SessionError),
    /// Anything else, which ends the phase.
    Phase(PhaseError),
}

impl From<SessionError> for StepError {
    fn from(error: SessionError) -> Self {
        Self::Session(error)
    }
}

impl From<PhaseError> for StepError {
    fn from(error: PhaseError) -> Self {
        Self::Phase(error)
    }
}

impl From<TaskError> for StepError {
    fn from(error: TaskError) -> Self {
        Self::Phase(error.into())
    }
}

/// The step and its input, from the task input.
fn step_of(input: &Value) -> Result<(AgentStep, Value), TaskError> {
    let step = input
        .get("step")
        .cloned()
        .ok_or_else(|| TaskError::terminal("invalid_input", "agent task without a step"))?;
    let step: AgentStep = serde_json::from_value(step)
        .map_err(|error| TaskError::terminal("invalid_input", error.to_string()))?;
    Ok((step, input.get("input").cloned().unwrap_or(Value::Null)))
}

/// The tools the agent may use; all when the step lists none.
fn tool_allowlist(step: &AgentStep) -> Option<Vec<String>> {
    step.tools
        .as_ref()
        .filter(|tools| !tools.allow.is_empty())
        .map(|tools| tools.allow.clone())
}

/// The prompt the agent receives: the step's prompt, then its input as JSON.
fn prompt(step: &AgentStep, input: &Value) -> String {
    if input.is_null() {
        return step.prompt.clone();
    }
    let input = serde_json::to_string_pretty(input).unwrap_or_default();
    format!("{}\n\nInput:\n```json\n{input}\n```", step.prompt)
}

/// The structured output the response asks for.
fn structured_output(step: &AgentStep, output_schema: Option<&Value>) -> Option<(Value, u32)> {
    match &step.response {
        AgentResponse::Text => None,
        AgentResponse::Schema {
            schema,
            max_corrections,
        } => Some((schema.0.clone(), max_corrections.unwrap_or(2))),
        AgentResponse::Contribute { field } => {
            let property = output_schema
                .and_then(|schema| schema.get("properties"))
                .and_then(|properties| properties.get(field))
                .cloned()
                .unwrap_or_else(|| json!({}));
            Some((
                json!({
                    "type": "object",
                    "properties": { field: property },
                    "required": [field],
                }),
                2,
            ))
        }
    }
}

/// The structured output the task's step asks for.
fn requested_output(runtime: &TaskRuntime, step: &AgentStep) -> Option<(Value, u32)> {
    structured_output(
        step,
        runtime
            .record()
            .output_schema
            .as_ref()
            .map(|schema| &schema.0),
    )
}

/// The step's output from a completed turn: all its `text`, or the value in its final
/// `answer` that satisfies the requested `schema`.
fn output(
    step: &AgentStep,
    input: &Value,
    session: &AgentSession,
    schema: Option<&Value>,
    text: Option<String>,
    answer: Option<&str>,
) -> Result<Value, TaskError> {
    let turn = session.turn.as_deref().unwrap_or_default();
    let structured = || -> Result<Value, TaskError> {
        let problem = match answer {
            None => "the agent gave no answer".to_owned(),
            Some(answer) => {
                match bcode_model_provider_runtime::extract_structured_json_candidate(
                    answer,
                    |value| {
                        schema.is_none_or(|schema| {
                            bcode_workflow::schema::check_value(schema, value).is_ok()
                        })
                    },
                ) {
                    Ok(value) => return Ok(value),
                    Err(problem) => problem,
                }
            }
        };
        Err(TaskError::terminal(
            "agent_output_invalid",
            format!("the agent did not answer with the requested JSON: {problem}"),
        )
        .with_detail(json!({
            "session_id": session.session,
            "turn_id": turn,
            "text": answer,
        })))
    };
    match &step.response {
        AgentResponse::Text => Ok(json!({
            "text": text.unwrap_or_default(),
            "session_id": session.session,
            "turn_id": turn,
        })),
        AgentResponse::Schema { .. } => structured(),
        AgentResponse::Contribute { field } => {
            let answer = structured()?;
            let value = answer.get(field).cloned().unwrap_or(answer);
            let mut merged = match input {
                Value::Object(object) => object.clone(),
                _ => serde_json::Map::new(),
            };
            merged.insert(field.clone(), value);
            Ok(Value::Object(merged))
        }
    }
}

impl AgentKind {
    /// Admit the task's first turn where the step's `context` puts it, committing the session
    /// it runs in first. Returns the turn's id.
    async fn admit_first_turn(
        &self,
        runtime: &mut TaskRuntime,
        step: &AgentStep,
        request: &AgentTurnRequest,
    ) -> Result<String, StepError> {
        let attempt = identity_attempt(runtime.record());
        let session_memo = memo_name(SESSION_MEMO, attempt);
        let calling = runtime.run().session.clone();
        match (step.context, calling) {
            (AgentContext::Shared | AgentContext::Fork, None) => Err(TaskError::terminal(
                "agent_context_requires_session",
                "a `fork` or `shared` agent step needs a run started from a session",
            )
            .into()),
            (AgentContext::Shared, Some(parent)) => {
                runtime
                    .memo(&session_memo, json!({ "id": parent, "shared": true }))
                    .await?;
                Ok(self.sessions.submit(&parent, request).await?)
            }
            (AgentContext::Fork, Some(parent)) => {
                let session = if let Some(session) = memoed_session(runtime.record()) {
                    session.session
                } else {
                    let fork_memo = memo_name(FORK_MEMO, attempt);
                    let source = if let Some(source) = runtime.record().memos.get(&fork_memo) {
                        source.clone()
                    } else {
                        let source = self.sessions.fork_source(&parent).await?;
                        runtime.memo(&fork_memo, source).await?
                    };
                    let forked = self
                        .sessions
                        .fork(&source, &request.idempotency_key, &request.title)
                        .await?;
                    let chosen = runtime.memo(&session_memo, json!({ "id": forked })).await?;
                    chosen["id"].as_str().unwrap_or(&forked).to_owned()
                };
                Ok(self.sessions.submit(&session, request).await?)
            }
            (AgentContext::Fresh, Some(parent)) => {
                // The child's prompts appear in the launching session's view as well. The route
                // is memoed with the child's identity so a repeated spawn presents the identical
                // request: a child memoed without one is spawned without one.
                let candidate = json!({
                    "id": bcode_session_models::SessionId::new().to_string(),
                    "parent": parent,
                    ROUTE_FIELD: parent,
                });
                let chosen = runtime.memo(&session_memo, candidate).await?;
                let child = chosen["id"].as_str().unwrap_or_default().to_owned();
                let parent = chosen["parent"].as_str().unwrap_or(&parent).to_owned();
                let mut request = request.clone();
                request.interaction_destination = chosen[ROUTE_FIELD].as_str().map(str::to_owned);
                Ok(self.sessions.spawn_child(&parent, &child, &request).await?)
            }
            (AgentContext::Fresh, None) => {
                let session = if let Some(session) = memoed_session(runtime.record()) {
                    session.session
                } else {
                    let created = self
                        .sessions
                        .create_session(&request.title, &request.working_directory)
                        .await?;
                    let chosen = runtime
                        .memo(&session_memo, json!({ "id": created }))
                        .await?;
                    chosen["id"].as_str().unwrap_or(&created).to_owned()
                };
                Ok(self.sessions.submit(&session, request).await?)
            }
        }
    }

    /// Find or start the task's session and turn.
    async fn ensure_turn(
        &self,
        runtime: &mut TaskRuntime,
        step: &AgentStep,
        input: &Value,
    ) -> Result<AgentSession, StepError> {
        let attempt = identity_attempt(runtime.record());
        if let Some(session) = memoed_session(runtime.record())
            && session.turn.is_some()
        {
            return Ok(session);
        }
        let working_directory: PathBuf =
            runtime.run().working_directory.clone().ok_or_else(|| {
                TaskError::terminal(
                    "working_directory_required",
                    "the agent step needs the run's working directory: start the run from a \
                     workspace",
                )
            })?;
        let title = runtime.record().step_key.as_ref().map_or_else(
            || format!("workflow {}", runtime.run().definition.name),
            |step_key| format!("{} · {step_key}", runtime.run().definition.name),
        );
        let request = AgentTurnRequest {
            title,
            working_directory,
            prompt: prompt(step, input),
            execution: AgentExecution {
                profile: step.profile.clone(),
                model: step.model.clone(),
                tool_allowlist: tool_allowlist(step),
                structured_output: requested_output(runtime, step),
                pre_approved_tools: runtime.run().pre_approved_tools.clone(),
                recipe: launch_recipe(runtime)?,
            },
            idempotency_key: turn_key(runtime, attempt, 0),
            interaction_destination: None,
        };
        let turn = self.admit_first_turn(runtime, step, &request).await?;
        runtime
            .memo(&turn_memo(attempt, 0), Value::String(turn))
            .await?;
        Ok(memoed_session(runtime.record()).ok_or_else(|| {
            TaskError::ambiguous("memo_lost", "the agent session memo was not committed")
        })?)
    }
}

/// The launching client's model selection the run recorded, if any.
///
/// A launch context this build cannot read fails the step rather than running it with the
/// daemon's configuration in place of the selection it names.
fn launch_recipe(
    runtime: &TaskRuntime,
) -> Result<Option<Box<bcode_session_models::SubmissionExecutionDescriptor>>, TaskError> {
    let Some(value) = runtime.run().launch_context.as_ref() else {
        return Ok(None);
    };
    let unsupported = || {
        TaskError::terminal(
            "launch_context_unsupported",
            "this run was started by a newer bcode that recorded its model selection in a form \
             this build cannot read; let a daemon of that version run it",
        )
    };
    let context =
        serde_json::from_value::<bcode_workflow_plugin_models::RunLaunchContext>(value.clone())
            .map_err(|_| unsupported())?;
    if context.version != bcode_workflow_plugin_models::RunLaunchContext::VERSION {
        return Err(unsupported());
    }
    Ok(context.execution_recipe)
}

/// Why a step with a tool deny list is refused.
const TOOLS_DENY_MESSAGE: &str = "agent sessions take a tool allow list only, so `tools.deny` \
                                  cannot be honoured; list the tools the agent may use in \
                                  `tools.allow` instead";

/// How long to wait before the next try after `tries` of them.
fn backoff_ms(tries: u64) -> u64 {
    FIRST_POLL_MS
        .saturating_mul(1_u64 << tries.min(16))
        .min(MAX_POLL_MS)
}

/// Park until the next poll of the session's turn, keeping when it was first seen idle and
/// what it waits on a person for, if anything.
async fn park(
    runtime: &mut TaskRuntime,
    session: &AgentSession,
    idle_since: Option<u64>,
    waiting_on: Option<PersonWait>,
) -> PhaseResult {
    let polls = runtime
        .checkpoint()
        .get("polls")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let until: Timestamp = runtime.now().plus_millis(backoff_ms(polls));
    let mut checkpoint = json!({
        "polls": polls + 1,
        "idle_since": idle_since,
        "session_id": session.session,
        "turn_id": session.turn,
    });
    if let Some(wait) = waiting_on {
        checkpoint[WAITING_ON] = serde_json::to_value(wait).unwrap_or(Value::Null);
    }
    runtime.sleep(Some(until), Vec::new(), checkpoint).await
}

impl AgentKind {
    /// Admit a continuation turn in the session whose turn was lost, and poll it next.
    async fn resume(
        &self,
        runtime: &mut TaskRuntime,
        step: &AgentStep,
        session: &AgentSession,
    ) -> Result<(), StepError> {
        let detail = json!({ "session_id": session.session, "turn_id": session.turn });
        if session.resumes >= MAX_RESUMES {
            return Err(TaskError::ambiguous(
                "agent_turn_lost",
                "the agent's turn was lost repeatedly without finishing",
            )
            .with_detail(detail)
            .into());
        }
        let resume = session.resumes + 1;
        let attempt = identity_attempt(runtime.record());
        let working_directory = runtime.run().working_directory.clone().unwrap_or_default();
        let request = AgentTurnRequest {
            title: "resume".to_owned(),
            working_directory,
            prompt: RESUME_PROMPT.to_owned(),
            execution: AgentExecution {
                profile: step.profile.clone(),
                model: step.model.clone(),
                tool_allowlist: tool_allowlist(step),
                structured_output: requested_output(runtime, step),
                pre_approved_tools: runtime.run().pre_approved_tools.clone(),
                recipe: launch_recipe(runtime)?,
            },
            idempotency_key: turn_key(runtime, attempt, resume),
            interaction_destination: session.interaction_destination.clone(),
        };
        tracing::info!(
            session = session.session,
            resume,
            "workflow: resuming an agent turn that was lost"
        );
        // Clear what is left of the lost turn, so the continuation runs.
        match self
            .sessions
            .cancel(&session.session, session.turn.as_deref(), !session.shared)
            .await
        {
            Err(error) if error.code == SESSION_ACTIVE_ELSEWHERE => {
                return Ok(park(runtime, session, None, None).await?);
            }
            Err(error) => tracing::debug!(%error, "workflow: cannot clear a lost agent turn"),
            Ok(()) => {}
        }
        let turn = match self.sessions.submit(&session.session, &request).await {
            Ok(turn) => turn,
            Err(error) if error.code == SESSION_ACTIVE_ELSEWHERE => {
                return Ok(park(runtime, session, None, None).await?);
            }
            Err(error) => return Err(error.into()),
        };
        runtime
            .memo(&turn_memo(attempt, resume), Value::String(turn))
            .await?;
        let until = runtime.now().plus_millis(FIRST_POLL_MS);
        Ok(runtime
            .sleep(
                Some(until),
                Vec::new(),
                json!({ "polls": 0, "session_id": session.session }),
            )
            .await?)
    }

    /// Cancel the turn an aborted step runs in `session`, and nothing there that is not the
    /// step's. Returns false when no turn is known and none was found, unless it was already
    /// `missed` once: the admission may still be under way.
    async fn cancel_own_turn(
        &self,
        runtime: &TaskRuntime,
        session: &AgentSession,
        missed: bool,
    ) -> Result<bool, SessionError> {
        let record = runtime.record();
        // The turn whose admission may have gone unanswered: the first, or the next resume.
        let resume = session.turn.as_ref().map_or(0, |_| session.resumes + 1);
        let key = turn_key(runtime, identity_attempt(record), resume);
        let since = record.started_at.unwrap_or(record.created_at);
        let found = match self
            .sessions
            .find_turn(&session.session, &key, since.millis())
            .await
        {
            Ok(found) => found,
            Err(error) => {
                // The memoed turn need not wait for the lookup.
                if session.turn.is_some() {
                    self.sessions
                        .cancel(&session.session, session.turn.as_deref(), !session.shared)
                        .await?;
                }
                if error.transient || session.shared {
                    return Err(error);
                }
                // A child that was not created, or not yet, has no history to read.
                None
            }
        };
        let turn = found.as_deref().or(session.turn.as_deref());
        if turn.is_none() && !missed {
            return Ok(false);
        }
        if turn.is_some() || !session.shared {
            self.sessions
                .cancel(&session.session, turn, !session.shared)
                .await?;
        }
        Ok(true)
    }

    /// Find or start the turn, then finish the step from its result or wait for it.
    async fn follow(&self, runtime: &mut TaskRuntime) -> Result<(), StepError> {
        let (step, input) = step_of(runtime.input())?;
        if step
            .tools
            .as_ref()
            .is_some_and(|tools| !tools.deny.is_empty())
        {
            return Err(TaskError::terminal(TOOLS_DENY_UNSUPPORTED, TOOLS_DENY_MESSAGE).into());
        }
        let session = self.ensure_turn(runtime, &step, &input).await?;
        let turn = session.turn.clone().unwrap_or_default();
        let result = match self.sessions.turn_result(&session.session, &turn).await {
            Ok(result) => result,
            Err(error) if error.code == SESSION_ACTIVE_ELSEWHERE => {
                return Ok(park(runtime, &session, None, None).await?);
            }
            Err(error) => return Err(error.into()),
        };
        let Some(TurnResult {
            outcome,
            text,
            answer,
        }) = result
        else {
            let activity = match self.sessions.activity(&session.session).await {
                Ok(activity) => activity,
                Err(error) if error.code == SESSION_ACTIVE_ELSEWHERE => Activity::Unknown,
                Err(error) => return Err(error.into()),
            };
            // Only a session this daemon schedules can be seen to have lost its turn; one it
            // does not may be running elsewhere, and is recovered by its own daemon or this
            // one's takeover.
            let idle_since = (activity == Activity::Idle).then(|| {
                runtime
                    .checkpoint()
                    .get("idle_since")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(|| runtime.now().0)
            });
            if idle_since
                .is_some_and(|since| runtime.now().0.saturating_sub(since) >= LOST_TURN_IDLE_MS)
            {
                return self.resume(runtime, &step, &session).await;
            }
            let waiting_on = match activity {
                Activity::WaitingOnPerson(wait) => Some(wait),
                Activity::Busy | Activity::Idle | Activity::Unknown => None,
            };
            return Ok(park(runtime, &session, idle_since, waiting_on).await?);
        };
        let detail = json!({ "session_id": session.session, "turn_id": turn });
        match outcome {
            TurnEnd::Completed => {
                let requested = requested_output(runtime, &step);
                let value = output(
                    &step,
                    &input,
                    &session,
                    requested.as_ref().map(|(schema, _)| schema),
                    text,
                    answer.as_deref(),
                )?;
                Ok(runtime.complete(value).await?)
            }
            TurnEnd::Cancelled => Err(TaskError::terminal(
                "agent_cancelled",
                "the agent's turn was cancelled outside the workflow",
            )
            .with_detail(detail)
            .into()),
            TurnEnd::Failed { reason, message }
                if reason == "error"
                    && message
                        .as_deref()
                        .is_some_and(bcode_session_models::is_interrupted_turn_message) =>
            {
                self.resume(runtime, &step, &session).await
            }
            TurnEnd::Failed { reason, message } => {
                let message =
                    message.unwrap_or_else(|| format!("the agent's turn ended with {reason}"));
                let error = if TRANSIENT_FAILURES.contains(&reason.as_str()) {
                    TaskError::transient(format!("agent_{reason}"), message)
                } else {
                    TaskError::terminal("agent_failed", message)
                };
                Err(error.with_detail(detail).into())
            }
        }
    }
}

/// Sleep before the phase is repeated because a session operation failed for a reason that
/// passes. Fails the attempt with `error` once it was repeated often enough.
async fn retry_later(runtime: &mut TaskRuntime, error: &SessionError) -> PhaseResult {
    let attempt = runtime.record().attempt;
    // A new attempt starts with the last one's checkpoint, but with its own count.
    let count = runtime
        .checkpoint()
        .get(RETRY_FIELD)
        .filter(|retry| retry.get("attempt") == Some(&json!(attempt)))
        .and_then(|retry| retry.get("count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if count >= MAX_RETRIES {
        runtime
            .memo(&memo_name(UNANSWERED_MEMO, attempt), Value::Bool(true))
            .await?;
        return Err(session_error(error).into());
    }
    tracing::debug!(%error, count, "workflow: an agent session operation is tried again");
    let until = runtime.now().plus_millis(backoff_ms(count));
    let mut checkpoint = json!({
        "polls": runtime.checkpoint().get("polls").and_then(Value::as_u64).unwrap_or(0),
        RETRY_FIELD: { "attempt": attempt, "count": count + 1, "code": error.code },
    });
    if let Some(session) = memoed_session(runtime.record()) {
        checkpoint["session_id"] = Value::String(session.session);
        checkpoint["turn_id"] = json!(session.turn);
    }
    runtime.sleep(Some(until), Vec::new(), checkpoint).await
}

#[async_trait]
impl TaskKind for AgentKind {
    fn name(&self) -> &'static str {
        AGENT_KIND
    }

    fn effect(&self) -> EffectClass {
        EffectClass::Reconcilable
    }

    async fn run_phase(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        match self.follow(runtime).await {
            Ok(()) => Ok(()),
            Err(StepError::Session(error)) if error.transient => retry_later(runtime, &error).await,
            Err(StepError::Session(error)) => Err(session_error(&error).into()),
            Err(StepError::Phase(error)) => Err(error),
        }
    }

    async fn abort(&self, runtime: &mut TaskRuntime) -> PhaseResult {
        if let Some(session) = memoed_session(runtime.record()) {
            let progress = runtime.checkpoint().get(ABORT_FIELD).cloned();
            let progress = progress.unwrap_or_default();
            let tries = progress.get("tries").and_then(Value::as_u64).unwrap_or(0);
            let missed = progress.get("missed") == Some(&Value::Bool(true));
            let again = match self.cancel_own_turn(runtime, &session, missed).await {
                Ok(true) => None,
                Ok(false) => Some((SETTLE_MS, json!({ "tries": tries, "missed": true }))),
                Err(error) if error.transient && tries < MAX_RETRIES => Some((
                    backoff_ms(tries),
                    json!({ "tries": tries + 1, "missed": missed }),
                )),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        session = session.session,
                        turn = session.turn,
                        "workflow: cannot cancel an aborted agent"
                    );
                    None
                }
            };
            if let Some((delay, progress)) = again {
                let until = runtime.now().plus_millis(delay);
                let checkpoint = json!({
                    "session_id": session.session,
                    "turn_id": session.turn,
                    ABORT_FIELD: progress,
                });
                return runtime.sleep(Some(until), Vec::new(), checkpoint).await;
            }
        }
        let reason = runtime.record().abort_reason.clone();
        runtime.finish(TaskOutcome::Aborted { reason }).await
    }
}

#[cfg(test)]
mod tests;
