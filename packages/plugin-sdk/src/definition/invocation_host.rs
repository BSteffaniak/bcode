//! The host services an admitted invocation reaches through BMUX's invocation-bound host port,
//! declared in `bpdl/invocation-host.bpdl`.
//!
//! A host call names a contract's interface and operation and carries the operation's
//! checked request frame; the host answers with its response frame. The settings convert to and
//! from the contract's records here.

use super::ProductInvocationSettings;

/// The contracts generated from `bpdl/invocation-host.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/invocation_host.rs"));
}

/// Interface identity, operations and endpoints of `invocation-settings/v1`.
pub use bpdl::invocation_settings as settings_contract;

/// Interface identity, operations and endpoints of `invocation-artifacts/v1`.
pub use bpdl::invocation_artifacts as artifact_contract;
/// Interface identity, operations and endpoints of `invocation-credential/v1`.
pub use bpdl::invocation_credential as credential_contract;
/// Interface identity, operations and endpoints of `invocation-exchange/v1`.
pub use bpdl::invocation_exchange as exchange_contract;
/// Interface identity, operations and endpoints of `invocation-input/v1`.
pub use bpdl::invocation_input as input_contract;
/// Interface identity, operations and endpoints of `nested-services/v1`.
pub use bpdl::nested_services as nested_contract;

/// Capability a host call to these contracts names.
pub const CAPABILITY: &str = "bcode.product";

/// The `invocation-settings` `read` request frame.
///
/// # Errors
///
/// Returns an error when the frame cannot be encoded.
pub fn settings_request() -> bmux_plugin_sdk::Result<Vec<u8>> {
    crate::endpoint_request_payload::<settings_contract::client::ReadEndpoint>(&())
}

/// Whether `payload` is the `invocation-settings` `read` request frame.
#[must_use]
pub fn is_settings_request(payload: &[u8]) -> bool {
    crate::decode_endpoint_request_payload::<settings_contract::client::ReadEndpoint>(payload)
        .is_ok()
}

/// The `invocation-settings` `read` response frame carrying `settings`.
///
/// # Errors
///
/// Returns an error when a state root is not UTF-8 or the settings cannot be encoded.
pub fn settings_response(settings: &ProductInvocationSettings) -> bmux_plugin_sdk::Result<Vec<u8>> {
    let root = |root: &Option<std::path::PathBuf>| {
        root.as_ref()
            .map(|root| {
                root.to_str().map(str::to_owned).ok_or_else(|| {
                    bmux_plugin_sdk::PluginError::ServiceProtocol {
                        details: "plugin state root is not UTF-8".to_owned(),
                    }
                })
            })
            .transpose()
    };
    let limits = settings.transient_progress_limits;
    response_frame(&settings_contract::Settings {
        config: settings.config.config.clone(),
        redacted_config: settings.config.redacted_config.clone(),
        state_root: root(&settings.config.state_root)?,
        durable_state_root: root(&settings.config.durable_state_root)?,
        progress_limits: settings_contract::ProgressLimits {
            max_encoded_bytes: limits.max_encoded_bytes as u64,
            min_interval_ms: limits.min_interval_ms,
        },
    })
}

/// Read the `invocation-settings` `read` response frame.
///
/// # Errors
///
/// Returns an error when `payload` is not the frame.
pub fn decode_settings(payload: &[u8]) -> bmux_plugin_sdk::Result<ProductInvocationSettings> {
    let settings = crate::decode_endpoint_response_payload::<
        settings_contract::client::ReadEndpoint,
    >(payload)?;
    Ok(ProductInvocationSettings {
        config: crate::PluginConfigContext {
            config: settings.config,
            redacted_config: settings.redacted_config,
            state_root: settings.state_root.map(Into::into),
            durable_state_root: settings.durable_state_root.map(Into::into),
        },
        transient_progress_limits: crate::TransientProgressLimits {
            max_encoded_bytes: usize::try_from(settings.progress_limits.max_encoded_bytes)
                .unwrap_or(usize::MAX),
            min_interval_ms: settings.progress_limits.min_interval_ms,
        },
    })
}

pub(super) fn response_frame(response: &impl serde::Serialize) -> bmux_plugin_sdk::Result<Vec<u8>> {
    bmux_plugin_sdk::encode_service_message(response)
        .map(|payload| bmux_plugin_sdk::service_contract::encode_response(&payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_settings_request_frame_reads_the_settings() {
        assert!(is_settings_request(&settings_request().unwrap()));
        assert!(!is_settings_request(&[]));
    }
}
