//! The sign-ins that Claude Code can use, and starting it with the one that Bcode chose.
//!
//! Claude Code keeps its conversations as files, whoever pays for them, so a conversation goes on in a
//! new process with another sign-in. What the user's settings say goes over the environment of a
//! process, so a key that Bcode keeps is given in a settings file of its own (`--settings`), which
//! goes over both. The file is readable by the user only and is deleted with the process.
//!
//! An instance with a plan of its operator ([`crate::sign_ins`]) lists none, so the host leaves it alone.
use crate::{ClaudeCodePlugin, PLUGIN_ID, environment, sign_ins::Accounts};
use bcode_claude_code::{BillingRoute, LaunchOptions};
use bcode_harness_models::{
    HarnessAuthCustody, HarnessFailure, HarnessInstance, HarnessSignIn, HarnessSignInEnd,
    HarnessSignInsRequest, HarnessUseSignInRequest, OWN_SIGN_IN, sign_ins_contract::v1,
};
use bcode_plugin_sdk::{SensitiveCredential, definition::product_invocation};
use bmux_plugin_sdk::author::{self, Call};
use serde_json::{Map, Value, json};
use std::{future::ready, io::Write as _, path::Path};

/// The method by which an API key is added.
pub const API_KEY: &str = "api_key";
/// The method by which a token of `claude setup-token` is added.
pub const SETUP_TOKEN: &str = "setup_token";
const API_KEY_VARIABLE: &str = "ANTHROPIC_API_KEY";
const TOKEN_VARIABLE: &str = "CLAUDE_CODE_OAUTH_TOKEN";
const BASE_URL: &str = "ANTHROPIC_BASE_URL";
const ANTHROPIC: &str = "https://api.anthropic.com";
/// Without a value these count as not set. They are named also when no settings are found, as Claude
/// Code reads more settings than these.
const REPLACED: [&str; 3] = [API_KEY_VARIABLE, "ANTHROPIC_AUTH_TOKEN", TOKEN_VARIABLE];
/// Begins the names of the settings files. The process that wrote one follows.
const FILE_PREFIX: &str = "bcode-claude-sign-in-";

/// How a kept sign-in is given to Claude Code.
struct Method {
    id: &'static str,
    title: &'static str,
    costs: bool,
    credential_id: &'static str,
    variable: &'static str,
}

const METHODS: [Method; 2] = [
    Method {
        id: API_KEY,
        title: "API credit",
        costs: true,
        credential_id: API_KEY,
        variable: API_KEY_VARIABLE,
    },
    Method {
        id: SETUP_TOKEN,
        title: "Claude subscription",
        costs: false,
        credential_id: SETUP_TOKEN,
        variable: TOKEN_VARIABLE,
    },
];

/// How sign-ins are added to those that Bcode keeps.
pub fn auth_methods() -> Vec<bcode_provider_auth_models::AuthMethodContribution> {
    use bcode_provider_auth_models::{
        AuthMethodContribution, AuthSecretField, AuthSecretValidation,
    };
    let method = |id: &str, name: &str, prompt: &str, variable: &str, validation| {
        AuthMethodContribution::SecretFields {
            method_id: id.to_owned(),
            display_name: name.to_owned(),
            fields: vec![AuthSecretField {
                credential_id: id.to_owned(),
                storage_key: variable.to_owned(),
                prompt: prompt.to_owned(),
                optional: false,
                validation,
                discovery_sources: Vec::new(),
                invocation_env: Vec::new(),
            }],
            supports_verification: false,
            supports_revocation: false,
        }
    };
    let (key, token) = ("Anthropic API key", "Token of `claude setup-token`");
    let whole_token = AuthSecretValidation {
        min_bytes: Some(bcode_claude_code::SETUP_TOKEN_LENGTH),
        max_bytes: None,
        required_prefix: Some(bcode_claude_code::SETUP_TOKEN_PREFIX.to_owned()),
    };
    vec![
        method(
            API_KEY,
            key,
            key,
            API_KEY_VARIABLE,
            AuthSecretValidation::default(),
        ),
        method(
            SETUP_TOKEN,
            "Claude subscription",
            token,
            TOKEN_VARIABLE,
            whole_token,
        ),
    ]
}

/// The API credit that an auth broker gives this computer, beside what Claude Code signs in with itself.
pub const BROKER: &str = "broker";
/// Below Bcode's configuration directory, the directory with the settings for that. They are those that
/// `bcode auth-broker connect --claude` writes, and hold no credential.
pub const BROKER_SETTINGS: &str = "claude-code/broker";

/// What Claude Code gets its short-lived tokens of the broker with.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Broker {
    helper: String,
    address: String,
}

impl Broker {
    /// `None` when nothing is there, or not what the broker's own command writes.
    fn read(directory: &Path) -> Option<Self> {
        let settings = std::fs::read(directory.join(BROKER_SETTINGS).join("settings.json")).ok()?;
        let settings = serde_json::from_slice::<Value>(&settings).ok()?;
        let text = |value: &Value| {
            (value.as_str())
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        };
        Some(Self {
            helper: text(&settings["apiKeyHelper"])?,
            address: text(&settings["env"][BASE_URL])?,
        })
    }
}

/// Whether an auth broker gives this computer API credit for Claude Code.
#[cfg(test)]
pub fn has_broker(directory: &Path) -> bool {
    Broker::read(directory).is_some()
}

/// What Bcode gives to a process, in place of Claude Code's own sign-in.
enum Given {
    Kept(&'static Method, SensitiveCredential),
    Broker(Broker),
}

fn method(id: &str) -> Option<&'static Method> {
    METHODS.iter().find(|method| method.id == id)
}

/// The sign-in of the next process of a session.
pub struct Next {
    pub generation: u64,
    /// Absent for Claude Code's own.
    given: Option<Given>,
    /// What to tell in the conversation.
    pub note: Option<String>,
}

impl Next {
    /// Whether it is another one than Claude Code's own.
    pub const fn is_given(&self) -> bool {
        self.given.is_some()
    }

    /// Start the process of `options` with this sign-in. The file has to stay as long as the process
    /// runs.
    ///
    /// # Errors
    /// Fails when the settings cannot be written. The process must not start then, as it would use
    /// another sign-in.
    pub fn apply(
        &self,
        options: &mut LaunchOptions,
    ) -> Result<Option<tempfile::TempPath>, HarnessFailure> {
        let Some(given) = &self.given else {
            return Ok(None);
        };
        let mut variables = Map::new();
        for name in REPLACED {
            variables.insert(name.to_owned(), json!(""));
        }
        for settings in all_settings(&options.config_directory, &options.cwd) {
            for name in (settings["env"].as_object().into_iter()).flat_map(Map::keys) {
                if name == BASE_URL {
                    variables.insert(name.clone(), json!(ANTHROPIC));
                } else if environment::is_sign_in(name) {
                    variables.insert(name.clone(), json!(""));
                }
            }
        }
        // Nothing of the daemon's own sign-in reaches the process.
        (options.environment.0).retain(|name, _| !environment::is_sign_in(name));
        let mut helper = "";
        options.billing_route = BillingRoute::NativeAccount;
        match given {
            Given::Kept(method, credential) => {
                let secret = credential.expose();
                variables.insert(method.variable.to_owned(), json!(secret));
                (options.environment.0).insert(method.variable.to_owned(), secret.to_owned());
                options.billing_route = if method.costs {
                    BillingRoute::ApiKey
                } else {
                    BillingRoute::SubscriptionToken
                };
            }
            Given::Broker(broker) => {
                helper = &broker.helper;
                variables.insert(BASE_URL.to_owned(), json!(broker.address));
            }
        }
        let settings = json!({ "apiKeyHelper": helper, "env": variables });
        let mut file = tempfile::Builder::new()
            .prefix(&format!("{FILE_PREFIX}{}-", std::process::id()))
            .suffix(".json")
            .tempfile()
            .map_err(|_| HarnessFailure::Unavailable)?;
        file.write_all(settings.to_string().as_bytes())
            .and_then(|()| file.flush())
            .map_err(|_| HarnessFailure::Unavailable)?;
        let file = file.into_temp_path();
        options.settings_file = Some(file.to_path_buf());
        Ok(Some(file))
    }
}

/// The settings that Claude Code reads for a conversation in `cwd`, as far as they can be read.
fn all_settings(config_directory: &Path, cwd: &Path) -> Vec<Value> {
    [
        config_directory.join("settings.json"),
        cwd.join(".claude/settings.json"),
        cwd.join(".claude/settings.local.json"),
    ]
    .iter()
    .filter_map(|path| serde_json::from_slice(&std::fs::read(path).ok()?).ok())
    .collect()
}

/// Whether Claude Code's own sign-in is paid by use: an API key, a key helper as of an auth broker, or
/// a cloud provider. Only the names of what is set are looked at.
fn own_costs(config_directory: &Path, uses_environment: bool) -> bool {
    let pays = |name: &str| {
        name.starts_with("CLAUDE_CODE_USE_")
            || matches!(name, API_KEY_VARIABLE | "ANTHROPIC_AUTH_TOKEN")
    };
    let is_set = |value: &Value| value.as_str().is_some_and(|value| !value.trim().is_empty());
    let in_settings = serde_json::from_slice::<Value>(
        &std::fs::read(config_directory.join("settings.json")).unwrap_or_default(),
    )
    .is_ok_and(|settings| {
        is_set(&settings["apiKeyHelper"])
            || (settings["env"].as_object())
                .is_some_and(|env| env.iter().any(|(name, value)| pays(name) && is_set(value)))
    });
    in_settings
        || environment::launch(uses_environment)
            .iter()
            .any(|(name, value)| pays(name) && !value.trim().is_empty())
}

fn own(instance: &HarnessInstance, uses_environment: bool) -> HarnessSignIn {
    let costs = instance.auth.custody == HarnessAuthCustody::VaultManaged
        || own_costs(Path::new(&instance.config_namespace), uses_environment);
    HarnessSignIn {
        name: OWN_SIGN_IN.to_owned(),
        title: if costs {
            "Claude Code's own API credit"
        } else {
            "Claude Code's own subscription"
        }
        .to_owned(),
        costs,
    }
}

/// Why the sign-in cannot be used any more, when `reply` is what Claude Code says of an error with that
/// meaning. These are what it says of the answers in
/// <https://platform.claude.com/docs/en/api/errors>, as seen with 2.1.358. See also
/// [`crate::broker_offers`].
pub fn end(reply: &Value) -> Option<HarnessSignInEnd> {
    let text = |name: &str| reply[name].as_str().unwrap_or_default();
    let message = (reply["api_error_params"]["server_message"].as_str()).unwrap_or_default();
    let is_spending_limit = matches!(
        text("api_error_code"),
        "enforced_spend_limit_reached" | "contract_spend_limit_reached"
    ) || [
        "You have reached your specified API usage limits",
        "You have reached your specified workspace API usage limits",
    ]
    .iter()
    .any(|begins| message.starts_with(begins));
    if is_spending_limit {
        Some(HarnessSignInEnd::SpendingLimit)
    } else if text("error") == "billing_error" || text("api_error_type") == "billing_error" {
        Some(HarnessSignInEnd::NoCredit)
    } else if text("error") == "authentication_failed"
        || text("api_error") == "org_disabled_credential"
    {
        Some(HarnessSignInEnd::Refused)
    } else {
        None
    }
}

/// Delete the settings files of processes that ended without doing so.
#[cfg(target_os = "linux")]
fn delete_abandoned() {
    let Ok(files) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for file in files.flatten() {
        let name = file.file_name();
        let writer = (name.to_str())
            .and_then(|name| name.strip_prefix(FILE_PREFIX)?.split_once('-'))
            .and_then(|(process, _)| process.parse::<u32>().ok());
        if writer.is_some_and(|process| !Path::new(&format!("/proc/{process}")).exists()) {
            let _ = std::fs::remove_file(file.path());
        }
    }
}

#[cfg(not(target_os = "linux"))]
const fn delete_abandoned() {}

/// The sign-ins of the instance that `request` names.
fn all(cx: &Call, request: &HarnessSignInsRequest) -> author::Result<Vec<HarnessSignIn>> {
    let context = product_invocation(cx)?;
    let config = crate::configuration(&context)?;
    // One thing chooses: the plan of an operator decides alone for its instance, also a broken one.
    // An instance that the user registered may not be in this configuration: it has the defaults.
    let plan = match config.instances.get(&request.instance.instance_id) {
        Some(selected) => Accounts::plan(selected, &request.instance),
        None if config.environment_sign_in => Accounts::environment_plan(&request.instance),
        None => Ok(None),
    };
    if !matches!(plan, Ok(None)) {
        return Ok(Vec::new());
    }
    let kept = request.kept.iter().filter_map(|kept| {
        let method = method(&kept.method)?;
        Some(HarnessSignIn {
            name: kept.name.clone(),
            title: method.title.to_owned(),
            costs: method.costs,
        })
    });
    let broker = Broker::read(&bcode_config::default_config_dir()).map(|_| HarnessSignIn {
        name: BROKER.to_owned(),
        title: "API credit of your auth broker".to_owned(),
        costs: true,
    });
    let kept = kept.filter(|kept| broker.is_none() || kept.name != BROKER);
    Ok(
        std::iter::once(own(&request.instance, config.environment_sign_in))
            .chain(kept)
            .chain(broker.clone())
            .collect(),
    )
}

impl v1::HarnessSignIns for ClaudeCodePlugin {
    fn list(
        &self,
        cx: &Call,
        request: HarnessSignInsRequest,
    ) -> impl Future<Output = author::Result<Vec<HarnessSignIn>>> + Send {
        ready(all(cx, &request))
    }

    async fn use_next(&self, cx: &Call, request: HarnessUseSignInRequest) -> author::Result<bool> {
        if request.validate().is_err() || request.instance.plugin_id != PLUGIN_ID {
            return Err(author::Error::service(
                "invalid_request",
                "Incompatible sign-in request",
            ));
        }
        let context = product_invocation(cx)?;
        let given = match &request.kept {
            None if request.name == OWN_SIGN_IN => None,
            None if request.name == BROKER => {
                let Some(broker) = Broker::read(&bcode_config::default_config_dir()) else {
                    return Ok(false);
                };
                delete_abandoned();
                Some(Given::Broker(broker))
            }
            None => return Ok(false),
            Some(kept) => {
                let Some(method) = method(&kept.method) else {
                    return Ok(false);
                };
                let selection = bcode_plugin_sdk::PluginCredentialSelection {
                    instance_id: request.instance.instance_id.clone(),
                    provider_id: request.instance.auth.provider_id.clone(),
                    profile: request.name.clone(),
                    credential_namespace: kept.credential_namespace.clone(),
                    custody: HarnessAuthCustody::VaultManaged,
                    credential_id: method.credential_id.to_owned(),
                };
                let Ok(credential) = context.host.credential(&selection).await else {
                    tracing::warn!("a sign-in that Bcode keeps for Claude Code cannot be read");
                    return Ok(false);
                };
                delete_abandoned();
                Some(Given::Kept(method, credential))
            }
        };
        let next = Next {
            generation: request.generation,
            given,
            note: request.note,
        };
        let session = request.session_id;
        self.on_state(move |mut state| async move {
            state.next_sign_ins.insert(session, next);
            Ok(true)
        })
        .await?
    }
}

#[cfg(test)]
#[path = "host_sign_ins_tests.rs"]
mod tests;
