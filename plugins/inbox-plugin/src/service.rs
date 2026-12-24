//! The `inbox/v1` service, hosted in the daemon.
//!
//! The service reads the daemon's pending state through the same application operations a
//! client uses, as a client of the daemon serving this process: one bound to the resolved state
//! location first, then one in the process's runtime scope (the workflow plugin reaches its
//! daemon the same way). Connections are released after each call so the service never keeps
//! the daemon attached.

use bcode_inbox_plugin_models::{DEFAULT_SUMMARY_ITEMS, InboxSummary, SummaryRequest, error};
use bcode_model_provider_runtime::RetainedRuntime;
use bmux_plugin_sdk::author;

use crate::collect::collect;
use crate::source::DaemonSource;

/// What is waiting on a person, read on the plugin's own `runtime` and awaited by the caller.
pub async fn summary(
    runtime: &RetainedRuntime,
    request: SummaryRequest,
) -> author::Result<InboxSummary> {
    let sources =
        daemon_sources().map_err(|message| author::Error::service(error::UNAVAILABLE, message))?;
    read_on(runtime, summarize(sources, request)).await
}

/// Read a summary on `runtime`; the read ends when the caller stops waiting for it.
async fn read_on(
    runtime: &RetainedRuntime,
    read: impl Future<Output = Result<InboxSummary, String>> + Send + 'static,
) -> author::Result<InboxSummary> {
    let failed = |error: bcode_model_provider_runtime::ProviderRuntimeError| {
        author::Error::service(error::FAILED, error.to_string())
    };
    runtime
        .get()
        .map_err(failed)?
        .execute(read)
        .await
        .map_err(failed)?
        .map_err(|message| author::Error::service(error::UNAVAILABLE, message))
}

/// The summary through the first source that can read the daemon's pending state.
async fn summarize(
    sources: Vec<DaemonSource>,
    request: SummaryRequest,
) -> Result<InboxSummary, String> {
    let limit = request.limit.unwrap_or(DEFAULT_SUMMARY_ITEMS);
    let mut failures = Vec::new();
    for source in sources {
        let collected = collect(&source, request.session_id.map(Into::into)).await;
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

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_model_provider_runtime::{ProviderRuntime, ProviderRuntimeError};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    fn empty() -> InboxSummary {
        bcode_inbox_plugin_models::InboxSnapshot {
            version: bcode_inbox_plugin_models::INBOX_CONTRACT_VERSION,
            viewer_session_id: None,
            items: Vec::new(),
            diagnostics: Vec::new(),
        }
        .summary(0)
    }

    #[tokio::test]
    async fn a_failed_runtime_start_is_reported_and_retried() {
        static FAILED: AtomicBool = AtomicBool::new(false);
        let runtime = RetainedRuntime::starting_with(|| {
            if FAILED.swap(true, Ordering::SeqCst) {
                ProviderRuntime::new()
            } else {
                Err(ProviderRuntimeError::StartupDropped)
            }
        });
        let failed = read_on(&runtime, async { Ok(empty()) })
            .await
            .expect_err("no runtime");
        assert_eq!(failed.service_code(), Some(error::FAILED));
        read_on(&runtime, async { Ok(empty()) })
            .await
            .expect("started");
        runtime.release(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test]
    async fn an_unreadable_daemon_is_unavailable() {
        let runtime = RetainedRuntime::default();
        let refused = read_on(&runtime, async { Err("no daemon".to_owned()) })
            .await
            .expect_err("no daemon");
        assert_eq!(refused.service_code(), Some(error::UNAVAILABLE));
        runtime.release(Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test]
    async fn a_read_ends_with_its_caller_and_none_starts_after_deactivation() {
        let runtime = RetainedRuntime::default();
        let (started, running) = tokio::sync::oneshot::channel::<()>();
        let (held, ended) = tokio::sync::oneshot::channel::<()>();
        let read = read_on(&runtime, async move {
            let _held = held;
            started.send(()).unwrap();
            std::future::pending().await
        });
        tokio::select! {
            _ = read => panic!("the read never answers"),
            running = running => running.unwrap(),
        }
        // Dropped with the read, not answered.
        assert!(ended.await.is_err());

        runtime.release(Duration::from_secs(5)).await.unwrap();
        let refused = read_on(&runtime, async { Ok(empty()) })
            .await
            .expect_err("released");
        assert_eq!(refused.service_code(), Some(error::FAILED));
    }
}
