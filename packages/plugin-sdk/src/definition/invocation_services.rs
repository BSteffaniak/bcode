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

use super::invocation_host::{CAPABILITY, credential_contract, response_frame};
use crate::{
    PluginCredentialError, PluginCredentialSelection, SensitiveCredential, ServiceCancellation,
};
pub use credential_contract::ConfiguredName;
use credential_contract::client::{
    ReadConfiguredEndpoint, ReadConfiguredRequest, ReadEndpoint, ReadRequest,
};
use credential_contract::{ConfiguredAnswer, ConfiguredCredential, CredentialAnswer};

/// Largest credential read request.
const MAX_CREDENTIAL_REQUEST_BYTES: usize = 8192;

/// Most configured credentials one read names.
const MAX_CONFIGURED_NAMES: usize = 32;

/// A host's pending answer.
pub type HostAnswer<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// What a host answers for one admitted invocation. A value serves exactly one invocation;
/// an operation it does not implement is refused.
pub trait InvocationHost: Send + Sync {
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

/// Whether `interface` is one of the services [`serve`] answers.
#[must_use]
pub fn serves(interface: &str) -> bool {
    interface == credential_contract::INTERFACE_ID_STR
}

/// Answer one asynchronous host call of the invocation `host` serves.
///
/// # Errors
///
/// Returns a protocol error, before any effect, when `request` is not an operation of these
/// services or does not carry its request frame.
pub async fn serve(
    host: Arc<dyn InvocationHost>,
    request: HostServiceOwnedRequest,
) -> bmux_plugin_sdk::Result<Vec<u8>> {
    if request.capability != CAPABILITY || request.kind != ServiceKind::Command {
        return Err(refused_call("invocation host authority mismatch"));
    }
    if request.interface != credential_contract::INTERFACE_ID_STR {
        return Err(refused_call("unknown invocation host service"));
    }
    if request.payload.len() > MAX_CREDENTIAL_REQUEST_BYTES {
        return Err(refused_call("invocation credential selection is too large"));
    }
    if request.operation == credential_contract::OP_READ_CONFIGURED.as_str() {
        let ReadConfiguredRequest { names } =
            crate::decode_endpoint_request_payload::<ReadConfiguredEndpoint>(&request.payload)?;
        let answer = if names.len() <= MAX_CONFIGURED_NAMES
            && names.iter().all(|name| name.validate().is_ok())
        {
            host.configured_credentials(names).await
        } else {
            Err(PluginCredentialError::Unavailable)
        };
        return configured_answer(answer);
    }
    if request.operation == credential_contract::OP_READ.as_str() {
        let ReadRequest { selection } =
            crate::decode_endpoint_request_payload::<ReadEndpoint>(&request.payload)?;
        let answer = if selection.validate().is_ok() {
            host.credential(selection).await
        } else {
            Err(PluginCredentialError::Unavailable)
        };
        return credential_answer(answer.as_ref().ok());
    }
    Err(refused_call("unknown invocation host operation"))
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
        Self::new(
            PluginHostServices::new(|_| Err(refused_call("this host answers asynchronously")))
                .with_async(move |request| Box::pin(serve(Arc::clone(&host), request))),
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
}
