//! Agents that work without a terminal.
//!
//! `bcode session start` makes a session with its first message, for Bcode's own agent or for a
//! harness. Bcode's own agent works in the daemon and needs nobody. A harness is different: the
//! daemon delivers permission decisions and queued messages to it only while a client is attached
//! (see `docs/daemon-dormancy.md`). A terminal is such a client. Without one, a small process of
//! this program, [`attend`], delivers the message and stays attached until the agent is done, also
//! when the shell or the SSH connection that began it is gone. It decides nothing itself: what the
//! user's permissions do not allow, and what the agent asks, waits in the session for an answer.

use crate::{BcodeClient, CliError, PromptInput};
use bcode_client::{ManagedSessionClient, ManagedSessionCommandHandle, ManagedSessionConnection};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessDeliveryState, HarnessFailure, HarnessInstance,
    HarnessModelsResponseKind, HarnessOpenRequest, HarnessRequest, HarnessRequestKind,
    HarnessServiceResponseKind,
};
use bcode_model::execution::{ExecutionModel, ExecutionModelSelection, ExecutionRoute};
use bcode_plugin_sdk::managed_session::{
    self as managed, CallOperation, ManagedSessionCall, contract::client as endpoint,
};
use bcode_session_models::{
    ExternalHarnessResponseKind, SessionActivityState, SessionId, TurnAdmission,
};
use clap::{Args, Parser as _};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    io::Write as _,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};

/// How often the process that stays with an agent looks whether it is done.
const LOOK: Duration = Duration::from_secs(5);

/// After how many looks the daemon is asked again to supply the agent. It keeps on if it still does,
/// and begins again if it had to stop, so that the agent never waits for an answer that nobody gives.
const LOOKS_PER_WATCH: u32 = 6;

/// How often attaching is tried, a second apart, and how often a lost connection is made again.
const TRIES: u32 = 5;

/// How long what comes before a message is tried again. A computer whose disk is still being
/// filled needs minutes for what usually takes seconds.
const PATIENCE: Duration = Duration::from_mins(5);

/// The pause between two tries.
const PAUSE: Duration = Duration::from_secs(5);

/// How long one answer may take. Where a second try is not safe, waiting is all that helps.
const ANSWER: Duration = Duration::from_mins(2);

/// How long the first turn of Bcode's own agent is watched for a failure before it asks its model
/// anything. Usually it asks within a second, which ends the wait. A provider that cannot be reached
/// takes longer: connecting to one ends after ten seconds.
const BEGINNING: Duration = Duration::from_secs(15);

/// How much of a new session's history is read to see how its first turn began.
const BEGINNING_EVENTS: usize = 64;

/// The new session of `bcode session start`, and its first message.
#[derive(Debug, Args)]
pub struct StartOptions {
    /// The first message.
    message: Option<String>,
    /// Read the message from this file.
    #[arg(long, value_name = "FILE")]
    file: Option<PathBuf>,
    /// Read the message from standard input.
    #[arg(long)]
    stdin: bool,
    /// The harness whose agent does the work: the name of one that is set up in Bcode, or of a
    /// tool that is installed here, such as "claude-code". Bcode's own agent does it without this.
    #[arg(long, value_name = "NAME")]
    harness: Option<String>,
    /// The model, by its ID or name. The agent's own choice without this.
    #[arg(long)]
    model: Option<String>,
    /// The plugin that provides the model to Bcode's own agent.
    #[arg(
        long,
        value_name = "PLUGIN",
        requires = "model",
        conflicts_with = "harness"
    )]
    provider: Option<String>,
    /// The directory the agent works in. The current one without this.
    #[arg(long, value_name = "DIR")]
    cwd: Option<PathBuf>,
    /// The name of the session.
    #[arg(long)]
    name: Option<String>,
    /// Print the result as JSON.
    #[arg(long)]
    json: bool,
}

fn failed(message: impl Into<String>) -> CliError {
    CliError::InvalidArguments(message.into())
}

/// Why the agent did not get a message, which is no mistake in the arguments.
fn not_taken(reason: impl Into<String>) -> CliError {
    CliError::MessageNotTaken(reason.into())
}

/// Why a harness refused something, as the end of a sentence.
const fn cause(failure: HarnessFailure) -> &'static str {
    match failure {
        HarnessFailure::Conflict => "it is still at work or waits for an answer",
        HarnessFailure::Unavailable => "its tool cannot be reached now",
        HarnessFailure::StaleGeneration => "it was started anew meanwhile",
        HarnessFailure::Authentication => "its tool is not signed in",
        HarnessFailure::Policy => "the settings of Bcode or of its tool do not allow it",
        HarnessFailure::Unsupported | HarnessFailure::InvalidRequest => {
            "its tool does not know how to do that"
        }
        HarnessFailure::Uncertain => "its tool gave no clear answer",
    }
}

/// What `failure` means for a message to the agent of `session_id`, and what to do about it.
fn why_not_taken(session_id: SessionId, failure: HarnessFailure) -> String {
    let id = session_id;
    let advice = match failure {
        HarnessFailure::Conflict => format!(
            "`bcode session activity {id}` shows what it does. Send the message again when that \
             is done, or end it with `bcode cancel {id}`"
        ),
        HarnessFailure::Unavailable => {
            format!("Send the message again later. `bcode tui {id}` shows the session")
        }
        HarnessFailure::StaleGeneration => "Send the message again".to_owned(),
        HarnessFailure::Authentication => "Sign in, then send the message again".to_owned(),
        HarnessFailure::Policy => "Change them, or start another session".to_owned(),
        HarnessFailure::Unsupported | HarnessFailure::InvalidRequest => {
            return "the agent did not take the message, because its tool cannot take a message \
                    like this. Change the message, or start another session"
                .to_owned();
        }
        HarnessFailure::Uncertain => {
            return format!(
                "it is not certain that the agent got the message. Look at the session with \
                 `bcode tui {id}` before sending it again"
            );
        }
    };
    let cause = cause(failure);
    format!("the agent did not take the message, because {cause}. {advice}")
}

/// As [`failed`], when the same may work later.
fn no_answer(message: String) -> CliError {
    CliError::Client(bcode_client::ClientError::Server {
        code: "managed_session_unavailable".to_owned(),
        message,
    })
}

/// Why an agent was not given a message.
#[derive(Debug)]
struct NotGiven {
    error: CliError,
    fate: Fate,
}

/// What is known of a message that an agent was not given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    /// The agent does not have it.
    Without,
    /// The agent may have it all the same, so it must not simply be given again.
    Perhaps,
    /// The agent does not need it: the session went on by itself, or somebody cancelled its wait.
    WentOn,
}

impl Fate {
    fn of(failure: HarnessFailure) -> Self {
        if failure == HarnessFailure::Uncertain {
            Self::Perhaps
        } else {
            Self::Without
        }
    }
}

impl From<CliError> for NotGiven {
    fn from(error: CliError) -> Self {
        Self {
            error,
            fate: Fate::Without,
        }
    }
}

/// Whether the same may work later, because something did not answer in time.
fn may_work_later(error: &CliError) -> bool {
    use bcode_client::ClientError;
    match error {
        CliError::Client(error) | CliError::Tui(bcode_tui::TuiError::Client(error)) => {
            match error {
                ClientError::RequestTimeout { .. }
                | ClientError::ConnectTimeout { .. }
                | ClientError::DaemonStartupTimeout { .. } => true,
                // It ended at once, and would do so again.
                ClientError::DaemonStart(_) => false,
                ClientError::Server { code, .. } => matches!(
                    code.as_str(),
                    "managed_session_deadline"
                        | "managed_session_unavailable"
                        | "managed_session_uncertain"
                        | bcode_client::DAEMON_ANSWERS_REQUEST
                ),
                error => {
                    error.is_daemon_unavailable()
                        || ManagedSessionClient::start_may_succeed_later(error)
                }
            }
        }
        // See `bcode_tui::harness_instance`.
        CliError::Tui(bcode_tui::TuiError::Io(error)) => !matches!(
            error.kind(),
            std::io::ErrorKind::NotFound
                | std::io::ErrorKind::InvalidInput
                | std::io::ErrorKind::Unsupported
        ),
        _ => false,
    }
}

/// Do something that gives no message to an agent, again and again while it may still work.
async fn patiently<T, F>(patience: Duration, mut attempt: impl FnMut() -> F) -> Result<T, CliError>
where
    F: Future<Output = Result<T, CliError>> + Send,
{
    let end = tokio::time::Instant::now() + patience;
    let mut said = String::new();
    loop {
        // The futures of a session's start are large.
        match Box::pin(attempt()).await {
            Err(error) if may_work_later(&error) && tokio::time::Instant::now() + PAUSE < end => {
                let reason = error.to_string();
                if reason != said {
                    eprintln!("not ready yet, trying again: {reason}");
                    said = reason;
                }
                tokio::time::sleep(PAUSE).await;
            }
            result => return result,
        }
    }
}

/// A client that waits long for each answer.
fn harness_client() -> ManagedSessionClient {
    let client = ManagedSessionClient::default_endpoint();
    let answer = client.request_timeout().max(ANSWER);
    client.with_request_timeout(answer)
}

/// Start a session, give its agent the first message, and return once the agent has it. A turn
/// that fails before the agent asks its model anything is a failure of the start.
///
/// What comes before the message is tried again for a while when something does not answer in
/// time. The message itself is given once.
pub async fn start(options: StartOptions) -> Result<(), CliError> {
    let json = options.json;
    match Box::pin(start_session(options)).await {
        Ok(session_id) => {
            if json {
                println!("{}", serde_json::json!({ "session_id": session_id }));
            } else {
                println!("{session_id}");
            }
            Ok(())
        }
        Err(NotGiven { error, fate }) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "error": error.to_string(),
                        "message_may_have_arrived": fate == Fate::Perhaps,
                    })
                );
            }
            Err(error)
        }
    }
}

async fn start_session(options: StartOptions) -> Result<SessionId, NotGiven> {
    let text = PromptInput {
        message: options.message,
        file: options.file,
        stdin: options.stdin,
    }
    .read()?;
    let directory = options.cwd.unwrap_or_else(|| PathBuf::from("."));
    let directory = std::fs::canonicalize(&directory)
        .ok()
        .filter(|directory| directory.is_dir())
        .ok_or_else(|| failed(format!("there is no directory {}", directory.display())))?;
    // Bcode reads a project's settings from the directory that it is started in.
    std::env::set_current_dir(&directory).map_err(CliError::from)?;
    if let Some(harness) = &options.harness {
        let instance = patiently(PATIENCE, || async {
            Ok(bcode_tui::harness_instance(harness).await?)
        })
        .await?;
        // A start that got no answer may have left a session. It has no message, and the next one
        // is another session.
        let session_id = patiently(PATIENCE, || async {
            open(instance.clone(), options.model.as_deref(), &directory).await
        })
        .await?;
        if options.name.is_some() {
            patiently(PATIENCE, || async {
                BcodeClient::default_endpoint()
                    .rename_session(session_id, options.name.clone())
                    .await?;
                Ok(())
            })
            .await?;
        }
        hand_over(session_id, &directory, Errand::Message(&text, None))
            .await
            .map_err(|failure| without_the_message(session_id, &failure))?;
        Ok(session_id)
    } else {
        start_own(
            options.name,
            options.provider,
            options.model,
            directory,
            text,
        )
        .await
    }
}

/// Says which session is there although its message did not arrive, or perhaps did not.
fn without_the_message(session_id: SessionId, NotGiven { error, fate }: &NotGiven) -> NotGiven {
    NotGiven {
        error: not_taken(if *fate == Fate::Perhaps {
            format!(
                "it is not certain that the agent of session {session_id} got the message. Look \
                 at the session before giving it again: {error}"
            )
        } else {
            format!(
                "session {session_id} was made, but its agent did not take the message: {error}"
            )
        }),
        fate: *fate,
    }
}

/// A session of Bcode's own agent.
async fn start_own(
    name: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    directory: PathBuf,
    text: String,
) -> Result<SessionId, NotGiven> {
    let client = BcodeClient::default_endpoint();
    let session_id = patiently(PATIENCE, || async {
        Ok(client
            .create_session_in_working_directory(name.clone(), directory.clone())
            .await?
            .id)
    })
    .await?;
    if let Some(model) = model {
        patiently(PATIENCE, || async {
            client
                .set_session_model(session_id, provider.clone(), model.clone())
                .await?;
            Ok(())
        })
        .await
        .map_err(|error| without_the_message(session_id, &error.into()))?;
    }
    // The daemon takes a turn with the same key once, however often it is asked.
    let metadata = bcode_session_models::TurnAdmissionMetadata {
        origin: Some(bcode_session_models::TurnOrigin {
            producer: "bcode.cli".to_owned(),
            correlation_id: None,
            display_label: Some("Bcode CLI".to_owned()),
        }),
        idempotency_key: Some(uuid::Uuid::new_v4().to_string()),
        ..bcode_session_models::TurnAdmissionMetadata::default()
    };
    // Also when a later try is refused, an earlier one without an answer may have arrived.
    let unanswered = std::sync::atomic::AtomicBool::new(false);
    let receipt = patiently(PATIENCE, || async {
        let admission = client
            .submit_turn(session_id, text.clone(), metadata.clone())
            .await
            .map_err(CliError::from)
            .inspect_err(|error| {
                unanswered.fetch_or(may_work_later(error), std::sync::atomic::Ordering::Relaxed);
            })?;
        match admission {
            TurnAdmission::Accepted(receipt)
            | TurnAdmission::Existing(receipt)
            | TurnAdmission::Deferred(receipt) => Ok(receipt),
            TurnAdmission::Rejected(reason) => Err(CliError::TurnRejected(reason)),
            TurnAdmission::CancelledBeforeStart(_) => Err(CliError::TurnCancelledBeforeStart),
        }
    })
    .await
    .map_err(|error| {
        let fate = if unanswered.load(std::sync::atomic::Ordering::Relaxed) {
            Fate::Perhaps
        } else {
            Fate::Without
        };
        without_the_message(session_id, &NotGiven { error, fate })
    })?;
    match first_turn(&client, session_id, &receipt.turn_id.0).await {
        // Nobody works on it, so the message can be given again.
        Beginning::Failed(reason) => Err(not_taken(format!(
            "Bcode's own agent could not begin in session {session_id}: {reason}"
        ))
        .into()),
        Beginning::Working => Ok(session_id),
    }
}

/// What became of a turn at its beginning.
#[derive(Debug, Eq, PartialEq)]
enum Beginning {
    /// The agent asks its model, or somebody else decided about the turn.
    Working,
    /// The turn ended before that, for this reason.
    Failed(String),
}

/// See how the first turn of a session begins. The daemon has the message by now, so whatever
/// cannot be seen in time counts as an agent that works.
async fn first_turn(client: &BcodeClient, session_id: SessionId, turn_id: &str) -> Beginning {
    let look = async {
        let mut watcher = client.watch_session(session_id, BEGINNING_EVENTS).await?;
        let before = watcher.take_initial().map(|initial| initial.history);
        for event in before.iter().flatten() {
            if let Some(beginning) = beginning(&event.kind, turn_id) {
                return Ok(beginning);
            }
        }
        loop {
            match watcher.next_event().await? {
                bcode_client::SessionWatchEvent::Durable(event) => {
                    if event.session_id == session_id
                        && let Some(beginning) = beginning(&event.kind, turn_id)
                    {
                        return Ok(beginning);
                    }
                }
                bcode_client::SessionWatchEvent::Live(_) => {}
                bcode_client::SessionWatchEvent::ResyncRequired => return Ok(Beginning::Working),
            }
        }
    };
    let look: Result<Result<_, bcode_client::ClientError>, _> =
        tokio::time::timeout(BEGINNING, look).await;
    look.ok().and_then(Result::ok).unwrap_or(Beginning::Working)
}

/// What an event tells about the beginning of a turn, if anything.
fn beginning(event: &bcode_session_models::SessionEventKind, turn_id: &str) -> Option<Beginning> {
    use bcode_session_models::{ModelTurnOutcome, SessionEventKind};
    match event {
        // It is recorded shortly before the model is asked. What can still fail in between, such as
        // reading the credentials of a chosen account, counts as begun.
        SessionEventKind::RequestContextObserved { .. } => Some(Beginning::Working),
        SessionEventKind::ModelTurnFinished {
            turn_id: finished,
            outcome,
            message,
        } if finished == turn_id => Some(match outcome {
            ModelTurnOutcome::Completed | ModelTurnOutcome::Cancelled => Beginning::Working,
            ModelTurnOutcome::Error
            | ModelTurnOutcome::IdleTimeout
            | ModelTurnOutcome::ToolRoundLimitReached
            | ModelTurnOutcome::ProviderUnavailable => Beginning::Failed(
                message
                    .clone()
                    .unwrap_or_else(|| "its turn failed at once".to_owned()),
            ),
        }),
        _ => None,
    }
}

/// Open a session of a harness, with one of its models if somebody named one.
async fn open(
    instance: HarnessInstance,
    model: Option<&str>,
    directory: &Path,
) -> Result<SessionId, CliError> {
    let client = harness_client();
    let session_id = SessionId::new();
    let open = HarnessOpenRequest {
        context: None,
        open_id: uuid::Uuid::new_v4().to_string(),
        session_id: session_id.to_string(),
        generation: 1,
        working_directory: directory
            .to_str()
            .ok_or_else(|| failed("the directory's name is not valid UTF-8"))?
            .to_owned(),
        resume: None,
        parent_assistance: None,
        bridged_tools: Vec::new(),
    };
    let target = if let Some(model) = model {
        let selection = harness_model(&client, &instance, model).await?;
        let response = client
            .start_selected_session(managed::ManagedSelectedStartRequest {
                selection: selection.into(),
                instance,
                open,
                parent_session_id: None,
            })
            .await?;
        match response.response.kind {
            HarnessModelsResponseKind::Selected { target, .. } => Some(target),
            _ => None,
        }
    } else {
        let call = ManagedSessionCall {
            session_id: Some(session_id.into()),
            harness: HarnessRequest {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: open.open_id.clone(),
                instance,
                kind: HarnessRequestKind::Open { request: open },
            },
            parent_session_id: None,
            assistance_destination_session_id: None,
        };
        let frame = CallOperation::Start
            .request_frame(&call)
            .map_err(|_| failed("the harness cannot be started like this"))?;
        let response = client
            .call_plugin_service(
                managed::INTERFACE_ID_STR.into(),
                CallOperation::Start.as_str().into(),
                frame,
            )
            .await?;
        if let Some(error) = response.error {
            return Err(bcode_client::ClientError::Server {
                code: error.code,
                message: format!("the harness did not start: {}", error.message),
            }
            .into());
        }
        let response = managed::decode_response_frame::<endpoint::StartEndpoint>(&response.payload)
            .map_err(|_| not_taken("the harness gave an answer that Bcode does not understand"))?;
        match response.kind {
            HarnessServiceResponseKind::Prepared { response: session } => {
                Some(bcode_harness_models::HarnessSessionTarget::Prepared { session })
            }
            HarnessServiceResponseKind::Opened { response: session } => {
                Some(bcode_harness_models::HarnessSessionTarget::Confirmed { session })
            }
            HarnessServiceResponseKind::Failure {
                response: response @ (HarnessFailure::Unavailable | HarnessFailure::Uncertain),
            } => {
                return Err(no_answer(format!(
                    "the agent did not start, because {}. Try again later",
                    cause(response)
                )));
            }
            HarnessServiceResponseKind::Failure { response } => {
                return Err(not_taken(format!(
                    "the agent did not start, because {}. `bcode tui` shows what is missing",
                    cause(response)
                )));
            }
            _ => None,
        }
    };
    target
        .filter(|target| target.validate_owner(&session_id.to_string(), 1).is_ok())
        .ok_or_else(|| {
            not_taken(format!(
                "it is not certain that the harness started. Look at session {session_id} before trying again"
            ))
        })?;
    Ok(session_id)
}

/// The harness's own model that somebody named.
async fn harness_model(
    client: &ManagedSessionClient,
    instance: &HarnessInstance,
    name: &str,
) -> Result<ExecutionModelSelection, CliError> {
    let catalog = client
        .discover_execution_catalog(managed::ManagedExecutionCatalogRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            instances: vec![instance.clone()],
            provider_plugin_id: None,
            model_id: Some(name.to_owned()),
        })
        .await?;
    if catalog.models.is_empty() {
        let reasons = catalog
            .issues
            .into_iter()
            .map(|issue| issue.code)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(no_answer(format!(
            "the harness could not say whether it has the model \"{name}\" ({reasons})"
        )));
    }
    let models = catalog
        .models
        .into_iter()
        .map(ExecutionModel::from)
        .filter(|model| {
            matches!(&model.route, ExecutionRoute::ManagedHarness { instance_id, .. }
                if *instance_id == instance.instance_id)
        })
        .collect::<Vec<_>>();
    let selection = named_model(&models, name)?;
    bcode_model_catalog::ModelCatalogResolver::resolve_execution_selection(
        &models,
        selection.clone(),
    )
    .map_err(|_| {
        failed(format!(
            "the harness is not ready to use {}. Check that it is signed in",
            selection.model_id
        ))
    })?;
    Ok(selection)
}

/// Find a model by its exact ID, or else by the ID or the shown name in any case.
fn named_model(models: &[ExecutionModel], name: &str) -> Result<ExecutionModelSelection, CliError> {
    let exact = models.iter().find(|entry| entry.model.model_id == name);
    let mut similar = models.iter().filter(|entry| {
        entry.model.model_id.eq_ignore_ascii_case(name)
            || entry.model.display_name.eq_ignore_ascii_case(name)
    });
    let found = exact.or_else(|| match (similar.next(), similar.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    });
    let Some(found) = found else {
        let known = models
            .iter()
            .map(|entry| format!("{} ({})", entry.model.model_id, entry.model.display_name))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(failed(format!(
            "the harness has no model \"{name}\". It has: {known}"
        )));
    };
    Ok(ExecutionModelSelection {
        model_id: found.model.model_id.clone(),
        route: Some(found.route.clone()),
        account_reference: found.account_reference.clone(),
    })
}

/// Whether the agent of a session is a harness's, not Bcode's own.
pub async fn is_harness_session(session_id: SessionId) -> Result<bool, CliError> {
    Ok(ManagedSessionClient::default_endpoint()
        .session_binding(session_id)
        .await?
        .is_some())
}

/// Go to the directory of a session. A harness is only reached from there.
async fn go_to_session(session_id: SessionId) -> Result<PathBuf, CliError> {
    let directory = BcodeClient::default_endpoint_without_runtime_context()
        .session_summary(session_id)
        .await?
        .working_directory;
    std::env::set_current_dir(&directory)?;
    Ok(directory)
}

/// Give a message to the agent of a harness session, whether it is still running or not.
pub async fn send(session_id: SessionId, text: &str, json: bool) -> Result<(), CliError> {
    let directory = go_to_session(session_id).await?;
    let queued = hand_over(session_id, &directory, Errand::Message(text, None))
        .await
        .map_err(|failure| failure.error)?;
    if json {
        println!(
            "{}",
            serde_json::json!({ "session_id": session_id, "queued": queued })
        );
    } else if queued {
        println!("Queued. The agent gets the message as soon as it can take one.");
    } else {
        println!("The agent has the message.");
    }
    Ok(())
}

/// Stop what the agent of a harness session does now, and forget its queued messages if wanted.
/// Returns whether there was something to stop.
pub async fn cancel(session_id: SessionId, clear_queue: bool) -> Result<bool, CliError> {
    go_to_session(session_id).await?;
    let (connection, _) = once_let_go(|| {
        Box::pin(ManagedSessionClient::default_endpoint().attach_session_recent(session_id, 1))
    })
    .await?;
    let commands = connection.command_handle();
    if clear_queue {
        for input in commands.queued_input().await?.queued {
            commands.withdraw_queued_input(input.submission_id).await?;
        }
    }
    let ended = commands
        .end_limit_wait(managed::ManagedLimitAction::Cancel)
        .await?;
    // What is only queued stays so, and nothing runs that could be stopped.
    if !runs(&own_states(&commands).await?) && (ended.waited || !is_working(&commands).await?) {
        return Ok(ended.waited);
    }
    let generation = commands.binding().await?.target.generation();
    let response = commands
        .interrupt(generation, uuid::Uuid::new_v4().to_string())
        .await?;
    match response.kind {
        // The wait ended, or a message to go on that is just being sent is not sent again, and
        // nothing runs beside it.
        HarnessServiceResponseKind::Failure {
            response: HarnessFailure::Conflict,
        } if ended.waited || ended.cancelled => Ok(true),
        HarnessServiceResponseKind::Failure { response } => {
            let advice = format!("`bcode tui {session_id}` shows what it does");
            Err(not_taken(match response {
                HarnessFailure::Conflict => {
                    format!("the agent did not stop: it does nothing that can be stopped. {advice}")
                }
                failure => format!(
                    "the agent did not stop, because {}. {advice}",
                    cause(failure)
                ),
            }))
        }
        _ => Ok(true),
    }
}

/// The sessions that wait until a usage limit is reset.
pub async fn limits(json: bool) -> Result<(), CliError> {
    let managed::ManagedLimitWaits { waits, stopped } = BcodeClient::default_endpoint()
        .managed_limit_waits(None)
        .await?;
    if json {
        let sessions = waits
            .iter()
            .map(|wait| {
                // In the order in which the machines plugin reads them.
                serde_json::json!({
                    "continues_at_ms": wait.continues_at_ms,
                    "gave_up": wait.gave_up,
                    "limit": wait.window,
                    "resets_at_ms": wait.resets_at_ms,
                    "session_id": wait.session_id,
                })
            })
            .collect::<Vec<_>>();
        println!("{}", serde_json::json!({ "sessions": sessions }));
        return Ok(());
    }
    if waits.is_empty() && stopped.is_empty() {
        println!("No session waits for a usage limit.");
    }
    for wait in waits {
        println!("{}  {}", wait.session_id, limit_wait_words(&wait));
    }
    for wait in stopped {
        println!(
            "{}  was stopped by a limit that is over; `bcode session go-on` lets it go on",
            wait.session_id
        );
    }
    Ok(())
}

/// What a wait for a usage limit is waiting for, in the local time.
fn limit_wait_words(wait: &managed::ManagedLimitWait) -> String {
    let local = |at: u64| {
        i64::try_from(at)
            .ok()
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map_or_else(
                || "an unknown time".to_owned(),
                |at| {
                    at.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                },
            )
    };
    let resets = wait.resets_at_ms.map_or_else(
        || "the time of the reset is not known".to_owned(),
        |at| format!("resets at {}", local(at)),
    );
    if wait.gave_up {
        return "the agent could not be reached; send a message or use `bcode session go-on`"
            .to_owned();
    }
    wait.continues_at_ms.map_or_else(
        || format!("{resets}; does not go on by itself"),
        |at| format!("{resets}; goes on at {}", local(at)),
    )
}

/// Which agents to let go on after a usage limit, and what to tell them.
#[derive(Debug, clap::Args)]
pub struct GoOnOptions {
    #[arg(required_unless_present = "all")]
    session_id: Option<SessionId>,
    /// Every session that a usage limit stopped, and no other.
    #[arg(long, conflicts_with = "session_id")]
    all: bool,
    /// Tell the agents this, instead of that the limit is over.
    #[arg(long, value_name = "TEXT", conflicts_with = "stdin")]
    text: Option<String>,
    /// Read what to tell them from standard input.
    #[arg(long)]
    stdin: bool,
    #[arg(long)]
    json: bool,
}

/// For how many agents this waits at once until they may go on. The daemon says when each may, so
/// that those of one sign-in do not start together.
const GO_ON_AT_ONCE: usize = 64;

/// Go on with sessions that a usage limit stopped, whether it was reset or not.
pub async fn go_on(options: GoOnOptions) -> Result<(), CliError> {
    use futures::StreamExt as _;
    let text = if options.stdin {
        let mut given = String::new();
        tokio::io::stdin().read_to_string(&mut given).await?;
        Some(given)
    } else {
        options.text
    };
    if text.as_ref().is_some_and(|text| text.trim().is_empty()) {
        return Err(failed("there is no text to send"));
    }
    let has_text = text.is_some();
    let text = text.as_deref().unwrap_or(bcode_server::GO_ON);
    let limited = limited_sessions(options.session_id).await?;
    if let (Some(session_id), true) = (options.session_id, limited.is_empty()) {
        return Err(not_taken(format!(
            "no usage limit stopped session {session_id}. Send it a message instead, with \
             `bcode send {session_id} TEXT`"
        )));
    }
    if limited.len() > 1 && !options.json {
        eprintln!("The agents of one sign-in go on one after another, 15 seconds apart.");
    }
    let mut told = futures::stream::iter(limited)
        .map(|session_id| async move { (session_id, tell_to_go_on(session_id, text).await) })
        .buffered(GO_ON_AT_ONCE);
    let (mut sessions, mut failures) = (Vec::new(), 0);
    while let Some((session_id, told)) = told.next().await {
        let queued = matches!(told, Ok(GoesOn::Queued));
        let went_on = matches!(told, Ok(GoesOn::Has | GoesOn::Queued | GoesOn::ByItself));
        let problem = told.as_ref().err().map(ToString::to_string);
        failures += usize::from(problem.is_some());
        // Of a failure the problem tells.
        let text_sent = (told.as_ref().ok())
            .filter(|_| has_text)
            .map(|told| matches!(told, GoesOn::Has | GoesOn::Queued));
        if !options.json {
            let words = told.map_or_else(
                |error| error.to_string(),
                |told| told.words(session_id, has_text),
            );
            println!("{session_id}  {words}");
        }
        sessions.push(serde_json::json!({
            "session_id": session_id, "went_on": went_on, "queued": queued, "problem": problem,
            "text_sent": text_sent,
        }));
    }
    if options.json {
        println!("{}", serde_json::json!({ "sessions": sessions }));
    } else if sessions.is_empty() {
        println!("No agent is stopped by a usage limit.");
    }
    if failures > 0 {
        return Err(not_taken(format!(
            "{failures} of {} agents did not get the message to go on",
            sessions.len()
        )));
    }
    Ok(())
}

/// What became of an agent that was told to go on.
enum GoesOn {
    Has,
    Queued,
    ByItself,
    /// Somebody cancelled its wait, so that it gets no message.
    Cancelled,
}

impl GoesOn {
    /// What to say of `session_id`, for which the user may have given a text.
    fn words(&self, session_id: SessionId, has_text: bool) -> String {
        match self {
            Self::Has => "goes on".to_owned(),
            Self::Queued => "goes on as soon as its agent can take a message".to_owned(),
            Self::ByItself if has_text => format!(
                "went on meanwhile, without your message; send it with `bcode send {session_id}`"
            ),
            Self::ByItself => "went on meanwhile".to_owned(),
            Self::Cancelled => "stays stopped, as its wait was cancelled meanwhile".to_owned(),
        }
    }
}

/// The sessions that a usage limit stopped, or only `session_id`.
async fn limited_sessions(session_id: Option<SessionId>) -> Result<Vec<SessionId>, CliError> {
    let found = BcodeClient::default_endpoint()
        .managed_limit_waits(session_id)
        .await?;
    Ok((found.waits.iter().chain(&found.stopped))
        .map(|wait| wait.session_id.into())
        .collect())
}

async fn tell_to_go_on(session_id: SessionId, text: &str) -> Result<GoesOn, CliError> {
    let ask = || async {
        BcodeClient::default_endpoint()
            .end_managed_limit_wait(session_id, managed::ManagedLimitAction::GoOn)
            .await
    };
    let without_message = |answer: &managed::ManagedEndLimitWait| {
        if answer.cancelled {
            GoesOn::Cancelled
        } else {
            GoesOn::ByItself
        }
    };
    let answer = ask().await?;
    let Some(start) = answer.starts_in_ms else {
        return Ok(without_message(&answer));
    };
    tokio::time::sleep(Duration::from_millis(start)).await;
    let directory = BcodeClient::default_endpoint_without_runtime_context()
        .session_summary(session_id)
        .await?
        .working_directory;
    match hand_over(
        session_id,
        &directory,
        Errand::Message(text, Some(&asked_id())),
    )
    .await
    {
        Ok(true) => Ok(GoesOn::Queued),
        Ok(false) => Ok(GoesOn::Has),
        Err(NotGiven {
            fate: Fate::WentOn, ..
        }) => Ok(without_message(&ask().await?)),
        Err(failure) => Err(failure.error),
    }
}

/// The identity of a message that counts only while a usage limit stops the session.
fn asked_id() -> String {
    format!("{}{}", bcode_server::ASKED_ID, uuid::Uuid::new_v4())
}

/// Lets sessions of the daemon go on after a usage limit, through [`attend`].
pub struct Continuer;

impl bcode_server::SessionContinuer for Continuer {
    fn go_on(
        &self,
        session: SessionId,
        directory: PathBuf,
        text: &'static str,
        submission_id: String,
    ) -> std::pin::Pin<Box<dyn Future<Output = bcode_server::Continued> + Send>> {
        Box::pin(async move {
            let errand = Errand::Message(text, Some(&submission_id));
            continued(hand_over(session, &directory, errand).await)
        })
    }

    fn supply(
        &self,
        session: SessionId,
        directory: PathBuf,
    ) -> std::pin::Pin<Box<dyn Future<Output = bcode_server::Continued> + Send>> {
        Box::pin(async move { continued(hand_over(session, &directory, Errand::Queued).await) })
    }
}

/// What the daemon is told of what [`hand_over`] did.
fn continued(outcome: Result<bool, NotGiven>) -> bcode_server::Continued {
    use bcode_server::Continued;
    match outcome {
        Ok(_) => Continued::Delivered,
        Err(NotGiven {
            error,
            fate: Fate::Perhaps,
        }) => Continued::Uncertain(error.to_string()),
        Err(NotGiven { error, .. }) => Continued::Failed(error.to_string()),
    }
}

/// What [`attend`] is there for.
#[derive(Clone, Copy)]
enum Errand<'a> {
    /// To give the agent this message, under this identity if it matters.
    Message(&'a str, Option<&'a str>),
    /// To have it get what the daemon holds for it.
    Queued,
}

/// What [`attend`] says once about the message that it was given.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Delivery {
    /// The agent has it, or gets it after what it does now.
    Delivered { queued: bool },
    /// It did not arrive, for this reason.
    Failed(String),
    /// Nobody can tell whether it arrived, for this reason.
    Uncertain(String),
    /// It was to let the agent go on, which nobody waits for any more, for this reason.
    WentOn(String),
}

/// Leave a message and the agent that it is for to a process of its own, and wait only until the
/// agent has the message, or until that process is attached when it brings none. Returns whether
/// the message is queued behind other work.
async fn hand_over(
    session_id: SessionId,
    directory: &Path,
    errand: Errand<'_>,
) -> Result<bool, NotGiven> {
    let (text, option) = match errand {
        Errand::Message(text, id) => (text, id.map(|id| format!("--submission-id={id}"))),
        Errand::Queued => ("", Some("--queued".to_owned())),
    };
    // An update may have removed the file that this process was started from.
    let program =
        bcode_daemon_lifecycle::ensure_current_executable_cached().map_err(CliError::from)?;
    let mut command = tokio::process::Command::new(program);
    command
        .args(selected_state_and_settings(std::env::args_os())?)
        .args(["session", "attend"])
        .arg(session_id.to_string())
        .args(option)
        .current_dir(directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    bcode_daemon_lifecycle::detach_process(&mut command);
    let mut child = command.spawn().map_err(CliError::from)?;
    if let Some(mut stdin) = child.stdin.take() {
        // A process that is gone gives no answer below either.
        let _ = stdin.write_all(text.as_bytes()).await;
    }
    let mut answer = String::new();
    if let Some(stdout) = child.stdout.take() {
        let _ = tokio::io::BufReader::new(stdout)
            .read_line(&mut answer)
            .await;
    }
    let uncertain = |reason: String| NotGiven {
        error: not_taken(reason),
        fate: Fate::Perhaps,
    };
    match serde_json::from_str(&answer) {
        Ok(Delivery::Delivered { queued }) => Ok(queued),
        Ok(Delivery::Failed(reason)) => Err(not_taken(reason).into()),
        Ok(Delivery::Uncertain(reason)) => Err(uncertain(reason)),
        Ok(Delivery::WentOn(reason)) => Err(NotGiven {
            error: not_taken(reason),
            fate: Fate::WentOn,
        }),
        Err(_) => Err(uncertain(format!(
            "it is not certain that the message arrived. Look at session {session_id} before sending it again"
        ))),
    }
}

/// The options of this call that say which state and settings to use. The process that stays with
/// the agent has to use the same.
fn selected_state_and_settings(
    arguments: impl Iterator<Item = OsString>,
) -> Result<Vec<OsString>, CliError> {
    let cli = crate::Cli::try_parse_from(arguments).map_err(|error| failed(error.to_string()))?;
    let mut options = Vec::new();
    if let Some(path) = cli.config_only {
        options.extend(["--config-only".into(), std::path::absolute(path)?.into()]);
    }
    if let Some(context) = cli.context {
        options.extend(["--context".into(), context.into()]);
    }
    if let Some(root) = cli.state_root {
        options.extend(["--state-root".into(), root.into()]);
    }
    if let Some(profile) = cli.state_profile {
        options.extend(["--state-profile".into(), profile.into()]);
    }
    Ok(options)
}

/// Give the message on standard input to the agent of a harness session, say on standard output
/// whether it arrived, and stay attached until the agent has nothing left to do.
///
/// With `queued` there is no message: the agent gets what the daemon holds for it.
pub async fn attend(
    session_id: SessionId,
    submission_id: Option<String>,
    queued: bool,
) -> Result<(), CliError> {
    let given = if queued {
        patiently(PATIENCE, || attach_or_resume(session_id))
            .await
            .map(|attached| (Delivery::Delivered { queued: true }, attached))
            .map_err(NotGiven::from)
    } else {
        let mut text = String::new();
        tokio::io::stdin().read_to_string(&mut text).await?;
        deliver(session_id, text, submission_id).await
    };
    let (delivery, attached) = match given {
        Ok((delivery, attached)) => (delivery, Some(attached)),
        Err(NotGiven { error, fate }) => {
            let say = match fate {
                Fate::Without => Delivery::Failed,
                Fate::Perhaps => Delivery::Uncertain,
                Fate::WentOn => Delivery::WentOn,
            };
            (say(error.to_string()), None)
        }
    };
    // Whoever waits for the answer may be gone. The agent works on all the same.
    let _ = writeln!(
        std::io::stdout().lock(),
        "{}",
        serde_json::to_string(&delivery)?
    );
    if let Some(attached) = attached {
        Box::pin(stay(session_id, attached)).await;
    }
    Ok(())
}

type Attached = (ManagedSessionConnection, ManagedSessionCommandHandle);

/// Do something with a session that the daemon may be letting go of. It does that when the last
/// client leaves, and attaching fails until it is done, so that is tried again. So is an attach
/// during which the agent confirmed its conversation, as it does at the start of its first turn.
async fn once_let_go<T, F>(mut attempt: impl FnMut() -> F) -> Result<T, bcode_client::ClientError>
where
    F: Future<Output = Result<T, bcode_client::ClientError>> + Send,
{
    let mut tries = 1;
    loop {
        match attempt().await {
            Err(error)
                if tries < TRIES
                    && (ManagedSessionClient::binding_changed_while_attaching(&error)
                        || matches!(&error, bcode_client::ClientError::Server { code, .. }
                            if code == "managed_session_storage_unavailable")) =>
            {
                tries += 1;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            result => return result,
        }
    }
}

/// Attach to a session as a terminal does, so that the daemon keeps its agent supplied.
async fn attach(session_id: SessionId) -> Result<Attached, bcode_client::ClientError> {
    once_let_go(|| Box::pin(attach_now(session_id))).await
}

async fn attach_now(session_id: SessionId) -> Result<Attached, bcode_client::ClientError> {
    let (connection, _) = harness_client()
        .attach_session_recent(session_id, 1)
        .await?;
    let commands = connection.command_handle();
    watch(&commands).await?;
    Ok((connection, commands))
}

/// Ask the daemon to keep the agent supplied while this process is attached.
async fn watch(commands: &ManagedSessionCommandHandle) -> Result<(), bcode_client::ClientError> {
    let binding = commands.binding().await?;
    commands
        .watch_native_observations(&binding.instance.instance_id, binding.target.generation())
        .await?;
    Ok(())
}

/// Attach to a session and, when its agent was let go or ended with an earlier daemon, bring the
/// agent back first.
async fn attach_or_resume(session_id: SessionId) -> Result<Attached, CliError> {
    match attach(session_id).await {
        Err(bcode_client::ClientError::Server { code, .. })
            if code == "managed_session_stale_owner" =>
        {
            let (connection, _) =
                once_let_go(|| Box::pin(harness_client().attach_session_recent(session_id, 1)))
                    .await?;
            let commands = connection.command_handle();
            let binding = commands.binding().await?;
            // A session that came from another computer may use a tool that is not set up here yet.
            bcode_tui::harness_instance(&binding.instance.instance_id).await?;
            commands
                .recover(
                    binding.target.generation(),
                    uuid::Uuid::new_v4().to_string(),
                )
                .await?;
            drop(connection);
            Ok(attach(session_id).await?)
        }
        attached => Ok(attached?),
    }
}

/// What became of one attempt to give a message to an agent.
enum Attempt {
    /// The agent has it, or gets it after what it does now.
    Given { queued: bool },
    /// The agent refused it as busy, and certainly does not have it.
    Busy,
    /// The agent was let go of meanwhile and has to be brought back. It does not have it.
    Gone,
}

/// Give a message to the agent of a session. One that refuses it for a moment, or that has to be
/// brought back first, gets it again.
async fn deliver(
    session_id: SessionId,
    text: String,
    submission_id: Option<String>,
) -> Result<(Delivery, Attached), NotGiven> {
    let mut attached = patiently(PATIENCE, || attach_or_resume(session_id)).await?;
    let mut tries = 1;
    loop {
        // What was refused is recorded, so another attempt needs other identities. One that somebody
        // else chose stands for this attempt only, unless all that counts is what it is for.
        let (is_last, id) = match &submission_id {
            Some(id) if id.starts_with(bcode_server::ASKED_ID) => (tries >= TRIES, asked_id()),
            Some(id) => (true, id.clone()),
            None => (tries >= TRIES, uuid::Uuid::new_v4().to_string()),
        };
        let attempt = match submit(session_id, &attached.1, &text, id).await {
            // It may have gone on because this client attached, and then only this one supplies it.
            Err(NotGiven {
                error,
                fate: Fate::WentOn,
            }) => return Ok((Delivery::WentOn(error.to_string()), attached)),
            attempt => attempt?,
        };
        match attempt {
            Attempt::Given { queued } => return Ok((Delivery::Delivered { queued }, attached)),
            Attempt::Gone if tries < TRIES => {
                attached = patiently(PATIENCE, || attach_or_resume(session_id)).await?;
            }
            // Before its first turn it can have asked something, and nothing can be queued yet.
            Attempt::Busy if !is_last && is_confirmed(&attached.1).await? => {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Attempt::Busy | Attempt::Gone => {
                let reason = why_not_taken(session_id, HarnessFailure::Conflict);
                return Err(not_taken(reason).into());
            }
        }
        tries += 1;
    }
}

/// Whether the agent has a conversation that it can continue.
async fn is_confirmed(commands: &ManagedSessionCommandHandle) -> Result<bool, CliError> {
    let target = commands.binding().await?.target;
    Ok(matches!(
        target,
        bcode_harness_models::HarnessSessionTarget::Confirmed { .. }
    ))
}

/// Give a message to an agent once, as `submission_id`.
async fn submit(
    session_id: SessionId,
    commands: &ManagedSessionCommandHandle,
    text: &str,
    submission_id: String,
) -> Result<Attempt, NotGiven> {
    let identities = (submission_id, uuid::Uuid::new_v4().to_string());
    let request = patiently(PATIENCE, || async {
        Ok(commands
            .prepare_managed_composer_submission(identities.clone(), text.to_owned(), false, None)
            .await?)
    })
    .await?;
    // Once only: an agent that works on it already would get a second one as its next message.
    let response = match commands.submit_managed_composer_request(request).await {
        Ok(response) => response,
        // The daemon refuses before it gives anything to the agent, unless it says otherwise.
        Err(bcode_client::ClientError::Server { code, .. })
            if code == "managed_session_stale_owner" =>
        {
            return Ok(Attempt::Gone);
        }
        Err(error) => return Err(not_submitted(session_id, error)),
    };
    let failure = match response.kind {
        ExternalHarnessResponseKind::Receipt(receipt) => match receipt.state {
            HarnessDeliveryState::Rejected => {
                return Err(not_taken("the agent refused the message").into());
            }
            HarnessDeliveryState::Uncertain => HarnessFailure::Uncertain,
            state => {
                let queued = state == HarnessDeliveryState::Accepted;
                return Ok(Attempt::Given { queued });
            }
        },
        ExternalHarnessResponseKind::Failure(HarnessFailure::Conflict) => {
            return Ok(Attempt::Busy);
        }
        ExternalHarnessResponseKind::Failure(failure) => failure,
        _ => {
            return Err(NotGiven {
                error: not_taken("the agent gave no answer to the message"),
                fate: Fate::Perhaps,
            });
        }
    };
    Err(NotGiven {
        error: not_taken(why_not_taken(session_id, failure)),
        fate: Fate::of(failure),
    })
}

/// Why a message did not get through the daemon, in words that say what to do where it is known.
fn not_submitted(session_id: SessionId, error: bcode_client::ClientError) -> NotGiven {
    use bcode_client::ClientError;
    let failure = match &error {
        ClientError::Server { code, .. } => match code.as_str() {
            "managed_session_went_on" => {
                return NotGiven {
                    error: error.into(),
                    fate: Fate::WentOn,
                };
            }
            "managed_session_uncertain" | "managed_session_deadline" => HarnessFailure::Uncertain,
            "managed_session_conflict" => HarnessFailure::Conflict,
            "managed_session_unsupported" => HarnessFailure::Unsupported,
            "managed_session_invalid" => HarnessFailure::InvalidRequest,
            "managed_session_unavailable" => HarnessFailure::Unavailable,
            _ => return CliError::from(error).into(),
        },
        _ => {
            return NotGiven {
                error: error.into(),
                fate: Fate::Perhaps,
            };
        }
    };
    NotGiven {
        error: not_taken(why_not_taken(session_id, failure)),
        fate: Fate::of(failure),
    }
}

/// Whether the agent works, waits for somebody, or has messages to get yet.
async fn is_working(commands: &ManagedSessionCommandHandle) -> Result<bool, CliError> {
    let states = own_states(commands).await?;
    if runs(&states) || states.contains(&SessionActivityState::Queued) {
        return Ok(true);
    }
    Ok(!commands.queued_input().await?.queued.is_empty())
}

/// Whether a session of these `states` works or waits for somebody.
fn runs(states: &[SessionActivityState]) -> bool {
    states.iter().any(|state| {
        matches!(
            state,
            SessionActivityState::Running
                | SessionActivityState::PermissionWait
                | SessionActivityState::InputWait
        )
    })
}

/// What the session does itself, without its children.
async fn own_states(
    commands: &ManagedSessionCommandHandle,
) -> Result<Vec<SessionActivityState>, CliError> {
    let page = commands
        .host_client()
        .session_activity(
            commands.session_id(),
            bcode_session_models::SessionActivityQuery {
                scope: bcode_session_models::SessionActivityScope::Own,
                after: None,
                limit: 1,
            },
        )
        .await?;
    Ok(page.own.states)
}

/// Stay attached until the agent is done. A lost connection is made again. A daemon that is gone
/// is not started again: the agent went with it.
async fn stay(session_id: SessionId, attached: Attached) {
    let mut attached = Some(attached);
    let mut tries = 0;
    while let Some((mut connection, commands)) = attached.take() {
        let mut events = tokio::spawn(async move {
            while connection.recv_event_without_reconnect().await.is_ok() {}
        });
        // Between a finished turn and the queued message after it there is nothing to see for a
        // moment, so the agent is done when it has nothing to do twice.
        let mut rested = false;
        for look in 1_u32.. {
            tokio::select! {
                _ = &mut events => break,
                () = tokio::time::sleep(LOOK) => {}
            }
            if look.is_multiple_of(LOOKS_PER_WATCH) && watch(&commands).await.is_err() {
                break;
            }
            match is_working(&commands).await {
                Ok(true) => (rested, tries) = (false, 0),
                Ok(false) if rested => {
                    events.abort();
                    return;
                }
                Ok(false) => rested = true,
                Err(_) => break,
            }
        }
        events.abort();
        while attached.is_none() && tries < TRIES {
            tries += 1;
            tokio::time::sleep(Duration::from_secs(1)).await;
            if matches!(is_working(&commands).await, Ok(true)) {
                attached = attach_or_resume(session_id).await.ok();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn what_fails_while_an_agent_is_let_go_is_tried_again_and_nothing_else() {
        let refused = |code: &str| bcode_client::ClientError::Server {
            code: code.to_owned(),
            message: "refused".to_owned(),
        };
        let answers = std::sync::Mutex::new(vec![
            Err(refused("managed_session_stale_owner")),
            Ok("attached"),
            Err(refused("managed_session_storage_unavailable")),
        ]);
        let attempt = || async { answers.lock().unwrap().pop().unwrap() };
        assert_eq!(once_let_go(attempt).await.unwrap(), "attached");
        assert!(matches!(
            once_let_go(attempt).await,
            Err(bcode_client::ClientError::Server { code, .. })
                if code == "managed_session_stale_owner"
        ));
    }

    #[test]
    fn a_text_that_was_not_sent_is_told() {
        let session = SessionId::new();
        let said = GoesOn::ByItself.words(session, true);
        assert!(
            said.contains("without your message")
                && said.contains(&format!("bcode send {session}")),
            "{said}"
        );
        assert_eq!(GoesOn::ByItself.words(session, false), "went on meanwhile");
    }

    #[test]
    fn only_a_failure_of_the_first_turn_before_the_model_is_asked_is_told() {
        use bcode_session_models::{ModelTurnOutcome, SessionEventKind};
        let finished = |turn_id: &str, outcome, message: Option<&str>| {
            beginning(
                &SessionEventKind::ModelTurnFinished {
                    turn_id: turn_id.to_owned(),
                    outcome,
                    message: message.map(ToOwned::to_owned),
                },
                "first",
            )
        };
        assert_eq!(
            finished(
                "first",
                ModelTurnOutcome::ProviderUnavailable,
                Some("no model")
            ),
            Some(Beginning::Failed("no model".to_owned()))
        );
        assert!(matches!(
            finished("first", ModelTurnOutcome::Error, None),
            Some(Beginning::Failed(reason)) if !reason.is_empty()
        ));
        assert_eq!(finished("other", ModelTurnOutcome::Error, None), None);
        for outcome in [ModelTurnOutcome::Completed, ModelTurnOutcome::Cancelled] {
            assert_eq!(finished("first", outcome, None), Some(Beginning::Working));
        }
        let started = SessionEventKind::ModelTurnStarted {
            turn_id: "first".to_owned(),
        };
        assert_eq!(beginning(&started, "first"), None);
        // Without this, every normal start would take as long as the bound.
        let asked = SessionEventKind::RequestContextObserved {
            observation: serde_json::from_value(serde_json::json!({
                "request": {
                    "provider_plugin_id": "a.provider",
                    "requested_model_id": "large",
                    "effective_model_id": "large",
                    "request_id": "request",
                    "model_turn_id": "first",
                    "round": 0,
                    "request_fingerprint": "fingerprint"
                },
                "context_through_sequence": 1,
                "context_tokens": { "estimated": 1 },
                "local_estimate": { "tokens": 1, "algorithm_version": 1 }
            }))
            .expect("observation"),
        };
        assert_eq!(beginning(&asked, "first"), Some(Beginning::Working));
    }

    fn model(id: &str, name: &str) -> ExecutionModel {
        serde_json::from_value(serde_json::json!({
            "model": { "model_id": id, "display_name": name },
            "route": {
                "kind": "managed_harness",
                "instance_id": "tool",
                "plugin_id": "a.tool"
            },
            "account_reference": "own",
            "billing_route": "unknown",
            "native_model_id": id,
            "confirmed_model_id": null,
            "provenance": "harness_discovery",
            "readiness": "unknown"
        }))
        .expect("a model of a harness")
    }

    #[tokio::test(start_paused = true)]
    async fn what_did_not_answer_is_tried_again_and_a_refusal_is_not() {
        let slow = || {
            CliError::Client(bcode_client::ClientError::RequestTimeout {
                timeout: Duration::from_secs(15),
            })
        };
        let mut tries = 0;
        let result = patiently(PATIENCE, || {
            tries += 1;
            std::future::ready(if tries < 4 { Err(slow()) } else { Ok(tries) })
        })
        .await;
        assert_eq!(result.expect("the fourth try"), 4);

        let mut tries = 0;
        let refused = patiently(PATIENCE, || {
            tries += 1;
            std::future::ready(Err::<(), _>(failed("no such model")))
        });
        assert!(refused.await.is_err());
        assert_eq!(tries, 1);

        // It ends.
        let begun = tokio::time::Instant::now();
        let slow = patiently(PATIENCE, || std::future::ready(Err::<(), _>(slow()))).await;
        assert!(may_work_later(&slow.expect_err("too slow")));
        assert!(begun.elapsed() <= PATIENCE);
    }

    #[test]
    fn a_message_that_was_not_taken_comes_with_a_reason_and_advice() {
        let id = SessionId::new();
        let busy = not_taken(why_not_taken(id, HarnessFailure::Conflict)).to_string();
        assert!(
            busy.starts_with("the agent did not take the message, because it is still at work"),
            "{busy}"
        );
        for command in ["bcode session activity", "bcode cancel"] {
            assert!(busy.contains(&format!("`{command} {id}`")), "{busy}");
        }
        // Whoever is told to send it again must not give the agent the same work twice.
        let uncertain = why_not_taken(id, HarnessFailure::Uncertain);
        assert!(uncertain.contains("not certain"), "{uncertain}");
        assert!(uncertain.contains("before sending it again"), "{uncertain}");
    }

    #[test]
    fn a_harness_that_is_not_there_is_not_waited_for() {
        let kind = |kind| {
            may_work_later(&CliError::Tui(bcode_tui::TuiError::Io(
                std::io::Error::new(kind, "no harness"),
            )))
        };
        assert!(!kind(std::io::ErrorKind::NotFound));
        assert!(!kind(std::io::ErrorKind::Unsupported));
        assert!(kind(std::io::ErrorKind::TimedOut));
        assert!(kind(std::io::ErrorKind::Other));
        let code = |code: &str| {
            may_work_later(&CliError::Client(bcode_client::ClientError::Server {
                code: code.to_owned(),
                message: String::new(),
            }))
        };
        assert!(code("managed_session_unavailable"));
        assert!(code(bcode_client::DAEMON_ANSWERS_REQUEST));
        assert!(!code("incompatible_config"));
    }

    #[test]
    fn a_model_is_found_by_its_id_or_its_name() {
        let models = [
            model("large", "Large 3"),
            model("Large", "Large 2"),
            model("small", "Small 3"),
            model("small-fast", "small 3"),
        ];
        let found = |name| named_model(&models, name).map(|selection| selection.model_id);
        assert_eq!(found("large").unwrap(), "large");
        assert_eq!(found("Large").unwrap(), "Large");
        assert_eq!(found("large 2").unwrap(), "Large");
        assert_eq!(found("SMALL").unwrap(), "small");
        let error = found("Small 3").unwrap_err().to_string();
        assert!(
            error.contains("small (Small 3), small-fast (small 3)"),
            "two could be meant, so the choice is shown: {error}"
        );
        assert!(found("medium").is_err());
    }

    #[test]
    fn the_process_that_stays_uses_the_same_state_and_settings() {
        let selected = |arguments: &[&str]| {
            selected_state_and_settings(arguments.iter().map(OsString::from))
                .expect("a call of this program")
        };
        assert_eq!(
            selected(&["bcode", "session", "start", "Hello"]),
            Vec::<OsString>::new()
        );
        assert_eq!(
            selected(&[
                "bcode",
                "session",
                "start",
                "--state-root",
                "/somewhere",
                "--context",
                "work",
                "Hello"
            ]),
            ["--context", "work", "--state-root", "/somewhere"]
        );
    }
}
