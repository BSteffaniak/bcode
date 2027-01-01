use crate::{Error, NativeAuthSupport, SettlementSupport};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;

/// Who decides how Claude Code signs in. Bcode never falls back from one to the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BillingRoute {
    /// Claude Code does, from its own login, its settings and the sign-in variables it is
    /// given: a Claude account, a token, an API key, a key helper or a cloud provider.
    NativeAccount,
    /// A single selected subscription. Native status must confirm token authentication.
    SubscriptionToken,
    /// An API key Bcode delivers to this process as `ANTHROPIC_API_KEY` in
    /// [`LaunchOptions::environment`]. Variables that would replace or redirect it are rejected.
    ApiKey,
}
/// Whether native user/project settings remain active. Managed policy is never bypassed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsInheritance {
    Native,
    ExplicitSources,
}
/// Child environment, to which the driver adds only its own `CLAUDE_*` variables. No ambient
/// variables are inherited by the process.
/// Do not log this value: it can contain credentials.
#[derive(Clone, Default)]
pub struct NativeEnvironment(pub BTreeMap<String, String>);
/// Memory and concurrency bounds, not completion timers.
///
/// Launch rejects zero values, `frame_bytes` above 64 MiB, `queued_event_bytes` below
/// `frame_bytes` or above 1 GiB, `active_tasks` above 4096 and other counts above 1024.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Largest native frame read; a longer one is skipped with a notice. Also bounds outgoing
    /// frames and the output of the `auth status` probe made at launch.
    pub frame_bytes: usize,
    /// Bytes of native frames held for a consumer that has fallen behind; exceeding this ends
    /// the transport with [`Error::Capacity`].
    pub queued_event_bytes: usize,
    /// Outgoing frames that may wait to be written.
    pub queued_writes: usize,
    /// Control requests that may await a response at once.
    pub pending_requests: usize,
    /// Unanswered native callbacks; further ones are refused.
    pub active_callbacks: usize,
    /// Native tasks tracked for settlement; beyond this, settlement is reported as unsupported.
    pub active_tasks: usize,
    /// Deadline for each wait on the native process, such as a probe, write or response. It does
    /// not limit how long a turn may run.
    pub request_timeout: Duration,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            frame_bytes: 32 * 1024 * 1024,
            queued_event_bytes: 256 * 1024 * 1024,
            queued_writes: 32,
            pending_requests: 32,
            active_callbacks: 32,
            active_tasks: 256,
            request_timeout: Duration::from_secs(60),
        }
    }
}
/// Most bytes of [`LaunchOptions::append_system_prompt`].
pub const MAX_APPEND_SYSTEM_PROMPT_BYTES: usize = 64 * 1024;
/// Maximum pre-allowed native tool patterns passed via `--allowedTools`.
pub const MAX_ALLOWED_TOOLS: usize = 256;
/// Maximum bytes of one entry in [`LaunchOptions::allowed_tools`].
pub const MAX_ALLOWED_TOOL_BYTES: usize = 256;

/// Explicit executable/configuration provenance for one native process.
#[derive(Clone)]
pub struct LaunchOptions {
    pub executable: PathBuf,
    /// Configured expected `--version` output. A different well-formed native version is
    /// accepted at launch (version drift); the probed version is what sessions report.
    pub expected_version: String,
    pub cwd: PathBuf,
    /// Claude Code's configuration directory, passed as `CLAUDE_CONFIG_DIR` unless it is the
    /// default one (see [`is_default_config_directory`]).
    pub config_directory: PathBuf,
    pub environment: NativeEnvironment,
    pub billing_route: BillingRoute,
    pub settings: SettingsInheritance,
    /// Must be empty with `Native`; with `ExplicitSources`, empty disables optional settings
    /// sources. Each entry is `user`, `project` or `local`.
    pub setting_sources: Vec<String>,
    /// A specific native identity, never `--continue` or most-recent selection.
    pub resume_session_id: Option<String>,
    /// Instructions appended to Claude Code's own system prompt (`--append-system-prompt`)
    /// for this process. Per process: a resumed session must be given it again.
    /// Launch rejects blank text, more than 64 KiB or a NUL character.
    pub append_system_prompt: Option<String>,
    /// Tool names pre-allowed via `--allowedTools` so Claude Code invokes them without asking
    /// over the permission stream (used for bridged Bcode tools that Bcode authorizes itself).
    pub allowed_tools: Vec<String>,
    pub settlement_support: SettlementSupport,
    /// Exact-version native auth status and login attestation. On the `NativeAccount` route,
    /// launch fails with `Unknown`.
    pub auth_support: NativeAuthSupport,
    pub limits: Limits,
}
impl LaunchOptions {
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if !self.executable.is_absolute()
            || !self.cwd.is_absolute()
            || !self.config_directory.is_absolute()
            || self.expected_version.is_empty()
            || self.expected_version.len() > 256
        {
            return Err(Error::InvalidConfiguration(
                "absolute paths and exact version required",
            ));
        }
        if self.append_system_prompt.as_ref().is_some_and(|prompt| {
            prompt.trim().is_empty()
                || prompt.len() > MAX_APPEND_SYSTEM_PROMPT_BYTES
                || prompt.contains('\0')
        }) {
            return Err(Error::InvalidConfiguration(
                "appended system prompt must be non-empty, bounded text",
            ));
        }
        validate_allowed_tools(&self.allowed_tools)?;
        if self
            .executable
            .extension()
            .and_then(|v| v.to_str())
            .is_some_and(|v| v.eq_ignore_ascii_case("cmd") || v.eq_ignore_ascii_case("bat"))
        {
            return Err(Error::InvalidConfiguration(
                "shell wrappers are unsupported",
            ));
        }
        let l = &self.limits;
        if l.frame_bytes == 0
            || l.frame_bytes > 64 * 1024 * 1024
            || l.queued_event_bytes < l.frame_bytes
            || l.queued_event_bytes > 1024 * 1024 * 1024
            || l.queued_writes == 0
            || l.queued_writes > 1024
            || l.pending_requests == 0
            || l.pending_requests > 1024
            || l.active_callbacks == 0
            || l.active_callbacks > 1024
            || l.active_tasks == 0
            || l.active_tasks > 4096
            || l.request_timeout.is_zero()
        {
            return Err(Error::InvalidConfiguration("invalid transport limits"));
        }
        self.validate_environment()?;
        if let Some(id) = &self.resume_session_id {
            validate_id(id)?;
        }
        if self
            .setting_sources
            .iter()
            .any(|v| !matches!(v.as_str(), "user" | "project" | "local"))
        {
            return Err(Error::InvalidConfiguration(
                "unknown native settings source",
            ));
        }
        if self.settings == SettingsInheritance::Native && !self.setting_sources.is_empty() {
            return Err(Error::InvalidConfiguration(
                "ambiguous settings inheritance",
            ));
        }
        Ok(())
    }
    fn validate_environment(&self) -> Result<(), Error> {
        let env = &self.environment.0;
        if env.contains_key("CLAUDE_CONFIG_DIR")
            || env.contains_key("CLAUDE_CODE_SDK_READS_SESSION_STATE")
        {
            return Err(Error::InvalidConfiguration("reserved environment override"));
        }
        if self.billing_route == BillingRoute::SubscriptionToken
            && (self.settings != SettingsInheritance::ExplicitSources
                || !self.setting_sources.is_empty()
                || env
                    .get("CLAUDE_CODE_OAUTH_TOKEN")
                    .is_none_or(|token| token.trim().is_empty())
                || env.keys().any(|key| {
                    key.starts_with("ANTHROPIC_") || key.starts_with("CLAUDE_CODE_USE_")
                }))
        {
            return Err(Error::InvalidConfiguration(
                "selected subscription is missing or ambiguous",
            ));
        }
        if self.billing_route == BillingRoute::ApiKey {
            // These outrank the key, or send it elsewhere.
            let redirected = env.keys().any(|key| {
                key.starts_with("CLAUDE_CODE_USE_")
                    || matches!(key.as_str(), "ANTHROPIC_AUTH_TOKEN" | "ANTHROPIC_BASE_URL")
            });
            if redirected {
                return Err(Error::InvalidConfiguration(
                    "another sign-in would replace the selected API key",
                ));
            }
            if env
                .get("ANTHROPIC_API_KEY")
                .is_none_or(|key| key.trim().is_empty())
            {
                return Err(Error::InvalidConfiguration(
                    "the selected API key is missing",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn command(&self) -> Command {
        let mut command = Command::new(&self.executable);
        command
            .env_clear()
            .envs(&self.environment.0)
            .current_dir(&self.cwd)
            .kill_on_drop(true);
        if !is_default_config_directory(
            self.environment.0.get("HOME").map(String::as_str),
            &self.config_directory,
        ) {
            command.env("CLAUDE_CONFIG_DIR", &self.config_directory);
        }
        command
    }
    /// Probe the executable and return its actual native version.
    ///
    /// Output exactly equal to the configured `expected_version` is accepted as before.
    /// Otherwise any well-formed `X.Y.Z (Claude Code)` output is accepted, including drift
    /// from `expected_version`; callers bind the returned probed version and gate verified
    /// behavior on [`crate::is_tested_version`]. Other unparseable output (wrappers, other
    /// vendors, extra lines) still fails closed.
    ///
    /// # Errors
    ///
    /// Invalid options, process failure, timeout, bounded output overflow or an unparseable
    /// version.
    pub async fn verify(&self) -> Result<String, Error> {
        self.validate()?;
        let mut command = self.command();
        command.arg("--version");
        let (status, output) =
            crate::auth::bounded_output(command, self.limits.request_timeout, 4096).await?;
        if !status.success() {
            return Err(Error::VersionMismatch);
        }
        let trimmed = String::from_utf8_lossy(&output);
        let trimmed = trimmed.trim();
        if trimmed == self.expected_version {
            return Ok(trimmed.to_owned());
        }
        crate::parse_version(&output).map_err(|_| Error::VersionMismatch)
    }
    pub(crate) fn stream_command(&self) -> Command {
        let mut command = self.command();
        command
            .args([
                "--print",
                "--include-partial-messages",
                "--output-format",
                "stream-json",
                "--verbose",
                "--input-format",
                "stream-json",
                "--permission-prompt-tool",
                "stdio",
            ])
            .env("CLAUDE_CODE_SDK_READS_SESSION_STATE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(id) = &self.resume_session_id {
            command.arg(format!("--resume={id}"));
        }
        if let Some(prompt) = &self.append_system_prompt {
            command.arg("--append-system-prompt").arg(prompt);
        }
        if !self.allowed_tools.is_empty() {
            command.arg(format!("--allowedTools={}", self.allowed_tools.join(",")));
        }
        if self.settings == SettingsInheritance::ExplicitSources {
            command.arg(format!(
                "--setting-sources={}",
                self.setting_sources.join(",")
            ));
        }
        command
    }
}

fn validate_allowed_tools(tools: &[String]) -> Result<(), Error> {
    if tools.len() > MAX_ALLOWED_TOOLS
        || tools.iter().any(|tool| {
            tool.trim().is_empty()
                || tool.trim() != tool
                || tool.len() > MAX_ALLOWED_TOOL_BYTES
                || tool.contains(',')
                || tool.chars().any(char::is_control)
        })
    {
        return Err(Error::InvalidConfiguration(
            "allowed tools must be bounded, valid tool names",
        ));
    }
    Ok(())
}

/// Validate the UUID required by the native `--session-id` create option.
/// # Errors
/// Returns `Protocol` for anything other than a canonical, lower-case hyphenated UUID.
pub fn validate_session_uuid(id: &str) -> Result<(), Error> {
    if id.len() != 36
        || !id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()
            }
        })
    {
        return Err(Error::Protocol);
    }
    Ok(())
}
/// Whether `config_directory` is Claude Code's default namespace (`$HOME/.claude`).
///
/// Claude Code selects a different OS credential-store entry whenever `CLAUDE_CONFIG_DIR` is
/// set, even to the default path. Launches and login handoffs omit the variable for the default
/// namespace so they use the account the user already signed in with.
#[must_use]
pub fn is_default_config_directory(home: Option<&str>, config_directory: &Path) -> bool {
    home.is_some_and(|home| {
        let default = PathBuf::from(home).join(".claude");
        default == config_directory
            || default.canonicalize().ok().as_deref() == Some(config_directory)
    })
}

pub fn validate_id(id: &str) -> Result<(), Error> {
    if id.is_empty()
        || id.len() > 256
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(Error::Protocol);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_namespace_preserves_native_credential_store_selection() {
        let mut options = options();
        options
            .environment
            .0
            .insert("HOME".into(), "/synthetic/home".into());
        options.config_directory = "/synthetic/home/.claude".into();
        let command = options.command();
        assert!(
            !command
                .as_std()
                .get_envs()
                .any(|(key, _)| key == "CLAUDE_CONFIG_DIR")
        );
        options.config_directory = "/synthetic/isolated".into();
        let command = options.command();
        assert!(
            command
                .as_std()
                .get_envs()
                .any(|(key, value)| key == "CLAUDE_CONFIG_DIR"
                    && value == Some(std::ffi::OsStr::new("/synthetic/isolated")))
        );
    }

    fn options() -> LaunchOptions {
        LaunchOptions {
            executable: PathBuf::from("/isolated/claude"),
            expected_version: "fixture".into(),
            cwd: PathBuf::from("/isolated/work"),
            config_directory: PathBuf::from("/isolated/config"),
            environment: NativeEnvironment::default(),
            billing_route: BillingRoute::NativeAccount,
            settings: SettingsInheritance::Native,
            setting_sources: Vec::new(),
            resume_session_id: None,
            append_system_prompt: None,
            allowed_tools: Vec::new(),
            settlement_support: SettlementSupport::Unknown,
            auth_support: NativeAuthSupport::Unknown,
            limits: Limits::default(),
        }
    }

    fn arguments(options: &LaunchOptions) -> Vec<String> {
        options
            .stream_command()
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn appended_system_prompt_is_passed_only_when_given_including_on_resume() {
        let mut options = options();
        assert!(!arguments(&options).contains(&"--append-system-prompt".to_owned()));
        options.append_system_prompt = Some("Use pages for diagrams.".into());
        options.resume_session_id = Some("0f6a3a52-5b8c-4b67-9c1e-3d2f9a1b7c11".into());
        assert!(options.validate().is_ok());
        let args = arguments(&options);
        let flag = args
            .iter()
            .position(|arg| arg == "--append-system-prompt")
            .unwrap();
        assert_eq!(args[flag + 1], "Use pages for diagrams.");
        assert!(args.iter().any(|arg| arg.starts_with("--resume=")));
        for invalid in [
            "  ".to_owned(),
            "nul\0byte".to_owned(),
            "x".repeat(MAX_APPEND_SYSTEM_PROMPT_BYTES + 1),
        ] {
            options.append_system_prompt = Some(invalid);
            assert!(options.validate().is_err());
        }
    }

    #[test]
    fn selected_subscription_rejects_missing_tokens_and_competing_settings() {
        let mut options = options();
        options.billing_route = BillingRoute::SubscriptionToken;
        options.settings = SettingsInheritance::ExplicitSources;
        assert!(options.validate().is_err());
        options
            .environment
            .0
            .insert("CLAUDE_CODE_OAUTH_TOKEN".into(), "fixture".into());
        assert!(options.validate().is_ok());
        for key in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_BASE_URL",
            "CLAUDE_CODE_USE_BEDROCK",
        ] {
            options.environment.0.insert(key.into(), "other".into());
            assert!(options.validate().is_err());
            options.environment.0.remove(key);
        }
        options.setting_sources.push("project".into());
        assert!(options.validate().is_err());
        options.setting_sources.clear();
        options.settings = SettingsInheritance::Native;
        assert!(options.validate().is_err());
    }

    #[test]
    fn allowed_tools_are_validated_and_passed_as_single_comma_list() {
        let mut options = options();
        assert!(
            !arguments(&options)
                .iter()
                .any(|arg| arg.starts_with("--allowedTools"))
        );
        options.allowed_tools = vec![
            "mcp__bcode-tools__feedback_report".into(),
            "mcp__bcode-tools__ocr_extract".into(),
        ];
        assert!(options.validate().is_ok());
        let args = arguments(&options);
        assert!(
            args.contains(
                &"--allowedTools=mcp__bcode-tools__feedback_report,mcp__bcode-tools__ocr_extract"
                    .to_owned()
            )
        );
        for invalid in [
            vec![String::new()],
            vec!["a,b".into()],
            vec!["bad\ntool".into()],
            vec![" leading".into()],
            vec!["x".repeat(MAX_ALLOWED_TOOL_BYTES + 1)],
        ] {
            options.allowed_tools = invalid;
            assert!(options.validate().is_err());
        }
    }

    #[test]
    fn billing_route_requires_explicit_nonblank_api_credentials() {
        let mut options = options();
        // Claude Code itself chooses between the sign-ins it is given.
        for key in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_USE_BEDROCK",
        ] {
            assert!(options.validate().is_ok());
            options.environment.0.insert(key.into(), "fixture".into());
        }
        assert!(options.validate().is_ok());
        options.environment.0.clear();
        options.billing_route = BillingRoute::ApiKey;
        options.environment.0.remove("ANTHROPIC_API_KEY");
        assert!(options.validate().is_err());
        for key in ["", " ", "\t\n"] {
            options
                .environment
                .0
                .insert("ANTHROPIC_API_KEY".into(), key.into());
            assert!(options.validate().is_err());
        }
        options
            .environment
            .0
            .insert("ANTHROPIC_API_KEY".into(), "fixture-key".into());
        assert!(options.validate().is_ok());
        for key in [
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "CLAUDE_CODE_USE_BEDROCK",
        ] {
            let mut redirected = options.clone();
            redirected
                .environment
                .0
                .insert(key.into(), "alternate-route".into());
            assert!(redirected.validate().is_err(), "{key}");
        }
    }
}
