//! Native auth inspection and explicit terminal handoff. No credential-store reads.
use std::collections::BTreeMap;

/// Prepare namespace-specific login handoff data without launching or reading credentials.
///
/// Of `options.environment`, the plan keeps only basic, proxy and certificate variables;
/// sign-in and other variables are dropped without an error. Do not log the plan: the kept
/// variables can hold a client key passphrase or proxy credentials.
///
/// # Errors
/// Returns [`HarnessFailure::InvalidRequest`] for an invalid instance, or an environment value
/// that is oversized or contains NUL. Returns [`HarnessFailure::Policy`] for another plugin or
/// provider, custody or billing other than the native account, unverified login support, a
/// mismatched namespace or executable, nonabsolute paths, a working directory that is not UTF-8,
/// or an empty or oversized expected version. This does not verify a remote account.
pub fn native_login_handoff_data(
    instance: &HarnessInstance,
    options: &LaunchOptions,
) -> Result<HarnessLoginPlan, HarnessFailure> {
    instance
        .validate()
        .map_err(|_| HarnessFailure::InvalidRequest)?;
    if instance.plugin_id != "bcode.claude-code"
        || instance.auth.provider_id != "claude-code"
        || instance.auth.custody != HarnessAuthCustody::NativeManaged
        || options.auth_support != NativeAuthSupport::VerifiedStatusAndLogin
        || options.billing_route != bcode_claude_code::BillingRoute::NativeAccount
        || instance.executable != options.executable.to_string_lossy()
        || instance.config_namespace != options.config_directory.to_string_lossy()
        || instance.auth.credential_namespace != instance.config_namespace
        || !options.executable.is_absolute()
        || !options.cwd.is_absolute()
        || options.cwd.to_str().is_none()
        || !options.config_directory.is_absolute()
        || options.expected_version.is_empty()
        || options.expected_version.len() > 256
    {
        return Err(HarnessFailure::Policy);
    }
    let mut environment = crate::environment::for_login(&options.environment.0);
    if environment
        .values()
        .any(|value| value.len() > MAX_HARNESS_TEXT_BYTES || value.contains('\0'))
    {
        return Err(HarnessFailure::InvalidRequest);
    }
    // Sign in to the same credential-store entry the launched session reads.
    if !bcode_claude_code::is_default_config_directory(
        environment.get("HOME").map(String::as_str),
        std::path::Path::new(&instance.config_namespace),
    ) {
        environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            instance.config_namespace.clone(),
        );
    }
    Ok(HarnessLoginPlan {
        schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
        namespace: namespace(instance),
        method: HarnessLoginMethod {
            method_id: "native-login".into(),
            support: bcode_harness_models::HarnessSupportLevel::Supported,
            custody: AuthCustodyMode::NativeManaged,
            execution: HarnessLoginExecution::ClientTerminal,
            native_inactivity: HarnessNativeLoginState::Unknown,
        },
        executable: instance.executable.clone(),
        expected_version: options.expected_version.clone(),
        working_directory: options
            .cwd
            .to_str()
            .ok_or(HarnessFailure::Policy)?
            .to_owned(),
        arguments: vec!["auth".into(), "login".into()],
        environment,
    })
}

use bcode_claude_code::{LaunchOptions, NativeAuthSupport};
use bcode_harness_models::{
    HarnessAuthCustody, HarnessAuthStep, HarnessFailure, HarnessInstance, HarnessLoginExecution,
    HarnessLoginMethod, HarnessLoginPlan, HarnessNativeLoginState, HarnessRequest,
    HarnessRequestKind, HarnessServiceResponseKind, MAX_HARNESS_TEXT_BYTES,
};
use bcode_provider_auth_models::managed::{
    AuthCustodyMode, AuthNamespace, AuthReadiness, ManagedAuthStatus, SensitiveAuthInteraction,
};

#[derive(Default)]
pub struct AuthFlows {
    flows: BTreeMap<String, HarnessInstance>,
}
impl AuthFlows {
    pub async fn invoke(
        &mut self,
        request: &HarnessRequest,
        options: &LaunchOptions,
    ) -> Result<HarnessServiceResponseKind, HarnessFailure> {
        if options.billing_route == bcode_claude_code::BillingRoute::ApiKey {
            return api_readiness(request);
        }
        let status_only = matches!(
            request.kind,
            HarnessRequestKind::AuthStatus { verify: false }
        );
        if options.auth_support != NativeAuthSupport::VerifiedStatusAndLogin
            && !(options.auth_support == NativeAuthSupport::VerifiedStatus && status_only)
        {
            return Err(HarnessFailure::Unsupported);
        }
        match &request.kind {
            HarnessRequestKind::AuthStatus { verify } => {
                // Native `auth status` is local inspection, not a remote verification request.
                if *verify {
                    return Err(HarnessFailure::Unsupported);
                }
                Ok(HarnessServiceResponseKind::AuthStatus {
                    response: inspect(&request.instance, options).await?,
                    admission: None,
                })
            }
            HarnessRequestKind::AuthBegin { request: flow } => {
                if flow.method_id != "native-login" || flow.input.is_some() {
                    return Err(HarnessFailure::Unsupported);
                }
                native_login_handoff_data(&request.instance, options)?;
                if let Some(instance) = self.flows.get(&flow.flow_id) {
                    if instance != &request.instance {
                        return Err(HarnessFailure::Conflict);
                    }
                } else {
                    if self.flows.len() >= 32 {
                        return Err(HarnessFailure::Unavailable);
                    }
                    self.flows
                        .insert(flow.flow_id.clone(), request.instance.clone());
                }
                self.handoff_step(&flow.flow_id, &request.instance, options)
                    .await
            }
            HarnessRequestKind::AuthContinue { request: flow } => {
                if flow.method_id != "native-login" || flow.input.is_some() {
                    return Err(HarnessFailure::Unsupported);
                }
                if self.flows.get(&flow.flow_id) != Some(&request.instance) {
                    return Err(HarnessFailure::Conflict);
                }
                self.handoff_step(&flow.flow_id, &request.instance, options)
                    .await
            }
            HarnessRequestKind::AuthCancel { request: flow } => {
                if flow.method_id != "native-login" || flow.input.is_some() {
                    return Err(HarnessFailure::Unsupported);
                }
                if self.flows.get(&flow.flow_id) != Some(&request.instance) {
                    return Err(HarnessFailure::Conflict);
                }
                self.flows.remove(&flow.flow_id);
                // Cancel the local flow, not shared native credentials or another waiter's login.
                Ok(HarnessServiceResponseKind::AuthStep {
                    response: HarnessAuthStep {
                        flow_id: flow.flow_id.clone(),
                        complete: true,
                        interaction: None,
                        status: ManagedAuthStatus {
                            namespace: namespace(&request.instance),
                            custody: AuthCustodyMode::NativeManaged,
                            readiness: AuthReadiness::Unknown,
                        },
                    },
                })
            }
            _ => Err(HarnessFailure::InvalidRequest),
        }
    }
}
impl AuthFlows {
    /// The step of a native handoff flow: complete once native login is ready, otherwise
    /// still waiting on the handoff.
    async fn handoff_step(
        &mut self,
        flow_id: &str,
        instance: &HarnessInstance,
        options: &LaunchOptions,
    ) -> Result<HarnessServiceResponseKind, HarnessFailure> {
        let status = inspect(instance, options).await?;
        let complete = status.readiness == AuthReadiness::Ready;
        if complete {
            self.flows.remove(flow_id);
        }
        Ok(HarnessServiceResponseKind::AuthStep {
            response: HarnessAuthStep {
                flow_id: flow_id.to_owned(),
                status,
                complete,
                interaction: (!complete).then(|| SensitiveAuthInteraction::NativeHandoff {
                    request_id: flow_id.to_owned(),
                }),
            },
        })
    }
}
fn api_readiness(request: &HarnessRequest) -> Result<HarnessServiceResponseKind, HarnessFailure> {
    if !matches!(
        request.kind,
        HarnessRequestKind::AuthStatus { verify: false }
    ) {
        return Err(HarnessFailure::Unsupported);
    }
    if request.instance.auth.custody == HarnessAuthCustody::NativeManaged {
        return Ok(crate::live_native_auth_ready(&request.instance));
    }
    Ok(HarnessServiceResponseKind::AuthStatus {
        response: ManagedAuthStatus {
            namespace: namespace(&request.instance),
            custody: AuthCustodyMode::VaultManaged,
            readiness: AuthReadiness::Ready,
        },
        admission: None,
    })
}

fn namespace(instance: &HarnessInstance) -> AuthNamespace {
    AuthNamespace {
        plugin_id: instance.plugin_id.clone(),
        credential_namespace: instance.auth.credential_namespace.clone(),
    }
}
async fn inspect(
    instance: &HarnessInstance,
    options: &LaunchOptions,
) -> Result<ManagedAuthStatus, HarnessFailure> {
    let native = bcode_claude_code::auth_status(options)
        .await
        .map_err(|_| HarnessFailure::Authentication)?;
    Ok(ManagedAuthStatus {
        namespace: namespace(instance),
        custody: AuthCustodyMode::NativeManaged,
        readiness: if native.logged_in {
            AuthReadiness::Ready
        } else {
            AuthReadiness::LoginRequired
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_claude_code::{
        BillingRoute, Limits, NativeEnvironment, SettingsInheritance, SettlementSupport,
    };
    use bcode_harness_models::{HARNESS_SCHEMA_VERSION, HarnessAuthBinding, HarnessAuthRequest};

    #[tokio::test]
    async fn status_only_admission_preserves_login_fences() {
        let instance = HarnessInstance {
            instance_id: "test".into(),
            plugin_id: "bcode.claude-code".into(),
            executable: "/nonexistent/bcode-auth-test/claude".into(),
            config_namespace: "/isolated/config".into(),
            auth: HarnessAuthBinding {
                provider_id: "claude-code".into(),
                profile: "native".into(),
                credential_namespace: "/isolated/config".into(),
                custody: HarnessAuthCustody::NativeManaged,
            },
        };
        for support in [
            NativeAuthSupport::Unknown,
            NativeAuthSupport::VerifiedStatus,
            NativeAuthSupport::VerifiedStatusAndLogin,
        ] {
            let options = LaunchOptions {
                executable: instance.executable.clone().into(),
                expected_version: "test-only".into(),
                cwd: "/isolated".into(),
                config_directory: instance.config_namespace.clone().into(),
                environment: NativeEnvironment::default(),
                billing_route: BillingRoute::NativeAccount,
                settings: SettingsInheritance::ExplicitSources,
                setting_sources: Vec::new(),
                resume_session_id: None,
                append_system_prompt: None,
                allowed_tools: Vec::new(),
                settlement_support: SettlementSupport::Unknown,
                auth_support: support,
                limits: Limits::default(),
            };
            let flow = || HarnessAuthRequest {
                flow_id: "flow".into(),
                method_id: "native-login".into(),
                input: None,
            };
            for kind in [
                HarnessRequestKind::AuthStatus { verify: false },
                HarnessRequestKind::AuthStatus { verify: true },
                HarnessRequestKind::AuthBegin { request: flow() },
                HarnessRequestKind::AuthContinue { request: flow() },
            ] {
                let local_status = matches!(kind, HarnessRequestKind::AuthStatus { verify: false });
                let remote_status = matches!(kind, HarnessRequestKind::AuthStatus { verify: true });
                let request = HarnessRequest {
                    schema_version: HARNESS_SCHEMA_VERSION,
                    request_id: "request".into(),
                    instance: instance.clone(),
                    kind,
                };
                let mut flows = AuthFlows::default();
                let result = flows.invoke(&request, &options).await;
                if support == NativeAuthSupport::Unknown
                    || remote_status
                    || (support == NativeAuthSupport::VerifiedStatus && !local_status)
                {
                    assert!(matches!(result, Err(HarnessFailure::Unsupported)));
                    assert!(flows.flows.is_empty());
                } else if local_status
                    || matches!(request.kind, HarnessRequestKind::AuthBegin { .. })
                {
                    // The missing executable reaches sanitized status preflight failure,
                    // rather than the support gate. No native program can be launched.
                    assert!(matches!(result, Err(HarnessFailure::Authentication)));
                } else {
                    // Full-support continuation still requires a previously admitted flow.
                    assert!(matches!(result, Err(HarnessFailure::Conflict)));
                }
            }
        }
    }
}
