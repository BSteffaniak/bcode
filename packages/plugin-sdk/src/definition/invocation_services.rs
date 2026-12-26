//! The asynchronous host services of one admitted invocation.
//!
//! A plugin calls them through its [`InvocationHostPort`]; a host answers them with an
//! [`InvocationHost`]. Both sides use the contracts in `bpdl/invocation-host.bpdl`, and no
//! request names an invocation: the host answers for the one the call arrived through.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use bmux_plugin_sdk::definition::PluginHostServices;
use bmux_plugin_sdk::{HostServiceOwnedRequest, PluginError, ServiceKind};
use zeroize::Zeroize as _;

use super::invocation_host::{
    CAPABILITY, artifact_contract, credential_contract, exchange_contract, input_contract,
    nested_contract, response_frame,
};
use super::nested_service::{NestedCall, ServiceOutcome};
use crate::{
    PluginCredentialError, PluginCredentialSelection, SensitiveCredential, ServiceCancellation,
};
use bcode_tool::{
    ToolArtifactWriteResolution, ToolExchangeResolution, ToolInvocationInputResolution,
};
use std::sync::Mutex;
use std::time::Duration;

pub use artifact_contract::{Artifact, ArtifactOutcome, ArtifactPart};
pub use credential_contract::ConfiguredName;
pub use exchange_contract::{Exchange, ExchangeOutcome, ResponsePolicy};
pub use input_contract::{Input, InputOutcome};

use artifact_contract::client::{WriteEndpoint, WriteRequest};
use credential_contract::client::{
    ReadConfiguredEndpoint, ReadConfiguredRequest, ReadEndpoint, ReadRequest,
};
use credential_contract::{ConfiguredAnswer, ConfiguredCredential, CredentialAnswer};
use exchange_contract::client::{RequestEndpoint, RequestRequest};
use input_contract::client::{ReceiveEndpoint, ReceiveRequest};

/// Largest credential read request.
const MAX_CREDENTIAL_REQUEST_BYTES: usize = 8192;

/// Largest content of one artifact, such as an image.
pub const MAX_ARTIFACT_BYTES: usize = 6 * 1024 * 1024;

/// Artifact content one call carries: with its frame it stays below the bound of a call.
const ARTIFACT_PART_BYTES: usize = 640 * 1024;

/// Most configured credentials one read names.
const MAX_CONFIGURED_NAMES: usize = 32;

/// What the frame around a nested service's answer may take of the bound of a call.
const OUTCOME_FRAME_BYTES: usize = 1024;

/// A host's pending answer.
pub type HostAnswer<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// What a host answers for one admitted invocation. A value serves exactly one invocation;
/// an operation it does not implement has the answer of a host without that service.
pub trait InvocationHost: Send + Sync {
    /// Store a complete artifact.
    fn write_artifact(&self, artifact: Artifact) -> HostAnswer<ToolArtifactWriteResolution> {
        drop(artifact);
        Box::pin(std::future::ready(ToolArtifactWriteResolution::Failed {
            code: "unsupported".to_owned(),
            message: "this host stores no artifacts".to_owned(),
        }))
    }

    /// Wait for the next input, at most `timeout`. An input is taken only for an answer that
    /// is still awaited.
    fn receive_input(
        &self,
        timeout: Option<Duration>,
    ) -> HostAnswer<ToolInvocationInputResolution> {
        let _ = timeout;
        Box::pin(std::future::ready(ToolInvocationInputResolution::Closed))
    }

    /// Ask a person or client.
    fn exchange(&self, exchange: Exchange) -> HostAnswer<ToolExchangeResolution> {
        drop(exchange);
        Box::pin(std::future::ready(
            ToolExchangeResolution::NoCompatibleConsumer,
        ))
    }

    /// Read the exact credential `selection` names, already checked to be well formed.
    fn credential(
        &self,
        selection: PluginCredentialSelection,
    ) -> HostAnswer<Result<SensitiveCredential, PluginCredentialError>> {
        drop(selection);
        Box::pin(std::future::ready(Err(PluginCredentialError::Unavailable)))
    }

    /// Read the credentials the plugin's configuration holds for `names`, already checked to
    /// be well formed and few enough.
    fn configured_credentials(
        &self,
        names: Vec<ConfiguredName>,
    ) -> HostAnswer<Result<ConfiguredCredentials, PluginCredentialError>> {
        drop(names);
        Box::pin(std::future::ready(Err(PluginCredentialError::Unavailable)))
    }

    /// Call a service the host offers beside its own.
    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        drop(call);
        Box::pin(std::future::ready(ServiceOutcome::Unsupported))
    }
}

/// Credentials of the plugin's own configuration, by provider and credential.
#[derive(Debug, Default)]
pub struct ConfiguredCredentials(BTreeMap<(String, String), SensitiveCredential>);

impl ConfiguredCredentials {
    /// The credential `credential_id` of `provider_id`, when it is configured.
    #[must_use]
    pub fn get(&self, provider_id: &str, credential_id: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|((provider, credential), _)| {
                provider == provider_id && credential == credential_id
            })
            .map(|(_, value)| value.expose())
    }

    /// Hold `value` for `name`.
    ///
    /// # Errors
    ///
    /// Refuses malformed material.
    pub fn insert(
        &mut self,
        name: ConfiguredName,
        value: String,
    ) -> Result<(), PluginCredentialError> {
        let value = SensitiveCredential::new(value)?;
        self.0.insert((name.provider_id, name.credential_id), value);
        Ok(())
    }
}

impl From<ToolArtifactWriteResolution> for ArtifactOutcome {
    fn from(resolution: ToolArtifactWriteResolution) -> Self {
        match resolution {
            ToolArtifactWriteResolution::Written {
                artifact_id,
                byte_len,
                reference,
            } => Self::Written {
                artifact_id,
                byte_len,
                reference,
            },
            ToolArtifactWriteResolution::Cancelled => Self::Cancelled,
            ToolArtifactWriteResolution::TooLarge { max_bytes } => Self::TooLarge { max_bytes },
            ToolArtifactWriteResolution::Failed { code, message } => Self::Failed { code, message },
        }
    }
}

impl From<ToolInvocationInputResolution> for InputOutcome {
    fn from(resolution: ToolInvocationInputResolution) -> Self {
        match resolution {
            ToolInvocationInputResolution::Received { input } => Self::Received {
                input: Input {
                    input_id: input.input_id,
                    producer_id: input.producer_id,
                    schema: input.schema,
                    schema_version: input.schema_version,
                    payload: input.payload,
                },
            },
            ToolInvocationInputResolution::Cancelled => Self::Cancelled,
            ToolInvocationInputResolution::TimedOut => Self::TimedOut,
            ToolInvocationInputResolution::Closed => Self::Closed,
            ToolInvocationInputResolution::Failed { code, message } => {
                Self::Failed { code, message }
            }
        }
    }
}

impl From<ToolExchangeResolution> for ExchangeOutcome {
    fn from(resolution: ToolExchangeResolution) -> Self {
        match resolution {
            ToolExchangeResolution::Responded { payload } => Self::Responded { payload },
            ToolExchangeResolution::Cancelled => Self::Cancelled,
            ToolExchangeResolution::TimedOut => Self::TimedOut,
            ToolExchangeResolution::NoCompatibleConsumer => Self::NoCompatibleConsumer,
            ToolExchangeResolution::ConsumerDetached => Self::ConsumerDetached,
            ToolExchangeResolution::Failed { code, message } => Self::Failed { code, message },
        }
    }
}

impl Exchange {
    /// The exchange as the tool request of `invocation_id`, which only the host knows.
    #[must_use]
    pub fn into_request(self, invocation_id: String) -> bcode_tool::ToolExchangeRequest {
        bcode_tool::ToolExchangeRequest {
            invocation_id,
            exchange_id: self.exchange_id,
            producer_id: self.producer_id,
            schema: self.schema,
            schema_version: self.schema_version,
            payload: self.payload,
            response_policy: match self.response_policy {
                ResponsePolicy::Required => bcode_tool::ToolExchangeResponsePolicy::Required,
                ResponsePolicy::Optional => bcode_tool::ToolExchangeResponsePolicy::Optional,
            },
        }
    }
}

impl Artifact {
    /// The artifact as the write request of `invocation_id`, which only the host knows.
    #[must_use]
    pub fn into_request(self, invocation_id: String) -> bcode_tool::ToolArtifactWriteRequest {
        bcode_tool::ToolArtifactWriteRequest {
            invocation_id,
            artifact_id: self.artifact_id,
            content_type: self.content_type,
            bytes: self.content,
            metadata: self.metadata,
        }
    }
}

/// Whether `interface` is one of the services [`InvocationServices`] answers.
#[must_use]
pub fn serves(interface: &str) -> bool {
    [
        artifact_contract::INTERFACE_ID_STR,
        credential_contract::INTERFACE_ID_STR,
        exchange_contract::INTERFACE_ID_STR,
        input_contract::INTERFACE_ID_STR,
        nested_contract::INTERFACE_ID_STR,
    ]
    .contains(&interface)
}

/// The asynchronous services of one invocation, answered by its host.
pub struct InvocationServices {
    host: Arc<dyn InvocationHost>,
    /// The artifact whose pieces are arriving, and the position of the next one.
    partial: Mutex<Option<(u32, Artifact)>>,
}

impl InvocationServices {
    /// The services `host` answers.
    #[must_use]
    pub fn new(host: Arc<dyn InvocationHost>) -> Self {
        Self {
            host,
            partial: Mutex::new(None),
        }
    }

    /// Answer one asynchronous host call of the invocation.
    ///
    /// # Errors
    ///
    /// Returns a protocol error, before any effect, when `request` is not an operation of
    /// these services or does not carry its request frame.
    pub async fn serve(
        &self,
        request: HostServiceOwnedRequest,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        if request.capability != CAPABILITY || request.kind != ServiceKind::Command {
            return Err(refused_call("invocation host authority mismatch"));
        }
        let operation = |operation: &bmux_plugin_sdk::OperationId| {
            (request.operation == operation.as_str())
                .then_some(())
                .ok_or_else(|| refused_call("unknown invocation host operation"))
        };
        match request.interface.as_str() {
            artifact_contract::INTERFACE_ID_STR => {
                operation(&artifact_contract::OP_WRITE)?;
                let call =
                    crate::decode_endpoint_request_payload::<WriteEndpoint>(&request.payload)?;
                response_frame(&self.write_artifact(call.artifact).await?)
            }
            input_contract::INTERFACE_ID_STR => {
                operation(&input_contract::OP_RECEIVE)?;
                let call =
                    crate::decode_endpoint_request_payload::<ReceiveEndpoint>(&request.payload)?;
                let received = self
                    .host
                    .receive_input(call.timeout_ms.map(Duration::from_millis))
                    .await;
                response_frame(&InputOutcome::from(received))
            }
            exchange_contract::INTERFACE_ID_STR => {
                operation(&exchange_contract::OP_REQUEST)?;
                let call =
                    crate::decode_endpoint_request_payload::<RequestEndpoint>(&request.payload)?;
                response_frame(&ExchangeOutcome::from(
                    self.host.exchange(call.exchange).await,
                ))
            }
            credential_contract::INTERFACE_ID_STR => self.credentials(&request).await,
            nested_contract::INTERFACE_ID_STR => {
                operation(&nested_contract::OP_CALL)?;
                let call = crate::decode_endpoint_request_payload::<
                    nested_contract::client::CallEndpoint,
                >(&request.payload)?;
                let outcome = self
                    .host
                    .call_service(NestedCall {
                        interface_id: call.interface_id,
                        operation: call.operation,
                        request: call.request,
                    })
                    .await;
                response_frame(&bounded(outcome))
            }
            _ => Err(refused_call("unknown invocation host service")),
        }
    }

    async fn write_artifact(&self, artifact: Artifact) -> bmux_plugin_sdk::Result<ArtifactOutcome> {
        let whole = match artifact.part.clone() {
            None => artifact,
            Some(part) => match self.join(&part, artifact)? {
                Joined::Complete(artifact) => artifact,
                Joined::Answered(outcome) => return Ok(outcome),
            },
        };
        Ok(self.host.write_artifact(whole).await.into())
    }

    /// Add one piece to the artifact being received. A first piece replaces an artifact that
    /// was never completed.
    fn join(&self, part: &ArtifactPart, artifact: Artifact) -> bmux_plugin_sdk::Result<Joined> {
        let mut held = self
            .partial
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let whole = if part.index == 0 {
            artifact
        } else {
            let (next, mut whole) = held
                .take()
                .ok_or_else(|| refused_call("artifact piece without a beginning"))?;
            if next != part.index || whole.artifact_id != artifact.artifact_id {
                return Err(refused_call("artifact pieces do not fit together"));
            }
            if whole.content.len().saturating_add(artifact.content.len()) > MAX_ARTIFACT_BYTES {
                return Ok(Joined::Answered(ArtifactOutcome::TooLarge {
                    max_bytes: MAX_ARTIFACT_BYTES as u64,
                }));
            }
            whole.content.extend_from_slice(&artifact.content);
            whole
        };
        if part.last {
            return Ok(Joined::Complete(whole));
        }
        *held = Some((part.index + 1, whole));
        drop(held);
        Ok(Joined::Answered(ArtifactOutcome::Held))
    }

    async fn credentials(
        &self,
        request: &HostServiceOwnedRequest,
    ) -> bmux_plugin_sdk::Result<Vec<u8>> {
        if request.payload.len() > MAX_CREDENTIAL_REQUEST_BYTES {
            return Err(refused_call("invocation credential selection is too large"));
        }
        if request.operation == credential_contract::OP_READ_CONFIGURED.as_str() {
            let ReadConfiguredRequest { names } =
                crate::decode_endpoint_request_payload::<ReadConfiguredEndpoint>(&request.payload)?;
            let answer = if names.len() <= MAX_CONFIGURED_NAMES
                && names.iter().all(|name| name.validate().is_ok())
            {
                self.host.configured_credentials(names).await
            } else {
                Err(PluginCredentialError::Unavailable)
            };
            return configured_answer(answer);
        }
        if request.operation == credential_contract::OP_READ.as_str() {
            let ReadRequest { selection } =
                crate::decode_endpoint_request_payload::<ReadEndpoint>(&request.payload)?;
            let answer = if selection.validate().is_ok() {
                self.host.credential(selection).await
            } else {
                Err(PluginCredentialError::Unavailable)
            };
            return credential_answer(answer.as_ref().ok());
        }
        Err(refused_call("unknown invocation host operation"))
    }
}

/// `outcome` when it fits one call. The service may have had effects either way.
fn bounded(outcome: ServiceOutcome) -> ServiceOutcome {
    const MOST: usize = crate::SERVICE_BRIDGE_MAX_RESPONSE_BYTES - OUTCOME_FRAME_BYTES;
    let size = match &outcome {
        ServiceOutcome::Responded { response } => response.len(),
        ServiceOutcome::Failed { code, message } => code.len() + message.len(),
        ServiceOutcome::Cancelled | ServiceOutcome::Unsupported => 0,
    };
    if size > MOST {
        return ServiceOutcome::failed(
            "response_too_large",
            format!("the answer has {size} bytes, more than {MOST}"),
        );
    }
    outcome
}

enum Joined {
    Complete(Artifact),
    /// The piece itself is answered; nothing is stored.
    Answered(ArtifactOutcome),
}

fn credential_answer(credential: Option<&SensitiveCredential>) -> bmux_plugin_sdk::Result<Vec<u8>> {
    let mut answer = credential.map_or(CredentialAnswer::Refused, |value| {
        CredentialAnswer::Delivered {
            value: value.expose().to_owned(),
        }
    });
    let frame = response_frame(&answer);
    if let CredentialAnswer::Delivered { value } = &mut answer {
        value.zeroize();
    }
    frame
}

fn configured_answer(
    answer: Result<ConfiguredCredentials, PluginCredentialError>,
) -> bmux_plugin_sdk::Result<Vec<u8>> {
    let mut answer = match answer {
        Ok(credentials) => ConfiguredAnswer::Delivered {
            credentials: credentials
                .0
                .iter()
                .map(
                    |((provider_id, credential_id), value)| ConfiguredCredential {
                        name: ConfiguredName {
                            provider_id: provider_id.clone(),
                            credential_id: credential_id.clone(),
                        },
                        value: value.expose().to_owned(),
                    },
                )
                .collect(),
        },
        Err(PluginCredentialError::Unresolved { message }) => {
            ConfiguredAnswer::Unresolved { message }
        }
        Err(_) => ConfiguredAnswer::Refused,
    };
    let frame = response_frame(&answer);
    if let ConfiguredAnswer::Delivered { credentials } = &mut answer {
        for credential in credentials {
            credential.value.zeroize();
        }
    }
    frame
}

fn refused_call(details: &str) -> PluginError {
    PluginError::ServiceProtocol {
        details: details.to_owned(),
    }
}

/// The asynchronous host services of the invocation being served.
///
/// Every call is awaited: it never blocks the thread that polls it. An empty port, of an
/// invocation without a host, refuses every call.
#[derive(Debug, Clone, Default)]
pub struct InvocationHostPort {
    services: Option<PluginHostServices>,
    cancellation: ServiceCancellation,
}

impl InvocationHostPort {
    /// The port of the invocation whose host services are `services`.
    #[must_use]
    pub const fn new(services: PluginHostServices, cancellation: ServiceCancellation) -> Self {
        Self {
            services: Some(services),
            cancellation,
        }
    }

    /// A port answered by `host` in this process, for tests and in-process callers.
    #[must_use]
    pub fn serving(host: Arc<dyn InvocationHost>, cancellation: ServiceCancellation) -> Self {
        let services = Arc::new(InvocationServices::new(host));
        Self::new(
            PluginHostServices::new(|_| Err(refused_call("this host answers asynchronously")))
                .with_async(move |request| {
                    let services = Arc::clone(&services);
                    Box::pin(async move { services.serve(request).await })
                }),
            cancellation,
        )
    }

    /// Read the exact credential `selection` names.
    ///
    /// # Errors
    ///
    /// Fails closed: an invalid selection, a host without credential delivery, a denied or
    /// exhausted selection, cancellation and malformed material are all errors.
    pub async fn credential(
        &self,
        selection: &PluginCredentialSelection,
    ) -> Result<SensitiveCredential, PluginCredentialError> {
        selection.validate()?;
        let answer = self
            .credential_call::<ReadEndpoint>(
                credential_contract::OP_READ.as_str(),
                &ReadRequest {
                    selection: selection.clone(),
                },
            )
            .await?;
        match answer {
            CredentialAnswer::Delivered { value } => SensitiveCredential::new(value),
            CredentialAnswer::Refused => Err(PluginCredentialError::Unavailable),
        }
    }

    /// Read the credentials the plugin's configuration holds for `names`, each a provider and
    /// a credential of it. A name without a configured credential is left out.
    ///
    /// # Errors
    ///
    /// Refuses invalid or too many names, a plugin whose credentials are delivered only by
    /// selection, more reads than an invocation has, cancellation and malformed material; a
    /// secret reference that does not resolve is told.
    pub async fn configured_credentials(
        &self,
        names: impl IntoIterator<Item = (&str, &str)> + Send,
    ) -> Result<ConfiguredCredentials, PluginCredentialError> {
        let names = names
            .into_iter()
            .map(|(provider_id, credential_id)| {
                let name = ConfiguredName {
                    provider_id: provider_id.to_owned(),
                    credential_id: credential_id.to_owned(),
                };
                name.validate().map(|()| name)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let answer = self
            .credential_call::<ReadConfiguredEndpoint>(
                credential_contract::OP_READ_CONFIGURED.as_str(),
                &ReadConfiguredRequest { names },
            )
            .await?;
        match answer {
            ConfiguredAnswer::Delivered { credentials } => {
                let mut held = ConfiguredCredentials::default();
                for credential in credentials {
                    held.insert(credential.name, credential.value)?;
                }
                Ok(held)
            }
            ConfiguredAnswer::Refused => Err(PluginCredentialError::Unavailable),
            ConfiguredAnswer::Unresolved { message } => {
                Err(PluginCredentialError::Unresolved { message })
            }
        }
    }

    /// Whether the invocation has a host at all.
    #[must_use]
    pub const fn is_available(&self) -> bool {
        self.services.is_some()
    }

    /// Store an artifact with the host, in pieces when it is too large for one call.
    ///
    /// # Errors
    ///
    /// Returns an error when the invocation has no host or the call itself failed; the write
    /// may then have happened.
    pub async fn write_artifact(&self, artifact: Artifact) -> Result<ArtifactOutcome, PluginError> {
        const WRITE: bmux_plugin_sdk::OperationId = artifact_contract::OP_WRITE;
        let send = async |artifact: Artifact| {
            self.call::<WriteEndpoint>(
                artifact_contract::INTERFACE_ID_STR,
                WRITE.as_str(),
                &WriteRequest { artifact },
            )
            .await
            .map(|outcome| outcome.unwrap_or(ArtifactOutcome::Cancelled))
        };
        let pieces = artifact.content.len().div_ceil(ARTIFACT_PART_BYTES);
        if pieces <= 1 {
            return send(artifact).await;
        }
        let mut outcome = ArtifactOutcome::Held;
        for (index, content) in artifact.content.chunks(ARTIFACT_PART_BYTES).enumerate() {
            outcome = send(Artifact {
                artifact_id: artifact.artifact_id.clone(),
                content_type: artifact.content_type.clone(),
                content: content.to_vec(),
                metadata: artifact.metadata.clone(),
                part: Some(ArtifactPart {
                    index: u32::try_from(index)
                        .map_err(|_| refused_call("artifact has too many pieces"))?,
                    last: index + 1 == pieces,
                }),
            })
            .await?;
            if outcome != ArtifactOutcome::Held {
                break;
            }
        }
        Ok(outcome)
    }

    /// Wait for the next input sent to the invocation, at most `timeout`.
    ///
    /// Dropping the wait after an input arrived loses that input: keep one wait alive instead
    /// of starting another.
    ///
    /// # Errors
    ///
    /// Returns an error when the invocation has no host or the call itself failed.
    pub async fn receive_input(
        &self,
        timeout: Option<Duration>,
    ) -> Result<InputOutcome, PluginError> {
        self.call::<ReceiveEndpoint>(
            input_contract::INTERFACE_ID_STR,
            input_contract::OP_RECEIVE.as_str(),
            &ReceiveRequest {
                timeout_ms: timeout
                    .map(|timeout| u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)),
            },
        )
        .await
        .map(|outcome| outcome.unwrap_or(InputOutcome::Cancelled))
    }

    /// Ask a person or client and wait for the end of the exchange.
    ///
    /// # Errors
    ///
    /// Returns an error when the invocation has no host or the call itself failed; the
    /// exchange may then have been shown.
    pub async fn exchange(&self, exchange: Exchange) -> Result<ExchangeOutcome, PluginError> {
        self.call::<RequestEndpoint>(
            exchange_contract::INTERFACE_ID_STR,
            exchange_contract::OP_REQUEST.as_str(),
            &RequestRequest { exchange },
        )
        .await
        .map(|outcome| outcome.unwrap_or(ExchangeOutcome::Cancelled))
    }

    /// Call the host; `None` when the invocation was cancelled.
    pub(super) async fn call<E: bmux_plugin_sdk::TypedServiceEndpoint>(
        &self,
        interface: &str,
        operation: &str,
        request: &E::Request,
    ) -> Result<Option<E::Response>, PluginError>
    where
        E::Request: Sync,
    {
        let services = self
            .services
            .as_ref()
            .ok_or_else(|| refused_call("the invocation has no host"))?;
        if self.cancellation.is_cancelled() {
            return Ok(None);
        }
        let request = crate::endpoint_request_payload::<E>(request)?;
        let call = HostServiceOwnedRequest::new(
            CAPABILITY,
            ServiceKind::Command,
            interface,
            operation,
            request,
        );
        match services.call_service_async(call).await {
            Ok(frame) => crate::decode_endpoint_response_payload::<E>(&frame).map(Some),
            Err(PluginError::InvocationCancelled) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Ask the credential service, failing closed on everything but its answer.
    async fn credential_call<E: bmux_plugin_sdk::TypedServiceEndpoint>(
        &self,
        operation: &str,
        request: &E::Request,
    ) -> Result<E::Response, PluginCredentialError>
    where
        E::Request: Sync,
    {
        const UNAVAILABLE: PluginCredentialError = PluginCredentialError::Unavailable;
        let services = self
            .services
            .as_ref()
            .filter(|_| !self.cancellation.is_cancelled())
            .ok_or(UNAVAILABLE)?;
        let request = crate::endpoint_request_payload::<E>(request).map_err(|_| UNAVAILABLE)?;
        let mut frame = services
            .call_service_async(HostServiceOwnedRequest::new(
                CAPABILITY,
                ServiceKind::Command,
                credential_contract::INTERFACE_ID_STR,
                operation,
                request,
            ))
            .await
            .map_err(|_| UNAVAILABLE)?;
        let answer = crate::decode_endpoint_response_payload::<E>(&frame);
        frame.zeroize();
        if self.cancellation.is_cancelled() {
            return Err(UNAVAILABLE);
        }
        answer.map_err(|_| UNAVAILABLE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "semantic-test-secret";

    /// A host that holds the one configured credential it is asked for first.
    struct Configured;

    impl InvocationHost for Configured {
        fn configured_credentials(
            &self,
            names: Vec<ConfiguredName>,
        ) -> HostAnswer<Result<ConfiguredCredentials, PluginCredentialError>> {
            Box::pin(async move {
                if names.is_empty() {
                    return Err(PluginCredentialError::Unresolved {
                        message: "reference 'example' is unset".to_owned(),
                    });
                }
                let mut held = ConfiguredCredentials::default();
                held.insert(names[0].clone(), SECRET.to_owned())?;
                Ok(held)
            })
        }
    }

    fn port(host: Arc<dyn InvocationHost>) -> InvocationHostPort {
        InvocationHostPort::serving(host, ServiceCancellation::default())
    }

    #[tokio::test]
    async fn configured_credentials_are_read_by_name_and_never_shown() {
        let port = port(Arc::new(Configured));
        let held = port
            .configured_credentials([("exa", "api_key"), ("exa", "other")])
            .await
            .expect("configured");
        assert_eq!(held.get("exa", "api_key"), Some(SECRET));
        assert_eq!(held.get("exa", "other"), None);
        assert_eq!(held.get("other", "api_key"), None);
        assert!(!format!("{held:?} {port:?}").contains(SECRET));
        assert_eq!(
            port.configured_credentials([]).await.err(),
            Some(PluginCredentialError::Unresolved {
                message: "reference 'example' is unset".to_owned()
            })
        );
    }

    #[tokio::test]
    async fn invalid_or_too_many_names_are_refused() {
        let port = port(Arc::new(Configured));
        assert_eq!(
            port.configured_credentials([("exa/other", "api_key")])
                .await
                .err(),
            Some(PluginCredentialError::InvalidIdentifier {
                field: "provider_id"
            })
        );
        let many = vec![("exa", "api_key"); MAX_CONFIGURED_NAMES + 1];
        assert!(
            port.configured_credentials(many[1..].to_vec())
                .await
                .is_ok()
        );
        assert_eq!(
            port.configured_credentials(many).await.err(),
            Some(PluginCredentialError::Unavailable)
        );
        // The host checks the names itself, whatever the client sends.
        let unchecked = ReadConfiguredRequest {
            names: vec![ConfiguredName {
                provider_id: "exa/other".to_owned(),
                credential_id: "api_key".to_owned(),
            }],
        };
        assert!(matches!(
            port.credential_call::<ReadConfiguredEndpoint>(
                credential_contract::OP_READ_CONFIGURED.as_str(),
                &unchecked
            )
            .await,
            Ok(ConfiguredAnswer::Refused)
        ));
    }

    #[tokio::test]
    async fn a_host_without_credentials_and_a_cancelled_call_deliver_none() {
        struct Nothing;
        impl InvocationHost for Nothing {}
        let cancellation = ServiceCancellation::default();
        cancellation.cancel();
        for port in [
            port(Arc::new(Nothing)),
            InvocationHostPort::default(),
            InvocationHostPort::serving(Arc::new(Configured), cancellation),
        ] {
            assert_eq!(
                port.configured_credentials([("exa", "api_key")])
                    .await
                    .err(),
                Some(PluginCredentialError::Unavailable)
            );
        }
    }

    /// Keeps what reaches it.
    #[derive(Default)]
    struct Kept {
        artifacts: Mutex<Vec<Artifact>>,
        waits: Mutex<Vec<Option<Duration>>>,
    }

    impl InvocationHost for Kept {
        fn write_artifact(&self, artifact: Artifact) -> HostAnswer<ToolArtifactWriteResolution> {
            let answer = ToolArtifactWriteResolution::Written {
                artifact_id: artifact.artifact_id.clone(),
                byte_len: artifact.content.len() as u64,
                reference: serde_json::Value::Null,
            };
            self.artifacts.lock().expect("artifacts").push(artifact);
            Box::pin(std::future::ready(answer))
        }

        fn receive_input(
            &self,
            timeout: Option<Duration>,
        ) -> HostAnswer<ToolInvocationInputResolution> {
            self.waits.lock().expect("waits").push(timeout);
            Box::pin(std::future::ready(ToolInvocationInputResolution::TimedOut))
        }
    }

    fn artifact(id: &str, content: Vec<u8>, part: Option<(u32, bool)>) -> Artifact {
        Artifact {
            artifact_id: id.to_owned(),
            content_type: "text/plain".to_owned(),
            content,
            metadata: serde_json::Value::Null,
            part: part.map(|(index, last)| ArtifactPart { index, last }),
        }
    }

    #[tokio::test]
    async fn an_artifact_of_several_pieces_arrives_whole() {
        let host = Arc::new(Kept::default());
        let port = port(Arc::clone(&host) as Arc<dyn InvocationHost>);
        let content: Vec<u8> = (0..ARTIFACT_PART_BYTES * 2 + 5)
            .map(|index| u8::try_from(index % 251).expect("byte"))
            .collect();
        let written = port
            .write_artifact(artifact("large", content.clone(), None))
            .await
            .expect("written");
        assert!(matches!(
            written,
            ArtifactOutcome::Written { byte_len, .. } if byte_len == content.len() as u64
        ));
        let kept = host.artifacts.lock().expect("artifacts");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].content, content);
        drop(kept);
    }

    #[tokio::test]
    async fn artifact_pieces_out_of_order_store_nothing() {
        let host = Arc::new(Kept::default());
        let services = InvocationServices::new(Arc::clone(&host) as Arc<dyn InvocationHost>);
        let piece = |id: &str, index, last| artifact(id, vec![1], Some((index, last)));
        // Without a beginning.
        assert!(services.write_artifact(piece("a", 1, true)).await.is_err());
        // A skipped piece, and a piece of another artifact, end the artifact they follow.
        for wrong in [piece("a", 2, true), piece("b", 1, true)] {
            let begun = services.write_artifact(piece("a", 0, false)).await;
            assert_eq!(begun.expect("held"), ArtifactOutcome::Held);
            assert!(services.write_artifact(wrong).await.is_err());
            assert!(services.write_artifact(piece("a", 1, true)).await.is_err());
        }
        assert!(host.artifacts.lock().expect("artifacts").is_empty());
        // A new beginning replaces an artifact that was never completed.
        for id in ["a", "b"] {
            let begun = services.write_artifact(piece(id, 0, false)).await;
            assert_eq!(begun.expect("held"), ArtifactOutcome::Held);
        }
        assert!(matches!(
            services.write_artifact(piece("b", 1, true)).await,
            Ok(ArtifactOutcome::Written { artifact_id, byte_len: 2, .. }) if artifact_id == "b"
        ));
    }

    #[tokio::test]
    async fn an_artifact_above_the_bound_is_refused_before_the_host() {
        let host = Arc::new(Kept::default());
        let port = port(Arc::clone(&host) as Arc<dyn InvocationHost>);
        let most = MAX_ARTIFACT_BYTES;
        assert_eq!(
            port.write_artifact(artifact("large", vec![0; most + 1], None))
                .await
                .expect("answered"),
            ArtifactOutcome::TooLarge {
                max_bytes: most as u64
            }
        );
        assert!(host.artifacts.lock().expect("artifacts").is_empty());
        let written = port
            .write_artifact(artifact("most", vec![0; most], None))
            .await;
        assert!(matches!(written, Ok(ArtifactOutcome::Written { .. })));
    }

    #[tokio::test]
    async fn artifact_pieces_above_the_bound_together_store_nothing() {
        // A plugin that skips the check of its own port meets the same bound at the host.
        let host = Arc::new(Kept::default());
        let services = InvocationServices::new(Arc::clone(&host) as Arc<dyn InvocationHost>);
        let half = MAX_ARTIFACT_BYTES / 2;
        let pieces = |last_len| {
            [(half, 0, false), (last_len, 1, true)]
                .map(|(len, index, last)| artifact("large", vec![0; len], Some((index, last))))
        };
        let [first, last] = pieces(half + 1);
        let begun = services.write_artifact(first).await;
        assert_eq!(begun.expect("held"), ArtifactOutcome::Held);
        assert_eq!(
            services.write_artifact(last).await.expect("answered"),
            ArtifactOutcome::TooLarge {
                max_bytes: MAX_ARTIFACT_BYTES as u64
            }
        );
        assert!(host.artifacts.lock().expect("artifacts").is_empty());
        // The bound itself is allowed.
        let [first, last] = pieces(half);
        assert!(services.write_artifact(first).await.is_ok());
        assert!(matches!(
            services.write_artifact(last).await,
            Ok(ArtifactOutcome::Written { byte_len, .. }) if byte_len == MAX_ARTIFACT_BYTES as u64
        ));
    }

    #[tokio::test]
    async fn an_input_wait_carries_its_bound_to_the_host() {
        let host = Arc::new(Kept::default());
        let port = port(Arc::clone(&host) as Arc<dyn InvocationHost>);
        for wait in [None, Some(Duration::from_millis(1500))] {
            assert_eq!(
                port.receive_input(wait).await.expect("answered"),
                InputOutcome::TimedOut
            );
        }
        assert_eq!(
            *host.waits.lock().expect("waits"),
            [None, Some(Duration::from_millis(1500))]
        );
    }

    #[tokio::test]
    async fn a_host_without_a_service_says_so_and_no_host_is_an_error() {
        struct Nothing;
        impl InvocationHost for Nothing {}
        let question = || Exchange {
            exchange_id: "exchange".to_owned(),
            producer_id: "test".to_owned(),
            schema: "test".to_owned(),
            schema_version: 1,
            payload: serde_json::Value::Null,
            response_policy: ResponsePolicy::Required,
        };
        let empty = port(Arc::new(Nothing));
        assert_eq!(
            empty.receive_input(None).await.expect("answered"),
            InputOutcome::Closed
        );
        assert_eq!(
            empty.exchange(question()).await.expect("answered"),
            ExchangeOutcome::NoCompatibleConsumer
        );
        assert!(matches!(
            empty.write_artifact(artifact("a", vec![1], None)).await,
            Ok(ArtifactOutcome::Failed { code, .. }) if code == "unsupported"
        ));

        let absent = InvocationHostPort::default();
        assert!(!absent.is_available());
        assert!(absent.receive_input(None).await.is_err());
        assert!(absent.exchange(question()).await.is_err());
        assert!(
            absent
                .write_artifact(artifact("a", vec![1], None))
                .await
                .is_err()
        );

        // A cancelled invocation asks nobody.
        let cancellation = ServiceCancellation::default();
        cancellation.cancel();
        let host = Arc::new(Kept::default());
        let cancelled =
            InvocationHostPort::serving(Arc::clone(&host) as Arc<dyn InvocationHost>, cancellation);
        assert_eq!(
            cancelled
                .write_artifact(artifact("a", vec![1], None))
                .await
                .expect("answered"),
            ArtifactOutcome::Cancelled
        );
        assert_eq!(
            cancelled.receive_input(None).await.expect("answered"),
            InputOutcome::Cancelled
        );
        assert!(host.artifacts.lock().expect("artifacts").is_empty());
        assert!(host.waits.lock().expect("waits").is_empty());
    }
}
