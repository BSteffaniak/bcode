//! Credentials the owner's configuration grants to one plugin.
//!
//! `plugins.config.<plugin>.credential_grants.<name>` names an exact sign-in and one credential
//! of it. The host looks the grant up under the calling plugin's own configuration, so a plugin
//! can read only what the owner listed for it, and never learns of other sign-ins.
use bcode_provider_auth_models::grants_contract as contract;
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};
use serde::Deserialize;

const GRANTS: &str = "credential_grants";

/// One granted credential. It holds only locators, never the credential.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    /// Registered authentication provider, such as `openai`.
    provider_id: String,
    /// Plugin that owns the provider.
    owner_plugin_id: String,
    /// Exact auth profile. There is no fallback to another account.
    auth_profile: String,
    /// Credential within the profile, such as `api_key`.
    credential: String,
}

fn failed(code: &str, message: &str) -> ToolInvocationServiceResolution {
    ToolInvocationServiceResolution::Failed {
        code: code.to_owned(),
        message: message.to_owned(),
    }
}

/// Whether the owner granted `plugin_id` any credential.
pub fn granted(config: &bcode_config::BcodeConfig, plugin_id: &str) -> bool {
    config
        .plugins
        .config
        .get(plugin_id)
        .and_then(|table| table.get(GRANTS))
        .and_then(toml::Value::as_table)
        .is_some_and(|grants| !grants.is_empty())
}

/// Read one credential for `caller`, which MUST come from the authenticated outer invocation.
/// This reads credential storage and can block.
pub fn resolve(
    config: &bcode_config::BcodeConfig,
    caller: &str,
    request: ToolInvocationServiceRequest,
) -> ToolInvocationServiceResolution {
    if request.interface_id != contract::INTERFACE_ID_STR
        || request.operation != contract::OP_READ.as_str()
    {
        return ToolInvocationServiceResolution::Unsupported;
    }
    let Ok(contract::client::ReadRequest { request: input }) =
        serde_json::from_value(request.payload)
    else {
        return failed("invalid_request", "invalid credential request");
    };
    let grant = config
        .plugins
        .config
        .get(caller)
        .and_then(|table| table.get(GRANTS))
        .and_then(|grants| grants.get(&input.grant))
        .and_then(|grant| grant.clone().try_into::<Grant>().ok());
    let Some(grant) = grant else {
        return failed(
            "credential_not_granted",
            "the credential is not granted to this plugin",
        );
    };
    let value = bcode_provider_auth::resolve_owned_profile_context(
        config,
        &grant.provider_id,
        &grant.owner_plugin_id,
        &grant.auth_profile,
    )
    .ok()
    .and_then(|context| context.auth)
    .and_then(|mut auth| auth.credentials.remove(&grant.credential))
    .map(|credential| credential.value)
    .filter(|value| !value.trim().is_empty());
    let Some(value) = value else {
        return failed(
            "credential_unavailable",
            "the granted sign-in has no usable credential; sign in to it again",
        );
    };
    serde_json::to_value(contract::CredentialResponse { value }).map_or_else(
        |_| failed("response_encoding_failed", "credential response is invalid"),
        |payload| ToolInvocationServiceResolution::Responded { payload },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `PATH` stands in for a credential, because tests cannot safely set variables.
    const CONFIG: &str = r#"
        [auth.profiles.work]
        backend = "env"
        provider_id = "openai"
        owner_plugin_id = "bcode.openai-compatible"
        scheme = "api_key"
        [auth.profiles.work.map.api_key]
        env = "PATH"

        [plugins.config."bcode.auth-broker".credential_grants.openai]
        provider_id = "openai"
        owner_plugin_id = "bcode.openai-compatible"
        auth_profile = "work"
        credential = "api_key"

        [plugins.config."bcode.auth-broker".credential_grants.missing]
        provider_id = "openai"
        owner_plugin_id = "bcode.openai-compatible"
        auth_profile = "absent"
        credential = "api_key"
    "#;

    fn read(caller: &str, grant: &str) -> ToolInvocationServiceResolution {
        let config = toml::from_str(CONFIG).expect("config");
        let request = ToolInvocationServiceRequest {
            invocation_id: "serve".into(),
            request_id: "read".into(),
            route_id: None,
            interface_id: contract::INTERFACE_ID_STR.into(),
            operation: contract::OP_READ.as_str().into(),
            payload: serde_json::json!({ "request": { "grant": grant } }),
        };
        resolve(&config, caller, request)
    }

    fn code(resolution: &ToolInvocationServiceResolution) -> &str {
        match resolution {
            ToolInvocationServiceResolution::Failed { code, .. } => code,
            _ => "",
        }
    }

    #[test]
    fn a_plugin_reads_only_the_credentials_granted_to_it() {
        let ToolInvocationServiceResolution::Responded { payload } =
            read("bcode.auth-broker", "openai")
        else {
            panic!("granted credential");
        };
        assert_eq!(
            payload["value"].as_str(),
            std::env::var("PATH").ok().as_deref()
        );
        assert_eq!(
            code(&read("bcode.other", "openai")),
            "credential_not_granted"
        );
        assert_eq!(
            code(&read("bcode.auth-broker", "anthropic")),
            "credential_not_granted"
        );
        assert_eq!(
            code(&read("bcode.auth-broker", "missing")),
            "credential_unavailable"
        );
    }

    #[test]
    fn only_a_plugin_with_grants_counts_as_granted() {
        let config = toml::from_str(CONFIG).expect("config");
        assert!(granted(&config, "bcode.auth-broker"));
        assert!(!granted(&config, "bcode.other"));
    }
}
