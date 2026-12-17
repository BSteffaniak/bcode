//! Optional `harness-terminal-auth/v1` preparation: a namespace-bound plan for the
//! client to run `agy acp --login` in its own terminal. Nothing is launched in the daemon, and a
//! prepared plan is neither readiness nor permission; the host reinspects status afterwards.
use crate::config::Config;
use crate::transport::AcpError;
use crate::{AUTH_PROVIDER_ID, PLUGIN_ID};
use bcode_harness_models::terminal_auth_contract::client::{
    PrepareLoginEndpoint, PrepareLoginRequest,
};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessAuthCustody, HarnessInstance, HarnessLoginExecution,
    HarnessLoginMethod, HarnessLoginPlan, HarnessLoginReply, HarnessNativeLoginState,
    HarnessSupportLevel, MAX_HARNESS_ID_BYTES,
};
use bcode_plugin_sdk::prelude::{NativeServiceContext, ServiceResponse};
use bcode_plugin_sdk::{decode_endpoint_request, endpoint_response};
use bcode_provider_auth_models::managed::{AuthCustodyMode, AuthNamespace};
use std::collections::BTreeMap;
use std::path::Path;

/// Auth method id for the client-terminal native login.
pub const NATIVE_LOGIN_METHOD: &str = "native-login";
/// Environment the client terminal may pass to native login; the same non-credential set the
/// daemon forwards to `agy`.
const ALLOWED_ENVIRONMENT: [&str; crate::transport::FORWARDED_ENV.len()] =
    crate::transport::FORWARDED_ENV;

/// Build the client-terminal login plan for an exact native-custody instance.
///
/// # Errors
/// * Rejects other plugins, providers or custody, relative paths, mismatched namespaces and an
///   unusable version.
pub fn login_plan(
    instance: &HarnessInstance,
    expected_version: &str,
    environment: impl IntoIterator<Item = (String, String)>,
) -> Result<HarnessLoginPlan, AcpError> {
    instance.validate().map_err(|_| AcpError::Configuration)?;
    if instance.plugin_id != PLUGIN_ID
        || instance.auth.provider_id != AUTH_PROVIDER_ID
        || instance.auth.custody != HarnessAuthCustody::NativeManaged
        || instance.auth.credential_namespace != instance.config_namespace
        || !Path::new(&instance.executable).is_absolute()
        || !Path::new(&instance.config_namespace).is_absolute()
        || expected_version.is_empty()
        || expected_version.len() > MAX_HARNESS_ID_BYTES
        || expected_version.chars().any(char::is_control)
    {
        return Err(AcpError::Configuration);
    }
    let env: BTreeMap<String, String> = environment
        .into_iter()
        .filter(|(key, value)| {
            ALLOWED_ENVIRONMENT.contains(&key.as_str())
                && value.len() <= 16 * 1024
                && !value.contains('\0')
        })
        .collect();
    Ok(client_terminal_plan(
        instance,
        expected_version,
        vec![
            "acp".into(),
            "--login".into(),
            "--disable-telemetry".into(),
            "--gemini-dir".into(),
            instance.config_namespace.clone(),
        ],
        env,
    ))
}

/// A client-terminal plan running `arguments` in the instance's exact namespace.
fn client_terminal_plan(
    instance: &HarnessInstance,
    expected_version: &str,
    arguments: Vec<String>,
    environment: BTreeMap<String, String>,
) -> HarnessLoginPlan {
    HarnessLoginPlan {
        schema_version: HARNESS_SCHEMA_VERSION,
        namespace: AuthNamespace {
            plugin_id: PLUGIN_ID.into(),
            credential_namespace: instance.auth.credential_namespace.clone(),
        },
        method: HarnessLoginMethod {
            method_id: NATIVE_LOGIN_METHOD.into(),
            support: HarnessSupportLevel::Supported,
            custody: AuthCustodyMode::NativeManaged,
            execution: HarnessLoginExecution::ClientTerminal,
            native_inactivity: HarnessNativeLoginState::Unknown,
        },
        executable: instance.executable.clone(),
        expected_version: expected_version.to_owned(),
        working_directory: instance.config_namespace.clone(),
        arguments,
        environment,
    }
}

/// Serve `prepare_login` for the generic terminal-auth interface.
pub fn prepare_login_service(context: &NativeServiceContext) -> ServiceResponse {
    if context.request.payload.len() > bcode_harness_models::MAX_HARNESS_WIRE_BYTES {
        return ServiceResponse::error("invalid_request", "Oversized login request");
    }
    let PrepareLoginRequest { request } =
        match decode_endpoint_request::<PrepareLoginEndpoint>(&context.request) {
            Ok(request) => request,
            Err(response) => return response,
        };
    if request.validate().is_err() {
        return ServiceResponse::error("invalid_request", "Invalid login request identity");
    }
    let plan = Config::from_context(context)
        .and_then(|config| {
            config.validate_instance(&request.instance)?;
            match config.instances.get(&request.instance.instance_id) {
                Some(selected) => Ok(selected.exact_version.clone()),
                None => crate::transport::probe_version(&crate::launch(
                    &request.instance,
                    &request.instance.config_namespace,
                )?),
            }
        })
        .and_then(|version| {
            login_plan(
                &request.instance,
                &version,
                ALLOWED_ENVIRONMENT.iter().filter_map(|key| {
                    std::env::var(key)
                        .ok()
                        .map(|value| ((*key).to_owned(), value))
                }),
            )
        });
    let Ok(plan) = plan else {
        return ServiceResponse::error(
            "policy",
            "Native login selection unsupported or mismatched",
        );
    };
    endpoint_response::<PrepareLoginEndpoint>(&HarnessLoginReply {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: request.request_id,
        plan,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_harness_models::HarnessAuthBinding;

    #[test]
    fn login_plan_uses_acp_login_and_strips_ambient_secrets() {
        let instance = HarnessInstance {
            instance_id: "antigravity".into(),
            plugin_id: PLUGIN_ID.into(),
            executable: "/usr/local/bin/agy".into(),
            config_namespace: "/home/user/.gemini".into(),
            auth: HarnessAuthBinding {
                provider_id: AUTH_PROVIDER_ID.into(),
                profile: "native".into(),
                credential_namespace: "/home/user/.gemini".into(),
                custody: HarnessAuthCustody::NativeManaged,
            },
        };
        let plan = login_plan(
            &instance,
            "1.5.15",
            [
                ("HOME".into(), "/home/user".into()),
                ("GEMINI_API_KEY".into(), "secret".into()),
                ("GOOGLE_API_KEY".into(), "secret2".into()),
            ],
        )
        .unwrap();
        plan.validate().unwrap();
        assert_eq!(
            plan.arguments,
            [
                "acp",
                "--login",
                "--disable-telemetry",
                "--gemini-dir",
                "/home/user/.gemini"
            ]
        );
        assert_eq!(plan.environment["HOME"], "/home/user");
        assert!(!plan.environment.contains_key("GEMINI_API_KEY"));
        assert!(!plan.environment.contains_key("GOOGLE_API_KEY"));
    }
}
