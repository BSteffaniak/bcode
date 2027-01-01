//! Explicit, non-secret launch configuration.
use bcode_claude_code::{
    BillingRoute, LaunchOptions, Limits, NativeAuthSupport, NativeEnvironment, SettingsInheritance,
    SettlementSupport,
};
use bcode_harness_models::{HarnessAuthCustody, HarnessFailure, HarnessInstance};
use serde::Deserialize;
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Whether Claude Code may sign in with the daemon's environment, as it does in a terminal.
    /// Without it only its own login and settings count.
    #[serde(default = "enabled")]
    pub environment_sign_in: bool,
    #[serde(default)]
    pub instances: BTreeMap<String, InstanceConfig>,
}

impl Config {
    /// Settle what one instance uses from the setting for all of them.
    pub fn settled(mut self) -> Self {
        if !self.environment_sign_in {
            for instance in self.instances.values_mut() {
                if let ApiBilling::Native { environment } = &mut instance.billing {
                    *environment = false;
                }
            }
        }
        self
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceConfig {
    /// Native is the compatibility default. API mode requires an exact host credential grant.
    #[serde(default)]
    pub billing: ApiBilling,

    pub executable: PathBuf,
    pub config_directory: PathBuf,
    pub exact_version: String,
    /// Operator attestation for this exact executable/version, not a version-number guess.
    #[serde(default)]
    pub verified_session_state: bool,
    /// Exact-version local status attestation only; never authorizes login handoff.
    #[serde(default)]
    pub verified_native_auth_status: bool,
    /// Exact-version combined local status and login handoff attestation.
    #[serde(default)]
    pub verified_native_auth: bool,
    /// Explicit inherited settings sources; None preserves native defaults and managed policy.
    pub setting_sources: Option<Vec<String>>,
}
const fn enabled() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(tag = "route", rename_all = "snake_case", deny_unknown_fields)]
pub enum ApiBilling {
    Native {
        /// As [`Config::environment_sign_in`], for this instance.
        #[serde(default = "enabled")]
        environment: bool,
    },
    ApiKey {
        provider_id: String,
        profile: String,
        credential_namespace: String,
    },
}

impl Default for ApiBilling {
    fn default() -> Self {
        Self::Native { environment: true }
    }
}

/// The credential the host admits for one invocation.
///
/// Read from the host before the operation reaches the plugin's runtime, which the readers of
/// other sessions share.
pub struct InvocationCredential {
    delivered: Option<(
        bcode_plugin_sdk::PluginCredentialSelection,
        Result<bcode_plugin_sdk::SensitiveCredential, HarnessFailure>,
    )>,
    cancellation: bcode_plugin_sdk::ServiceCancellation,
}

impl InvocationCredential {
    /// Ask the host for the credential `selected` names, if its billing route has one.
    ///
    /// A refusal is kept and reported by the launch that needs the credential.
    pub async fn read(
        context: &bcode_plugin_sdk::ProductInvocationContext,
        selected: &InstanceConfig,
        instance: &HarnessInstance,
    ) -> Self {
        let delivered = match selected.credential_selection(instance) {
            Ok(Some(selection)) => {
                let credential = context
                    .host
                    .credential(&selection)
                    .await
                    .map_err(|_| HarnessFailure::Authentication);
                Some((selection, credential))
            }
            _ => None,
        };
        Self {
            delivered,
            cancellation: context.cancellation.clone(),
        }
    }

    /// No credential, for an operation that launches nothing.
    pub fn none() -> Self {
        Self {
            delivered: None,
            cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
        }
    }

    pub(super) fn check_cancelled(&self) -> Result<(), HarnessFailure> {
        if self.cancellation.is_cancelled() {
            return Err(HarnessFailure::Unavailable);
        }
        Ok(())
    }

    fn for_selection(
        &self,
        selection: &bcode_plugin_sdk::PluginCredentialSelection,
    ) -> Result<&bcode_plugin_sdk::SensitiveCredential, HarnessFailure> {
        match &self.delivered {
            Some((delivered, Ok(credential)))
                if delivered == selection && !self.cancellation.is_cancelled() =>
            {
                Ok(credential)
            }
            _ => Err(HarnessFailure::Authentication),
        }
    }
}

impl InstanceConfig {
    /// Resolve non-secret selection only; these fields never grant credential access.
    /// # Errors
    /// Rejects any custody, provider, profile or namespace mismatch.
    pub fn credential_selection(
        &self,
        instance: &HarnessInstance,
    ) -> Result<Option<bcode_plugin_sdk::PluginCredentialSelection>, HarnessFailure> {
        match &self.billing {
            ApiBilling::Native { .. }
                if instance.auth.custody == HarnessAuthCustody::NativeManaged
                    && instance.auth.provider_id == "claude-code"
                    && instance.auth.credential_namespace == instance.config_namespace =>
            {
                Ok(None)
            }
            ApiBilling::ApiKey {
                provider_id,
                profile,
                credential_namespace,
            } if instance.auth.custody == HarnessAuthCustody::VaultManaged
                && provider_id == "claude-code"
                && instance.auth.provider_id == *provider_id
                && instance.auth.profile == *profile
                && instance.auth.credential_namespace == *credential_namespace =>
            {
                let selection = bcode_plugin_sdk::PluginCredentialSelection {
                    instance_id: instance.instance_id.clone(),
                    provider_id: provider_id.clone(),
                    profile: profile.clone(),
                    credential_namespace: credential_namespace.clone(),
                    custody: instance.auth.custody,
                    credential_id: "api_key".into(),
                };
                selection.validate().map_err(|_| HarnessFailure::Policy)?;
                Ok(Some(selection))
            }
            _ => Err(HarnessFailure::Policy),
        }
    }

    /// Validate non-secret launch selection for catalog inspection, without fetching credentials.
    /// # Errors
    /// Rejects mismatched launch selection.
    pub fn inspection_options(
        &self,
        instance: &HarnessInstance,
    ) -> Result<LaunchOptions, HarnessFailure> {
        self.options_selected(instance, self.config_directory.clone(), None)
    }

    /// Build the exact launch route with invocation-only credential delivery.
    /// # Errors
    /// Rejects invalid configuration, missing/revoked host grants or unavailable credentials.
    pub fn options_with_context(
        &self,
        instance: &HarnessInstance,
        cwd: PathBuf,
        resume: Option<String>,
        credential: &InvocationCredential,
    ) -> Result<LaunchOptions, HarnessFailure> {
        let selection = self.credential_selection(instance)?;
        let mut options = self.options_selected(instance, cwd, resume)?;
        if let Some(selection) = selection {
            Self::inject_api_credential(&mut options, credential, &selection)?;
        }
        Ok(options)
    }

    /// Launch options for the native process `open` starts or resumes: its working
    /// directory, its exact resume identity, and Bcode's instructions appended to the system
    /// prompt. The instructions are given on every spawn, since the native flag is per
    /// process and is not retained with a resumed session.
    /// # Errors
    /// Same as [`Self::options_with_context`].
    pub fn open_options(
        &self,
        instance: &HarnessInstance,
        open: &bcode_harness_models::HarnessOpenRequest,
        credential: &InvocationCredential,
    ) -> Result<LaunchOptions, HarnessFailure> {
        let mut options = self.options_with_context(
            instance,
            PathBuf::from(&open.working_directory),
            open.resume
                .as_ref()
                .map(|binding| binding.native_session_id.clone()),
            credential,
        )?;
        options.append_system_prompt = open.context.as_ref().map(|context| context.text.clone());
        // Pre-allow bridged Bcode tools so Claude Code invokes them directly without asking over
        // the permission stream. Bcode enforces real agent policy and user approval inside the
        // host ManagedToolBridge on every tools/call, and fails closed when no queue is bound.
        options.allowed_tools = open
            .bridged_tools
            .iter()
            .filter(|tool| tool.validate().is_ok())
            .map(|tool| format!("mcp__{}__{}", crate::tool_bridge::SERVER, tool.wire_name))
            .collect();
        Ok(options)
    }

    fn inject_api_credential(
        options: &mut LaunchOptions,
        credential: &InvocationCredential,
        selection: &bcode_plugin_sdk::PluginCredentialSelection,
    ) -> Result<(), HarnessFailure> {
        if options.billing_route != BillingRoute::ApiKey
            || options.environment.0.contains_key("ANTHROPIC_API_KEY")
        {
            return Err(HarnessFailure::Policy);
        }
        let key = credential.for_selection(selection)?;
        options
            .environment
            .0
            .insert("ANTHROPIC_API_KEY".into(), key.expose().into());
        Ok(())
    }

    pub const fn native_auth_support(&self) -> NativeAuthSupport {
        if self.verified_native_auth {
            NativeAuthSupport::VerifiedStatusAndLogin
        } else if self.verified_native_auth_status {
            NativeAuthSupport::VerifiedStatus
        } else {
            NativeAuthSupport::Unknown
        }
    }

    pub fn options(
        &self,
        instance: &HarnessInstance,
        cwd: PathBuf,
        resume: Option<String>,
    ) -> Result<LaunchOptions, HarnessFailure> {
        if self.credential_selection(instance)?.is_some() {
            return Err(HarnessFailure::Authentication);
        }
        self.options_selected(instance, cwd, resume)
    }

    fn options_selected(
        &self,
        instance: &HarnessInstance,
        cwd: PathBuf,
        resume: Option<String>,
    ) -> Result<LaunchOptions, HarnessFailure> {
        let api = self.credential_selection(instance)?.is_some();
        if instance.executable != self.executable.to_string_lossy()
            || instance.config_namespace != self.config_directory.to_string_lossy()
            || !self.executable.is_absolute()
            || !self.config_directory.is_absolute()
            || !cwd.is_absolute()
            || self.exact_version.is_empty()
            || self.exact_version.len() > 256
        {
            return Err(HarnessFailure::Policy);
        }
        // A selected API key is the only sign-in of its process.
        let environment = crate::environment::launch(matches!(
            self.billing,
            ApiBilling::Native { environment: true }
        ));
        Ok(LaunchOptions {
            executable: self.executable.clone(),
            expected_version: self.exact_version.clone(),
            cwd,
            config_directory: self.config_directory.clone(),
            environment: NativeEnvironment(environment),
            billing_route: if api {
                BillingRoute::ApiKey
            } else {
                BillingRoute::NativeAccount
            },
            settings: if self.setting_sources.is_some() {
                SettingsInheritance::ExplicitSources
            } else {
                SettingsInheritance::Native
            },
            setting_sources: self.setting_sources.clone().unwrap_or_default(),
            resume_session_id: resume,
            append_system_prompt: None,
            allowed_tools: Vec::new(),
            settlement_support: if self.verified_session_state {
                SettlementSupport::VerifiedSessionState
            } else {
                SettlementSupport::Unknown
            },
            auth_support: self.native_auth_support(),
            limits: Limits::default(),
        })
    }
}

#[cfg(test)]
#[path = "api_configuration_tests.rs"]
mod api_configuration_tests;
