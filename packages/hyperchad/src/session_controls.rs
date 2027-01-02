//! Shared daemon discovery and execution for web session controls and slash commands.
//!
//! Both the HTML frontend and the browser terminal frontend use this module so they offer the
//! same daemon-backed models, agents, reasoning efforts, compaction, renaming, and commands,
//! through the same application operations as the terminal.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use bcode_client::{BcodeClient, ClientError};
use bcode_command::application::{
    CommandApplication as _, CommandInvocationOutcome, CommandInvocationRequest,
};
use bcode_command::arguments::RAW_ARGUMENTS;
use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandInvocationContext,
    InvokeCommandRequest,
};
use bcode_model::{
    ModelAvailabilityStatus, ModelList, ModelVisibility, SessionModelStatus,
    ordered_reasoning_effort_values,
};
use bcode_session_models::SessionId;
use bcode_session_view::execute_session_view_action;
use bcode_session_view_models::controls::{
    AgentChoiceView, BrowserCommandResult, EffortChoiceView, MAX_COMMAND_INPUT_BYTES,
    MAX_CONTROL_CHOICES, ModelChoiceView, SessionControlsCatalog, UnavailableChoiceSource,
    WebCommandChoiceView, WebCommandSource, is_terminal_only_command, normalize_session_name,
    parse_slash_command_name, terminal_only_command_reason,
};
use bcode_session_view_models::{SessionViewAction, SessionViewActionOutcome, SessionViewSnapshot};
use bcode_skill_models::SkillId;

/// Bounded lifetime of cached controls catalogs between state changes.
const CONTROLS_CACHE_TTL: Duration = Duration::from_secs(1);
const MAX_CACHED_CONTROL_SESSIONS: usize = 16;

/// Outcome of classifying and executing a typed slash line in a web session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebSlashExecution {
    /// Recognized command executed (successfully or with a command-level error).
    Executed(BrowserCommandResult),
    /// Recognized command that requires the terminal; never sent to the model.
    NeedsTerminal(String),
    /// Text starts with `/` but does not match any known command; send only if confirmed.
    Unknown {
        /// Leading token including `/`, e.g. `/foo`.
        command: String,
    },
}

/// Fingerprint of snapshot fields that invalidate cached control catalogs immediately.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ControlsFingerprint {
    provider_plugin_id: Option<String>,
    requested_model_id: Option<String>,
    effective_model_id: Option<String>,
    account_reference: Option<String>,
    external_auth_binding: Option<String>,
    reasoning_effort: Option<String>,
    reasoning_summary: Option<String>,
    agent_id: Option<String>,
    active_turn: bool,
    managed: bool,
    active_skills: BTreeSet<String>,
}

impl ControlsFingerprint {
    fn of(snapshot: &SessionViewSnapshot) -> Self {
        Self {
            provider_plugin_id: snapshot.runtime.provider_plugin_id.clone(),
            requested_model_id: snapshot.runtime.requested_model_id.clone(),
            effective_model_id: snapshot.runtime.effective_model_id.clone(),
            account_reference: snapshot.runtime.account_reference.clone(),
            external_auth_binding: snapshot.runtime.external_auth_binding.clone(),
            reasoning_effort: snapshot.runtime.reasoning_effort.clone(),
            reasoning_summary: snapshot.runtime.reasoning_summary.clone(),
            agent_id: snapshot.runtime.agent_id.clone(),
            active_turn: snapshot.runtime.active_turn_id.is_some(),
            managed: snapshot.runtime.managed_model.is_some(),
            active_skills: snapshot.active_skills.clone(),
        }
    }
}

struct CachedControls {
    fingerprint: ControlsFingerprint,
    fetched_at: Instant,
    catalog: SessionControlsCatalog,
}

/// Bounded per-session controls cache to keep 1-second snapshot polling cheap while staying fresh.
#[derive(Default)]
pub struct ControlsCache {
    entries: BTreeMap<SessionId, CachedControls>,
}

impl ControlsCache {
    pub fn get(
        &self,
        session_id: SessionId,
        snapshot: &SessionViewSnapshot,
    ) -> Option<SessionControlsCatalog> {
        let entry = self.entries.get(&session_id)?;
        if entry.fetched_at.elapsed() <= CONTROLS_CACHE_TTL
            && entry.fingerprint == ControlsFingerprint::of(snapshot)
        {
            Some(entry.catalog.clone())
        } else {
            None
        }
    }

    pub fn insert(
        &mut self,
        session_id: SessionId,
        snapshot: &SessionViewSnapshot,
        catalog: SessionControlsCatalog,
    ) {
        if self.entries.len() >= MAX_CACHED_CONTROL_SESSIONS
            && !self.entries.contains_key(&session_id)
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.fetched_at)
                .map(|(id, _)| *id)
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(
            session_id,
            CachedControls {
                fingerprint: ControlsFingerprint::of(snapshot),
                fetched_at: Instant::now(),
                catalog,
            },
        );
    }

    pub fn invalidate(&mut self, session_id: SessionId) {
        self.entries.remove(&session_id);
    }
}

/// User-facing secret-safe error text for session-control and command errors.
#[must_use]
pub fn controls_error_message(error: &ClientError) -> String {
    match error {
        ClientError::Server { code, message }
            if matches!(
                code.as_str(),
                "invalid_model_selection"
                    | "model_configuration_unavailable"
                    | "model_provider_unavailable"
                    | "provider_account_unavailable"
                    | "external_connection_unavailable"
                    | "active_skill_unavailable"
                    | "skill_required_model_active"
                    | "model_revision_conflict"
                    | "unknown_agent"
                    | "session_rename_failed"
                    | "session_compaction_busy"
                    | "session_compaction_unavailable"
                    | "session_compaction_failed"
                    | "command_session_required"
                    | "command_session_must_be_absent"
                    | "invalid_command_arguments"
                    | "command_request_too_large"
            ) && !message.trim().is_empty() =>
        {
            message.clone()
        }
        _ => crate::client_error_message(error),
    }
}

/// Discover the daemon-offered controls and web-runnable commands for `session_id`.
pub async fn load_session_controls(
    client: &BcodeClient,
    session_id: SessionId,
    snapshot: &SessionViewSnapshot,
) -> SessionControlsCatalog {
    let managed = client
        .managed_session_binding(session_id)
        .await
        .ok()
        .flatten()
        .is_some();
    let status = client.session_model_status(session_id).await.ok();
    let (models, model_unavailable_reason, unavailable_providers) =
        load_model_choices(client, session_id, managed, snapshot, status.as_ref()).await;
    let (agents, agent_unavailable_reason) = load_agent_choices(client, snapshot).await;
    let (efforts, summary_values, default_effort, effort_unavailable_reason) =
        load_effort_choices(managed, status.as_ref());

    let (can_compact, compact_unavailable_reason) = if managed {
        (
            false,
            Some("Context compaction is managed by the external harness.".to_owned()),
        )
    } else if snapshot.runtime.active_turn_id.is_some() {
        (
            false,
            Some("Wait for the active turn to finish or cancel it before compacting.".to_owned()),
        )
    } else {
        (true, None)
    };

    let commands = load_web_commands(client, session_id, managed, &agents).await;

    SessionControlsCatalog {
        models,
        model_unavailable_reason,
        unavailable_providers,
        agents,
        agent_unavailable_reason,
        efforts,
        summary_values,
        default_effort,
        effort_unavailable_reason,
        can_compact,
        compact_unavailable_reason,
        can_rename: true,
        rename_unavailable_reason: None,
        commands,
    }
}

async fn load_model_choices(
    client: &BcodeClient,
    session_id: SessionId,
    managed: bool,
    snapshot: &SessionViewSnapshot,
    status: Option<&SessionModelStatus>,
) -> (
    Vec<ModelChoiceView>,
    Option<String>,
    Vec<UnavailableChoiceSource>,
) {
    if managed {
        return (
            Vec::new(),
            Some(
                "This session is managed by an external harness; change its model with /native or in the harness."
                    .to_owned(),
            ),
            Vec::new(),
        );
    }

    let skill_reason = status
        .and_then(|status| status.model_skill_id.as_deref())
        .map(|skill| {
            format!(
                "Skill `{skill}` pins the model for this session; deactivate it before switching models."
            )
        });
    let providers = collect_model_providers(client, status).await;

    let mut models = Vec::new();
    let mut unavailable_providers = Vec::new();
    let current_provider = status
        .and_then(|s| s.provider_plugin_id.as_deref())
        .or(snapshot.runtime.provider_plugin_id.as_deref());
    let current_account = status
        .and_then(|s| s.account_reference.as_deref())
        .or(snapshot.runtime.account_reference.as_deref());
    let current_connection = status
        .and_then(|s| s.external_auth_binding.as_deref())
        .or(snapshot.runtime.external_auth_binding.as_deref());
    let current_model_matches = |model_id: &str| {
        status.is_some_and(|s| {
            s.requested_model_id.as_deref() == Some(model_id)
                || s.effective_model_id.as_deref() == Some(model_id)
                || s.model_id.as_deref() == Some(model_id)
        }) || snapshot.runtime.requested_model_id.as_deref() == Some(model_id)
            || snapshot.runtime.effective_model_id.as_deref() == Some(model_id)
    };

    collect_all_provider_models(
        client,
        session_id,
        &providers,
        &mut models,
        &mut unavailable_providers,
        current_provider,
        current_account,
        current_connection,
        &current_model_matches,
        skill_reason.as_deref(),
    )
    .await;

    collect_account_models(
        client,
        &mut models,
        current_provider,
        current_account,
        current_connection,
        &current_model_matches,
        skill_reason.as_deref(),
    )
    .await;
    collect_external_connection_models(
        client,
        &providers,
        &mut models,
        current_provider,
        current_connection,
        &current_model_matches,
        skill_reason.as_deref(),
    )
    .await;
    ensure_active_model_choice(
        &mut models,
        &providers,
        status,
        current_provider,
        current_account,
        current_connection,
        skill_reason.as_deref(),
    );

    if models.len() > MAX_CONTROL_CHOICES {
        models.truncate(MAX_CONTROL_CHOICES);
    }

    let model_unavailable_reason = skill_reason.or_else(|| {
        models.is_empty().then(|| {
            unavailable_providers.first().map_or_else(
                || "No models are offered by the daemon.".to_owned(),
                |source| format!("{}: {}", source.name, source.reason),
            )
        })
    });

    (models, model_unavailable_reason, unavailable_providers)
}

#[allow(clippy::too_many_arguments)]
async fn collect_all_provider_models(
    client: &BcodeClient,
    session_id: SessionId,
    providers: &BTreeMap<String, String>,
    models: &mut Vec<ModelChoiceView>,
    unavailable_providers: &mut Vec<UnavailableChoiceSource>,
    current_provider: Option<&str>,
    current_account: Option<&str>,
    current_connection: Option<&str>,
    current_model_matches: &(impl Fn(&str) -> bool + Sync),
    skill_reason: Option<&str>,
) {
    for (provider_id, provider_name) in providers {
        match client
            .session_model_list_for_session(session_id, Some(provider_id.clone()))
            .await
        {
            Ok(list) => {
                collect_provider_models(
                    models,
                    provider_id,
                    provider_name,
                    None,
                    &list,
                    current_provider == Some(provider_id.as_str())
                        && current_account.is_none()
                        && current_connection.is_none(),
                    current_model_matches,
                    skill_reason,
                );
            }
            Err(error) => {
                unavailable_providers.push(UnavailableChoiceSource {
                    id: provider_id.clone(),
                    name: provider_name.clone(),
                    reason: controls_error_message(&error),
                });
            }
        }
    }
}

async fn collect_model_providers(
    client: &BcodeClient,
    status: Option<&SessionModelStatus>,
) -> BTreeMap<String, String> {
    let mut providers: BTreeMap<String, String> = client
        .plugin_services()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|service| service.interface_id == bcode_model::contract::INTERFACE_ID_STR)
        .map(|service| {
            let name = service
                .name
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| service.plugin_id.clone());
            (service.plugin_id, name)
        })
        .collect();
    if let Some(current_provider) = status.and_then(|s| s.provider_plugin_id.as_ref()) {
        providers
            .entry(current_provider.clone())
            .or_insert_with(|| current_provider.clone());
    }
    providers
}

async fn collect_account_models(
    client: &BcodeClient,
    models: &mut Vec<ModelChoiceView>,
    current_provider: Option<&str>,
    current_account: Option<&str>,
    current_connection: Option<&str>,
    current_model_matches: &(impl Fn(&str) -> bool + Sync),
    skill_reason: Option<&str>,
) {
    if let Ok(accounts) = client.provider_account_models().await {
        for account in accounts {
            let provider_name = if account.display_name.trim().is_empty() {
                account.provider_plugin_id.clone()
            } else {
                account.display_name.clone()
            };
            let matches_provider = current_provider == Some(account.provider_plugin_id.as_str())
                && current_account == Some(account.account_reference.as_str())
                && current_connection.is_none();
            collect_provider_models(
                models,
                &account.provider_plugin_id,
                &provider_name,
                Some(&account.account_reference),
                &account.models,
                matches_provider,
                current_model_matches,
                skill_reason,
            );
        }
    }
}

fn external_connection_readiness_reason(
    application: &str,
    status: &bcode_provider_auth_models::external::ExternalConnectionStatus,
) -> Option<String> {
    use bcode_provider_auth_models::external::ExternalConnectionStatus;
    match status {
        ExternalConnectionStatus::Ready { .. } => None,
        ExternalConnectionStatus::Expired => Some(format!(
            "{application} sign-in expired. Open {application} to renew it."
        )),
        ExternalConnectionStatus::AccountChanged => Some(format!(
            "{application} is signed in to a different account. Approve it again."
        )),
        ExternalConnectionStatus::SourceUnavailable => Some(format!(
            "{application} credentials were not found. Sign in to {application}."
        )),
        ExternalConnectionStatus::DeclarationChanged => Some(
            "This connection is no longer offered. Run `bcode auth disconnect` to remove it."
                .to_owned(),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_external_connection_models_from_list(
    connections: &[bcode_provider_auth_models::external::ExternalAuthConnection],
    providers: &BTreeMap<String, String>,
    models: &mut Vec<ModelChoiceView>,
    current_provider: Option<&str>,
    current_connection: Option<&str>,
    current_model_matches: &impl Fn(&str) -> bool,
    skill_reason: Option<&str>,
) {
    let mut app_counts: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    for connection in connections {
        *app_counts
            .entry((
                connection.grant.target.plugin_id.as_str(),
                connection.grant.application.as_str(),
            ))
            .or_insert(0) += 1;
    }
    let known_names: BTreeMap<(String, String), String> = models
        .iter()
        .map(|choice| {
            (
                (choice.provider_plugin_id.clone(), choice.model_id.clone()),
                choice.display_name.clone(),
            )
        })
        .collect();
    for connection in connections {
        let provider_id = connection.grant.target.plugin_id.as_str();
        let application = connection.grant.application.as_str();
        let binding_id = connection.grant.binding_id.as_str();
        let base_provider = providers
            .get(provider_id)
            .map_or(provider_id, String::as_str);
        let needs_disambiguator = app_counts
            .get(&(provider_id, application))
            .copied()
            .unwrap_or(0)
            > 1;
        let provider_name = if needs_disambiguator {
            let short_id: String = binding_id.chars().take(8).collect();
            format!("{base_provider} via {application} ({short_id})")
        } else {
            format!("{base_provider} via {application}")
        };
        let readiness_reason =
            external_connection_readiness_reason(application, &connection.status);
        let matches_connection =
            current_provider == Some(provider_id) && current_connection == Some(binding_id);
        for model_id in &connection.recommended_models {
            let current = matches_connection && current_model_matches(model_id);
            let unavailable_reason = readiness_reason.clone().or_else(|| {
                if current {
                    None
                } else {
                    skill_reason.map(ToOwned::to_owned)
                }
            });
            let available = unavailable_reason.is_none();
            let display_name = known_names
                .get(&(provider_id.to_owned(), model_id.clone()))
                .cloned()
                .unwrap_or_else(|| model_id.clone());
            models.push(ModelChoiceView {
                provider_plugin_id: provider_id.to_owned(),
                provider_name: Some(provider_name.clone()),
                model_id: model_id.clone(),
                display_name,
                account_reference: None,
                external_auth_binding: Some(binding_id.to_owned()),
                current,
                available,
                unavailable_reason,
            });
        }
    }
}

async fn collect_external_connection_models(
    client: &BcodeClient,
    providers: &BTreeMap<String, String>,
    models: &mut Vec<ModelChoiceView>,
    current_provider: Option<&str>,
    current_connection: Option<&str>,
    current_model_matches: &(impl Fn(&str) -> bool + Sync),
    skill_reason: Option<&str>,
) {
    use bcode_provider_auth_models::external::ExternalAuthApplication as _;
    if let Ok(connections) = client.external_auth_status().await {
        collect_external_connection_models_from_list(
            &connections,
            providers,
            models,
            current_provider,
            current_connection,
            current_model_matches,
            skill_reason,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn ensure_active_model_choice(
    models: &mut Vec<ModelChoiceView>,
    providers: &BTreeMap<String, String>,
    status: Option<&SessionModelStatus>,
    current_provider: Option<&str>,
    current_account: Option<&str>,
    current_connection: Option<&str>,
    skill_reason: Option<&str>,
) {
    if let (Some(provider_id), Some(model_id)) = (
        current_provider,
        status.and_then(|s| {
            s.requested_model_id
                .as_deref()
                .or(s.effective_model_id.as_deref())
                .or(s.model_id.as_deref())
        }),
    ) && !models.iter().any(|choice| choice.current)
    {
        models.insert(
            0,
            ModelChoiceView {
                provider_plugin_id: provider_id.to_owned(),
                provider_name: providers.get(provider_id).cloned(),
                model_id: model_id.to_owned(),
                display_name: status
                    .and_then(|s| s.display_name.clone())
                    .unwrap_or_else(|| model_id.to_owned()),
                account_reference: if current_connection.is_some() {
                    None
                } else {
                    current_account.map(ToOwned::to_owned)
                },
                external_auth_binding: current_connection.map(ToOwned::to_owned),
                current: true,
                available: skill_reason.is_none(),
                unavailable_reason: skill_reason.map(ToOwned::to_owned),
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_provider_models(
    out: &mut Vec<ModelChoiceView>,
    provider_id: &str,
    provider_name: &str,
    account_reference: Option<&str>,
    list: &ModelList,
    matches_provider: bool,
    current_model_matches: &impl Fn(&str) -> bool,
    skill_reason: Option<&str>,
) {
    for model in &list.models {
        let current = matches_provider && current_model_matches(&model.model_id);
        if model.visibility != ModelVisibility::Visible && !current {
            continue;
        }
        let availability_reason =
            list.catalog
                .availability
                .get(&model.model_id)
                .and_then(|availability| match availability.status {
                    ModelAvailabilityStatus::Unsupported => {
                        Some("Unsupported on this provider surface.".to_owned())
                    }
                    ModelAvailabilityStatus::AccountDenied => {
                        Some("Not available on this account.".to_owned())
                    }
                    ModelAvailabilityStatus::Verified
                    | ModelAvailabilityStatus::CatalogDeclared
                    | ModelAvailabilityStatus::Unverified => None,
                });
        let unavailable_reason = availability_reason.or_else(|| {
            if current {
                None
            } else {
                skill_reason.map(ToOwned::to_owned)
            }
        });
        let available = unavailable_reason.is_none();
        out.push(ModelChoiceView {
            provider_plugin_id: provider_id.to_owned(),
            provider_name: Some(provider_name.to_owned()),
            model_id: model.model_id.clone(),
            display_name: if model.display_name.trim().is_empty() {
                model.model_id.clone()
            } else {
                model.display_name.clone()
            },
            account_reference: account_reference.map(ToOwned::to_owned),
            external_auth_binding: None,
            current,
            available,
            unavailable_reason,
        });
    }
}

async fn load_agent_choices(
    client: &BcodeClient,
    snapshot: &SessionViewSnapshot,
) -> (Vec<AgentChoiceView>, Option<String>) {
    match client.list_agents().await {
        Ok(agents) if !agents.is_empty() => {
            let current_id = snapshot.runtime.agent_id.as_deref();
            let has_explicit =
                current_id.is_some_and(|id| agents.iter().any(|agent| agent.id == id));
            let choices = agents
                .into_iter()
                .take(MAX_CONTROL_CHOICES)
                .map(|agent| {
                    let current = if has_explicit {
                        current_id == Some(agent.id.as_str())
                    } else {
                        agent.is_default
                    };
                    AgentChoiceView {
                        agent_id: agent.id,
                        name: agent.name,
                        description: agent.description,
                        aliases: agent.aliases,
                        read_only: agent.read_only,
                        current,
                        available: true,
                        unavailable_reason: None,
                    }
                })
                .collect();
            (choices, None)
        }
        Ok(_) => (
            Vec::new(),
            Some("No agent profiles are enabled in the daemon.".to_owned()),
        ),
        Err(error) => (Vec::new(), Some(controls_error_message(&error))),
    }
}

fn load_effort_choices(
    managed: bool,
    status: Option<&SessionModelStatus>,
) -> (
    Vec<EffortChoiceView>,
    Vec<String>,
    Option<String>,
    Option<String>,
) {
    if managed {
        return (
            Vec::new(),
            Vec::new(),
            None,
            Some("Reasoning effort is managed by the external harness.".to_owned()),
        );
    }
    let Some(status) = status else {
        return (
            Vec::new(),
            Vec::new(),
            None,
            Some("Model reasoning capabilities are unavailable.".to_owned()),
        );
    };
    let Some(reasoning) = &status.reasoning else {
        return (
            Vec::new(),
            Vec::new(),
            None,
            Some("This model does not declare configurable reasoning effort.".to_owned()),
        );
    };
    let summary_values: Vec<String> = reasoning
        .summary_values
        .iter()
        .take(MAX_CONTROL_CHOICES)
        .cloned()
        .collect();
    let ordered = ordered_reasoning_effort_values(&reasoning.effort_values);
    if ordered.is_empty() {
        return (
            Vec::new(),
            summary_values,
            reasoning.default_effort.clone(),
            Some("This model does not declare configurable reasoning effort.".to_owned()),
        );
    }
    let current = status.reasoning_effort.as_deref();
    let default_effort = reasoning.default_effort.clone();
    let choices = ordered
        .into_iter()
        .take(MAX_CONTROL_CHOICES)
        .map(|value| {
            let is_default = default_effort.as_deref() == Some(value.as_str());
            let is_current = current.map_or(is_default, |active| active == value);
            EffortChoiceView {
                value,
                current: is_current,
                is_default,
                available: true,
                unavailable_reason: None,
            }
        })
        .collect();
    (choices, summary_values, default_effort, None)
}

fn push_web_command(
    commands: &mut Vec<WebCommandChoiceView>,
    reserved: &mut BTreeSet<String>,
    choice: WebCommandChoiceView,
) {
    reserved.insert(choice.name.clone());
    for alias in &choice.aliases {
        reserved.insert(alias.clone());
    }
    if commands.len() < MAX_CONTROL_CHOICES {
        commands.push(choice);
    }
}

fn builtin_web_command(
    name: &str,
    aliases: &[&str],
    usage: &str,
    description: &str,
    takes_arguments: bool,
) -> WebCommandChoiceView {
    WebCommandChoiceView {
        name: name.to_owned(),
        aliases: aliases.iter().map(|alias| (*alias).to_owned()).collect(),
        usage: usage.to_owned(),
        description: description.to_owned(),
        takes_arguments,
        source: WebCommandSource::Builtin,
    }
}

type BuiltinCommandSpec<'a> = (&'a str, &'a [&'a str], &'a str, &'a str, bool);

const MANAGED_BUILTINS: &[BuiltinCommandSpec<'_>] = &[(
    "native",
    &[],
    "/native <status|history|respond|steer|next>",
    "Inspect or control the managed external harness",
    true,
)];

const STANDARD_BUILTINS: &[BuiltinCommandSpec<'_>] = &[
    (
        "compact",
        &[],
        "/compact",
        "Compact the current session context",
        false,
    ),
    (
        "model",
        &["models", "set-model"],
        "/model <model-id>",
        "Show or change the session model",
        true,
    ),
    (
        "provider",
        &["set-provider"],
        "/provider [provider-id]",
        "Show or change the session provider",
        true,
    ),
    (
        "thinking",
        &["effort"],
        "/thinking [effort|status|capabilities]",
        "Show or change reasoning effort",
        true,
    ),
];

const SHARED_BUILTINS: &[BuiltinCommandSpec<'_>] = &[
    (
        "rename",
        &[],
        "/rename <title>",
        "Rename this session (leave empty to reset)",
        true,
    ),
    (
        "model-status",
        &[],
        "/model-status",
        "Explain the session's active model and account",
        false,
    ),
    ("stop", &[], "/stop", "Cancel the active turn", false),
    (
        "runtime",
        &["status"],
        "/runtime",
        "Show active runtime work",
        false,
    ),
    (
        "context",
        &["context-strategy"],
        "/context",
        "Show session context strategy",
        false,
    ),
    (
        "skill",
        &[],
        "/skill <skill-id> [args]",
        "Invoke or describe a skill",
        true,
    ),
];

fn push_builtin_web_commands(
    commands: &mut Vec<WebCommandChoiceView>,
    reserved: &mut BTreeSet<String>,
    managed: bool,
    agents: &[AgentChoiceView],
) {
    let mode_builtins = if managed {
        MANAGED_BUILTINS
    } else {
        STANDARD_BUILTINS
    };
    for &(name, aliases, usage, description, takes_arguments) in mode_builtins {
        push_web_command(
            commands,
            reserved,
            builtin_web_command(name, aliases, usage, description, takes_arguments),
        );
    }

    let mut agent_aliases = vec!["plan".to_owned(), "build".to_owned()];
    for agent in agents {
        for alias in &agent.aliases {
            if !agent_aliases.contains(alias) {
                agent_aliases.push(alias.clone());
            }
        }
    }
    push_web_command(
        commands,
        reserved,
        WebCommandChoiceView {
            name: "agent".to_owned(),
            aliases: agent_aliases,
            usage: "/agent <agent-id>".to_owned(),
            description: "Show or change the session agent".to_owned(),
            takes_arguments: true,
            source: WebCommandSource::Builtin,
        },
    );

    for &(name, aliases, usage, description, takes_arguments) in SHARED_BUILTINS {
        push_web_command(
            commands,
            reserved,
            builtin_web_command(name, aliases, usage, description, takes_arguments),
        );
    }
}

async fn load_web_commands(
    client: &BcodeClient,
    session_id: SessionId,
    managed: bool,
    agents: &[AgentChoiceView],
) -> Vec<WebCommandChoiceView> {
    let mut commands = Vec::new();
    let mut reserved = BTreeSet::new();
    push_builtin_web_commands(&mut commands, &mut reserved, managed, agents);

    if let Ok(contributions) = client.plugin_contributions().await {
        for contribution in contributions.command_contributions {
            let Some(slash_name) = contribution.slash_name() else {
                continue;
            };
            if contribution.session.refusal(true).is_some()
                || reserved.contains(slash_name)
                || is_terminal_only_command(slash_name)
                || matches!(contribution.action, CommandAction::Host { .. })
            {
                continue;
            }
            let aliases = contribution.slash.as_ref().map_or_else(Vec::new, |slash| {
                slash
                    .aliases
                    .iter()
                    .filter(|alias| !reserved.contains(*alias))
                    .cloned()
                    .collect()
            });
            push_web_command(
                &mut commands,
                &mut reserved,
                WebCommandChoiceView {
                    name: slash_name.to_owned(),
                    aliases,
                    usage: contribution.usage(),
                    description: contribution
                        .description
                        .clone()
                        .unwrap_or_else(|| contribution.title.clone()),
                    takes_arguments: !contribution.arguments.is_empty(),
                    source: WebCommandSource::Plugin,
                },
            );
        }
    }

    if let Ok(skills) = client.list_skills(Some(session_id)).await {
        for skill in skills.skills {
            let name = skill.id.as_str();
            if reserved.contains(name) || is_terminal_only_command(name) {
                continue;
            }
            push_web_command(
                &mut commands,
                &mut reserved,
                WebCommandChoiceView {
                    name: name.to_owned(),
                    aliases: Vec::new(),
                    usage: format!("/{name}"),
                    description: skill.description.unwrap_or(skill.name),
                    takes_arguments: true,
                    source: WebCommandSource::Skill,
                },
            );
        }
    }

    commands
}

/// Apply a verified model choice using the exact application operation the terminal uses.
///
/// # Errors
///
/// Returns a daemon client error when applying the selection fails.
pub async fn apply_model_choice(
    client: &BcodeClient,
    session_id: SessionId,
    choice: &ModelChoiceView,
) -> Result<(), ClientError> {
    if let Some(account_reference) = &choice.account_reference {
        client
            .set_session_model_with_account(
                session_id,
                Some(choice.provider_plugin_id.clone()),
                choice.model_id.clone(),
                account_reference.clone(),
            )
            .await
    } else {
        execute_session_view_action(
            client,
            SessionViewAction::SetModel {
                session_id,
                provider_plugin_id: Some(choice.provider_plugin_id.clone()),
                model_id: choice.model_id.clone(),
                external_auth_binding: choice.external_auth_binding.clone(),
            },
        )
        .await
        .map(|_| ())
    }
}

/// Classify and execute a slash-prefixed line against `session_id` using shared application
/// operations.
///
/// # Errors
///
/// Returns an error only when the command input violates request bounds.
#[allow(clippy::too_many_lines)]
pub async fn execute_web_slash_command(
    client: &BcodeClient,
    session_id: SessionId,
    snapshot: &SessionViewSnapshot,
    controls: &SessionControlsCatalog,
    launch_working_directory: &Path,
    input: &str,
) -> Result<WebSlashExecution, &'static str> {
    if input.len() > MAX_COMMAND_INPUT_BYTES {
        return Err("command_too_large");
    }
    let Some(name) = parse_slash_command_name(input) else {
        return Ok(WebSlashExecution::Unknown {
            command: "/".to_owned(),
        });
    };
    let trimmed = input.trim();
    let rest = trimmed
        .strip_prefix('/')
        .and_then(|value| value.split_once(char::is_whitespace))
        .map_or("", |(_, tail)| tail.trim());
    let parts: Vec<&str> = trimmed.split_whitespace().collect();

    // 1. Built-in web commands.
    match name {
        "compact" => return Ok(run_compact(client, session_id, controls).await),
        "rename" => return Ok(run_rename(client, session_id, rest).await),
        "model" | "models" | "set-model" => {
            return Ok(run_model(client, session_id, controls, rest).await);
        }
        "model-status" => return Ok(run_model_status(client, session_id).await),
        "provider" | "set-provider" => {
            return Ok(run_provider(client, session_id, controls, rest).await);
        }
        "agent" | "plan" | "build" => {
            return Ok(run_agent(client, session_id, snapshot, controls, name, rest).await);
        }
        "thinking" | "effort" => {
            return Ok(run_thinking(client, session_id, controls, name, &parts).await);
        }
        "stop" => return Ok(run_stop(client, session_id).await),
        "runtime" | "status" => return Ok(run_runtime(client, session_id).await),
        "context" | "context-strategy" => return Ok(run_context(client, session_id).await),
        "skill" => return Ok(run_skill_command(client, session_id, trimmed, &parts).await),
        "native" => return Ok(run_native(client, session_id, trimmed).await),
        _ => {}
    }

    // Dynamic agent slash aliases (e.g. custom configured agent aliases).
    if controls
        .agents
        .iter()
        .any(|agent| agent.aliases.iter().any(|alias| alias == name))
    {
        return Ok(run_agent(client, session_id, snapshot, controls, name, rest).await);
    }

    // 2. Known terminal-only built-in commands.
    if let Some(reason) = terminal_only_command_reason(name) {
        return Ok(WebSlashExecution::NeedsTerminal(format!(
            "/{name}: {reason}"
        )));
    }

    // 3. Registered plugin slash commands (invoked through CommandApplication so the server
    //    enforces CommandSessionRequirement and declared arguments).
    if let Ok(contributions) = client.plugin_contributions().await
        && let Some(contribution) = contributions
            .command_contributions
            .into_iter()
            .find(|candidate| candidate.matches_slash_name(name))
    {
        return Ok(run_plugin_command(
            client,
            session_id,
            snapshot,
            controls,
            launch_working_directory,
            contribution,
            trimmed,
            name,
        )
        .await);
    }

    // 4. Non-conflicting skill slash alias.
    if let Ok(skills) = client.list_skills(Some(session_id)).await
        && let Some(skill) = skills
            .skills
            .into_iter()
            .find(|skill| skill.id.as_str() == name)
    {
        return Ok(invoke_skill(client, session_id, skill.id, rest, trimmed).await);
    }

    // 5. Unknown slash command: never send to the model without explicit user confirmation.
    Ok(WebSlashExecution::Unknown {
        command: format!("/{name}"),
    })
}

async fn run_compact(
    client: &BcodeClient,
    session_id: SessionId,
    controls: &SessionControlsCatalog,
) -> WebSlashExecution {
    if !controls.can_compact {
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: controls
                .compact_unavailable_reason
                .clone()
                .unwrap_or_else(|| "Context compaction is unavailable right now.".to_owned()),
            clipboard: None,
            needs_terminal: false,
        });
    }
    match execute_session_view_action(client, SessionViewAction::CompactContext { session_id })
        .await
    {
        Ok(SessionViewActionOutcome::ContextCompacted { message }) => {
            WebSlashExecution::Executed(BrowserCommandResult {
                success: true,
                message,
                clipboard: None,
                needs_terminal: false,
            })
        }
        Ok(_) => WebSlashExecution::Executed(BrowserCommandResult {
            success: true,
            message: "Context compacted.".to_owned(),
            clipboard: None,
            needs_terminal: false,
        }),
        Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: controls_error_message(&error),
            clipboard: None,
            needs_terminal: false,
        }),
    }
}

async fn run_rename(client: &BcodeClient, session_id: SessionId, rest: &str) -> WebSlashExecution {
    let Ok(name) = normalize_session_name(Some(rest)) else {
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: "Session name must be at most 256 bytes without control characters."
                .to_owned(),
            clipboard: None,
            needs_terminal: false,
        });
    };
    match execute_session_view_action(
        client,
        SessionViewAction::RenameSession {
            session_id,
            name: name.clone(),
        },
    )
    .await
    {
        Ok(SessionViewActionOutcome::SessionRenamed { session }) => {
            let label = session
                .title()
                .map_or_else(|| "default title".to_owned(), ToOwned::to_owned);
            WebSlashExecution::Executed(BrowserCommandResult {
                success: true,
                message: if name.is_some() {
                    format!("Session renamed to \"{label}\".")
                } else {
                    format!("Session name reset ({label}).")
                },
                clipboard: None,
                needs_terminal: false,
            })
        }
        Ok(_) => WebSlashExecution::Executed(BrowserCommandResult {
            success: true,
            message: "Session renamed.".to_owned(),
            clipboard: None,
            needs_terminal: false,
        }),
        Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: controls_error_message(&error),
            clipboard: None,
            needs_terminal: false,
        }),
    }
}

/// Resolve `/model <arg>` against one controls catalog using the exact same rules as execution.
#[must_use]
pub fn resolve_model_command_choice<'a>(
    controls: &'a SessionControlsCatalog,
    rest: &str,
) -> Option<&'a ModelChoiceView> {
    if controls.model_unavailable_reason.is_some() {
        return None;
    }
    let (requested_provider, requested_model) = rest
        .split_once('/')
        .map_or((None, rest), |(provider, model)| {
            (Some(provider.trim()), model.trim())
        });
    controls
        .models
        .iter()
        .find(|choice| {
            choice.model_id == requested_model
                && requested_provider.is_none_or(|provider| choice.provider_plugin_id == provider)
        })
        .or_else(|| {
            controls
                .models
                .iter()
                .find(|choice| choice.model_id == rest)
        })
}

/// Resolve `/provider <provider-id>` against one controls catalog.
#[must_use]
pub fn resolve_provider_command_choice<'a>(
    controls: &'a SessionControlsCatalog,
    rest: &str,
) -> Option<&'a ModelChoiceView> {
    if controls.model_unavailable_reason.is_some() {
        return None;
    }
    controls
        .models
        .iter()
        .find(|choice| choice.provider_plugin_id == rest && choice.available)
}

/// Resolve `/agent <id-or-alias>` against one controls catalog.
#[must_use]
pub fn resolve_agent_command_choice<'a>(
    controls: &'a SessionControlsCatalog,
    requested: &str,
) -> Option<&'a AgentChoiceView> {
    if controls.agent_unavailable_reason.is_some() {
        return None;
    }
    controls.agents.iter().find(|agent| {
        agent.agent_id == requested || agent.aliases.iter().any(|alias| alias == requested)
    })
}

async fn run_model(
    client: &BcodeClient,
    session_id: SessionId,
    controls: &SessionControlsCatalog,
    rest: &str,
) -> WebSlashExecution {
    if let Some(reason) = &controls.model_unavailable_reason {
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: reason.clone(),
            clipboard: None,
            needs_terminal: false,
        });
    }
    if rest.is_empty() {
        let current = controls
            .models
            .iter()
            .find(|choice| choice.current)
            .map_or_else(|| "default".to_owned(), ModelChoiceView::label);
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: true,
            message: format!(
                "Current model: {current}. Use /model <model-id> or the model selector."
            ),
            clipboard: None,
            needs_terminal: false,
        });
    }
    let Some(choice) = resolve_model_command_choice(controls, rest) else {
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: format!("Model \"{rest}\" is not offered for this session."),
            clipboard: None,
            needs_terminal: false,
        });
    };
    if !choice.available {
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: choice
                .unavailable_reason
                .clone()
                .unwrap_or_else(|| format!("Model \"{}\" is unavailable.", choice.model_id)),
            clipboard: None,
            needs_terminal: false,
        });
    }
    match apply_model_choice(client, session_id, choice).await {
        Ok(()) => WebSlashExecution::Executed(BrowserCommandResult {
            success: true,
            message: format!("Model set to {}.", choice.label()),
            clipboard: None,
            needs_terminal: false,
        }),
        Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: controls_error_message(&error),
            clipboard: None,
            needs_terminal: false,
        }),
    }
}

async fn run_model_status(client: &BcodeClient, session_id: SessionId) -> WebSlashExecution {
    match client.session_model_status(session_id).await {
        Ok(status) => {
            let provider = status.provider_plugin_id.as_deref().unwrap_or("auto");
            let requested = status.requested_model_id.as_deref().unwrap_or("default");
            let effective = status
                .effective_model_id
                .as_deref()
                .or(status.model_id.as_deref())
                .unwrap_or("unknown");
            let access = status.external_auth_binding.as_deref().map_or_else(
                || {
                    format!(
                        "Account: {}",
                        status.account_reference.as_deref().unwrap_or("not pinned")
                    )
                },
                |binding| format!("Connection: {binding}"),
            );
            let effort = status.reasoning_effort.as_deref().unwrap_or("default");
            let summary = status.reasoning_summary.as_deref().unwrap_or("default");
            WebSlashExecution::Executed(BrowserCommandResult {
                success: true,
                message: format!(
                    "Current session: {provider} / {effective} (requested: {requested}) · {access} · Reasoning: {effort} (summary: {summary})"
                ),
                clipboard: None,
                needs_terminal: false,
            })
        }
        Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: controls_error_message(&error),
            clipboard: None,
            needs_terminal: false,
        }),
    }
}

async fn run_provider(
    client: &BcodeClient,
    session_id: SessionId,
    controls: &SessionControlsCatalog,
    rest: &str,
) -> WebSlashExecution {
    if rest.is_empty() {
        return match client.session_model_status(session_id).await {
            Ok(status) => WebSlashExecution::Executed(BrowserCommandResult {
                success: true,
                message: format!(
                    "Current provider: {}",
                    status.provider_plugin_id.as_deref().unwrap_or("auto")
                ),
                clipboard: None,
                needs_terminal: false,
            }),
            Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
                success: false,
                message: controls_error_message(&error),
                clipboard: None,
                needs_terminal: false,
            }),
        };
    }
    let Some(choice) = resolve_provider_command_choice(controls, rest) else {
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: format!("Provider \"{rest}\" has no available models for this session."),
            clipboard: None,
            needs_terminal: false,
        });
    };
    match apply_model_choice(client, session_id, choice).await {
        Ok(()) => WebSlashExecution::Executed(BrowserCommandResult {
            success: true,
            message: format!("Provider set to {} ({}).", rest, choice.model_id),
            clipboard: None,
            needs_terminal: false,
        }),
        Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: controls_error_message(&error),
            clipboard: None,
            needs_terminal: false,
        }),
    }
}

async fn run_agent(
    client: &BcodeClient,
    session_id: SessionId,
    snapshot: &SessionViewSnapshot,
    controls: &SessionControlsCatalog,
    name: &str,
    rest: &str,
) -> WebSlashExecution {
    if let Some(reason) = &controls.agent_unavailable_reason {
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: reason.clone(),
            clipboard: None,
            needs_terminal: false,
        });
    }
    let requested = if name == "agent" { rest } else { name };
    if requested.is_empty() {
        let current = snapshot
            .runtime
            .agent_id
            .as_deref()
            .or_else(|| {
                controls
                    .agents
                    .iter()
                    .find(|agent| agent.current)
                    .map(|agent| agent.agent_id.as_str())
            })
            .unwrap_or("default");
        let list = controls
            .agents
            .iter()
            .map(|agent| agent.agent_id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: true,
            message: format!("Current agent: {current} (available: {list})."),
            clipboard: None,
            needs_terminal: false,
        });
    }
    let Some(agent) = resolve_agent_command_choice(controls, requested) else {
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: format!("Unknown agent profile: {requested}."),
            clipboard: None,
            needs_terminal: false,
        });
    };
    if !agent.available {
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: agent
                .unavailable_reason
                .clone()
                .unwrap_or_else(|| format!("Agent \"{}\" is unavailable.", agent.agent_id)),
            clipboard: None,
            needs_terminal: false,
        });
    }
    match execute_session_view_action(
        client,
        SessionViewAction::SetAgent {
            session_id,
            agent_id: agent.agent_id.clone(),
        },
    )
    .await
    {
        Ok(_) => WebSlashExecution::Executed(BrowserCommandResult {
            success: true,
            message: format!("Agent set to {}.", agent.name),
            clipboard: None,
            needs_terminal: false,
        }),
        Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: controls_error_message(&error),
            clipboard: None,
            needs_terminal: false,
        }),
    }
}

async fn run_thinking_status(
    client: &BcodeClient,
    session_id: SessionId,
    controls: &SessionControlsCatalog,
) -> WebSlashExecution {
    match client.session_model_status(session_id).await {
        Ok(status) => {
            let effort = status.reasoning_effort.as_deref().unwrap_or("default");
            let summary = status.reasoning_summary.as_deref().unwrap_or("default");
            let supported = controls
                .efforts
                .iter()
                .map(|choice| choice.value.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let message = if supported.is_empty() {
                format!("Reasoning effort: {effort} · Summary: {summary}.")
            } else {
                format!("Reasoning effort: {effort} (available: {supported}) · Summary: {summary}.")
            };
            WebSlashExecution::Executed(BrowserCommandResult {
                success: true,
                message,
                clipboard: None,
                needs_terminal: false,
            })
        }
        Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: controls_error_message(&error),
            clipboard: None,
            needs_terminal: false,
        }),
    }
}

fn run_thinking_capabilities(controls: &SessionControlsCatalog) -> WebSlashExecution {
    let message = controls
        .effort_unavailable_reason
        .clone()
        .unwrap_or_else(|| {
            let values = controls
                .efforts
                .iter()
                .map(|choice| choice.value.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let summaries = if controls.summary_values.is_empty() {
                "provider default".to_owned()
            } else {
                controls.summary_values.join(", ")
            };
            format!(
                "Supported reasoning efforts: {values} (default: {}) · Summaries: {summaries}.",
                controls
                    .default_effort
                    .as_deref()
                    .unwrap_or("provider default")
            )
        });
    WebSlashExecution::Executed(BrowserCommandResult {
        success: true,
        message,
        clipboard: None,
        needs_terminal: false,
    })
}

async fn run_thinking_summary(
    client: &BcodeClient,
    session_id: SessionId,
    controls: &SessionControlsCatalog,
    requested: &str,
) -> WebSlashExecution {
    if let Some(reason) = &controls.effort_unavailable_reason {
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: reason.clone(),
            clipboard: None,
            needs_terminal: false,
        });
    }
    let summary = if requested == "default" {
        None
    } else if controls.allows_summary(requested) {
        Some(requested.to_owned())
    } else {
        let supported = controls.summary_values.join(", ");
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: format!(
                "Unsupported reasoning summary '{requested}' (supported: {supported})."
            ),
            clipboard: None,
            needs_terminal: false,
        });
    };
    let status = match client.session_model_status(session_id).await {
        Ok(status) => status,
        Err(error) => {
            return WebSlashExecution::Executed(BrowserCommandResult {
                success: false,
                message: controls_error_message(&error),
                clipboard: None,
                needs_terminal: false,
            });
        }
    };
    match execute_session_view_action(
        client,
        SessionViewAction::SetReasoning {
            session_id,
            effort: status.reasoning_effort,
            summary: summary.clone(),
        },
    )
    .await
    {
        Ok(_) => WebSlashExecution::Executed(BrowserCommandResult {
            success: true,
            message: summary.map_or_else(
                || "Visible reasoning summary reset to default.".to_owned(),
                |value| format!("Visible reasoning summary set to {value}."),
            ),
            clipboard: None,
            needs_terminal: false,
        }),
        Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: controls_error_message(&error),
            clipboard: None,
            needs_terminal: false,
        }),
    }
}

async fn run_thinking(
    client: &BcodeClient,
    session_id: SessionId,
    controls: &SessionControlsCatalog,
    name: &str,
    parts: &[&str],
) -> WebSlashExecution {
    match (name, parts.get(1).copied(), parts.get(2).copied()) {
        ("thinking", Some("mode" | "show" | "hide" | "toggle"), _) => {
            return WebSlashExecution::NeedsTerminal(
                "Local reasoning display settings require the terminal.".to_owned(),
            );
        }
        ("thinking", None | Some("effort" | "summary"), None) => {
            return WebSlashExecution::NeedsTerminal(
                "The interactive thinking settings dialog requires the terminal; use /thinking <effort>, /thinking summary <value>, or the Reasoning effort control.".to_owned(),
            );
        }
        (_, Some("status"), _) => return run_thinking_status(client, session_id, controls).await,
        (_, Some("capabilities"), _) => return run_thinking_capabilities(controls),
        ("thinking", Some("summary"), Some(value)) => {
            return run_thinking_summary(client, session_id, controls, value).await;
        }
        _ => {}
    }

    if let Some(reason) = &controls.effort_unavailable_reason {
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: reason.clone(),
            clipboard: None,
            needs_terminal: false,
        });
    }

    let requested = match (name, parts.get(1).copied(), parts.get(2).copied()) {
        ("thinking", Some("effort"), value) => value,
        (_, Some(value), _) => Some(value),
        (_, None, _) => None,
    };
    let Some(requested) = requested else {
        let values = controls
            .efforts
            .iter()
            .map(|choice| choice.value.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: true,
            message: format!("Available reasoning efforts: {values}. Use /thinking <effort>."),
            clipboard: None,
            needs_terminal: false,
        });
    };

    let effort = if requested == "default" {
        None
    } else if controls.allows_effort(Some(requested)) {
        Some(requested.to_owned())
    } else {
        let supported = controls
            .efforts
            .iter()
            .filter(|choice| choice.available)
            .map(|choice| choice.value.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: format!(
                "Unsupported reasoning effort '{requested}' (supported: {supported})."
            ),
            clipboard: None,
            needs_terminal: false,
        });
    };

    apply_thinking_effort(client, session_id, effort).await
}

async fn apply_thinking_effort(
    client: &BcodeClient,
    session_id: SessionId,
    effort: Option<String>,
) -> WebSlashExecution {
    let status = match client.session_model_status(session_id).await {
        Ok(status) => status,
        Err(error) => {
            return WebSlashExecution::Executed(BrowserCommandResult {
                success: false,
                message: controls_error_message(&error),
                clipboard: None,
                needs_terminal: false,
            });
        }
    };
    match execute_session_view_action(
        client,
        SessionViewAction::SetReasoning {
            session_id,
            effort: effort.clone(),
            summary: status.reasoning_summary,
        },
    )
    .await
    {
        Ok(_) => WebSlashExecution::Executed(BrowserCommandResult {
            success: true,
            message: effort.map_or_else(
                || "Reasoning effort reset to default.".to_owned(),
                |value| format!("Reasoning effort set to {value}."),
            ),
            clipboard: None,
            needs_terminal: false,
        }),
        Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: controls_error_message(&error),
            clipboard: None,
            needs_terminal: false,
        }),
    }
}

async fn run_stop(client: &BcodeClient, session_id: SessionId) -> WebSlashExecution {
    match execute_session_view_action(
        client,
        SessionViewAction::CancelTurn {
            session_id,
            clear_queue: false,
        },
    )
    .await
    {
        Ok(SessionViewActionOutcome::Cancelled { cancelled: true }) => {
            WebSlashExecution::Executed(BrowserCommandResult {
                success: true,
                message: "Turn cancelled.".to_owned(),
                clipboard: None,
                needs_terminal: false,
            })
        }
        Ok(_) => WebSlashExecution::Executed(BrowserCommandResult {
            success: true,
            message: "No active turn to cancel.".to_owned(),
            clipboard: None,
            needs_terminal: false,
        }),
        Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: controls_error_message(&error),
            clipboard: None,
            needs_terminal: false,
        }),
    }
}

async fn run_runtime(client: &BcodeClient, session_id: SessionId) -> WebSlashExecution {
    match client.list_runtime_work(session_id).await {
        Ok(work) if work.is_empty() => WebSlashExecution::Executed(BrowserCommandResult {
            success: true,
            message: "Runtime: idle.".to_owned(),
            clipboard: None,
            needs_terminal: false,
        }),
        Ok(work) => {
            let summary = work
                .into_iter()
                .map(|item| format!("{} ({:?}): {}", item.work_id, item.status, item.label))
                .collect::<Vec<_>>()
                .join("; ");
            WebSlashExecution::Executed(BrowserCommandResult {
                success: true,
                message: format!("Runtime work: {summary}"),
                clipboard: None,
                needs_terminal: false,
            })
        }
        Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: controls_error_message(&error),
            clipboard: None,
            needs_terminal: false,
        }),
    }
}

async fn run_context(client: &BcodeClient, session_id: SessionId) -> WebSlashExecution {
    match client.session_model_status(session_id).await {
        Ok(status) => WebSlashExecution::Executed(BrowserCommandResult {
            success: true,
            message: format!(
                "Context strategy: prompt_cache={}, conversation_reuse={}, compaction={}",
                status.prompt_cache_mode.as_deref().unwrap_or("unknown"),
                status
                    .conversation_reuse_mode
                    .as_deref()
                    .unwrap_or("unknown"),
                status.compaction_mode.as_deref().unwrap_or("unknown"),
            ),
            clipboard: None,
            needs_terminal: false,
        }),
        Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: controls_error_message(&error),
            clipboard: None,
            needs_terminal: false,
        }),
    }
}

async fn run_skill_command(
    client: &BcodeClient,
    session_id: SessionId,
    trimmed: &str,
    parts: &[&str],
) -> WebSlashExecution {
    if parts.get(1) == Some(&"describe") {
        let Some(skill_id) = parts.get(2) else {
            return WebSlashExecution::Executed(BrowserCommandResult {
                success: false,
                message: "Usage: /skill describe <skill-id>".to_owned(),
                clipboard: None,
                needs_terminal: false,
            });
        };
        return match client
            .describe_skill(Some(session_id), SkillId::new(*skill_id))
            .await
        {
            Ok(manifest) => WebSlashExecution::Executed(BrowserCommandResult {
                success: true,
                message: format!(
                    "{} ({}): {}",
                    manifest.summary.name,
                    manifest.summary.id.as_str(),
                    manifest
                        .summary
                        .description
                        .as_deref()
                        .unwrap_or("No description.")
                ),
                clipboard: None,
                needs_terminal: false,
            }),
            Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
                success: false,
                message: controls_error_message(&error),
                clipboard: None,
                needs_terminal: false,
            }),
        };
    }
    let Some(skill) = parts.get(1) else {
        return WebSlashExecution::NeedsTerminal(
            "The interactive skill picker requires the terminal; use /skill <skill-id> here."
                .to_owned(),
        );
    };
    let arguments = parts.iter().skip(2).copied().collect::<Vec<_>>().join(" ");
    invoke_skill(
        client,
        session_id,
        SkillId::new(*skill),
        &arguments,
        trimmed,
    )
    .await
}

async fn invoke_skill(
    client: &BcodeClient,
    session_id: SessionId,
    skill_id: SkillId,
    arguments: &str,
    display_text: &str,
) -> WebSlashExecution {
    match execute_session_view_action(
        client,
        SessionViewAction::InvokeSkill {
            session_id,
            skill_id: skill_id.as_str().to_owned(),
            arguments: arguments.to_owned(),
            display_text: display_text.to_owned(),
            execution: Box::default(),
        },
    )
    .await
    {
        Ok(_) => WebSlashExecution::Executed(BrowserCommandResult {
            success: true,
            message: format!("Skill /{} invoked.", skill_id.as_str()),
            clipboard: None,
            needs_terminal: false,
        }),
        Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: controls_error_message(&error),
            clipboard: None,
            needs_terminal: false,
        }),
    }
}

async fn run_native(
    client: &BcodeClient,
    session_id: SessionId,
    trimmed: &str,
) -> WebSlashExecution {
    match client.managed_session_command(session_id, trimmed).await {
        Ok(message) => WebSlashExecution::Executed(BrowserCommandResult {
            success: true,
            message,
            clipboard: None,
            needs_terminal: false,
        }),
        Err(error) => WebSlashExecution::Executed(BrowserCommandResult {
            success: false,
            message: controls_error_message(&error),
            clipboard: None,
            needs_terminal: false,
        }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_plugin_command(
    client: &BcodeClient,
    session_id: SessionId,
    snapshot: &SessionViewSnapshot,
    controls: &SessionControlsCatalog,
    launch_working_directory: &Path,
    contribution: CommandContribution,
    trimmed: &str,
    slash_name: &str,
) -> WebSlashExecution {
    let (plugin_id, command_id) = match contribution.action.clone() {
        CommandAction::Plugin {
            plugin_id,
            command_id,
        } => (plugin_id, command_id),
        CommandAction::Host { route } => {
            return WebSlashExecution::NeedsTerminal(format!(
                "/{slash_name} ({route}) requires the terminal."
            ));
        }
    };
    let mut args = BTreeMap::new();
    if let Some(typed) = contribution.typed_arguments(trimmed)
        && !typed.is_empty()
    {
        args.insert(RAW_ARGUMENTS.to_owned(), typed);
    }
    let working_directory = snapshot
        .working_directory
        .as_deref()
        .unwrap_or(launch_working_directory);
    let agent_id = snapshot.runtime.agent_id.clone().or_else(|| {
        controls
            .agents
            .iter()
            .find(|agent| agent.current)
            .or_else(|| controls.agents.first())
            .map(|agent| agent.agent_id.clone())
    });
    let invocation_id = SessionId::new().to_string();
    let result = client
        .invoke_command(CommandInvocationRequest {
            plugin_id: plugin_id.clone(),
            invocation_id,
            agent_id,
            launch_root: None,
            deadline_ms: 30_000,
            command: InvokeCommandRequest {
                command_id,
                args,
                context: Some(CommandInvocationContext::new(
                    Some(session_id),
                    working_directory,
                )),
            },
        })
        .await;
    match result.outcome {
        CommandInvocationOutcome::Completed(response) => {
            apply_plugin_command_response(
                client, session_id, controls, &plugin_id, slash_name, response,
            )
            .await
        }
        CommandInvocationOutcome::Failed(failure) => {
            WebSlashExecution::Executed(BrowserCommandResult {
                success: false,
                message: failure.message,
                clipboard: None,
                needs_terminal: false,
            })
        }
        CommandInvocationOutcome::Unknown(failure) => {
            WebSlashExecution::Executed(BrowserCommandResult {
                success: false,
                message: format!("Command outcome unknown: {}", failure.message),
                clipboard: None,
                needs_terminal: false,
            })
        }
    }
}

async fn apply_plugin_model_update(
    client: &BcodeClient,
    session_id: SessionId,
    controls: &SessionControlsCatalog,
    updated_provider: Option<&str>,
    model_id: &str,
) -> Result<(), String> {
    if let Some(reason) = &controls.model_unavailable_reason {
        return Err(format!("Model update failed: {reason}"));
    }
    let choice = controls
        .models
        .iter()
        .find(|choice| {
            choice.model_id == model_id
                && updated_provider.is_none_or(|provider| choice.provider_plugin_id == provider)
        })
        .ok_or_else(|| {
            format!("Model update failed: model \"{model_id}\" is not offered for this session.")
        })?;
    if !choice.available {
        return Err(format!(
            "Model update failed: {}",
            choice
                .unavailable_reason
                .as_deref()
                .unwrap_or("the requested model is unavailable.")
        ));
    }
    apply_model_choice(client, session_id, choice)
        .await
        .map_err(|error| format!("Model update failed: {}", controls_error_message(&error)))
}

async fn apply_plugin_thinking_update(
    client: &BcodeClient,
    session_id: SessionId,
    controls: &SessionControlsCatalog,
    thinking: bcode_command::bpdl::commands::ReasoningEffort,
) -> Result<(), String> {
    if let Some(reason) = &controls.effort_unavailable_reason {
        return Err(format!("Reasoning update failed: {reason}"));
    }
    let effort = match thinking {
        bcode_command::bpdl::commands::ReasoningEffort::Low => "low",
        bcode_command::bpdl::commands::ReasoningEffort::Medium => "medium",
        bcode_command::bpdl::commands::ReasoningEffort::High => "high",
    };
    if !controls.allows_effort(Some(effort)) {
        return Err(format!(
            "Reasoning update failed: unsupported reasoning effort '{effort}'."
        ));
    }
    let status = client
        .session_model_status(session_id)
        .await
        .map_err(|error| {
            format!(
                "Reasoning update failed: {}",
                controls_error_message(&error)
            )
        })?;
    execute_session_view_action(
        client,
        SessionViewAction::SetReasoning {
            session_id,
            effort: Some(effort.to_owned()),
            summary: status.reasoning_summary,
        },
    )
    .await
    .map(|_| ())
    .map_err(|error| {
        format!(
            "Reasoning update failed: {}",
            controls_error_message(&error)
        )
    })
}

async fn apply_plugin_command_updates(
    client: &BcodeClient,
    session_id: SessionId,
    controls: &SessionControlsCatalog,
    updated_provider: Option<&str>,
    updated_model: Option<&str>,
    updated_thinking: Option<bcode_command::bpdl::commands::ReasoningEffort>,
) -> (bool, Vec<String>) {
    let mut errors = Vec::new();
    let model_updated = if let Some(model_id) = updated_model {
        match apply_plugin_model_update(client, session_id, controls, updated_provider, model_id)
            .await
        {
            Ok(()) => true,
            Err(error) => {
                errors.push(error);
                false
            }
        }
    } else {
        false
    };
    let thinking_updated = if let Some(thinking) = updated_thinking {
        match apply_plugin_thinking_update(client, session_id, controls, thinking).await {
            Ok(()) => true,
            Err(error) => {
                errors.push(error);
                false
            }
        }
    } else {
        false
    };
    (model_updated || thinking_updated, errors)
}

async fn apply_plugin_command_response(
    client: &BcodeClient,
    session_id: SessionId,
    controls: &SessionControlsCatalog,
    plugin_id: &str,
    slash_name: &str,
    response: bcode_command::InvokeCommandResponse,
) -> WebSlashExecution {
    let mut status_parts = Vec::new();
    let mut clipboard = None;
    let mut needs_terminal = false;

    if let Some(message) = response.message
        && !message.trim().is_empty()
    {
        status_parts.push(message);
    }
    let (mut has_web_effect, update_errors) = apply_plugin_command_updates(
        client,
        session_id,
        controls,
        response.updated_provider.as_deref(),
        response.updated_model.as_deref(),
        response.updated_thinking,
    )
    .await;
    let updates_failed = !update_errors.is_empty();
    status_parts.extend(update_errors);
    for effect in response.effects {
        match effect {
            CommandEffect::Status { message } => {
                if !message.trim().is_empty() {
                    status_parts.push(message);
                }
                has_web_effect = true;
            }
            CommandEffect::CopyText { text } => {
                clipboard = Some(text);
                has_web_effect = true;
            }
            CommandEffect::AppendText { text, format } => {
                let note_id = SessionId::new().to_string();
                if client
                    .append_presentation_note(
                        session_id,
                        plugin_id.to_owned(),
                        note_id,
                        text.clone(),
                        format,
                    )
                    .await
                    .is_err()
                {
                    status_parts.push(text);
                }
                has_web_effect = true;
            }
            CommandEffect::OpenSession {
                session_id: target, ..
            } => {
                status_parts.push(format!(
                    "/{slash_name} requested switching to session {}, which requires the terminal or opening it from the Sessions list.",
                    bcode_command::session_id(target)
                ));
                needs_terminal = true;
            }
            CommandEffect::OpenXray { .. }
            | CommandEffect::OpenPluginSurface { .. }
            | CommandEffect::ToggleSurface { .. } => {
                needs_terminal = true;
            }
        }
    }
    if needs_terminal && !has_web_effect && !updates_failed && status_parts.is_empty() {
        return WebSlashExecution::NeedsTerminal(format!(
            "/{slash_name} requires the terminal to open its screen."
        ));
    }
    if needs_terminal
        && !status_parts
            .iter()
            .any(|part| part.to_ascii_lowercase().contains("terminal"))
    {
        status_parts.push(format!(
            "/{slash_name} requested a screen that requires the terminal."
        ));
    }
    let message = if status_parts.is_empty() {
        if response.success && !updates_failed {
            format!("/{slash_name} completed.")
        } else {
            format!("/{slash_name} failed.")
        }
    } else {
        status_parts.join(" ")
    };
    WebSlashExecution::Executed(BrowserCommandResult {
        success: response.success && !needs_terminal && !updates_failed,
        message,
        clipboard,
        needs_terminal,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_provider_auth_models::external::{
        ExternalAuthConnection, ExternalAuthGrant, ExternalAuthTarget, ExternalConnectionStatus,
    };

    fn connection(
        binding_id: &str,
        plugin_id: &str,
        application: &str,
        status: ExternalConnectionStatus,
        recommended_models: &[&str],
    ) -> ExternalAuthConnection {
        ExternalAuthConnection {
            grant: ExternalAuthGrant {
                binding_id: binding_id.to_owned(),
                application: application.to_owned(),
                target: ExternalAuthTarget {
                    plugin_id: plugin_id.to_owned(),
                    provider_id: "fake".to_owned(),
                    method_id: "api_key".to_owned(),
                    source_id: "src".to_owned(),
                },
                approved_at_unix: 1,
                account_fingerprint: None,
            },
            status,
            recommended_models: recommended_models.iter().map(|m| (*m).to_owned()).collect(),
        }
    }

    #[test]
    fn external_connection_models_distinguish_multiple_connections_and_readiness_reasons() {
        let providers = BTreeMap::from([("bcode.fake".to_owned(), "Fake".to_owned())]);
        let connections = vec![
            connection(
                "conn-aaaa1111",
                "bcode.fake",
                "Codex",
                ExternalConnectionStatus::Ready {
                    expires_at_unix: None,
                },
                &["shared-model"],
            ),
            connection(
                "conn-bbbb2222",
                "bcode.fake",
                "Codex",
                ExternalConnectionStatus::Ready {
                    expires_at_unix: None,
                },
                &["shared-model"],
            ),
            connection(
                "conn-cccc3333",
                "bcode.fake",
                "Claude",
                ExternalConnectionStatus::Expired,
                &["expired-model"],
            ),
        ];
        let mut models = Vec::new();
        collect_external_connection_models_from_list(
            &connections,
            &providers,
            &mut models,
            Some("bcode.fake"),
            Some("conn-bbbb2222"),
            &|model_id| model_id == "shared-model",
            None,
        );
        assert_eq!(models.len(), 3);
        assert_eq!(
            models[0].external_auth_binding.as_deref(),
            Some("conn-aaaa1111")
        );
        assert!(!models[0].current);
        assert!(models[0].available);
        assert_eq!(
            models[1].external_auth_binding.as_deref(),
            Some("conn-bbbb2222")
        );
        assert!(models[1].current);
        assert!(models[1].available);
        assert_ne!(models[0].choice_key(), models[1].choice_key());
        assert_ne!(models[0].label(), models[1].label());
        assert!(!models[2].available);
        assert!(
            models[2]
                .unavailable_reason
                .as_deref()
                .unwrap_or("")
                .contains("expired")
        );
    }
}
