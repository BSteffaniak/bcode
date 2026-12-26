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
    HARNESS_SCHEMA_VERSION, HarnessDeliveryState, HarnessInstance, HarnessModelsResponseKind,
    HarnessOpenRequest, HarnessRequest, HarnessRequestKind, HarnessServiceResponseKind,
};
use bcode_model::execution::{ExecutionModel, ExecutionModelSelection, ExecutionRoute};
use bcode_plugin_sdk::managed_session::{
    self as managed, CallOperation, ManagedSessionCall, contract::client as endpoint,
};
use bcode_session_models::{ExternalHarnessResponseKind, SessionActivityState, SessionId};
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

/// How often a lost connection to the daemon is tried again, a second apart.
const TRIES: u32 = 5;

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

/// Start a session, give its agent the first message, and return once the agent has it.
pub async fn start(options: StartOptions) -> Result<(), CliError> {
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
    std::env::set_current_dir(&directory)?;
    let session_id = if let Some(harness) = &options.harness {
        let instance = bcode_tui::harness_instance(harness).await?;
        let session_id = open(instance, options.model.as_deref(), &directory).await?;
        if options.name.is_some() {
            BcodeClient::default_endpoint()
                .rename_session(session_id, options.name)
                .await?;
        }
        hand_over(session_id, &directory, &text)
            .await
            .map_err(|error| without_the_message(session_id, &error))?;
        session_id
    } else {
        start_own(
            options.name,
            options.provider,
            options.model,
            directory,
            text,
        )
        .await?
    };
    if options.json {
        println!("{}", serde_json::json!({ "session_id": session_id }));
    } else {
        println!("{session_id}");
    }
    Ok(())
}

/// Says which session is there although its message did not arrive.
fn without_the_message(session_id: SessionId, error: &CliError) -> CliError {
    failed(format!(
        "session {session_id} was made, but its agent did not take the message: {error}"
    ))
}

/// A session of Bcode's own agent.
async fn start_own(
    name: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    directory: PathBuf,
    text: String,
) -> Result<SessionId, CliError> {
    let client = BcodeClient::default_endpoint();
    let session_id = client
        .create_session_in_working_directory(name, directory)
        .await?
        .id;
    let submitted = async {
        if let Some(model) = model {
            client
                .set_session_model(session_id, provider, model)
                .await?;
        }
        let admission = client
            .submit_turn(
                session_id,
                text,
                bcode_session_models::TurnAdmissionMetadata {
                    origin: Some(bcode_session_models::TurnOrigin {
                        producer: "bcode.cli".to_owned(),
                        correlation_id: None,
                        display_label: Some("Bcode CLI".to_owned()),
                    }),
                    ..bcode_session_models::TurnAdmissionMetadata::default()
                },
            )
            .await?;
        crate::turn_admission_failure(&admission).map_or(Ok(()), Err)
    };
    submitted
        .await
        .map_err(|error: CliError| without_the_message(session_id, &error))?;
    Ok(session_id)
}

/// Open a session of a harness, with one of its models if somebody named one.
async fn open(
    instance: HarnessInstance,
    model: Option<&str>,
    directory: &Path,
) -> Result<SessionId, CliError> {
    let client = ManagedSessionClient::default_endpoint();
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
            return Err(failed(format!(
                "the harness did not start: {} ({})",
                error.message, error.code
            )));
        }
        let response = managed::decode_response_frame::<endpoint::StartEndpoint>(&response.payload)
            .map_err(|_| failed("the harness gave an answer that Bcode does not understand"))?;
        match response.kind {
            HarnessServiceResponseKind::Prepared { response: session } => {
                Some(bcode_harness_models::HarnessSessionTarget::Prepared { session })
            }
            HarnessServiceResponseKind::Opened { response: session } => {
                Some(bcode_harness_models::HarnessSessionTarget::Confirmed { session })
            }
            HarnessServiceResponseKind::Failure { response } => {
                return Err(failed(format!("the harness did not start ({response:?})")));
            }
            _ => None,
        }
    };
    target
        .filter(|target| target.validate_owner(&session_id.to_string(), 1).is_ok())
        .ok_or_else(|| {
            failed(format!(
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
        })
        .await?;
    if catalog.models.is_empty() {
        let reasons = catalog
            .issues
            .into_iter()
            .map(|issue| issue.code)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(failed(format!(
            "the harness did not say which models it has ({reasons})"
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
    let queued = hand_over(session_id, &directory, text).await?;
    if json {
        println!(
            "{}",
            serde_json::json!({ "session_id": session_id, "queued": queued })
        );
    } else if queued {
        println!("Queued. The agent gets the message when it is done with what it does now.");
    } else {
        println!("The agent has the message.");
    }
    Ok(())
}

/// Stop what the agent of a harness session does now, and forget its queued messages if wanted.
/// Returns whether there was something to stop.
pub async fn cancel(session_id: SessionId, clear_queue: bool) -> Result<bool, CliError> {
    go_to_session(session_id).await?;
    let (connection, _) = ManagedSessionClient::default_endpoint()
        .attach_session_recent(session_id, 1)
        .await?;
    let commands = connection.command_handle();
    if clear_queue {
        for input in commands.queued_input().await?.queued {
            commands.withdraw_queued_input(input.submission_id).await?;
        }
    }
    if !is_working(&commands).await? {
        return Ok(false);
    }
    let generation = commands.binding().await?.target.generation();
    let response = commands
        .interrupt(generation, uuid::Uuid::new_v4().to_string())
        .await?;
    match response.kind {
        HarnessServiceResponseKind::Failure { response } => {
            Err(failed(format!("the agent did not stop ({response:?})")))
        }
        _ => Ok(true),
    }
}

/// What [`attend`] says once about the message that it was given.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Delivery {
    /// The agent has it, or gets it after what it does now.
    Delivered { queued: bool },
    /// It did not arrive, for this reason.
    Failed(String),
}

/// Leave a message and the agent that it is for to a process of its own, and wait only until the
/// agent has the message. Returns whether the message is queued behind other work.
async fn hand_over(session_id: SessionId, directory: &Path, text: &str) -> Result<bool, CliError> {
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .args(selected_state_and_settings(std::env::args_os())?)
        .args(["session", "attend"])
        .arg(session_id.to_string())
        .current_dir(directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    bcode_daemon_lifecycle::detach_process(&mut command);
    let mut child = command.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes()).await?;
    }
    let mut answer = String::new();
    if let Some(stdout) = child.stdout.take() {
        tokio::io::BufReader::new(stdout)
            .read_line(&mut answer)
            .await?;
    }
    match serde_json::from_str(&answer) {
        Ok(Delivery::Delivered { queued }) => Ok(queued),
        Ok(Delivery::Failed(reason)) => Err(failed(reason)),
        Err(_) => Err(failed(format!(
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
pub async fn attend(session_id: SessionId) -> Result<(), CliError> {
    let mut text = String::new();
    tokio::io::stdin().read_to_string(&mut text).await?;
    let (delivery, attached) = match deliver(session_id, text).await {
        Ok((queued, attached)) => (Delivery::Delivered { queued }, Some(attached)),
        Err(error) => (Delivery::Failed(error.to_string()), None),
    };
    // Whoever waits for the answer may be gone. The agent works on all the same.
    let _ = writeln!(
        std::io::stdout().lock(),
        "{}",
        serde_json::to_string(&delivery)?
    );
    if let Some(attached) = attached {
        stay(session_id, attached).await;
    }
    Ok(())
}

type Attached = (ManagedSessionConnection, ManagedSessionCommandHandle);

/// Attach to a session as a terminal does, so that the daemon keeps its agent supplied.
async fn attach(session_id: SessionId) -> Result<Attached, bcode_client::ClientError> {
    let (connection, _) = ManagedSessionClient::default_endpoint()
        .attach_session_recent(session_id, 1)
        .await?;
    let commands = connection.command_handle();
    let binding = commands.binding().await?;
    commands
        .watch_native_observations(&binding.instance.instance_id, binding.target.generation())
        .await?;
    Ok((connection, commands))
}

/// Attach to a session and, when its agent was let go or ended with an earlier daemon, bring the
/// agent back first.
async fn attach_or_resume(session_id: SessionId) -> Result<Attached, CliError> {
    match attach(session_id).await {
        Err(bcode_client::ClientError::Server { code, .. })
            if code == "managed_session_stale_owner" =>
        {
            let (connection, _) = ManagedSessionClient::default_endpoint()
                .attach_session_recent(session_id, 1)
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

async fn deliver(session_id: SessionId, text: String) -> Result<(bool, Attached), CliError> {
    let (connection, commands) = attach_or_resume(session_id).await?;
    let identities = (
        uuid::Uuid::new_v4().to_string(),
        uuid::Uuid::new_v4().to_string(),
    );
    let request = commands
        .prepare_managed_composer_submission(identities, text, false, None)
        .await?;
    let response = commands.submit_managed_composer_request(request).await?;
    let queued = match response.kind {
        ExternalHarnessResponseKind::Receipt(receipt) => match receipt.state {
            HarnessDeliveryState::Accepted => true,
            HarnessDeliveryState::Rejected => {
                return Err(failed("the agent refused the message"));
            }
            HarnessDeliveryState::Uncertain => {
                return Err(failed("it is not certain that the message arrived"));
            }
            _ => false,
        },
        ExternalHarnessResponseKind::Failure(failure) => {
            return Err(failed(format!("the agent did not take it ({failure:?})")));
        }
        _ => return Err(failed("the agent gave no answer to the message")),
    };
    Ok((queued, (connection, commands)))
}

/// Whether the agent works, waits for somebody, or has messages to get yet.
async fn is_working(commands: &ManagedSessionCommandHandle) -> Result<bool, CliError> {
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
    if page.own.states.iter().any(|state| {
        matches!(
            state,
            SessionActivityState::Running
                | SessionActivityState::Queued
                | SessionActivityState::PermissionWait
                | SessionActivityState::InputWait
        )
    }) {
        return Ok(true);
    }
    Ok(!commands.queued_input().await?.queued.is_empty())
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
        loop {
            tokio::select! {
                _ = &mut events => break,
                () = tokio::time::sleep(LOOK) => {}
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
                attached = attach(session_id).await.ok();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
