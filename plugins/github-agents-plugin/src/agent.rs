//! One agent: Claude Code or Bcode's own agent without a terminal, which can read and, where it
//! may, edit files and nothing else.
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// What the environment calls the sign-ins that agents use.
pub const SIGN_INS: [&str; 7] = [
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "XAI_API_KEY",
    "OPENCODE_GO_API_KEY",
];

const CLAUDE_SIGN_INS: [&str; 3] = [
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
];

/// Read-only filesystem tools offered to Bcode's own agent.
pub const BCODE_READ_TOOLS: [&str; 6] = [
    "filesystem.read",
    "filesystem.exists",
    "filesystem.list",
    "filesystem.find",
    "filesystem.grep",
    "filesystem.stat",
];

/// Editing filesystem tools additionally offered to Bcode's own agent when `writes` is true.
pub const BCODE_WRITE_TOOLS: [&str; 3] = [
    "filesystem.write",
    "filesystem.edit",
    "filesystem.multi_edit",
];

const OPENAI_COMPATIBLE_PLUGIN: &str = "bcode.openai-compatible";

/// Bundled API-key providers that Bcode's own agent can use without a person at the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiProvider {
    /// `OpenAI` API (`OPENAI_API_KEY`).
    OpenAi,
    /// `OpenRouter` API (`OPENROUTER_API_KEY`).
    OpenRouter,
    /// xAI API (`XAI_API_KEY`).
    Xai,
    /// `OpenCode` Go API (`OPENCODE_GO_API_KEY`).
    OpenCodeGo,
}

impl ApiProvider {
    /// All bundled API-key providers in selection order.
    pub const ALL: [Self; 4] = [Self::OpenAi, Self::OpenRouter, Self::Xai, Self::OpenCodeGo];

    /// Short name used in `agent` settings and catalog mapping.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenRouter => "openrouter",
            Self::Xai => "xai",
            Self::OpenCodeGo => "opencode-go",
        }
    }

    /// Environment variable / repository secret holding its API key.
    #[must_use]
    pub const fn secret(self) -> &'static str {
        match self {
            Self::OpenAi => "OPENAI_API_KEY",
            Self::OpenRouter => "OPENROUTER_API_KEY",
            Self::Xai => "XAI_API_KEY",
            Self::OpenCodeGo => "OPENCODE_GO_API_KEY",
        }
    }

    const fn base_url(self) -> &'static str {
        match self {
            Self::OpenAi => "https://api.openai.com/v1",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
            Self::Xai => "https://api.x.ai/v1",
            Self::OpenCodeGo => "https://opencode.ai/inference/go/openai/v1",
        }
    }

    const fn dialect(self) -> &'static str {
        match self {
            Self::OpenAi | Self::Xai => "responses_api",
            Self::OpenRouter | Self::OpenCodeGo => "chat_completions",
        }
    }

    /// Default model from Bcode's bundled model catalog, if this provider defines one.
    // Option is already must-use; repository style forbids a redundant attribute.
    #[allow(clippy::must_use_candidate)]
    pub fn default_model(self) -> Option<String> {
        let catalog = bcode_model_catalog::ModelCatalog::load_bundled().ok()?;
        catalog
            .provider(self.name())
            .and_then(|provider| provider.default_model_id.clone())
    }
}

/// What a job or workflow run names in `agent`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentChoice {
    /// Claude Code.
    Claude,
    /// Bcode's own agent, with whichever Bcode sign-in is set.
    Bcode,
    /// Bcode's own agent with one named API provider.
    Provider(ApiProvider),
}

impl AgentChoice {
    /// Parses the value of `agent` from a job file, CLI flag, or workflow input.
    ///
    /// # Errors
    /// Returns an error if `text` names no known agent or provider.
    pub fn parse(text: &str) -> Result<Self, String> {
        let normalized = text.trim().to_ascii_lowercase();
        let normalized = normalized.strip_prefix("bcode/").unwrap_or(&normalized);
        match normalized {
            "claude" | "claude-code" => Ok(Self::Claude),
            "bcode" => Ok(Self::Bcode),
            "openai" => Ok(Self::Provider(ApiProvider::OpenAi)),
            "openrouter" => Ok(Self::Provider(ApiProvider::OpenRouter)),
            "xai" => Ok(Self::Provider(ApiProvider::Xai)),
            "opencode-go" => Ok(Self::Provider(ApiProvider::OpenCodeGo)),
            _ => Err(format!(
                "unknown agent `{text}`: use `claude`, `bcode`, `openai`, `openrouter`, `xai` or \
                 `opencode-go`"
            )),
        }
    }

    /// Whether a workflow job with this choice should install Claude Code: `"true"` when Claude is
    /// explicitly chosen, `"false"` when Bcode's own agent is explicitly chosen, or `"auto"` when
    /// no `agent` is set so the workflow decides from whether a Claude sign-in secret is present.
    #[must_use]
    pub const fn claude_install_mode(choice: Option<Self>) -> &'static str {
        match choice {
            Some(Self::Claude) => "true",
            Some(Self::Bcode | Self::Provider(_)) => "false",
            None => "auto",
        }
    }

    /// Whether a workflow job with this choice may need Claude Code installed.
    #[must_use]
    pub const fn needs_claude(choice: Option<Self>) -> bool {
        matches!(choice, None | Some(Self::Claude))
    }
}

/// How Bcode's own agent reaches its model provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BcodeProvider {
    /// A bundled API-key provider.
    Api(ApiProvider),
    /// Explicit provider plugin and settings, used for offline testing with `bcode.fake-provider`.
    Custom {
        /// Plugin id implementing `model-provider/v1`.
        provider_plugin_id: String,
        /// Default model id when the job does not override `model`.
        model_id: String,
        /// Provider profile settings (for example `auth_mode = "none"` and fake scripts).
        settings: BTreeMap<String, String>,
    },
}

/// Which agent runtime runs prompts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Backend {
    /// Claude Code without a terminal.
    Claude {
        /// Claude Code's program.
        program: PathBuf,
    },
    /// Bcode's own agent via `bcode run` in an isolated private state root.
    Bcode {
        /// Bcode's program.
        program: PathBuf,
        /// Provider configuration for Bcode's agent.
        provider: BcodeProvider,
    },
}

impl Backend {
    /// Chooses the agent runtime from an explicit `choice` (if any) and the sign-ins present in
    /// `env`.
    ///
    /// # Errors
    /// Returns an error if no matching sign-in is set in `env`.
    pub fn resolve(
        choice: Option<AgentChoice>,
        claude: PathBuf,
        bcode: PathBuf,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let has = |name: &str| env(name).is_some_and(|value| !value.trim().is_empty());
        let first_bcode = || ApiProvider::ALL.into_iter().find(|api| has(api.secret()));
        match choice {
            Some(AgentChoice::Claude) => Ok(Self::Claude { program: claude }),
            Some(AgentChoice::Provider(provider)) => Ok(Self::Bcode {
                program: bcode,
                provider: BcodeProvider::Api(provider),
            }),
            Some(AgentChoice::Bcode) => {
                let provider = first_bcode().ok_or_else(|| {
                    "no sign-in for Bcode's agent is set: set OPENAI_API_KEY, OPENROUTER_API_KEY, \
                     XAI_API_KEY or OPENCODE_GO_API_KEY"
                        .to_owned()
                })?;
                Ok(Self::Bcode {
                    program: bcode,
                    provider: BcodeProvider::Api(provider),
                })
            }
            None => {
                if CLAUDE_SIGN_INS.iter().any(|name| has(name)) {
                    Ok(Self::Claude { program: claude })
                } else if let Some(provider) = first_bcode() {
                    Ok(Self::Bcode {
                        program: bcode,
                        provider: BcodeProvider::Api(provider),
                    })
                } else {
                    Err(
                        "no sign-in is set: set ANTHROPIC_API_KEY, CLAUDE_CODE_OAUTH_TOKEN, \
                         OPENAI_API_KEY, OPENROUTER_API_KEY, XAI_API_KEY or OPENCODE_GO_API_KEY"
                            .to_owned(),
                    )
                }
            }
        }
    }
}

/// How an agent's work ended.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// It finished. This is its last message, and what its use would cost as an API.
    Done { message: String, cost: f64 },
    /// It could not finish, but others may.
    Failed(String),
    /// Its time is over. What it changed until then may still be good.
    OutOfTime,
    /// No other agent can work now either: the sign-in is refused, or its limit is reached.
    Stopped(String),
}

/// Starts agents.
#[derive(Clone, Debug)]
pub struct Agents {
    /// Which agent runtime does the work.
    pub backend: Backend,
    /// Model to use instead of the agent's usual one.
    pub model: Option<String>,
    /// How long one may take.
    pub time: Duration,
    /// Whether it may change files, or only read them.
    pub writes: bool,
    /// Child-process environment overrides used only by offline integration tests.
    pub(crate) test_env: BTreeMap<String, Option<String>>,
    /// API base URL override used only by offline integration tests against a local stub.
    pub(crate) test_base_url: Option<String>,
}

impl Agents {
    /// Creates a runner for the chosen backend.
    #[must_use]
    pub const fn new(
        backend: Backend,
        model: Option<String>,
        time: Duration,
        writes: bool,
    ) -> Self {
        Self {
            backend,
            model,
            time,
            writes,
            test_env: BTreeMap::new(),
            test_base_url: None,
        }
    }

    /// Creates a runner backed by Claude Code.
    #[must_use]
    pub const fn claude(
        program: PathBuf,
        model: Option<String>,
        time: Duration,
        writes: bool,
    ) -> Self {
        Self::new(Backend::Claude { program }, model, time, writes)
    }

    /// Creates a runner backed by Bcode's own agent.
    #[must_use]
    pub const fn bcode(
        program: PathBuf,
        provider: BcodeProvider,
        model: Option<String>,
        time: Duration,
        writes: bool,
    ) -> Self {
        Self::new(Backend::Bcode { program, provider }, model, time, writes)
    }

    /// Returns a copy of this runner with `writes` set to the given value.
    #[must_use]
    pub fn with_writes(&self, writes: bool) -> Self {
        Self {
            writes,
            ..self.clone()
        }
    }

    /// Has an agent do this in the directory.
    #[must_use]
    pub fn run(&self, directory: &Path, prompt: &str) -> Outcome {
        match &self.backend {
            Backend::Claude { program } => self
                .start_claude(program, directory, prompt)
                .unwrap_or_else(|error| Outcome::Failed(format!("Claude Code: {error}"))),
            Backend::Bcode { program, provider } => self
                .start_bcode(program, provider, directory, prompt)
                .unwrap_or_else(|error| Outcome::Failed(format!("Bcode: {error}"))),
        }
    }

    fn start_claude(
        &self,
        program: &Path,
        directory: &Path,
        prompt: &str,
    ) -> std::io::Result<Outcome> {
        use std::io::{Seek as _, Write as _};
        let mut input = tempfile::tempfile()?;
        input.write_all(prompt.as_bytes())?;
        input.rewind()?;
        let output = tempfile::NamedTempFile::new()?;
        let errors = tempfile::NamedTempFile::new()?;
        let mut command = Command::new(program);
        command
            .args(["--print", "--output-format", "json"])
            .args([
                "--tools",
                if self.writes {
                    "Read,Grep,Glob,Edit,Write"
                } else {
                    "Read,Grep,Glob"
                },
            ])
            .args(["--permission-mode", "acceptEdits"])
            // Settings, hooks and servers of the checkout are not for this.
            .args([
                "--safe-mode",
                "--strict-mcp-config",
                "--no-session-persistence",
            ])
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .current_dir(directory)
            .stdin(Stdio::from(input))
            .stdout(output.reopen()?)
            .stderr(errors.reopen()?);
        for name in SIGN_INS {
            if !CLAUDE_SIGN_INS.contains(&name) {
                command.env_remove(name);
            }
        }
        if let Some(model) = &self.model {
            command.args(["--model", model]);
        }
        let mut child = command.spawn()?;
        let begin = Instant::now();
        while child.try_wait()?.is_none() {
            if begin.elapsed() > self.time {
                child.kill()?;
                child.wait()?;
                return Ok(Outcome::OutOfTime);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(claude_outcome(
            &std::fs::read_to_string(output.path())?,
            &std::fs::read_to_string(errors.path())?,
        ))
    }

    fn start_bcode(
        &self,
        program: &Path,
        provider: &BcodeProvider,
        directory: &Path,
        prompt: &str,
    ) -> std::io::Result<Outcome> {
        let model_id = match resolve_bcode_model(provider, self.model.as_deref()) {
            Ok(model_id) => model_id,
            Err(reason) => return Ok(Outcome::Failed(reason)),
        };
        let scratch = private_tempdir()?;
        let home = scratch.path().join("home");
        for subdir in ["config", "data", "state"] {
            std::fs::create_dir_all(home.join(subdir))?;
        }
        let config_path = scratch.path().join("bcode.toml");
        let prompt_path = scratch.path().join("prompt.txt");
        let state_root = scratch.path().join("state");
        let config_toml = bcode_config_toml_with_base_url(
            provider,
            &model_id,
            self.writes,
            self.test_base_url.as_deref(),
        )?;
        write_private(&config_path, config_toml.as_bytes())?;
        write_private(&prompt_path, prompt.as_bytes())?;

        let _stop = StopDaemon {
            program,
            config: &config_path,
            state: &state_root,
            home: &home,
        };

        let output = tempfile::NamedTempFile::new()?;
        let errors = tempfile::NamedTempFile::new()?;
        let timeout_secs = self.time.as_secs().clamp(1, 86_400);
        let kept_secret = match provider {
            BcodeProvider::Api(api) => Some(api.secret()),
            BcodeProvider::Custom { .. } => None,
        };

        let mut command = Command::new(program);
        isolate_bcode_env(&mut command, &home, kept_secret);
        for (name, value) in &self.test_env {
            match value {
                Some(value) => {
                    command.env(name, value);
                }
                None => {
                    command.env_remove(name);
                }
            }
        }
        command
            .arg("--config-only")
            .arg(&config_path)
            .args(["--profile", "github", "--state-root"])
            .arg(&state_root)
            .args([
                "--no-credential-discovery",
                "--json-errors",
                "run",
                "--agent",
                "build",
                "--cwd",
            ])
            .arg(directory)
            .arg("--file")
            .arg(&prompt_path)
            .args([
                "--timeout-secs",
                &timeout_secs.to_string(),
                "--cancellation-grace-secs",
                "5",
            ])
            .current_dir(scratch.path())
            .stdin(Stdio::null())
            .stdout(output.reopen()?)
            .stderr(errors.reopen()?);

        let mut child = command.spawn()?;
        let begin = Instant::now();
        // Give `bcode run` a short grace margin beyond its own `--timeout-secs` so it can cancel
        // cleanly and write its terminal JSON envelope before we kill it.
        let hard_limit = self.time.saturating_add(Duration::from_secs(15));
        while child.try_wait()?.is_none() {
            if begin.elapsed() > hard_limit {
                child.kill()?;
                child.wait()?;
                return Ok(Outcome::OutOfTime);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(bcode_outcome(
            &std::fs::read_to_string(output.path())?,
            &std::fs::read_to_string(errors.path())?,
        ))
    }
}

/// Stops the isolated daemon started by `bcode run` before the temporary scratch directory is
/// removed.
struct StopDaemon<'a> {
    program: &'a Path,
    config: &'a Path,
    state: &'a Path,
    home: &'a Path,
}

impl Drop for StopDaemon<'_> {
    fn drop(&mut self) {
        if !self.state.exists() {
            return;
        }
        let mut command = Command::new(self.program);
        isolate_bcode_env(&mut command, self.home, None);
        let _ = command
            .arg("--config-only")
            .arg(self.config)
            .arg("--state-root")
            .arg(self.state)
            .args([
                "--no-credential-discovery",
                "server",
                "stop",
                "--force",
                "--yes",
            ])
            .current_dir(self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn isolate_bcode_env(command: &mut Command, home: &Path, kept_secret: Option<&str>) {
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("CI", "true")
        .env("BCODE_NO_ONBOARD", "1")
        .env("BCODE_DISABLE_REMOTE_MODEL_CATALOG", "1");
    for variable in [
        "BCODE_CONFIG",
        "BCODE_CONFIG_TOML",
        "BCODE_CONTEXT",
        "BCODE_PROFILE",
        "BCODE_MODEL_PROFILE",
        "BCODE_AUTH_PROFILE",
        "BCODE_SESSION_STORE_DIR",
        "GH_TOKEN",
        "GITHUB_TOKEN",
    ] {
        command.env_remove(variable);
    }
    for name in SIGN_INS {
        if kept_secret != Some(name) {
            command.env_remove(name);
        }
    }
}

fn private_tempdir() -> std::io::Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

fn write_private(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(content)
}

fn resolve_bcode_model(provider: &BcodeProvider, explicit: Option<&str>) -> Result<String, String> {
    if let Some(model) = explicit.map(str::trim).filter(|model| !model.is_empty()) {
        return Ok(model.to_owned());
    }
    match provider {
        BcodeProvider::Custom { model_id, .. } => Ok(model_id.clone()),
        BcodeProvider::Api(api) => api.default_model().ok_or_else(|| {
            format!(
                "choose a `model` for {}, because it has no default model",
                api.name()
            )
        }),
    }
}

/// Builds the exclusive trusted `bcode.toml` for one isolated agent run.
///
/// The configuration loads only the default agent policy, the filesystem plugin, and the chosen
/// model provider, restricts tools to the allowed read/edit set, blocks external directories and
/// commands, and disables checkout instructions, skills, and background model work.
///
/// # Errors
/// Returns an I/O error if TOML serialization fails.
pub fn bcode_config_toml(
    provider: &BcodeProvider,
    model_id: &str,
    writes: bool,
) -> std::io::Result<String> {
    bcode_config_toml_with_base_url(provider, model_id, writes, None)
}

fn bcode_config_toml_with_base_url(
    provider: &BcodeProvider,
    model_id: &str,
    writes: bool,
    base_url_override: Option<&str>,
) -> std::io::Result<String> {
    use toml::{Table, Value};

    let (provider_plugin_id, profile_settings, auth_profile) =
        provider_profile_parts(provider, base_url_override);
    let allowed_tools: Vec<&str> = if writes {
        BCODE_READ_TOOLS
            .into_iter()
            .chain(BCODE_WRITE_TOOLS)
            .collect()
    } else {
        BCODE_READ_TOOLS.into_iter().collect()
    };

    let mut root = Table::new();
    root.insert(
        "plugins".into(),
        Value::Table(plugins_table(provider_plugin_id)),
    );
    root.insert("tools".into(), Value::Table(tools_table(&allowed_tools)));
    root.insert("skills".into(), Value::Table(bool_table("enabled", false)));
    root.insert(
        "judgement".into(),
        Value::Table(string_table("mode", "off")),
    );
    root.insert(
        "milestones".into(),
        Value::Table(bool_table("enabled", false)),
    );
    root.insert("observability".into(), Value::Table(observability_table()));
    root.insert("system_prompt".into(), Value::Table(system_prompt_table()));
    root.insert(
        "agent".into(),
        Value::Table(agent_policy_table(&allowed_tools, writes)),
    );
    root.insert(
        "model".into(),
        Value::Table(model_table(
            provider_plugin_id,
            model_id,
            profile_settings,
            auth_profile.is_some(),
        )),
    );
    if let Some(api) = auth_profile {
        root.insert("auth".into(), Value::Table(auth_table(api)));
    }

    toml::to_string_pretty(&root).map_err(|error| std::io::Error::other(error.to_string()))
}

fn observability_table() -> toml::Table {
    use toml::{Table, Value};

    let mut observability = Table::new();
    observability.insert("level".into(), Value::String("standard".into()));
    observability.insert("persist_model_requests".into(), Value::Boolean(false));
    observability.insert("persist_tool_io".into(), Value::Boolean(false));
    observability.insert("persist_provider_errors".into(), Value::Boolean(true));
    observability
}

fn provider_profile_parts<'a>(
    provider: &'a BcodeProvider,
    base_url_override: Option<&str>,
) -> (&'a str, toml::Table, Option<ApiProvider>) {
    use toml::{Table, Value};

    match provider {
        BcodeProvider::Api(api) => {
            let mut settings = Table::new();
            settings.insert("auth_mode".into(), Value::String("api_key".into()));
            settings.insert(
                "base_url".into(),
                Value::String(base_url_override.unwrap_or_else(|| api.base_url()).into()),
            );
            settings.insert("dialect".into(), Value::String(api.dialect().into()));
            settings.insert(
                "catalog_provider_id".into(),
                Value::String(api.name().into()),
            );
            (OPENAI_COMPATIBLE_PLUGIN, settings, Some(*api))
        }
        BcodeProvider::Custom {
            provider_plugin_id,
            settings,
            ..
        } => {
            let mut table = Table::new();
            for (key, value) in settings {
                table.insert(key.clone(), Value::String(value.clone()));
            }
            (provider_plugin_id.as_str(), table, None)
        }
    }
}

fn bool_table(key: &str, value: bool) -> toml::Table {
    let mut table = toml::Table::new();
    table.insert(key.into(), toml::Value::Boolean(value));
    table
}

fn string_table(key: &str, value: &str) -> toml::Table {
    let mut table = toml::Table::new();
    table.insert(key.into(), toml::Value::String(value.into()));
    table
}

fn plugins_table(provider_plugin_id: &str) -> toml::Table {
    use toml::{Table, Value};

    let mut plugins = Table::new();
    plugins.insert("default".into(), Value::String("none".into()));
    plugins.insert(
        "enabled".into(),
        Value::Array(vec![
            Value::String("bcode.default-agents".into()),
            Value::String("bcode.filesystem".into()),
            Value::String(provider_plugin_id.into()),
        ]),
    );
    plugins
}

fn tools_table(allowed_tools: &[&str]) -> toml::Table {
    use toml::{Table, Value};

    let mut tools = Table::new();
    tools.insert("default".into(), Value::String("none".into()));
    tools.insert(
        "enabled".into(),
        Value::Array(
            allowed_tools
                .iter()
                .map(|tool| Value::String((*tool).into()))
                .collect(),
        ),
    );
    tools.insert(
        "question".into(),
        Value::Table(bool_table("enabled", false)),
    );
    tools
}

fn system_prompt_table() -> toml::Table {
    use toml::{Table, Value};

    let mut sections = Table::new();
    for key in [
        "repository_context",
        "repository_invariants",
        "user_instructions",
        "dynamic_repository_context",
        "git_revision",
        "worktree_context",
        "toolchain_context",
        "skill_catalog",
    ] {
        sections.insert(key.into(), Value::Boolean(false));
    }
    let mut system_prompt = Table::new();
    system_prompt.insert("sections".into(), Value::Table(sections));
    system_prompt
}

fn agent_policy_table(allowed_tools: &[&str], writes: bool) -> toml::Table {
    use toml::{Table, Value};

    let mut agent_tools = Table::new();
    agent_tools.insert("question".into(), Value::Boolean(false));
    agent_tools.insert("ask".into(), Value::Boolean(false));

    let write_action = if writes { "allow" } else { "deny" };
    let mut perm_tools = string_table("*", "deny");
    for tool in allowed_tools {
        perm_tools.insert((*tool).into(), Value::String("allow".into()));
    }

    let mut permission = Table::new();
    permission.insert("external_directory".into(), Value::String("deny".into()));
    permission.insert("read".into(), Value::Table(string_table("*", "allow")));
    permission.insert(
        "write".into(),
        Value::Table(string_table("*", write_action)),
    );
    permission.insert("edit".into(), Value::Table(string_table("*", write_action)));
    permission.insert("tools".into(), Value::Table(perm_tools));
    permission.insert("command".into(), Value::Table(string_table("*", "deny")));

    let mut build_agent = Table::new();
    build_agent.insert("tools".into(), Value::Table(agent_tools));
    build_agent.insert("permission".into(), Value::Table(permission));
    let mut agent = Table::new();
    agent.insert("build".into(), Value::Table(build_agent));
    agent
}

fn model_table(
    provider_plugin_id: &str,
    model_id: &str,
    profile_settings: toml::Table,
    has_auth_profile: bool,
) -> toml::Table {
    use toml::{Table, Value};

    let mut github_profile = Table::new();
    github_profile.insert(
        "provider_plugin_id".into(),
        Value::String(provider_plugin_id.into()),
    );
    github_profile.insert("model_id".into(), Value::String(model_id.into()));
    if has_auth_profile {
        github_profile.insert("auth_profile".into(), Value::String("github-api".into()));
    }
    github_profile.insert("settings".into(), Value::Table(profile_settings));

    let mut model_profiles = Table::new();
    model_profiles.insert("github".into(), Value::Table(github_profile));
    let mut model = Table::new();
    model.insert("retry".into(), Value::Table(bool_table("enabled", false)));
    if !has_auth_profile {
        model.insert(
            "prompt_cache".into(),
            Value::Table(string_table("mode", "off")),
        );
    }
    model.insert("profiles".into(), Value::Table(model_profiles));
    model
}

fn auth_table(api: ApiProvider) -> toml::Table {
    use toml::{Table, Value};

    let mut map = Table::new();
    map.insert(
        "api_key".into(),
        Value::Table(string_table("env", api.secret())),
    );
    let mut auth_entry = Table::new();
    auth_entry.insert("backend".into(), Value::String("env".into()));
    auth_entry.insert("provider_id".into(), Value::String(api.name().into()));
    auth_entry.insert(
        "owner_plugin_id".into(),
        Value::String(OPENAI_COMPATIBLE_PLUGIN.into()),
    );
    auth_entry.insert("scheme".into(), Value::String("api_key".into()));
    auth_entry.insert("map".into(), Value::Table(map));
    let mut auth_profiles = Table::new();
    auth_profiles.insert("github-api".into(), Value::Table(auth_entry));
    let mut auth = Table::new();
    auth.insert("profiles".into(), Value::Table(auth_profiles));
    auth
}

fn claude_outcome(output: &str, errors: &str) -> Outcome {
    #[derive(Deserialize)]
    struct Answer {
        #[serde(default)]
        is_error: bool,
        result: Option<String>,
        #[serde(default)]
        total_cost_usd: f64,
    }
    let answer = serde_json::from_str::<Answer>(output.trim());
    let message = match answer {
        Ok(Answer {
            is_error: false,
            result: Some(message),
            total_cost_usd: cost,
        }) => return Outcome::Done { message, cost },
        Ok(answer) => answer
            .result
            .unwrap_or_else(|| "ended without an answer".to_owned()),
        Err(_) => [output, errors]
            .into_iter()
            .map(str::trim)
            .find(|text| !text.is_empty())
            .unwrap_or("ended without an answer")
            .chars()
            .take(500)
            .collect(),
    };
    let text = message.to_lowercase();
    let stopped = [
        "usage limit",
        "hit your",
        "limit reached",
        "credit balance",
        "invalid api key",
        "invalid bearer",
        "authentication",
        "oauth token",
        "/login",
    ];
    if stopped.iter().any(|sign| text.contains(sign)) {
        Outcome::Stopped(message)
    } else {
        Outcome::Failed(message)
    }
}

fn bcode_outcome(output: &str, errors: &str) -> Outcome {
    #[derive(Deserialize)]
    struct RunError {
        category: Option<String>,
        message: String,
    }
    #[derive(Deserialize)]
    struct RunResult {
        outcome: Option<String>,
        observation: Option<String>,
        #[serde(default)]
        cancellation_requested: bool,
        result: Option<String>,
        #[serde(default)]
        cost_usd: f64,
        error: Option<RunError>,
    }
    #[derive(Deserialize)]
    struct CliDiagnostic {
        code: Option<String>,
        message: Option<String>,
    }

    if let Ok(run) = serde_json::from_str::<RunResult>(output.trim()) {
        if run.outcome.as_deref() == Some("completed") {
            return match run.result {
                Some(message) => Outcome::Done {
                    message,
                    cost: run.cost_usd,
                },
                None => Outcome::Failed("ended without an answer".to_owned()),
            };
        }
        if let Some(error) = &run.error
            && matches!(error.category.as_deref(), Some("auth" | "rate_limit"))
        {
            return Outcome::Stopped(error.message.clone());
        }
        // Turn-level cancellation or idle timeout reflects agent wall-clock exhaustion (even if
        // the provider also emitted a `cancelled` diagnostic while winding down).
        if matches!(run.outcome.as_deref(), Some("cancelled" | "idle_timeout"))
            || (run.observation.as_deref() == Some("unverified") && run.cancellation_requested)
        {
            return Outcome::OutOfTime;
        }
        // Request-level provider timeouts (`timeout`) and unsolicited provider cancellations
        // (`cancelled` with `outcome = "error"`) fail the turn rather than claiming the agent
        // exhausted its wall-clock budget.
        if let Some(error) = run.error {
            return Outcome::Failed(error.message);
        }
    }

    if let Ok(diagnostic) = serde_json::from_str::<CliDiagnostic>(errors.trim()) {
        let message = diagnostic
            .message
            .unwrap_or_else(|| "ended without an answer".to_owned());
        return match diagnostic.code.as_deref() {
            Some("authentication_failed") => Outcome::Stopped(message),
            _ => Outcome::Failed(message),
        };
    }

    let message: String = [errors, output]
        .into_iter()
        .map(str::trim)
        .find(|text| !text.is_empty())
        .unwrap_or("ended without an answer")
        .chars()
        .take(500)
        .collect();
    Outcome::Failed(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_stops_all_but_a_failure_only_one() {
        assert_eq!(
            claude_outcome(
                r#"{"is_error":false,"result":"Done.","total_cost_usd":0.5}"#,
                ""
            ),
            Outcome::Done {
                message: "Done.".to_owned(),
                cost: 0.5
            }
        );
        assert!(matches!(
            claude_outcome(
                r#"{"is_error":true,"result":"You've hit your session limit · resets 3pm"}"#,
                ""
            ),
            Outcome::Stopped(_)
        ));
        assert!(matches!(
            claude_outcome("", "Invalid API key · Please run /login"),
            Outcome::Stopped(_)
        ));
        assert!(matches!(
            claude_outcome(
                r#"{"is_error":true,"result":"API Error: 529 overloaded"}"#,
                ""
            ),
            Outcome::Failed(_)
        ));
        assert!(matches!(claude_outcome("", ""), Outcome::Failed(_)));
    }

    #[test]
    fn bcode_recognizes_limits_and_refused_sign_ins_by_typed_category() {
        assert_eq!(
            bcode_outcome(
                r#"{"schema_version":1,"outcome":"completed","result":"Done.","cost_usd":0.25}"#,
                ""
            ),
            Outcome::Done {
                message: "Done.".to_owned(),
                cost: 0.25
            }
        );
        // Arbitrary text with no keywords is still Stopped when category is auth or rate_limit.
        assert_eq!(
            bcode_outcome(
                r#"{"schema_version":1,"outcome":"error","error":{"category":"auth","code":"bad","message":"refused"}}"#,
                ""
            ),
            Outcome::Stopped("refused".to_owned())
        );
        assert_eq!(
            bcode_outcome(
                r#"{"schema_version":1,"outcome":"error","error":{"category":"rate_limit","code":"quota","message":"full"}}"#,
                ""
            ),
            Outcome::Stopped("full".to_owned())
        );
        // Misleading text under another category does NOT falsely stop the run.
        assert_eq!(
            bcode_outcome(
                r#"{"schema_version":1,"outcome":"error","error":{"category":"overloaded","code":"busy","message":"authentication limit reached? no, busy"}}"#,
                ""
            ),
            Outcome::Failed("authentication limit reached? no, busy".to_owned())
        );
        assert_eq!(
            bcode_outcome(
                r#"{"schema_version":1,"outcome":"error","error":{"category":"timeout","code":"request_timeout","message":"upstream timed out"}}"#,
                ""
            ),
            Outcome::Failed("upstream timed out".to_owned())
        );
        assert_eq!(
            bcode_outcome(
                r#"{"schema_version":1,"outcome":"error","error":{"category":"cancelled","code":"cancelled","message":"provider cancelled"}}"#,
                ""
            ),
            Outcome::Failed("provider cancelled".to_owned())
        );
        assert_eq!(
            bcode_outcome(
                r#"{"schema_version":1,"outcome":"cancelled","error":{"category":"cancelled","code":"cancelled","message":"turn cancelled"}}"#,
                ""
            ),
            Outcome::OutOfTime
        );
        assert_eq!(
            bcode_outcome(r#"{"schema_version":1,"outcome":"cancelled"}"#, ""),
            Outcome::OutOfTime
        );
        assert_eq!(
            bcode_outcome(
                r#"{"schema_version":1,"observation":"unverified","cancellation_requested":true}"#,
                ""
            ),
            Outcome::OutOfTime
        );
        assert_eq!(
            bcode_outcome(
                "",
                r#"{"schema_version":1,"code":"authentication_failed","phase":"authentication","message":"missing key"}"#
            ),
            Outcome::Stopped("missing key".to_owned())
        );
    }

    #[test]
    fn agent_choice_and_backend_resolution_preserve_claude_and_support_bcode_providers() {
        assert_eq!(AgentChoice::parse("claude"), Ok(AgentChoice::Claude));
        assert_eq!(AgentChoice::parse("claude-code"), Ok(AgentChoice::Claude));
        assert_eq!(AgentChoice::parse("bcode"), Ok(AgentChoice::Bcode));
        assert_eq!(
            AgentChoice::parse("openai"),
            Ok(AgentChoice::Provider(ApiProvider::OpenAi))
        );
        assert_eq!(
            AgentChoice::parse("bcode/openrouter"),
            Ok(AgentChoice::Provider(ApiProvider::OpenRouter))
        );
        assert_eq!(
            AgentChoice::parse("xai"),
            Ok(AgentChoice::Provider(ApiProvider::Xai))
        );
        assert_eq!(
            AgentChoice::parse("opencode-go"),
            Ok(AgentChoice::Provider(ApiProvider::OpenCodeGo))
        );
        assert!(AgentChoice::parse("unknown").is_err());

        assert_eq!(AgentChoice::claude_install_mode(None), "auto");
        assert_eq!(
            AgentChoice::claude_install_mode(Some(AgentChoice::Claude)),
            "true"
        );
        assert_eq!(
            AgentChoice::claude_install_mode(Some(AgentChoice::Bcode)),
            "false"
        );
        assert_eq!(
            AgentChoice::claude_install_mode(Some(AgentChoice::Provider(ApiProvider::OpenAi))),
            "false"
        );
        assert!(AgentChoice::needs_claude(None));
        assert!(AgentChoice::needs_claude(Some(AgentChoice::Claude)));
        assert!(!AgentChoice::needs_claude(Some(AgentChoice::Bcode)));
        assert!(!AgentChoice::needs_claude(Some(AgentChoice::Provider(
            ApiProvider::OpenAi
        ))));

        let resolve = |choice, present: &[&str]| {
            Backend::resolve(
                choice,
                PathBuf::from("claude"),
                PathBuf::from("bcode"),
                |k| present.contains(&k).then(|| "secret-value".to_owned()),
            )
        };
        assert!(matches!(
            resolve(None, &["ANTHROPIC_API_KEY", "OPENAI_API_KEY"]),
            Ok(Backend::Claude { .. })
        ));
        assert_eq!(
            resolve(None, &["OPENAI_API_KEY"]),
            Ok(Backend::Bcode {
                program: PathBuf::from("bcode"),
                provider: BcodeProvider::Api(ApiProvider::OpenAi),
            })
        );
        assert_eq!(
            resolve(
                Some(AgentChoice::Bcode),
                &["ANTHROPIC_API_KEY", "XAI_API_KEY"]
            ),
            Ok(Backend::Bcode {
                program: PathBuf::from("bcode"),
                provider: BcodeProvider::Api(ApiProvider::Xai),
            })
        );
        assert_eq!(
            resolve(
                Some(AgentChoice::Provider(ApiProvider::OpenRouter)),
                &["ANTHROPIC_API_KEY"]
            ),
            Ok(Backend::Bcode {
                program: PathBuf::from("bcode"),
                provider: BcodeProvider::Api(ApiProvider::OpenRouter),
            })
        );
        assert!(resolve(None, &[]).is_err());
        assert!(resolve(Some(AgentChoice::Bcode), &["ANTHROPIC_API_KEY"]).is_err());
    }

    #[test]
    fn bcode_config_restricts_plugins_tools_and_checkout_context() {
        for writes in [false, true] {
            let text =
                bcode_config_toml(&BcodeProvider::Api(ApiProvider::OpenAi), "gpt-5.4", writes)
                    .expect("toml");
            let doc: toml::Table = toml::from_str(&text).expect("valid toml");
            assert_eq!(doc["plugins"]["default"].as_str(), Some("none"));
            assert_eq!(doc["tools"]["default"].as_str(), Some("none"));
            let tools: Vec<&str> = doc["tools"]["enabled"]
                .as_array()
                .expect("tools")
                .iter()
                .filter_map(toml::Value::as_str)
                .collect();
            assert!(!tools.contains(&"shell.run"));
            assert_eq!(tools.contains(&"filesystem.write"), writes);
            assert_eq!(tools.contains(&"filesystem.edit"), writes);
            assert!(tools.contains(&"filesystem.read"));
            assert_eq!(
                doc["agent"]["build"]["permission"]["external_directory"].as_str(),
                Some("deny")
            );
            assert_eq!(
                doc["agent"]["build"]["permission"]["command"]["*"].as_str(),
                Some("deny")
            );
            assert_eq!(
                doc["system_prompt"]["sections"]["repository_context"].as_bool(),
                Some(false)
            );
            assert_eq!(doc["skills"]["enabled"].as_bool(), Some(false));
            assert_eq!(
                doc["auth"]["profiles"]["github-api"]["map"]["api_key"]["env"].as_str(),
                Some("OPENAI_API_KEY")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn claude_is_given_only_its_allowed_tools_and_sign_ins() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("dir");
        let args_file = dir.path().join("args.txt");
        let env_file = dir.path().join("env.txt");
        let script = dir.path().join("fake-claude");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >{}\nenv >{}\nprintf '{{\"is_error\":false,\"result\":\"ok\",\"total_cost_usd\":0}}'\n",
                args_file.display(),
                env_file.display(),
            ),
        )
        .expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("mode");

        for (writes, expected_tools) in [
            (false, "Read,Grep,Glob"),
            (true, "Read,Grep,Glob,Edit,Write"),
        ] {
            let agents = Agents::claude(script.clone(), None, Duration::from_secs(30), writes);
            assert_eq!(
                agents.run(dir.path(), "hi"),
                Outcome::Done {
                    message: "ok".to_owned(),
                    cost: 0.0
                }
            );
            let args: Vec<String> = std::fs::read_to_string(&args_file)
                .expect("args")
                .lines()
                .map(str::to_owned)
                .collect();
            let pos = args.iter().position(|a| a == "--tools").expect("--tools");
            assert_eq!(args[pos + 1], expected_tools);
            assert!(args.contains(&"--safe-mode".to_owned()));
            assert!(args.contains(&"--strict-mcp-config".to_owned()));
            assert!(args.contains(&"--no-session-persistence".to_owned()));
            assert!(!args.iter().any(|a| a.contains("Bash")));
        }
    }
}
