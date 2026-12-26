//! Optional `harness-terminal-auth/v1` preparation: a namespace-bound plan for the
//! client to run `codex login` in its own terminal. The daemon launches only a version
//! probe, never the login. A prepared plan is neither readiness nor permission; the host
//! reinspects status afterwards.
use crate::config::Config;
use crate::transport::CodexError;
use crate::{AUTH_PROVIDER_ID, PLUGIN_ID};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessAuthCustody, HarnessInstance, HarnessLoginExecution,
    HarnessLoginMethod, HarnessLoginPlan, HarnessLoginReply, HarnessLoginRequest,
    HarnessNativeLoginState, HarnessSupportLevel, MAX_HARNESS_ID_BYTES,
};
use bcode_plugin_sdk::NativeServiceContext;
use bcode_provider_auth_models::managed::{AuthCustodyMode, AuthNamespace};
use bmux_plugin_sdk::author;
use std::collections::BTreeMap;
use std::path::Path;

/// Auth method id for the client-terminal native login.
pub const NATIVE_LOGIN_METHOD: &str = "native-login";
/// Environment the client terminal may pass to native login; never credentials.
const ALLOWED_ENVIRONMENT: [&str; 7] = ["HOME", "USER", "PATH", "TMPDIR", "LANG", "LC_ALL", "TERM"];

/// Build the client-terminal login plan for an exact native-custody instance.
///
/// # Errors
/// Rejects other plugins, providers or custody, relative paths, mismatched namespaces and an
/// unusable version.
pub fn login_plan(
    instance: &HarnessInstance,
    expected_version: &str,
    environment: impl IntoIterator<Item = (String, String)>,
) -> Result<HarnessLoginPlan, CodexError> {
    instance.validate().map_err(|_| CodexError::Configuration)?;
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
        return Err(CodexError::Configuration);
    }
    let mut env: BTreeMap<String, String> = environment
        .into_iter()
        .filter(|(key, value)| {
            ALLOWED_ENVIRONMENT.contains(&key.as_str())
                && value.len() <= 16 * 1024
                && !value.contains('\0')
        })
        .collect();
    env.insert("CODEX_HOME".into(), instance.config_namespace.clone());
    Ok(client_terminal_plan(
        instance,
        expected_version,
        vec!["login".into()],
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
pub fn prepare_login(
    request: HarnessLoginRequest,
    context: &NativeServiceContext,
) -> author::Result<HarnessLoginReply> {
    if request.validate().is_err() {
        return Err(author::Error::service(
            "invalid_request",
            "Invalid login request identity",
        ));
    }
    let plan = Config::from_context(context)
        .and_then(|config| {
            config.validate_instance(&request.instance)?;
            // The version that is installed now, which an update makes differ from the configured one.
            crate::transport::probe_version(&crate::launch(
                &request.instance,
                &request.instance.config_namespace,
            )?)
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
    let plan = plan.map_err(|_| {
        author::Error::service("policy", "Native login selection unsupported or mismatched")
    })?;
    Ok(HarnessLoginReply {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: request.request_id,
        plan,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_harness_models::HarnessAuthBinding;

    fn instance(custody: HarnessAuthCustody) -> HarnessInstance {
        HarnessInstance {
            instance_id: "codex".into(),
            plugin_id: PLUGIN_ID.into(),
            executable: "/bin/codex".into(),
            config_namespace: "/home/user/.codex".into(),
            auth: HarnessAuthBinding {
                provider_id: AUTH_PROVIDER_ID.into(),
                profile: "native".into(),
                credential_namespace: "/home/user/.codex".into(),
                custody,
            },
        }
    }

    #[test]
    fn plan_runs_native_login_in_the_exact_namespace_without_credentials() {
        let plan = login_plan(
            &instance(HarnessAuthCustody::NativeManaged),
            "0.164.0",
            [
                ("HOME".to_owned(), "/home/user".to_owned()),
                ("OPENAI_API_KEY".to_owned(), "secret".to_owned()),
            ],
        )
        .unwrap();
        plan.validate().unwrap();
        assert_eq!(plan.arguments, ["login"]);
        assert_eq!(plan.environment["CODEX_HOME"], "/home/user/.codex");
        assert_eq!(plan.environment["HOME"], "/home/user");
        assert!(!plan.environment.contains_key("OPENAI_API_KEY"));
        assert_eq!(plan.method.execution, HarnessLoginExecution::ClientTerminal);
        assert_eq!(plan.namespace.credential_namespace, "/home/user/.codex");
        assert_eq!(
            login_plan(&instance(HarnessAuthCustody::VaultManaged), "0.164.0", []),
            Err(CodexError::Configuration)
        );
        assert_eq!(
            login_plan(&instance(HarnessAuthCustody::NativeManaged), "", []),
            Err(CodexError::Configuration)
        );
    }

    #[cfg(unix)]
    #[test]
    fn plan_names_the_installed_version_after_an_upgrade() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| directory.path().join(name).to_str().unwrap().to_owned();
        let executable = path("native");
        std::fs::write(&executable, "#!/bin/sh\necho 'codex-cli 0.200.0'\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let home = path("home");
        std::fs::create_dir(&home).unwrap();
        let mut instance = instance(HarnessAuthCustody::NativeManaged);
        instance.executable.clone_from(&executable);
        instance.config_namespace.clone_from(&home);
        instance.auth.credential_namespace.clone_from(&home);
        let context = NativeServiceContext {
            plugin_id: PLUGIN_ID.into(),
            request: bcode_plugin_sdk::ServiceRequest {
                interface_id: String::new(),
                operation: String::new(),
                payload: Vec::new(),
            },
            config: bcode_plugin_sdk::PluginConfigContext {
                config: serde_json::json!({"instances": {instance.instance_id.clone(): {
                    "executable": executable, "codex_home": home, "exact_version": "0.0.1"
                }}}),
                ..Default::default()
            },
            events: bcode_plugin_sdk::ServiceEventEmitter::default(),
            cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
            bridge: bcode_plugin_sdk::ServiceBridge::default(),
            host: bcode_plugin_sdk::InvocationHostPort::default(),
            transient_progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
        };
        let request = HarnessLoginRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "login".into(),
            instance,
        };
        let reply = prepare_login(request, &context).unwrap();
        assert_eq!(reply.plan.expected_version, "0.200.0");
    }
}
