//! Provider setup commands, which edit the user's configuration file in place.
//!
//! Only the keys a command is about change. When the file selects a context, the model and
//! accounts in effect are that context's, so the command writes there.
//!
//! A command selects a provider plugin. A selected account or pool of another plugin would make
//! every request fail, so the command replaces it by the account it configures.
//!
//! A read-only file, for example from Nix, stays as it is. The choice then goes to Bcode's own
//! state; see [`remember_selection`].

use crate::edit::ConfigDocument;
use crate::startup::StartupSelection;
use crate::{
    AuthConfig, AuthMode, BcodeConfig, ConfigError, ModelConfig, RuntimeAuthProfile,
    RuntimeAuthSubscriptions,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const OPENAI_COMPATIBLE_PLUGIN: &str = "bcode.openai-compatible";
const BEDROCK_PLUGIN: &str = "bcode.bedrock";
const AWS_DEFAULT_CHAIN: &str = "aws_default_chain";

mod state;
pub use state::{SavedInState, remember_selection};

/// What a setup command did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupResult {
    /// The file that holds the choice: the configuration file, or `startup.toml` for a choice
    /// that was saved in state.
    pub path: PathBuf,
    /// One sentence for the user about each account, pool or model profile that was selected,
    /// deselected, or kept in place of the configured account.
    pub selection_notes: Vec<String>,
    /// Set when the configuration file is read-only and the choice was saved in state instead.
    pub saved_in_state: Option<SavedInState>,
}

/// Configure an OpenAI-compatible provider auth profile backed by an `sshenv` vault.
///
/// Edits the file in place; see [`set_openai_compatible_sshenv_auth_method`].
///
/// # Errors
///
/// Returns an error when the config cannot be read, updated, or written.
pub fn set_openai_compatible_sshenv_auth_mode(
    provider: &str,
    profile: String,
    vault: PathBuf,
    model_id: Option<String>,
    mode: AuthMode,
    base_url: Option<&str>,
) -> Result<SetupResult, ConfigError> {
    let method = auth_mode_setting(&mode);
    set_openai_compatible_sshenv_auth_method(OpenAiCompatibleAuthConfigUpdate {
        provider,
        profile,
        vault,
        model_id,
        mode,
        method,
        base_url,
    })
}

/// Options for writing OpenAI-compatible provider configuration after enrollment.
pub struct OpenAiCompatibleAuthConfigUpdate<'a> {
    /// Provider ID registered by the OpenAI-compatible plugin.
    pub provider: &'a str,
    /// Auth profile to configure.
    pub profile: String,
    /// Credential vault path.
    pub vault: PathBuf,
    /// Optional model selection.
    pub model_id: Option<String>,
    /// Provider auth mode.
    pub mode: AuthMode,
    /// Registered auth method ID.
    pub method: &'a str,
    /// Optional provider API base URL.
    pub base_url: Option<&'a str>,
}

/// Configure an OpenAI-compatible provider auth profile with a registered auth method.
///
/// Edits `BCODE_CONFIG`, else `bcode.toml` in [`crate::default_config_dir`], in place: other
/// settings, comments and formatting stay as they are. If the file selects a context, the
/// context's `model` and `auth` are edited.
///
/// # Errors
///
/// * [`ConfigError::NotEditable`] when the file is not valid configuration.
/// * [`ConfigError::ReadOnly`] when the file or its directory cannot be written.
/// * The file changed during the edit, the profile name is not valid in the selected context, or
///   other I/O failed.
pub fn set_openai_compatible_sshenv_auth_method(
    options: OpenAiCompatibleAuthConfigUpdate<'_>,
) -> Result<SetupResult, ConfigError> {
    set_openai_compatible_auth_in(
        crate::writable_config_path(),
        crate::load_runtime_auth_subscriptions(),
        options,
    )
}

fn set_openai_compatible_auth_in(
    path: PathBuf,
    runtime: RuntimeAuthSubscriptions,
    options: OpenAiCompatibleAuthConfigUpdate<'_>,
) -> Result<SetupResult, ConfigError> {
    let OpenAiCompatibleAuthConfigUpdate {
        provider,
        profile,
        vault,
        model_id,
        mode,
        method,
        base_url,
    } = options;
    let mut edit = SetupEdit::read(path, runtime)?;
    let vault = vault.display().to_string();
    let mode_setting = auth_mode_setting(&mode);
    edit.enable_plugin(OPENAI_COMPATIBLE_PLUGIN)?;
    // xAI and other OpenAI-compatibles reuse the same plugin ID + service
    edit.set(&["model", "provider_plugin_id"], OPENAI_COMPATIBLE_PLUGIN)?;
    if let Some(model_id) = &model_id {
        edit.set(&["model", "model_id"], model_id)?;
    }
    // Contexts refuse the `auth.openai` shortcut.
    let shortcut = provider == "openai" && edit.context.is_none();
    if shortcut {
        for (key, value) in [
            ("backend", "sshenv"),
            ("mode", mode_setting),
            ("profile", profile.as_str()),
            ("vault", vault.as_str()),
        ] {
            edit.set(&["auth", "openai", key], value)?;
        }
    }
    let profile_has_account = edit.keep_usable_model_profile(OPENAI_COMPATIBLE_PLUGIN, &profile)?;
    // The shortcut is in effect while nothing is selected, and leaves room for an automatic pool.
    edit.select_account(
        OPENAI_COMPATIBLE_PLUGIN,
        &profile,
        profile_has_account || shortcut,
    )?;

    let account = ["auth", "profiles", profile.as_str()];
    for (key, value) in [
        ("backend", "sshenv"),
        ("provider_id", provider),
        ("owner_plugin_id", OPENAI_COMPATIBLE_PLUGIN),
        ("scheme", method),
    ] {
        edit.set(&[&account[..], &[key]].concat(), value)?;
    }
    let other_mode = match mode {
        AuthMode::ApiKey => AuthMode::ChatGpt,
        AuthMode::ChatGpt => AuthMode::ApiKey,
    };
    for (credential, _) in credential_variables(provider, &other_mode) {
        edit.remove(&[&account[..], &["map", credential]].concat())?;
    }
    for (credential, variable) in credential_variables(provider, &mode) {
        let key = [&account[..], &["map", credential, "env"]].concat();
        edit.set(&key, variable)?;
    }
    for (key, value) in [
        ("provider", provider),
        ("profile", profile.as_str()),
        ("vault", vault.as_str()),
        ("mode", mode_setting),
    ] {
        edit.set(&[&account[..], &["settings", key]].concat(), value)?;
    }
    let base_url_key = [&account[..], &["settings", "base_url"]].concat();
    if let Some(base_url) = base_url {
        edit.set(&base_url_key, base_url)?;
    } else if edit.auth.profiles.get(&profile).is_some_and(|account| {
        let previous = account.provider_id.as_ref();
        let previous = previous.or_else(|| account.settings.get("provider"));
        previous.map(String::as_str) != Some(provider)
    }) {
        // Another provider's endpoint must not receive this provider's credential.
        edit.remove(&base_url_key)?;
    }

    let selected_model = model_id.or_else(|| edit.model.model_id.clone());
    if let Some(model_id) = selected_model
        && !edit.model.profiles.contains_key(&profile)
    {
        let model_profile = ["model", "profiles", profile.as_str()];
        for (key, value) in [
            ("provider_plugin_id", OPENAI_COMPATIBLE_PLUGIN),
            ("model_id", model_id.as_str()),
            ("auth_profile", profile.as_str()),
        ] {
            edit.set(&[&model_profile[..], &[key]].concat(), value)?;
        }
    }
    edit.apply(OPENAI_COMPATIBLE_PLUGIN, &profile)
}

/// Credentials of an auth mode, with the environment variable each is mapped to.
fn credential_variables(provider: &str, mode: &AuthMode) -> Vec<(&'static str, &'static str)> {
    match mode {
        AuthMode::ApiKey => vec![(
            "api_key",
            match provider {
                "xai" | "grok" => "BCODE_XAI_API_KEY",
                _ => "BCODE_OPENAI_API_KEY",
            },
        )],
        AuthMode::ChatGpt => vec![
            ("access_token", "BCODE_OPENAI_CODEX_ACCESS_TOKEN"),
            ("refresh_token", "BCODE_OPENAI_CODEX_REFRESH_TOKEN"),
            ("id_token", "BCODE_OPENAI_CODEX_ID_TOKEN"),
            ("expires_at", "BCODE_OPENAI_CODEX_EXPIRES_AT"),
            ("account_id", "BCODE_OPENAI_CODEX_ACCOUNT_ID"),
        ],
    }
}

const fn auth_mode_setting(mode: &AuthMode) -> &'static str {
    match mode {
        AuthMode::ApiKey => "api_key",
        AuthMode::ChatGpt => "chatgpt",
    }
}

/// Configure and select a Bedrock model profile using AWS's default credential chain.
///
/// Options that are not given keep their value in an existing profile. Edits the file in place;
/// see [`set_openai_compatible_sshenv_auth_method`]. When the file is read-only, the account is
/// saved in the runtime account registry and the choice with [`remember_selection`]. Options that
/// are not given then keep the values that were saved there for the same account.
///
/// # Errors
///
/// * The config cannot be read or updated, or neither the config nor the state can be written.
/// * The config is read-only and declares the account with another AWS profile.
pub fn set_bedrock_model_profile(
    profile: &str,
    model_id: &str,
    aws_profile: Option<&str>,
    region: Option<&str>,
    endpoint_url: Option<&str>,
    model_ids: &[String],
) -> Result<SetupResult, ConfigError> {
    let result = set_bedrock_model_profile_in(
        crate::writable_config_path(),
        crate::load_runtime_auth_subscriptions(),
        profile,
        model_id,
        aws_profile,
        region,
        endpoint_url,
        model_ids,
    );
    if !matches!(result, Err(ConfigError::ReadOnly { .. })) {
        return result;
    }
    let account_name = format!("{profile}-aws");
    if let Some(aws_profile) = aws_profile {
        check_declared_aws_profile(&crate::load_config()?, &account_name, aws_profile)?;
    }
    let registered = crate::try_load_runtime_auth_subscriptions()?
        .profiles
        .remove(&account_name)
        .filter(|account| account.owner_plugin_id == BEDROCK_PLUGIN);
    let previous = crate::startup::load_to_replace()?
        .filter(|choice| {
            choice.provider_plugin_id == BEDROCK_PLUGIN
                && choice.auth_profile.as_ref() == Some(&account_name)
        })
        .unwrap_or_else(|| StartupSelection::new(BEDROCK_PLUGIN, model_id));
    // The provider offers the selected model anyway, and older versions read a choice without
    // settings.
    let kept = |key: &str| previous.settings.get(key).cloned();
    let models = if model_ids.is_empty() {
        kept("models")
    } else {
        let others = model_ids.iter().any(|id| id != model_id);
        others.then(|| model_ids.join(","))
    };
    let settings = [
        (
            "region",
            region.map(str::to_owned).or_else(|| kept("region")),
        ),
        (
            "endpoint_url",
            endpoint_url
                .map(str::to_owned)
                .or_else(|| kept("endpoint_url")),
        ),
        ("models", models),
    ]
    .into_iter()
    .filter_map(|(key, value)| Some((key.to_owned(), value?)))
    .collect();
    let account = RuntimeAuthProfile {
        provider_id: "bedrock".to_owned(),
        owner_plugin_id: BEDROCK_PLUGIN.to_owned(),
        backend: AWS_DEFAULT_CHAIN.to_owned(),
        scheme: AWS_DEFAULT_CHAIN.to_owned(),
        // The AWS chain keeps its own credentials; this names an AWS profile.
        storage_profile: aws_profile.map_or_else(
            || registered.map_or_default(|account| account.storage_profile),
            str::to_owned,
        ),
        vault: PathBuf::new(),
        map: BTreeMap::new(),
        device_seal: None,
    };
    let selection = StartupSelection {
        auth_profile: Some(account_name),
        settings,
        ..StartupSelection::new(BEDROCK_PLUGIN, model_id)
    };
    state::remember_with_account(&selection, account)
}

/// Refuse another AWS profile than the one that a read-only configuration declares for `account`:
/// the declaration would win, and requests would go to an AWS account that was not asked for.
fn check_declared_aws_profile(
    config: &BcodeConfig,
    account: &str,
    aws_profile: &str,
) -> Result<(), ConfigError> {
    let Some(declared) = config.auth.profiles.get(account) else {
        return Ok(());
    };
    // In a vault account `profile` names the vault entry.
    let key = if declared.backend == "sshenv" {
        "aws_profile"
    } else {
        "profile"
    };
    let current = declared.settings.get(key).map(String::as_str);
    if config.active_context.is_some() || current == Some(aws_profile) {
        return Ok(());
    }
    let mut lines = ConfigDocument::empty();
    lines.set_str(&["auth", "profiles", account, "settings", key], aws_profile)?;
    Err(ConfigError::Composition {
        message: format!(
            "Your configuration is read-only and declares account '{account}' with {}, which wins over '{aws_profile}'. Nothing was saved. Choose another --profile, or change these lines in your configuration:\n{}",
            current.map_or_else(
                || "no AWS profile".to_owned(),
                |current| format!("the AWS profile '{current}'")
            ),
            lines.render()
        ),
    })
}

#[allow(clippy::too_many_arguments)]
fn set_bedrock_model_profile_in(
    path: PathBuf,
    runtime: RuntimeAuthSubscriptions,
    profile: &str,
    model_id: &str,
    aws_profile: Option<&str>,
    region: Option<&str>,
    endpoint_url: Option<&str>,
    model_ids: &[String],
) -> Result<SetupResult, ConfigError> {
    let mut edit = SetupEdit::read(path, runtime)?;
    let auth_profile = format!("{profile}-aws");
    let models = (!model_ids.is_empty()).then(|| model_ids.join(","));
    edit.enable_plugin(BEDROCK_PLUGIN)?;
    edit.set(&["model", "profile"], profile)?;
    edit.set(&["model", "provider_plugin_id"], BEDROCK_PLUGIN)?;
    edit.set(&["model", "model_id"], model_id)?;
    // The model profile below names its account, but a pool selected here would still apply to it.
    edit.select_account(BEDROCK_PLUGIN, &auth_profile, true)?;

    let model_profile = ["model", "profiles", profile];
    for (key, value) in [
        ("provider_plugin_id", BEDROCK_PLUGIN),
        ("model_id", model_id),
        ("auth_profile", &auth_profile),
    ] {
        edit.set(&[&model_profile[..], &[key]].concat(), value)?;
    }
    // A pool would take precedence over the account set above.
    edit.remove(&[&model_profile[..], &["auth_pool"]].concat())?;
    for (key, value) in [
        ("region", region),
        ("endpoint_url", endpoint_url),
        ("models", models.as_deref()),
    ] {
        if let Some(value) = value {
            edit.set(&[&model_profile[..], &["settings", key]].concat(), value)?;
        }
    }

    let account = ["auth", "profiles", auth_profile.as_str()];
    for key in ["backend", "scheme"] {
        edit.set(&[&account[..], &[key]].concat(), AWS_DEFAULT_CHAIN)?;
    }
    let owner = edit.auth.profiles.get(&auth_profile);
    if owner.is_some_and(|account| account.owner_plugin_id.is_some()) {
        edit.set(
            &[&account[..], &["owner_plugin_id"]].concat(),
            BEDROCK_PLUGIN,
        )?;
    }
    for (key, value) in [("profile", aws_profile), ("region", region)] {
        if let Some(value) = value {
            edit.set(&[&account[..], &["settings", key]].concat(), value)?;
        }
    }
    edit.apply(BEDROCK_PLUGIN, &auth_profile)
}

/// An in-place edit of the user's file together with what the file configures so far.
struct SetupEdit {
    document: ConfigDocument,
    /// Context the file selects, whose `model` and `auth` are edited.
    context: Option<String>,
    /// Model settings in effect, with context-local names.
    model: ModelConfig,
    /// Accounts in effect, with context-local names.
    auth: AuthConfig,
    enabled_plugins: Vec<String>,
    /// Everything the file configures, with the qualified names of a selected context.
    config: BcodeConfig,
    runtime: RuntimeAuthSubscriptions,
    selection_notes: Vec<String>,
}

impl SetupEdit {
    fn read(path: PathBuf, runtime: RuntimeAuthSubscriptions) -> Result<Self, ConfigError> {
        let document = ConfigDocument::read(path)?;
        let config = resolve(document.original(), document.path())?;
        let context = config.active_context.clone();
        let local = context
            .as_ref()
            .and_then(|context| config.contexts.as_ref()?.entries.get(context));
        let (model, auth) = local.map_or((&config.model, &config.auth), |local| {
            (&local.model, &local.auth)
        });
        Ok(Self {
            document,
            context,
            model: model.clone(),
            auth: auth.clone(),
            enabled_plugins: config.plugins.enabled.iter().cloned().collect(),
            config,
            runtime,
            selection_notes: Vec::new(),
        })
    }

    fn set(&mut self, keys: &[&str], value: &str) -> Result<(), ConfigError> {
        self.document
            .set_str(&scoped(self.context.as_deref(), keys), value)
    }

    fn remove(&mut self, keys: &[&str]) -> Result<(), ConfigError> {
        self.document.remove(&scoped(self.context.as_deref(), keys))
    }

    fn enable_plugin(&mut self, plugin_id: &str) -> Result<(), ConfigError> {
        if self.enabled_plugins.iter().any(|id| id == plugin_id) {
            return Ok(());
        }
        let keys = ["plugins", "enabled"];
        if self.document.contains(&keys) {
            return self.document.push_str(&keys, plugin_id);
        }
        // A list in the file replaces one from a composition profile, so keep its members.
        self.enabled_plugins.push(plugin_id.to_owned());
        self.document
            .set(&keys, &toml::Value::from(self.enabled_plugins.clone()))
    }

    /// Select `account` unless the selected account or pool belongs to `plugin`, and deselect
    /// those that do not. With `optional`, a file that selects nothing here stays like that.
    fn select_account(
        &mut self,
        plugin: &str,
        account: &str,
        optional: bool,
    ) -> Result<(), ConfigError> {
        let foreign = self.foreign(&self.config, plugin, account)?;
        let model = self.model.clone();
        let selects = model.auth_pool.is_some() || model.external_auth_binding.is_some();
        let mut kept = optional && !selects;
        if let Some(pool) = &model.auth_pool {
            if foreign.pool {
                self.remove(&["model", "auth_pool"])?;
                self.selection_notes.push(format!(
                    "Account pool '{pool}' is not usable with {plugin} and is no longer selected."
                ));
            } else {
                kept = true;
                self.selection_notes
                    .push(format!("Account pool '{pool}' stays selected."));
            }
        }
        if model.external_auth_binding.is_some() {
            if foreign.external_binding {
                self.remove(&["model", "external_auth_binding"])?;
                self.selection_notes.push(format!(
                    "The external account is not usable with {plugin} and is no longer selected."
                ));
            } else {
                kept = true;
                self.selection_notes
                    .push("The external account stays selected.".to_owned());
            }
        }
        match &model.auth_profile {
            Some(selected) if foreign.account => {
                self.set(&["model", "auth_profile"], account)?;
                self.selection_notes.push(format!(
                    "Account '{account}' is selected instead of '{selected}', which is not usable with {plugin}."
                ));
            }
            Some(selected) if selected != account => self
                .selection_notes
                .push(format!("Account '{selected}' stays selected.")),
            None if !kept => {
                self.set(&["model", "auth_profile"], account)?;
                self.selection_notes
                    .push(format!("Account '{account}' is selected."));
            }
            _ => {}
        }
        Ok(())
    }

    /// Deselect a model profile that would keep another plugin, or its account, in effect.
    ///
    /// Returns whether a profile stays selected that names its own account or pool.
    fn keep_usable_model_profile(
        &mut self,
        plugin: &str,
        account: &str,
    ) -> Result<bool, ConfigError> {
        let Some(name) = self.model.profile.clone() else {
            return Ok(false);
        };
        if self.foreign(&self.config, plugin, account)?.model_profile {
            self.remove(&["model", "profile"])?;
            self.selection_notes.push(format!(
                "Model profile '{name}' is not usable with {plugin} and is no longer selected."
            ));
            return Ok(false);
        }
        self.selection_notes
            .push(format!("Model profile '{name}' stays selected."));
        Ok(self
            .model
            .profiles
            .get(&name)
            .is_some_and(|profile| profile.auth_profile.is_some() || profile.auth_pool.is_some()))
    }

    /// Which selections in `config` cannot be used with `plugin`. `account` is the one the command
    /// configures for the plugin.
    fn foreign(
        &self,
        config: &BcodeConfig,
        plugin: &str,
        account: &str,
    ) -> Result<Foreign, ConfigError> {
        let account = match &self.context {
            Some(context) => crate::contexts::qualify(context, account)?,
            None => account.to_owned(),
        };
        let none = RuntimeAuthSubscriptions::default();
        let ownership = Ownership {
            plugin,
            account: &account,
            config,
            // Contexts never use accounts from outside the file.
            runtime: if self.context.is_some() {
                &none
            } else {
                &self.runtime
            },
            plugin_was_selected: self.config.model.provider_plugin_id.as_deref() == Some(plugin),
        };
        let model = &config.model;
        let foreign_pool = |pool: &String| !ownership.has_pool(pool);
        let pool = model.auth_pool.as_ref().is_some_and(foreign_pool);
        let kept_pool = model.auth_pool.as_deref().filter(|_| !pool);
        Ok(Foreign {
            account: (model.auth_profile.as_ref())
                .is_some_and(|name| !ownership.has_account(name, kept_pool)),
            pool,
            external_binding: model.external_auth_binding.is_some()
                && !ownership.plugin_was_selected,
            model_profile: model.profile.as_ref().is_some_and(|name| {
                model.profiles.get(name).is_none_or(|profile| {
                    let own_pool = profile.auth_pool.as_deref();
                    profile.provider_plugin_id != plugin
                        || profile.auth_pool.as_ref().is_some_and(foreign_pool)
                        || (profile.auth_profile.as_ref())
                            .is_some_and(|name| !ownership.has_account(name, own_pool))
                })
            }),
        })
    }

    fn apply(self, plugin: &str, account: &str) -> Result<SetupResult, ConfigError> {
        if self.document.render() != self.document.original() {
            // Say this first: what follows is advice about changing the file.
            crate::edit::check_writable(self.document.path())?;
        }
        let not_editable = |reason: &str| ConfigError::NotEditable {
            path: self.document.path().to_owned(),
            reason: reason.to_owned(),
        };
        let config = resolve(&self.document.render(), self.document.path()).map_err(|error| {
            // The file was valid before, so this is about the requested values.
            match error {
                ConfigError::NotEditable { .. } => {
                    not_editable("the requested settings do not fit its other settings")
                }
                error => error,
            }
        })?;
        if self.foreign(&config, plugin, account)? != Foreign::default() {
            // A removed key can still have a value in the active composition profile.
            return Err(not_editable(
                "its composition profile selects an account, account pool or model profile of another provider; remove that selection there first",
            ));
        }
        Ok(SetupResult {
            path: self.document.into_edit().apply()?,
            selection_notes: self.selection_notes,
            saved_in_state: None,
        })
    }
}

/// Selections that belong to another provider plugin.
#[derive(Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
struct Foreign {
    account: bool,
    pool: bool,
    external_binding: bool,
    model_profile: bool,
}

/// What a provider plugin may use. This is as strict as the check before each request.
struct Ownership<'a> {
    plugin: &'a str,
    /// The account the command configures, whatever it was before.
    account: &'a str,
    config: &'a BcodeConfig,
    runtime: &'a RuntimeAuthSubscriptions,
    /// Whether the file selected the plugin before the command.
    plugin_was_selected: bool,
}

impl Ownership<'_> {
    /// `pool` is the pool selected together with the account.
    fn has_account(&self, name: &str, pool: Option<&str>) -> bool {
        if name == self.account {
            return true;
        }
        if let Some(declared) = self.config.auth.profiles.get(name) {
            // Older files name no owner. Such an account belongs to the plugin it was used with.
            return declared
                .owner_plugin_id
                .as_ref()
                .map_or(self.plugin_was_selected, |owner| owner == self.plugin);
        }
        if let Some(registered) = self.runtime.profiles.get(name) {
            return registered.owner_plugin_id == self.plugin;
        }
        pool.and_then(|pool| self.runtime.pools.get(pool))
            .and_then(|pool| {
                pool.profiles
                    .iter()
                    .find(|member| member.auth_profile == name)
            })
            .is_some_and(|member| member.owner_plugin_id.as_deref() == Some(self.plugin))
    }

    fn has_pool(&self, name: &str) -> bool {
        let declared = self.config.auth.pools.get(name);
        let runtime = self.runtime.pools.get(name);
        let mut owners = [
            declared.and_then(|pool| pool.provider_plugin_id.as_ref()),
            runtime.and_then(|pool| pool.provider_plugin_id.as_ref()),
            runtime.and_then(|pool| pool.owner_plugin_id.as_ref()),
        ]
        .into_iter()
        .flatten();
        let order = crate::effective_auth_pool_order(self.config, self.runtime, name, None);
        owners.all(|owner| owner == self.plugin)
            && order.degraded_reason.is_none()
            && !order.profiles.is_empty()
            && order
                .profiles
                .iter()
                .all(|member| self.has_account(member, Some(name)))
    }
}

/// Where a `model` or `auth` key lives in the file.
fn scoped<'a>(context: Option<&'a str>, keys: &[&'a str]) -> Vec<&'a str> {
    let mut scoped = context.map_or_else(Vec::new, |context| vec!["contexts", "entries", context]);
    scoped.extend(keys);
    scoped
}

/// Load the text as the only configuration file.
pub fn resolve(text: &str, path: &Path) -> Result<BcodeConfig, ConfigError> {
    let load = || {
        let mut raw = crate::parse_raw_toml_config(text, "configuration")?;
        crate::shared_pools::expand(&mut raw, path)?;
        let (resolved, _) = crate::resolve_composed_config_value(&raw)?;
        crate::validate_config_value(resolved, "configuration")
    };
    // Load errors can quote values from the file, which may be credentials.
    load().map_err(|_| ConfigError::NotEditable {
        path: path.to_owned(),
        reason: "it is not a valid Bcode configuration".to_owned(),
    })
}

#[cfg(test)]
mod tests;
