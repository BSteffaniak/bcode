//! Provider-owned refresh exchange bracketed by durable host admission and commit.

use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

use bcode_model::{
    ProviderError, ProviderErrorCategory, ProviderRequestContext, ProviderRetryHint,
};
use bcode_plugin_sdk::{ServiceBridgeRequest, ServiceBridgeResponse};
use bcode_provider_auth_models::{
    AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION, AuthRefreshAttemptRequest, AuthRefreshAttemptResponse,
    AuthRefreshBeginRequest, AuthRefreshBeginResponse, AuthRefreshCommitRequest, host_contract,
};
use bmux_plugin_sdk::ServiceCancellation;
use tokio::sync::oneshot;

use super::{
    AuthSettings, RefreshedChatGptAuth, Settings, credential_update_result,
    openai_oauth_credential_storage, provider_error, refresh_was_answered, unix_timestamp,
    wait_cancelled,
};

mod backoff;

pub use backoff::RefreshBackoff;

type CredentialRecord = BTreeMap<String, Option<String>>;
/// Settings holding usable credentials, and the credentials to use instead when they rotated.
pub type Refreshed = (Settings, Option<CredentialRecord>);

fn reconnect() -> ProviderError {
    provider_error(
        "token_refresh_requires_reconnect",
        ProviderErrorCategory::Auth,
        "ChatGPT credential refresh could not be safely completed; reconnect this auth profile",
    )
}

fn host_request(
    invocation_id: &str,
    operation: &str,
    payload: serde_json::Value,
) -> ServiceBridgeRequest {
    ServiceBridgeRequest::InvokeService(bcode_tool::ToolInvocationServiceRequest {
        invocation_id: invocation_id.to_owned(),
        request_id: format!("{invocation_id}-{operation}"),
        route_id: None,
        interface_id: host_contract::INTERFACE_ID_STR.to_owned(),
        operation: operation.to_owned(),
        payload,
    })
}

fn admit_refresh<H>(
    begin: AuthRefreshBeginRequest,
    invocation_id: &str,
    host: &mut H,
) -> Result<AuthRefreshCommitRequest, ProviderError>
where
    H: FnMut(ServiceBridgeRequest) -> Result<ServiceBridgeResponse, ProviderError>,
{
    begin.validate().map_err(|_| reconnect())?;
    let response = match host(host_request(
        invocation_id,
        host_contract::OP_BEGIN_REFRESH.as_str(),
        serde_json::to_value(host_contract::client::BeginRefreshRequest {
            request: begin.clone(),
        })
        .map_err(|_| reconnect())?,
    ))? {
        ServiceBridgeResponse::Service(bcode_tool::ToolInvocationServiceResolution::Failed {
            code,
            message,
        }) => {
            return Err(provider_error(code, ProviderErrorCategory::Auth, message));
        }
        ServiceBridgeResponse::Service(bcode_tool::ToolInvocationServiceResolution::Cancelled) => {
            return Err(cancelled_refresh());
        }
        response @ ServiceBridgeResponse::Service(_) => response,
    };
    let ServiceBridgeResponse::Service(bcode_tool::ToolInvocationServiceResolution::Responded {
        payload,
    }) = response
    else {
        return Err(reconnect());
    };
    let admitted: AuthRefreshBeginResponse =
        serde_json::from_value(payload).map_err(|_| reconnect())?;
    if admitted.schema_version != AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION {
        return Err(reconnect());
    }
    let commit = AuthRefreshCommitRequest {
        schema_version: begin.schema_version,
        provider_id: begin.provider_id,
        profile: begin.profile,
        attempt: admitted.attempt,
        credentials: begin.credentials,
    };
    commit.validate().map_err(|_| reconnect())?;
    Ok(commit)
}

/// Code of a server error that the token endpoint answered with.
const SERVER_ERROR: &str = "token_refresh_transient";

/// Holds the refresh credential back until the host recorded that it is about to be sent.
///
/// The client asks for the request body only once it is connected. So an exchange that fails or
/// is cancelled before that provably did not use the credential.
pub struct DispatchGate(Option<oneshot::Sender<oneshot::Sender<()>>>);

impl DispatchGate {
    fn new() -> (Self, oneshot::Receiver<oneshot::Sender<()>>) {
        let (ready, connected) = oneshot::channel();
        (Self(Some(ready)), connected)
    }

    /// A gate that lets the credential pass at once.
    #[cfg(test)]
    pub const fn open() -> Self {
        Self(None)
    }

    /// A request body with `content` that passes this gate when the client sends it.
    pub fn body(self, content: Vec<u8>) -> reqwest::Body {
        reqwest::Body::wrap_stream(futures_util::stream::once(async move {
            self.pass().await.map(|()| content)
        }))
    }

    async fn pass(self) -> Result<(), std::io::Error> {
        let refused = || std::io::Error::other("credential refresh was not dispatched");
        let Some(ready) = self.0 else {
            return Ok(());
        };
        let (allow, allowed) = oneshot::channel();
        ready.send(allow).map_err(|_| refused())?;
        allowed.await.map_err(|_| refused())
    }
}

/// Run one exchange, and `dispatch` once it is about to send the credential.
///
/// Returns whether the credential may have been sent. From then on the exchange runs to its own
/// time limit even if the turn is cancelled: the host still accepts its outcome, and giving up
/// would lose a credential that was already replaced.
async fn run_exchange<T, F>(
    cancellation: &ServiceCancellation,
    exchange: impl FnOnce(DispatchGate) -> F,
    dispatch: impl FnOnce() -> Result<(), ProviderError>,
) -> (bool, Result<T, ProviderError>)
where
    F: Future<Output = Result<T, ProviderError>>,
{
    let (gate, connected) = DispatchGate::new();
    let mut exchange = std::pin::pin!(exchange(gate));
    let mut cancelled = std::pin::pin!(wait_cancelled(cancellation));
    let allow = tokio::select! {
        biased;
        result = &mut exchange => return (false, result),
        () = &mut cancelled => return (false, Err(cancelled_refresh())),
        Ok(allow) = connected => allow,
    };
    if let Err(error) = dispatch() {
        return (false, Err(error));
    }
    if allow.send(()).is_err() {
        return (false, exchange.await);
    }
    (true, exchange.await)
}

/// The error of a refresh that ended because its turn was cancelled.
pub fn cancelled_refresh() -> ProviderError {
    provider_error(
        "token_refresh_cancelled",
        ProviderErrorCategory::Cancelled,
        "credential refresh was cancelled",
    )
}

/// The real reason of a failure that left the credentials usable.
fn unused_failure(mut error: ProviderError, dispatched: bool) -> ProviderError {
    if !dispatched
        && matches!(
            error.category,
            ProviderErrorCategory::Network | ProviderErrorCategory::Timeout
        )
    {
        "the ChatGPT sign-in service could not be reached to refresh the access token; check the network connection and retry"
            .clone_into(&mut error.message);
    }
    error
}

/// A server error of the sign-in service, after which a refresh is tried again in `wait`.
fn unavailable_for(wait: Duration, mut error: ProviderError) -> ProviderError {
    let seconds = wait.as_millis().div_ceil(1_000);
    error.message = format!(
        "the ChatGPT sign-in service is temporarily unavailable; the access token can be refreshed again in {seconds} s"
    );
    error.retry = Some(Box::new(ProviderRetryHint {
        retry_after_ms: u64::try_from(wait.as_millis()).ok(),
        retry_at_unix: None,
        source: Some("token-refresh-backoff".to_owned()),
    }));
    error
}

/// A failure after which the provider may or may not have rotated the credential.
fn ambiguous_failure(error: ProviderError) -> ProviderError {
    let mut unresolved = reconnect();
    unresolved.message = format!(
        "ChatGPT credential refresh did not finish ({}), so the saved sign-in may no longer be valid; sign in to this auth profile again",
        error.code
    );
    unresolved.diagnostic_context = error.diagnostic_context;
    unresolved.sources = error.sources;
    unresolved
}

/// Report one step of an admitted attempt to the host.
fn attempt_request<H>(
    host: &mut H,
    invocation_id: &str,
    operation: &str,
    payload: Result<serde_json::Value, serde_json::Error>,
) -> Result<(), ProviderError>
where
    H: FnMut(ServiceBridgeRequest) -> Result<ServiceBridgeResponse, ProviderError>,
{
    match host(host_request(
        invocation_id,
        operation,
        payload.map_err(|_| reconnect())?,
    ))? {
        ServiceBridgeResponse::Service(
            bcode_tool::ToolInvocationServiceResolution::Responded { payload },
        ) if serde_json::from_value::<AuthRefreshAttemptResponse>(payload.clone()).is_ok_and(
            |response| response.schema_version == AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
        ) =>
        {
            Ok(())
        }
        ServiceBridgeResponse::Service(bcode_tool::ToolInvocationServiceResolution::Failed {
            code,
            message,
        }) => Err(provider_error(code, ProviderErrorCategory::Auth, message)),
        ServiceBridgeResponse::Service(bcode_tool::ToolInvocationServiceResolution::Cancelled) => {
            Err(cancelled_refresh())
        }
        ServiceBridgeResponse::Service(_) => Err(reconnect()),
    }
}

/// The refresh to admit when the `ChatGPT` credentials expired; `None` when they are usable.
fn due_refresh(
    settings: &Settings,
    context: &ProviderRequestContext,
    cancellation: &ServiceCancellation,
) -> Result<Option<AuthRefreshBeginRequest>, ProviderError> {
    let AuthSettings::ChatGpt {
        expires_at: Some(expiry),
        refresh_token,
        profile,
        ..
    } = &settings.auth
    else {
        return Ok(None);
    };
    if *expiry > unix_timestamp() + 60 {
        return Ok(None);
    }
    if cancellation.is_cancelled() {
        return Err(cancelled_refresh());
    }
    if refresh_token
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
    {
        return Err(reconnect());
    }
    let auth = context.auth.as_ref().ok_or_else(reconnect)?;
    if auth
        .credentials
        .get("refresh_token")
        .map(|value| value.value.as_str())
        != refresh_token.as_deref()
    {
        return Err(reconnect());
    }
    let profile = profile
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(reconnect)?;
    if auth.profile.as_deref() != Some(profile)
        || auth
            .attributes
            .get("provider")
            .is_some_and(|value| value != "openai")
    {
        return Err(reconnect());
    }
    // Snapshot the six registered subscription-method fields exactly from the invocation,
    // including absent optional values, rather than reconstructing parsed settings.
    let credentials: CredentialRecord = openai_oauth_credential_storage()
        .into_iter()
        .map(|field| {
            let value = auth
                .credentials
                .get(&field.credential_id)
                .map(|value| value.value.clone());
            (field.credential_id, value)
        })
        .collect();
    Ok(Some(AuthRefreshBeginRequest {
        schema_version: AUTH_CREDENTIAL_UPDATE_SCHEMA_VERSION,
        provider_id: "openai".to_owned(),
        profile: profile.to_owned(),
        credentials,
        staged: Some(true),
    }))
}

/// Refresh expired `ChatGPT` credentials in the host's custody.
///
/// The host fences the profile while the exchange runs. An exchange that provably did not rotate
/// the credential ends its fence, so the next request tries again. So does a server error, after
/// a `backoff`: the retry either works or is refused. Any other outcome keeps the fence until the
/// user signs in again. No newly rotated credential is returned until its commit is
/// acknowledged.
pub async fn refresh<H, E, F>(
    settings: Settings,
    context: &ProviderRequestContext,
    invocation_id: &str,
    cancellation: &ServiceCancellation,
    backoff: &RefreshBackoff,
    mut host: H,
    exchange: E,
) -> Result<Refreshed, ProviderError>
where
    H: FnMut(ServiceBridgeRequest) -> Result<ServiceBridgeResponse, ProviderError>,
    E: FnOnce(Settings, DispatchGate) -> F,
    F: Future<Output = Result<(Settings, Option<RefreshedChatGptAuth>), ProviderError>>,
{
    let Some(begin) = due_refresh(&settings, context, cancellation)? else {
        return Ok((settings, None));
    };
    let credential = begin
        .credentials
        .get("refresh_token")
        .cloned()
        .flatten()
        .ok_or_else(reconnect)?;
    if let Some(wait) = backoff.remaining(&credential) {
        return Err(unavailable_for(
            wait,
            provider_error(SERVER_ERROR, ProviderErrorCategory::Overloaded, ""),
        ));
    }
    let mut commit = admit_refresh(begin, invocation_id, &mut host)?;
    let attempt = AuthRefreshAttemptRequest {
        schema_version: commit.schema_version,
        provider_id: commit.provider_id.clone(),
        profile: commit.profile.clone(),
        attempt: commit.attempt.clone(),
    };
    let original = settings.clone();
    let (dispatched, outcome) = run_exchange(
        cancellation,
        |gate| exchange(settings, gate),
        || {
            attempt_request(
                &mut host,
                invocation_id,
                host_contract::OP_DISPATCH_REFRESH.as_str(),
                serde_json::to_value(host_contract::client::DispatchRefreshRequest {
                    request: attempt.clone(),
                }),
            )
        },
    )
    .await;
    let unused = match &outcome {
        Ok((_, rotated)) => !dispatched && rotated.is_none(),
        Err(error) => !dispatched || refresh_was_answered(error),
    };
    let outcome = match outcome {
        Err(error) if error.code == SERVER_ERROR => {
            let asked = error.retry.as_ref().and_then(|hint| hint.retry_after_ms);
            let wait = backoff.failed(&credential, asked.map(Duration::from_millis));
            Err(unavailable_for(wait, error))
        }
        outcome => {
            if dispatched {
                backoff.answered(&credential);
            }
            outcome
        }
    };
    if unused {
        // If this fails, an attempt that sent nothing expires by itself and a refused one stays
        // fenced. Either way the reason why the exchange failed is what the user needs.
        let _ = attempt_request(
            &mut host,
            invocation_id,
            host_contract::OP_ABANDON_REFRESH.as_str(),
            serde_json::to_value(host_contract::client::AbandonRefreshRequest { request: attempt }),
        );
    }
    let (settings, rotated) = match outcome {
        Ok((settings, Some(rotated))) => (settings, rotated),
        Ok((_, None)) if unused => return Ok((original, None)),
        Ok((_, None)) => return Err(reconnect()),
        Err(error) if error.category == ProviderErrorCategory::Cancelled => return Err(error),
        Err(error) if unused => return Err(unused_failure(error, dispatched)),
        Err(error) => return Err(ambiguous_failure(error)),
    };
    commit.credentials.extend([
        ("access_token".to_owned(), Some(rotated.access_token)),
        ("refresh_token".to_owned(), Some(rotated.refresh_token)),
        (
            "expires_at".to_owned(),
            Some(rotated.expires_at.to_string()),
        ),
        ("id_token".to_owned(), rotated.id_token),
        ("account_id".to_owned(), rotated.account_id),
    ]);
    commit.validate().map_err(|_| reconnect())?;
    // Do not check cancellation here: a completed rotation must be durably committed first.
    let response = host(host_request(
        invocation_id,
        host_contract::OP_COMMIT_REFRESH.as_str(),
        serde_json::to_value(host_contract::client::CommitRefreshRequest {
            request: commit.clone(),
        })
        .map_err(|_| reconnect())?,
    ))?;
    credential_update_result(response, &commit.credentials.keys().cloned().collect())?;
    Ok((settings, Some(commit.credentials)))
}

#[cfg(test)]
pub mod tests;
