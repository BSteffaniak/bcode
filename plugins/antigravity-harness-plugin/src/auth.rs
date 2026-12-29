//! Native Antigravity authentication inspection.
//!
//! Readiness is probed via `session/list` on a short-lived ACP server:
//! * A successful `session/list` response proves the native account is ready.
//! * JSON-RPC error `-32000` ("Authentication required") reports `LoginRequired`.
//! * A namespace directory that does not exist holds no login; it reports `LoginRequired`
//!   without launching anything, so inspection never scaffolds a new namespace.
//!
//! No session is created, no prompt is sent, and no native credentials are copied or changed.
//! Launching `agy acp` does let the native CLI initialize its own bookkeeping files (settings,
//! installation id, logs) inside an existing namespace.
use crate::transport::{AcpError, AcpServer, Launch, wipe_value};
use crate::{PLUGIN_ID, store};
use bcode_harness_models::HarnessAuthBinding;
use bcode_provider_auth_models::managed::{
    AuthCustodyMode, AuthNamespace, AuthReadiness, ManagedAuthStatus,
};
use serde_json::json;

/// Inspect native account readiness without creating a session or touching credentials.
///
/// # Errors
/// * Returns `Unsupported` if the binding's custody is not native managed.
/// * Returns the error of [`AcpServer::spawn`] or [`AcpServer::initialize`] if the ACP server
///   cannot be started and initialized. A failed `session/list` probe is not an error.
pub fn inspect_status(
    launch: &Launch,
    binding: &HarnessAuthBinding,
) -> Result<ManagedAuthStatus, AcpError> {
    if binding.custody != AuthCustodyMode::NativeManaged {
        return Err(AcpError::Unsupported);
    }
    let readiness = if launch.gemini_dir.is_dir() {
        launch_readiness(launch)?
    } else {
        AuthReadiness::LoginRequired
    };
    Ok(ManagedAuthStatus {
        namespace: AuthNamespace {
            plugin_id: PLUGIN_ID.to_owned(),
            credential_namespace: binding.credential_namespace.clone(),
        },
        custody: AuthCustodyMode::NativeManaged,
        readiness,
    })
}

/// Probe readiness on a short-lived ACP server. Where a login is required, the next look at the
/// installation asks anew where its sign-in is.
///
/// # Errors
/// * Those of [`AcpServer::spawn`] and [`AcpServer::initialize`].
pub(crate) fn launch_readiness(launch: &Launch) -> Result<AuthReadiness, AcpError> {
    let mut server = AcpServer::spawn(launch)?;
    server.initialize(launch)?;
    let readiness = probe_readiness(&mut server);
    if readiness == AuthReadiness::LoginRequired {
        store::forget(launch);
    }
    Ok(readiness)
}

/// Probe readiness on an already-initialized ACP server using non-mutating `session/list`.
#[must_use]
pub fn probe_readiness(server: &mut AcpServer) -> AuthReadiness {
    server
        .call_raw("session/list", &json!({}))
        .map_or(AuthReadiness::Unknown, |mut response| {
            let result = if response
                .get("result")
                .is_some_and(serde_json::Value::is_object)
            {
                AuthReadiness::Ready
            } else if is_auth_required_error(response.get("error")) {
                AuthReadiness::LoginRequired
            } else {
                AuthReadiness::Unknown
            };
            wipe_value(&mut response);
            result
        })
}

/// Whether a JSON-RPC error object indicates ACP authentication is required: code `-32000`, or a
/// message containing "authentication required" in any ASCII case.
#[must_use]
pub fn is_auth_required_error(error: Option<&serde_json::Value>) -> bool {
    let Some(err) = error else {
        return false;
    };
    let code = err.get("code").and_then(serde_json::Value::as_i64);
    let message = err
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    code == Some(-32000)
        || message
            .to_ascii_lowercase()
            .contains("authentication required")
}
