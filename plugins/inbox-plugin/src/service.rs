//! The `bcode.inbox/v1` service, hosted in the daemon.
//!
//! The service reads the daemon's pending state through the same application operations a
//! client uses, as a client of the daemon serving this process: one bound to the resolved state
//! location first, then one in the process's runtime scope (the workflow plugin reaches its
//! daemon the same way). Connections are released after each call so the service never keeps
//! the daemon attached.

use bcode_inbox_plugin_models::{DEFAULT_SUMMARY_ITEMS, InboxSummary, SummaryRequest, error, op};
use bcode_plugin_sdk::{ServiceRequest, ServiceResponse};

use crate::collect::collect;
use crate::source::DaemonSource;

/// Answer one request of the inbox interface.
pub fn invoke(request: &ServiceRequest) -> ServiceResponse {
    if request.operation != op::SUMMARY {
        return ServiceResponse::error(
            error::UNSUPPORTED_OPERATION,
            format!("unsupported inbox operation `{}`", request.operation),
        );
    }
    let request = match decode(&request.payload) {
        Ok(request) => request,
        Err(message) => return ServiceResponse::error(error::INVALID_REQUEST, message),
    };
    let sources = match daemon_sources() {
        Ok(sources) => sources,
        Err(message) => return ServiceResponse::error(error::UNAVAILABLE, message),
    };
    match run_detached(summarize(sources, request)) {
        Ok(Ok(summary)) => ServiceResponse::json(&summary)
            .unwrap_or_else(|failure| ServiceResponse::error(error::FAILED, failure.to_string())),
        Ok(Err(message)) => ServiceResponse::error(error::UNAVAILABLE, message),
        Err(message) => ServiceResponse::error(error::FAILED, message),
    }
}

/// Decode a summary request; an empty payload is the default request.
fn decode(payload: &[u8]) -> Result<SummaryRequest, String> {
    if payload.iter().all(u8::is_ascii_whitespace) {
        return Ok(SummaryRequest::default());
    }
    serde_json::from_slice(payload).map_err(|error| format!("invalid summary request: {error}"))
}

/// The summary through the first source that can read the daemon's pending state.
async fn summarize(
    sources: Vec<DaemonSource>,
    request: SummaryRequest,
) -> Result<InboxSummary, String> {
    let limit = request.limit.unwrap_or(DEFAULT_SUMMARY_ITEMS);
    let mut failures = Vec::new();
    for source in sources {
        let collected = collect(&source, request.session_id).await;
        source.release_idle_connections();
        match collected {
            Ok(snapshot) => return Ok(snapshot.summary(limit)),
            Err(error) => failures.push(error.to_string()),
        }
    }
    Err(failures.join("; "))
}

/// Clients of the daemon serving this process.
fn daemon_sources() -> Result<Vec<DaemonSource>, String> {
    let location = bcode_config::resolve_state_location_set(
        &bcode_config::StateConfig::default(),
        &bcode_config::StateLocationSelection {
            root: Some(bcode_config::default_state_dir()),
            profile: None,
        },
    )
    .map_err(|error| error.to_string())?
    .primary()
    .clone();
    Ok(vec![
        DaemonSource::new(bcode_client::BcodeClient::for_state_location(
            bcode_ipc::default_endpoint(),
            &location,
        )),
        DaemonSource::new(bcode_client::BcodeClient::new(bcode_ipc::default_endpoint())),
    ])
}

/// Run `future` to completion on a dedicated thread with its own runtime, so the service never
/// blocks inside (or requires) the caller's async runtime.
fn run_detached<T: Send>(future: impl std::future::Future<Output = T> + Send) -> Result<T, String> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map(|runtime| runtime.block_on(future))
                    .map_err(|error| format!("inbox runtime unavailable: {error}"))
            })
            .join()
            .map_err(|_| "inbox summary panicked".to_owned())?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_operations_are_rejected() {
        let response = invoke(&ServiceRequest {
            interface_id: bcode_inbox_plugin_models::INBOX_SERVICE_INTERFACE_ID.to_owned(),
            operation: "list".to_owned(),
            payload: Vec::new(),
        });
        assert_eq!(
            response.error.map(|error| error.code),
            Some(error::UNSUPPORTED_OPERATION.to_owned())
        );
    }

    #[test]
    fn invalid_payloads_are_rejected_before_reading_the_daemon() {
        let response = invoke(&ServiceRequest {
            interface_id: bcode_inbox_plugin_models::INBOX_SERVICE_INTERFACE_ID.to_owned(),
            operation: op::SUMMARY.to_owned(),
            payload: b"{\"limit\":\"many\"}".to_vec(),
        });
        assert_eq!(
            response.error.map(|error| error.code),
            Some(error::INVALID_REQUEST.to_owned())
        );
    }

    #[test]
    fn empty_payload_is_the_default_request() {
        assert_eq!(decode(b"").unwrap(), SummaryRequest::default());
        assert_eq!(
            decode(br#"{"limit":5}"#).unwrap(),
            SummaryRequest {
                session_id: None,
                limit: Some(5),
            }
        );
    }

    #[test]
    fn detached_runs_complete_inside_a_runtime() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let value = runtime.block_on(async { run_detached(async { 7 }) });
        assert_eq!(value, Ok(7));
    }
}
