//! Transport-neutral operations by which a person sees and stops a session's background jobs.
//!
//! Tool plugins own the jobs. The host asks every plugin that serves `background-job-view/v1`
//! about the session, bounds and cleans what it answers, and adds the one fact it owns: whether
//! the session's turn waits for the job ([`super::background_jobs`]). The plugins read jobs from
//! the session's artifact directory, so all of this works after a daemon restart, for any number
//! of clients, and without opening the session.

use super::request_routing::BackgroundJobRequest;
use super::session_application::SessionApplicationHandle;
use super::{ServerError, ServerState, SharedWriter, send_response};
use bcode_ipc::{ErrorResponse, Response, ResponsePayload};
use bcode_plugin::PluginInvocationScope;
use bcode_plugin_sdk::ServiceCancellation;
use bcode_plugin_sdk::background_job::{MAX_VIEW_TEXT_BYTES, is_valid_job_id, view_contract};
use bcode_session_models::{
    BackgroundJob, BackgroundJobApplication as _, BackgroundJobList, BackgroundJobOutput,
    BackgroundJobReadRequest, BackgroundJobRef, BackgroundJobState, BackgroundJobStop,
    BackgroundJobStopCause, ClientId, MAX_BACKGROUND_JOB_READ_BYTES, MAX_LISTED_BACKGROUND_JOBS,
    SessionApplicationFailure, SessionId,
};
use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// Deadline of a list or read.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Deadline of a stop, which gives the job time to end by itself before it is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);

fn failure(code: &str, message: impl Into<String>) -> SessionApplicationFailure {
    SessionApplicationFailure {
        code: code.to_owned(),
        message: message.into(),
    }
}

fn not_found() -> SessionApplicationFailure {
    failure(
        "background_job_not_found",
        "the session has no such background job",
    )
}

fn unavailable(plugin_id: &str) -> SessionApplicationFailure {
    failure(
        "background_job_unavailable",
        format!("plugin {plugin_id} did not answer about the background job"),
    )
}

fn providers(state: &ServerState) -> BTreeSet<String> {
    state
        .plugins
        .registry()
        .service_registry()
        .providers_for(view_contract::INTERFACE_ID_STR)
        .cloned()
        .unwrap_or_default()
}

/// Whether `job` can be asked about: its plugin shows jobs and its identifier is well-formed.
fn require_known(
    state: &ServerState,
    job: &BackgroundJobRef,
) -> Result<(), SessionApplicationFailure> {
    if is_valid_job_id(&job.job_id) && providers(state).contains(&job.plugin_id) {
        Ok(())
    } else {
        Err(not_found())
    }
}

fn artifact_root(state: &ServerState, session_id: SessionId) -> Option<String> {
    super::session_artifact_dir(state, session_id)
        .ok()
        .map(|root| root.display().to_string())
}

async fn call<E>(
    state: &ServerState,
    plugin_id: &str,
    session_id: SessionId,
    request: &E::Request,
    timeout: Duration,
) -> Option<E::Response>
where
    E: bmux_plugin_sdk::TypedServiceEndpoint,
{
    match state
        .plugins
        .invoke_endpoint_scoped_cancellable::<E>(
            plugin_id,
            request,
            PluginInvocationScope::session(session_id.to_string()),
            timeout,
            &ServiceCancellation::default(),
        )
        .await
    {
        Ok(response) => Some(response),
        Err(error) => {
            tracing::warn!(plugin_id, %session_id, %error, "background jobs could not be read from their plugin");
            None
        }
    }
}

/// Whether `character` only changes the order in which text is shown, and so can disguise it.
const fn reorders_text(character: char) -> bool {
    matches!(
        character,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// One line of plugin text for display, in its written order, without control characters and
/// within its bound.
fn line(text: &str) -> String {
    let mut line = text
        .chars()
        .filter(|character| !reorders_text(*character))
        .map(|character| {
            if character.is_control() || matches!(character, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    line.truncate(line.floor_char_boundary(MAX_VIEW_TEXT_BYTES));
    line
}

/// The portable view of a plugin's job. `held` names the jobs the session's turn waits for.
fn job(
    plugin_id: &str,
    view: view_contract::JobView,
    held: &BTreeSet<(String, String)>,
) -> BackgroundJob {
    let state = match view.state {
        view_contract::JobState::Running => BackgroundJobState::Running,
        view_contract::JobState::Exited => BackgroundJobState::Exited,
        view_contract::JobState::Lost => BackgroundJobState::Lost,
    };
    BackgroundJob {
        holds_turn: state == BackgroundJobState::Running
            && held.contains(&(plugin_id.to_owned(), view.job_id.clone())),
        job: BackgroundJobRef {
            plugin_id: plugin_id.to_owned(),
            job_id: view.job_id,
        },
        command: line(&view.command),
        state,
        started_at_ms: view.started_at_ms,
        runtime_ms: view.runtime_ms,
        exit_code: view.exit_code,
        signal: view.signal,
        stop_cause: if view.stopped_by_user {
            Some(BackgroundJobStopCause::User)
        } else {
            view.timed_out.then_some(BackgroundJobStopCause::TimeLimit)
        },
        remaining_processes: view.remaining_processes,
        error: view.error.as_deref().map(line),
        output_bytes: view.output_bytes,
        output_truncated: view.output_truncated,
    }
}

/// List the jobs of `session_id`, whose location the caller has checked.
pub async fn list(state: &ServerState, session_id: SessionId) -> BackgroundJobList {
    let request = view_contract::client::ListRequest {
        request: view_contract::ListRequest {
            session_id: session_id.to_string(),
            artifact_root: artifact_root(state, session_id),
            limit: u32::try_from(MAX_LISTED_BACKGROUND_JOBS).unwrap_or(u32::MAX),
        },
    };
    let held = state.background_jobs.held_jobs(session_id);
    let request = &request;
    let answers =
        futures::future::join_all(providers(state).into_iter().map(|plugin_id| async move {
            let answer = call::<view_contract::client::ListEndpoint>(
                state,
                &plugin_id,
                session_id,
                request,
                READ_TIMEOUT,
            )
            .await;
            (plugin_id, answer)
        }))
        .await;
    let mut list = BackgroundJobList::default();
    for (plugin_id, answer) in answers {
        let Some(answer) = answer else {
            list.unavailable_plugins.push(plugin_id);
            continue;
        };
        list.more |= answer.more || answer.jobs.len() > MAX_LISTED_BACKGROUND_JOBS;
        list.jobs.extend(
            answer
                .jobs
                .into_iter()
                .filter(|view| is_valid_job_id(&view.job_id))
                .take(MAX_LISTED_BACKGROUND_JOBS)
                .map(|view| job(&plugin_id, view, &held)),
        );
    }
    // Also what a job left behind comes first, so that it is not cut off.
    list.jobs.sort_by_key(|job| {
        let changed = if job.is_running() {
            job.started_at_ms
        } else {
            job.started_at_ms
                .saturating_add(job.runtime_ms.unwrap_or_default())
        };
        (!job.can_stop(), Reverse(changed))
    });
    if list.jobs.len() > MAX_LISTED_BACKGROUND_JOBS {
        list.jobs.truncate(MAX_LISTED_BACKGROUND_JOBS);
        list.more = true;
    }
    list
}

/// Read part of a job's output.
///
/// # Errors
/// Fails when the session has no such job or its plugin does not answer within the contract.
pub async fn read(
    state: &ServerState,
    request: BackgroundJobReadRequest,
) -> Result<BackgroundJobOutput, SessionApplicationFailure> {
    require_known(state, &request.job)?;
    let max_bytes = request.max_bytes.clamp(1, MAX_BACKGROUND_JOB_READ_BYTES);
    let plugin_id = request.job.plugin_id;
    let output = call::<view_contract::client::ReadEndpoint>(
        state,
        &plugin_id,
        request.session_id,
        &view_contract::client::ReadRequest {
            request: view_contract::ReadRequest {
                session_id: request.session_id.to_string(),
                artifact_root: artifact_root(state, request.session_id),
                job_id: request.job.job_id.clone(),
                offset: request.offset,
                max_bytes,
            },
        },
        READ_TIMEOUT,
    )
    .await
    .ok_or_else(|| unavailable(&plugin_id))?
    .output
    .ok_or_else(not_found)?;
    // Each invalid byte may have become a three-byte replacement character.
    if output.job.job_id != request.job.job_id
        || output.next_offset < output.offset
        || output.text.len() > 3 * max_bytes as usize
    {
        return Err(unavailable(&plugin_id));
    }
    let held = state.background_jobs.held_jobs(request.session_id);
    Ok(BackgroundJobOutput {
        job: job(&plugin_id, output.job, &held),
        offset: output.offset,
        next_offset: output.next_offset,
        text: output
            .text
            .chars()
            .filter(|character| matches!(character, '\n' | '\t') || !character.is_control())
            .collect(),
    })
}

/// Stop a job for the user. It goes on when the caller stops waiting, for example because its
/// client disconnected.
///
/// # Errors
/// Fails when the session has no such job, its plugin refused to stop it, or does not answer in
/// time.
pub async fn stop(
    state: &Arc<ServerState>,
    session_id: SessionId,
    target: BackgroundJobRef,
) -> Result<BackgroundJobStop, SessionApplicationFailure> {
    require_known(state, &target)?;
    let state = Arc::clone(state);
    let plugin_id = target.plugin_id.clone();
    tokio::spawn(async move {
        let answer = call::<view_contract::client::StopEndpoint>(
            &state,
            &target.plugin_id,
            session_id,
            &view_contract::client::StopRequest {
                request: view_contract::StopRequest {
                    session_id: session_id.to_string(),
                    artifact_root: artifact_root(&state, session_id),
                    job_id: target.job_id,
                },
            },
            STOP_TIMEOUT,
        )
        .await
        .ok_or_else(|| unavailable(&target.plugin_id))?;
        let view = answer.job.ok_or_else(not_found)?;
        if let Some(reason) = answer.refused {
            return Err(failure("background_job_not_stopped", line(&reason)));
        }
        let held = state.background_jobs.held_jobs(session_id);
        Ok(BackgroundJobStop {
            job: job(&target.plugin_id, view, &held),
            stopped: answer.stopped,
        })
    })
    .await
    .unwrap_or_else(|_| Err(unavailable(&plugin_id)))
}

/// Let the turn of `session_id` end while a job runs on.
///
/// # Errors
/// Fails when this daemon does not follow the job, or the change cannot be recorded.
pub fn leave_running(
    state: &ServerState,
    session_id: SessionId,
    job: &BackgroundJobRef,
) -> Result<(), SessionApplicationFailure> {
    match state
        .background_jobs
        .update(&job.plugin_id, &job.job_id, session_id, false)
    {
        Some(Ok(())) => Ok(()),
        Some(Err(error)) => {
            tracing::warn!(plugin_id = job.plugin_id, job_id = job.job_id, %session_id, %error, "background job registration could not be changed");
            Err(failure(
                "background_job_not_recorded",
                "the change could not be recorded",
            ))
        }
        None => Err(failure(
            "background_job_not_running",
            "the job no longer runs, or this daemon does not follow it",
        )),
    }
}

/// Answer one request of a client. Only the selected operation's future is built, so the request
/// dispatcher does not reserve stack for all of them.
pub fn respond<'a>(
    request: BackgroundJobRequest,
    request_id: u64,
    client_id: ClientId,
    state: &'a Arc<ServerState>,
    writer: &'a SharedWriter,
) -> Pin<Box<dyn Future<Output = Result<(), ServerError>> + Send + 'a>> {
    let application = SessionApplicationHandle::new(state, client_id);
    let send = move |result: Result<ResponsePayload, SessionApplicationFailure>| {
        let response = result.map_or_else(
            |error| Response::Err(ErrorResponse::new(error.code, error.message)),
            Response::Ok,
        );
        send_response(writer, request_id, response)
    };
    match request {
        BackgroundJobRequest::List { session_id } => Box::pin(async move {
            let result = application.list_background_jobs(session_id).await;
            send(result.map(|list| ResponsePayload::BackgroundJobList { list })).await
        }),
        BackgroundJobRequest::Read { request } => Box::pin(async move {
            let result = application.read_background_job(request).await;
            send(result.map(|output| ResponsePayload::BackgroundJobOutput { output })).await
        }),
        BackgroundJobRequest::Stop { session_id, job } => Box::pin(async move {
            let result = application.stop_background_job(session_id, job).await;
            send(result.map(|result| ResponsePayload::BackgroundJobStopped { result })).await
        }),
        BackgroundJobRequest::LeaveRunning { session_id, job } => Box::pin(async move {
            let result = application
                .leave_background_job_running(session_id, job)
                .await;
            send(result.map(|()| ResponsePayload::BackgroundJobLeftRunning)).await
        }),
    }
}
