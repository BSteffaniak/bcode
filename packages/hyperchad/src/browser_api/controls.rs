//! Allowlisted, observation-fenced controls. Never accepts `SessionViewAction`,
//! execution settings, generic invocation or host-owned exchange resolutions.
use bcode_session_view_models::controls::{
    BrowserCommandResult, MAX_COMMAND_INPUT_BYTES, ModelChoiceView, SessionControlsCatalog,
    normalize_session_name, parse_slash_command_name,
};
use bcode_session_view_models::{SessionViewAction, SessionViewSnapshot};
use hyperchad::{renderer::Content, router::RouteRequest};
use serde::Deserialize;

use super::{
    BACKEND_TIMEOUT, BrowserActionResponse, ObservationGuard, error, error_with_message,
    json_content, parse_body,
};
use crate::session_controls::{self, WebSlashExecution};
use crate::{HyperChadAppState, InteractionForm, InteractionInputKind, InteractionSubmissionGuard};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ControlRequest {
    session_id: bcode_session_models::SessionId,
    epoch: bcode_session_models::SessionId,
    revision: u64,
    action: Control,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Control {
    CancelTurn {
        turn_id: String,
    },
    Permission {
        permission_id: String,
        approved: bool,
        remember: bool,
        #[serde(default)]
        remember_scope: Option<bcode_session_models::PermissionRememberScope>,
    },
    PermissionBatch {
        batch_id: String,
        approved: bool,
    },
    /// Ask again for the external resources a `page` fence waits for.
    FenceApproval {
        page_id: String,
        source_digest: String,
    },
    Interaction {
        interaction_id: String,
        input: Input,
    },
    SetModel {
        provider_plugin_id: String,
        model_id: String,
        #[serde(default)]
        account_reference: Option<String>,
        #[serde(default)]
        external_auth_binding: Option<String>,
    },
    SetAgent {
        agent_id: String,
    },
    SetReasoning {
        #[serde(default)]
        effort: Option<String>,
    },
    CompactContext,
    RenameSession {
        #[serde(default)]
        name: Option<String>,
    },
    RunCommand {
        input: String,
    },
}

// Producer-neutral input, not an arbitrary final exchange resolution. In
// particular callers cannot send timed_out, failed, closed or host metadata.
#[derive(Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    Activate {
        control_id: String,
    },
    Change {
        control_id: String,
        value: serde_json::Value,
    },
    Focus {
        control_id: String,
    },
    Blur {
        control_id: String,
    },
    Navigate {
        direction: bcode_tool::InteractionNavigation,
    },
    Submit {
        value: Option<serde_json::Value>,
    },
    Cancel,
}

impl Input {
    fn form(
        self,
        session_id: bcode_session_models::SessionId,
        interaction_id: String,
    ) -> Result<InteractionForm, &'static str> {
        let mut form = InteractionForm {
            session_id: session_id.to_string(),
            interaction_id,
            kind: InteractionInputKind::Cancel,
            control_id: None,
            value: None,
            value_is_json: false,
            direction: None,
        };
        match self {
            Self::Activate { control_id } => {
                form.kind = InteractionInputKind::Activate;
                form.control_id = Some(control_id);
            }
            Self::Change { control_id, value } => {
                form.kind = InteractionInputKind::Change;
                form.control_id = Some(control_id);
                form.value =
                    Some(serde_json::to_string(&value).map_err(|_| "invalid_control_input")?);
                form.value_is_json = true;
            }
            Self::Focus { control_id } => {
                form.kind = InteractionInputKind::Focus;
                form.control_id = Some(control_id);
            }
            Self::Blur { control_id } => {
                form.kind = InteractionInputKind::Blur;
                form.control_id = Some(control_id);
            }
            Self::Navigate { direction } => {
                form.kind = InteractionInputKind::Navigate;
                form.direction = Some(
                    match direction {
                        bcode_tool::InteractionNavigation::Next => "next",
                        bcode_tool::InteractionNavigation::Previous => "previous",
                    }
                    .to_owned(),
                );
            }
            Self::Submit { value } => {
                form.kind = InteractionInputKind::Submit;
                form.value = value
                    .map(|value| serde_json::to_string(&value))
                    .transpose()
                    .map_err(|_| "invalid_control_input")?;
                form.value_is_json = true;
            }
            Self::Cancel => {}
        }
        if form.control_id.as_ref().is_some_and(|id| !valid_id(id)) {
            return Err("invalid_control_identity");
        }
        Ok(form)
    }
}

fn valid_id(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
}

fn permission_action(
    observed: &SessionViewSnapshot,
    fresh: &SessionViewSnapshot,
    session_id: bcode_session_models::SessionId,
    permission_id: String,
    approved: bool,
    remember: bool,
    remember_scope: Option<bcode_session_models::PermissionRememberScope>,
) -> Result<SessionViewAction, &'static str> {
    if !valid_id(&permission_id) {
        return Err("invalid_control_identity");
    }
    let previous = observed
        .permissions
        .iter()
        .find(|permission| permission.permission_id == permission_id && !permission.resolved)
        .ok_or("stale_control")?;
    let current = fresh
        .permissions
        .iter()
        .find(|permission| permission.permission_id == permission_id && !permission.resolved)
        .ok_or("stale_control")?;
    // A routed checkpoint can belong to a source session; hydration establishes
    // destination membership. Compare every displayed checkpoint field, not just ID.
    if previous != current
        || (remember && !current.can_remember)
        || remember_scope.is_some_and(|scope| {
            !approved
                || remember
                || !current
                    .remember_options
                    .iter()
                    .any(|option| option.scope == scope)
        })
        || fresh.session_id != Some(session_id)
    {
        return Err("stale_control");
    }
    Ok(SessionViewAction::ResolvePermission {
        permission_id,
        approved,
        remember,
        remember_scope,
    })
}

fn batch_action(
    observed: &SessionViewSnapshot,
    fresh: &SessionViewSnapshot,
    batch_id: String,
    approved: bool,
) -> Result<SessionViewAction, &'static str> {
    if !valid_id(&batch_id) {
        return Err("invalid_control_identity");
    }
    let members = |snapshot: &SessionViewSnapshot| {
        snapshot
            .permissions
            .iter()
            .filter(|permission| {
                !permission.resolved
                    && permission
                        .batch
                        .as_ref()
                        .is_some_and(|batch| batch.batch_id == batch_id)
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let previous = members(observed);
    let current = members(fresh);
    if previous.is_empty() || previous != current {
        return Err("stale_control");
    }
    let count = current.len();
    let mut indices = std::collections::BTreeSet::new();
    if current.iter().any(|permission| {
        permission.batch.as_ref().is_none_or(|batch| {
            batch.call_count != count
                || batch.call_index >= count
                || !indices.insert(batch.call_index)
        })
    }) {
        return Err("incomplete_permission_batch");
    }
    Ok(SessionViewAction::ResolvePermissionBatch { batch_id, approved })
}

fn validate_cancel_turn(
    observed: &SessionViewSnapshot,
    fresh: &SessionViewSnapshot,
    turn_id: &str,
) -> Result<(), &'static str> {
    if !valid_id(turn_id) {
        return Err("invalid_control_identity");
    }
    if observed.runtime.active_turn_id.as_deref() != Some(turn_id)
        || fresh.runtime.active_turn_id.as_deref() != Some(turn_id)
    {
        return Err("stale_control");
    }
    Ok(())
}

fn validate_set_model(
    observed_controls: Option<&SessionControlsCatalog>,
    fresh_controls: &SessionControlsCatalog,
    provider_plugin_id: &str,
    model_id: &str,
    account_reference: Option<&str>,
    external_auth_binding: Option<&str>,
) -> Result<ModelChoiceView, &'static str> {
    if !valid_id(provider_plugin_id)
        || !valid_id(model_id)
        || account_reference.is_some_and(|value| !valid_id(value))
        || external_auth_binding.is_some_and(|value| !valid_id(value))
    {
        return Err("invalid_control_identity");
    }
    let observed = observed_controls.ok_or("stale_control")?;
    observed
        .find_available_model(
            provider_plugin_id,
            model_id,
            account_reference,
            external_auth_binding,
        )
        .ok_or("stale_control")?;
    fresh_controls
        .find_available_model(
            provider_plugin_id,
            model_id,
            account_reference,
            external_auth_binding,
        )
        .cloned()
        .ok_or("stale_control")
}

fn validate_set_agent(
    observed_controls: Option<&SessionControlsCatalog>,
    fresh_controls: &SessionControlsCatalog,
    agent_id: &str,
) -> Result<(), &'static str> {
    if !valid_id(agent_id) {
        return Err("invalid_control_identity");
    }
    let observed = observed_controls.ok_or("stale_control")?;
    observed
        .find_available_agent(agent_id)
        .ok_or("stale_control")?;
    fresh_controls
        .find_available_agent(agent_id)
        .ok_or("stale_control")?;
    Ok(())
}

fn validate_set_reasoning(
    observed_controls: Option<&SessionControlsCatalog>,
    fresh_controls: &SessionControlsCatalog,
    effort: Option<&str>,
) -> Result<(), &'static str> {
    if effort.is_some_and(|value| !valid_id(value)) {
        return Err("invalid_control_identity");
    }
    let observed = observed_controls.ok_or("stale_control")?;
    if !observed.allows_effort(effort) || !fresh_controls.allows_effort(effort) {
        return Err("stale_control");
    }
    Ok(())
}

fn validate_compact_context(
    observed: &SessionViewSnapshot,
    fresh: &SessionViewSnapshot,
    observed_controls: Option<&SessionControlsCatalog>,
    fresh_controls: &SessionControlsCatalog,
) -> Result<(), &'static str> {
    let observed_controls = observed_controls.ok_or("stale_control")?;
    if !observed_controls.can_compact
        || !fresh_controls.can_compact
        || observed.runtime.active_turn_id.is_some()
        || fresh.runtime.active_turn_id.is_some()
    {
        return Err("stale_control");
    }
    Ok(())
}

fn validate_rename_session(
    observed_controls: Option<&SessionControlsCatalog>,
    fresh_controls: &SessionControlsCatalog,
    name: Option<&str>,
) -> Result<Option<String>, &'static str> {
    let normalized = normalize_session_name(name).map_err(|_| "invalid_control_input")?;
    let observed = observed_controls.ok_or("stale_control")?;
    if !observed.can_rename || !fresh_controls.can_rename {
        return Err("stale_control");
    }
    Ok(normalized)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FencedSlashCommand {
    CancelExactTurn(String),
    NoActiveTurnToCancel,
    Dispatch,
}

fn same_model_choice_identity(left: &ModelChoiceView, right: &ModelChoiceView) -> bool {
    left.provider_plugin_id == right.provider_plugin_id
        && left.model_id == right.model_id
        && left.account_reference == right.account_reference
        && left.external_auth_binding == right.external_auth_binding
}

fn validate_thinking_slash_command(
    observed_catalog: &SessionControlsCatalog,
    fresh_controls: &SessionControlsCatalog,
    name: &str,
    parts: &[&str],
) -> Result<(), &'static str> {
    match (name, parts.get(1).copied(), parts.get(2).copied()) {
        ("thinking", Some("mode" | "show" | "hide" | "toggle"), _)
        | ("thinking", None | Some("effort" | "summary"), None)
        | (_, Some("status" | "capabilities") | None, _) => Ok(()),
        ("thinking", Some("summary"), Some(value)) => {
            let ok = if value == "default" {
                observed_catalog.effort_unavailable_reason.is_none()
                    && fresh_controls.effort_unavailable_reason.is_none()
            } else {
                observed_catalog.allows_summary(value) && fresh_controls.allows_summary(value)
            };
            if ok { Ok(()) } else { Err("stale_control") }
        }
        ("thinking", Some("effort"), Some(value)) | (_, Some(value), _) => {
            let target = (value != "default").then_some(value);
            if observed_catalog.allows_effort(target) && fresh_controls.allows_effort(target) {
                Ok(())
            } else {
                Err("stale_control")
            }
        }
    }
}

fn validate_agent_slash_command(
    observed_catalog: &SessionControlsCatalog,
    fresh_controls: &SessionControlsCatalog,
    requested: &str,
) -> Result<(), &'static str> {
    let obs_agent = session_controls::resolve_agent_command_choice(observed_catalog, requested)
        .filter(|agent| agent.available)
        .ok_or("stale_control")?;
    let fresh_agent = session_controls::resolve_agent_command_choice(fresh_controls, requested)
        .filter(|agent| agent.available)
        .ok_or("stale_control")?;
    if obs_agent.agent_id != fresh_agent.agent_id {
        return Err("stale_control");
    }
    Ok(())
}

fn validate_model_slash_command(
    observed_catalog: &SessionControlsCatalog,
    fresh_controls: &SessionControlsCatalog,
    is_provider: bool,
    rest: &str,
) -> Result<(), &'static str> {
    let (obs_choice, fresh_choice) = if is_provider {
        (
            session_controls::resolve_provider_command_choice(observed_catalog, rest),
            session_controls::resolve_provider_command_choice(fresh_controls, rest),
        )
    } else {
        (
            session_controls::resolve_model_command_choice(observed_catalog, rest)
                .filter(|choice| choice.available),
            session_controls::resolve_model_command_choice(fresh_controls, rest)
                .filter(|choice| choice.available),
        )
    };
    let (Some(obs), Some(fresh)) = (obs_choice, fresh_choice) else {
        return Err("stale_control");
    };
    if !same_model_choice_identity(obs, fresh) {
        return Err("stale_control");
    }
    Ok(())
}

fn validate_run_command(
    observed: &SessionViewSnapshot,
    fresh: &SessionViewSnapshot,
    observed_controls: Option<&SessionControlsCatalog>,
    fresh_controls: &SessionControlsCatalog,
    input: &str,
) -> Result<FencedSlashCommand, &'static str> {
    if input.len() > MAX_COMMAND_INPUT_BYTES
        || input.trim().is_empty()
        || input
            .chars()
            .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
    {
        return Err("invalid_control_input");
    }
    let name = parse_slash_command_name(input).ok_or("invalid_control_input")?;
    let observed_catalog = observed_controls.ok_or("stale_control")?;
    if observed_catalog.find_command(name).is_none() || fresh_controls.find_command(name).is_none()
    {
        return Err("stale_control");
    }
    let trimmed = input.trim();
    let rest = trimmed
        .strip_prefix('/')
        .and_then(|value| value.split_once(char::is_whitespace))
        .map_or("", |(_, remainder)| remainder.trim());
    let parts: Vec<&str> = trimmed
        .strip_prefix('/')
        .unwrap_or("")
        .split_whitespace()
        .collect();
    match name {
        "stop" => match (
            observed.runtime.active_turn_id.as_deref(),
            fresh.runtime.active_turn_id.as_deref(),
        ) {
            (Some(obs_turn), Some(fresh_turn)) if obs_turn == fresh_turn => {
                Ok(FencedSlashCommand::CancelExactTurn(obs_turn.to_owned()))
            }
            (None, None) => Ok(FencedSlashCommand::NoActiveTurnToCancel),
            _ => Err("stale_control"),
        },
        "compact" => {
            validate_compact_context(observed, fresh, observed_controls, fresh_controls)?;
            Ok(FencedSlashCommand::Dispatch)
        }
        "rename" => {
            validate_rename_session(observed_controls, fresh_controls, Some(rest))?;
            Ok(FencedSlashCommand::Dispatch)
        }
        "model" | "models" | "set-model" if !rest.is_empty() => {
            validate_model_slash_command(observed_catalog, fresh_controls, false, rest)?;
            Ok(FencedSlashCommand::Dispatch)
        }
        "provider" | "set-provider" if !rest.is_empty() => {
            validate_model_slash_command(observed_catalog, fresh_controls, true, rest)?;
            Ok(FencedSlashCommand::Dispatch)
        }
        "thinking" | "effort" => {
            validate_thinking_slash_command(observed_catalog, fresh_controls, name, &parts)?;
            Ok(FencedSlashCommand::Dispatch)
        }
        "agent" if !rest.is_empty() => {
            validate_agent_slash_command(observed_catalog, fresh_controls, rest)?;
            Ok(FencedSlashCommand::Dispatch)
        }
        other
            if observed_catalog
                .find_command("agent")
                .is_some_and(|cmd| cmd.matches(other) && other != "agent") =>
        {
            validate_agent_slash_command(observed_catalog, fresh_controls, other)?;
            Ok(FencedSlashCommand::Dispatch)
        }
        _ => Ok(FencedSlashCommand::Dispatch),
    }
}

const fn is_session_control(control: &Control) -> bool {
    matches!(
        control,
        Control::SetModel { .. }
            | Control::SetAgent { .. }
            | Control::SetReasoning { .. }
            | Control::CompactContext
            | Control::RenameSession { .. }
            | Control::RunCommand { .. }
    )
}

impl HyperChadAppState {
    pub(super) async fn browser_control(&self, request: RouteRequest) -> Content {
        if !self.authorizes(&request) {
            return error("unauthorized");
        }
        let query: ControlRequest = match parse_body(&request) {
            Ok(value) => value,
            Err(code) => return error(code),
        };
        let Some(mut observations) = self.browser_turn().await else {
            return error("browser_busy");
        };
        let guard = ObservationGuard {
            session_id: query.session_id,
            epoch: query.epoch,
            revision: query.revision,
        };
        let observed = match observations.guarded_snapshot(&guard) {
            Ok(value) => value.clone(),
            Err(code) => return error(code),
        };
        let permissions = observations
            .permissions
            .get(&query.session_id)
            .cloned()
            .unwrap_or_default();
        let observed_controls = observations.controls.get(&query.session_id).cloned();
        // Consume this observation before any controller mutation or admission.
        // A retry must first refresh; this is not an exactly-once receipt.
        let Some(next_revision) = observations.revision.checked_add(1) else {
            return error("revision_exhausted");
        };
        observations.revision = next_revision;
        if let Some((revision, _)) = observations.snapshots.get_mut(&query.session_id) {
            *revision = next_revision;
        }
        // This lock bounds concurrent browser mutations. A timeout is not rejection;
        // durable interactions retain their exact operation until a server receipt arrives.
        match Box::pin(tokio::time::timeout(
            BACKEND_TIMEOUT,
            self.execute_browser_control(
                query.session_id,
                &observed,
                &permissions,
                observed_controls.as_ref(),
                query.action,
            ),
        ))
        .await
        {
            Ok(Ok(content)) => content,
            Ok(Err(code)) => error(code),
            Err(_) => error("control_outcome_unknown"),
        }
    }

    async fn try_durable_browser_control(
        &self,
        session_id: bcode_session_models::SessionId,
        observed: &SessionViewSnapshot,
        control: &Control,
    ) -> Result<bool, &'static str> {
        let Control::Interaction {
            interaction_id,
            input,
        } = control
        else {
            return Ok(false);
        };
        {
            let controllers = self
                .interaction_controllers
                .lock()
                .map_err(|_| "control_state_unavailable")?;
            let retry = controllers.pending_operations.contains_key(interaction_id);
            if !retry
                && (!controllers.durable_sessions.contains(&session_id)
                    || controllers.is_legacy(session_id, interaction_id))
            {
                return Ok(false);
            }
            if !valid_id(interaction_id) {
                return Err("stale_control");
            }
            if !retry {
                // An identity the observer never saw is stale; one it saw without a committed
                // controller here is unavailable.
                let previous = observed
                    .interactions
                    .iter()
                    .find(|item| item.interaction_id == *interaction_id)
                    .ok_or("stale_control")?;
                let committed = controllers
                    .durable
                    .get(interaction_id)
                    .map(|view| controllers.summary(view))
                    .ok_or("control_state_unavailable")?;
                drop(controllers);
                if previous != &committed {
                    return Err("stale_control");
                }
            }
        }
        let form = input.clone().form(session_id, interaction_id.clone())?;
        let semantic =
            crate::interaction_input_from_form(&form).map_err(|_| "invalid_control_input")?;
        self.durable_interaction_input(session_id, interaction_id, semantic)
            .await
            .map_err(|_| "control_outcome_unknown")
    }

    async fn execute_browser_control(
        &self,
        session_id: bcode_session_models::SessionId,
        observed: &SessionViewSnapshot,
        permissions: &super::permissions::PermissionObservation,
        observed_controls: Option<&SessionControlsCatalog>,
        control: Control,
    ) -> Result<Content, &'static str> {
        if let Control::FenceApproval {
            page_id,
            source_digest,
        } = &control
        {
            return self
                .request_fence_approval(session_id, page_id, source_digest)
                .await;
        }
        self.execute_session_control(
            session_id,
            observed,
            permissions,
            observed_controls,
            control,
        )
        .await
    }

    async fn execute_session_control(
        &self,
        session_id: bcode_session_models::SessionId,
        observed: &SessionViewSnapshot,
        permissions: &super::permissions::PermissionObservation,
        observed_controls: Option<&SessionControlsCatalog>,
        control: Control,
    ) -> Result<Content, &'static str> {
        if self
            .try_durable_browser_control(session_id, observed, &control)
            .await?
        {
            return Ok(json_content(&BrowserActionResponse {
                schema_version: 1,
                outcome: bcode_session_view_models::SessionViewActionOutcome::None,
                command: None,
            }));
        }
        let mut fresh = self
            .session_snapshot(session_id)
            .await
            .map_err(|_| "control_state_unavailable")?;
        if let Control::CancelTurn { turn_id } = &control {
            validate_cancel_turn(observed, &fresh, turn_id)?;
            return self.cancel_browser_turn(session_id, turn_id.clone()).await;
        }
        if is_session_control(&control) {
            return self
                .execute_catalog_control(session_id, observed, &fresh, observed_controls, control)
                .await;
        }
        if !matches!(&control, Control::Interaction { .. }) {
            self.browser_permission_observation(session_id, &mut fresh)
                .await?;
        }
        if let Some(content) = self
            .try_permission_browser_control(session_id, observed, &fresh, permissions, &control)
            .await?
        {
            return Ok(content);
        }
        let Control::Interaction {
            interaction_id,
            input,
        } = control
        else {
            return Err("invalid_control");
        };
        self.execute_browser_interaction(session_id, observed, &fresh, interaction_id, input)
            .await
    }

    async fn try_permission_browser_control(
        &self,
        session_id: bcode_session_models::SessionId,
        observed: &SessionViewSnapshot,
        fresh: &SessionViewSnapshot,
        permissions: &super::permissions::PermissionObservation,
        control: &Control,
    ) -> Result<Option<Content>, &'static str> {
        let decision = match control {
            Control::Permission {
                permission_id,
                approved,
                remember,
                remember_scope,
            } => {
                permission_action(
                    observed,
                    fresh,
                    session_id,
                    permission_id.clone(),
                    *approved,
                    *remember,
                    *remember_scope,
                )?;
                Some((
                    permissions.decision(
                        session_id,
                        Some(permission_id),
                        None,
                        *approved,
                        *remember,
                        *remember_scope,
                    )?,
                    false,
                ))
            }
            Control::PermissionBatch { batch_id, approved } => {
                batch_action(observed, fresh, batch_id.clone(), *approved)?;
                Some((
                    permissions.decision(
                        session_id,
                        None,
                        Some(batch_id),
                        *approved,
                        false,
                        None,
                    )?,
                    true,
                ))
            }
            _ => None,
        };
        let Some((decision, batch)) = decision else {
            return Ok(None);
        };
        let result = self
            .client
            .resolve_permissions_conditional(decision)
            .await
            .map_err(|_| "control_outcome_unknown")?;
        let bcode_session_models::ConditionalPermissionResult::Resolved { resolved } = result
        else {
            return Err("conditional_permission_not_resolved");
        };
        let outcome = if batch {
            bcode_session_view_models::SessionViewActionOutcome::PermissionBatchResolved {
                resolved_count: resolved,
            }
        } else {
            bcode_session_view_models::SessionViewActionOutcome::PermissionResolved {
                resolved: resolved == 1,
            }
        };
        Ok(Some(json_content(&BrowserActionResponse {
            schema_version: 1,
            outcome,
            command: None,
        })))
    }

    async fn execute_catalog_action(
        &self,
        session_id: bcode_session_models::SessionId,
        action: SessionViewAction,
    ) -> Result<Content, &'static str> {
        match bcode_session_view::execute_session_view_action(&self.client, action).await {
            Ok(outcome) => {
                self.invalidate_session_controls(session_id);
                Ok(json_content(&BrowserActionResponse {
                    schema_version: 1,
                    outcome,
                    command: None,
                }))
            }
            Err(err) => Ok(error_with_message(
                "control_rejected",
                &session_controls::controls_error_message(&err),
            )),
        }
    }

    async fn execute_catalog_control(
        &self,
        session_id: bcode_session_models::SessionId,
        observed: &SessionViewSnapshot,
        fresh: &SessionViewSnapshot,
        observed_controls: Option<&SessionControlsCatalog>,
        control: Control,
    ) -> Result<Content, &'static str> {
        let fresh_controls =
            session_controls::load_session_controls(&self.client, session_id, fresh).await;
        match control {
            Control::SetModel {
                provider_plugin_id,
                model_id,
                account_reference,
                external_auth_binding,
            } => {
                let choice = validate_set_model(
                    observed_controls,
                    &fresh_controls,
                    &provider_plugin_id,
                    &model_id,
                    account_reference.as_deref(),
                    external_auth_binding.as_deref(),
                )?;
                match session_controls::apply_model_choice(&self.client, session_id, &choice).await
                {
                    Ok(()) => {
                        self.invalidate_session_controls(session_id);
                        Ok(json_content(&BrowserActionResponse {
                            schema_version: 1,
                            outcome: bcode_session_view_models::SessionViewActionOutcome::None,
                            command: None,
                        }))
                    }
                    Err(err) => Ok(error_with_message(
                        "control_rejected",
                        &session_controls::controls_error_message(&err),
                    )),
                }
            }
            Control::SetAgent { agent_id } => {
                validate_set_agent(observed_controls, &fresh_controls, &agent_id)?;
                self.execute_catalog_action(
                    session_id,
                    SessionViewAction::SetAgent {
                        session_id,
                        agent_id,
                    },
                )
                .await
            }
            Control::SetReasoning { effort } => {
                validate_set_reasoning(observed_controls, &fresh_controls, effort.as_deref())?;
                self.execute_set_reasoning_control(session_id, effort).await
            }
            Control::CompactContext => {
                validate_compact_context(observed, fresh, observed_controls, &fresh_controls)?;
                self.execute_catalog_action(
                    session_id,
                    SessionViewAction::CompactContext { session_id },
                )
                .await
            }
            Control::RenameSession { name } => {
                let normalized =
                    validate_rename_session(observed_controls, &fresh_controls, name.as_deref())?;
                self.execute_catalog_action(
                    session_id,
                    SessionViewAction::RenameSession {
                        session_id,
                        name: normalized,
                    },
                )
                .await
            }
            Control::RunCommand { input } => {
                let fenced = validate_run_command(
                    observed,
                    fresh,
                    observed_controls,
                    &fresh_controls,
                    &input,
                )?;
                self.execute_fenced_slash_command(
                    session_id,
                    fresh,
                    &fresh_controls,
                    &input,
                    fenced,
                )
                .await
            }
            _ => Err("invalid_control"),
        }
    }

    async fn execute_set_reasoning_control(
        &self,
        session_id: bcode_session_models::SessionId,
        effort: Option<String>,
    ) -> Result<Content, &'static str> {
        let status = match self.client.session_model_status(session_id).await {
            Ok(status) => status,
            Err(err) => {
                return Ok(error_with_message(
                    "control_rejected",
                    &session_controls::controls_error_message(&err),
                ));
            }
        };
        self.execute_catalog_action(
            session_id,
            SessionViewAction::SetReasoning {
                session_id,
                effort,
                summary: status.reasoning_summary,
            },
        )
        .await
    }

    async fn execute_fenced_slash_command(
        &self,
        session_id: bcode_session_models::SessionId,
        fresh: &SessionViewSnapshot,
        fresh_controls: &SessionControlsCatalog,
        input: &str,
        fenced: FencedSlashCommand,
    ) -> Result<Content, &'static str> {
        match fenced {
            FencedSlashCommand::CancelExactTurn(turn_id) => {
                let cancelled = self
                    .client
                    .cancel_exact_session_turn(session_id, turn_id)
                    .await
                    .map_err(|_| "control_outcome_unknown")?;
                self.invalidate_session_controls(session_id);
                Ok(json_content(&BrowserActionResponse {
                    schema_version: 1,
                    outcome: bcode_session_view_models::SessionViewActionOutcome::Cancelled {
                        cancelled,
                    },
                    command: Some(BrowserCommandResult {
                        success: true,
                        message: if cancelled {
                            "Turn cancelled.".to_owned()
                        } else {
                            "No active turn to cancel.".to_owned()
                        },
                        clipboard: None,
                        needs_terminal: false,
                    }),
                }))
            }
            FencedSlashCommand::NoActiveTurnToCancel => Ok(json_content(&BrowserActionResponse {
                schema_version: 1,
                outcome: bcode_session_view_models::SessionViewActionOutcome::None,
                command: Some(BrowserCommandResult {
                    success: true,
                    message: "No active turn to cancel.".to_owned(),
                    clipboard: None,
                    needs_terminal: false,
                }),
            })),
            FencedSlashCommand::Dispatch => {
                self.execute_run_command_control(session_id, fresh, fresh_controls, input)
                    .await
            }
        }
    }

    async fn execute_run_command_control(
        &self,
        session_id: bcode_session_models::SessionId,
        fresh: &SessionViewSnapshot,
        fresh_controls: &SessionControlsCatalog,
        input: &str,
    ) -> Result<Content, &'static str> {
        let execution = session_controls::execute_web_slash_command(
            &self.client,
            session_id,
            fresh,
            fresh_controls,
            &self.launch_working_directory,
            input,
        )
        .await
        .map_err(|_| "invalid_control_input")?;
        match execution {
            WebSlashExecution::Executed(result) => {
                self.invalidate_session_controls(session_id);
                Ok(json_content(&BrowserActionResponse {
                    schema_version: 1,
                    outcome: bcode_session_view_models::SessionViewActionOutcome::None,
                    command: Some(result),
                }))
            }
            WebSlashExecution::NeedsTerminal(message) => Ok(json_content(&BrowserActionResponse {
                schema_version: 1,
                outcome: bcode_session_view_models::SessionViewActionOutcome::None,
                command: Some(BrowserCommandResult {
                    success: false,
                    message,
                    clipboard: None,
                    needs_terminal: true,
                }),
            })),
            WebSlashExecution::Unknown { .. } => Err("stale_control"),
        }
    }
    /// Ask the daemon to raise the approval a fence's waiting resources need; it decides what
    /// still waits and raises the normal permission request.
    async fn request_fence_approval(
        &self,
        session_id: bcode_session_models::SessionId,
        page_id: &str,
        source_digest: &str,
    ) -> Result<Content, &'static str> {
        if !valid_id(page_id) || !valid_id(source_digest) {
            return Err("invalid_control_identity");
        }
        self.client
            .request_fence_approval(session_id, page_id.to_owned(), source_digest.to_owned())
            .await
            .map_err(|_| "control_outcome_unknown")?;
        Ok(json_content(&BrowserActionResponse {
            schema_version: 1,
            outcome: bcode_session_view_models::SessionViewActionOutcome::None,
            command: None,
        }))
    }

    async fn cancel_browser_turn(
        &self,
        session_id: bcode_session_models::SessionId,
        turn_id: String,
    ) -> Result<Content, &'static str> {
        let cancelled = self
            .client
            .cancel_exact_session_turn(session_id, turn_id)
            .await
            .map_err(|_| "control_outcome_unknown")?;
        Ok(json_content(&BrowserActionResponse {
            schema_version: 1,
            outcome: bcode_session_view_models::SessionViewActionOutcome::Cancelled { cancelled },
            command: None,
        }))
    }

    async fn execute_browser_interaction(
        &self,
        session_id: bcode_session_models::SessionId,
        observed: &SessionViewSnapshot,
        fresh: &SessionViewSnapshot,
        interaction_id: String,
        input: Input,
    ) -> Result<Content, &'static str> {
        if !valid_id(&interaction_id) {
            return Err("invalid_control_identity");
        }
        let semantic = crate::interaction_input_from_form(
            &input.clone().form(session_id, interaction_id.clone())?,
        )
        .map_err(|_| "invalid_control_input")?;
        if self
            .durable_interaction_input(session_id, &interaction_id, semantic)
            .await
            .map_err(|_| "control_outcome_unknown")?
        {
            return Ok(json_content(&BrowserActionResponse {
                schema_version: 1,
                outcome: bcode_session_view_models::SessionViewActionOutcome::None,
                command: None,
            }));
        }
        let previous = observed
            .interactions
            .iter()
            .find(|value| value.interaction_id == interaction_id && !value.resolved)
            .ok_or("stale_control")?;
        let current = fresh
            .interactions
            .iter()
            .find(|value| value.interaction_id == interaction_id && !value.resolved)
            .ok_or("stale_control")?;
        if previous != current {
            return Err("stale_control");
        }
        let pending = self
            .client
            .inspect_pending_tool_exchange(&interaction_id)
            .await
            .map_err(|_| "control_state_unavailable")?
            .ok_or("stale_control")?;
        if !pending.is_addressed_to(session_id) {
            return Err("stale_control");
        }
        let exchange = pending.request;
        if current.producer_id.as_deref() != Some(exchange.producer_id.as_str())
            || current.exchange_schema.as_deref() != Some(exchange.schema.as_str())
            || current.exchange_schema_version != Some(exchange.schema_version)
        {
            return Err("stale_control");
        }
        let _submission = InteractionSubmissionGuard::acquire(
            &self.interaction_submissions,
            &exchange.exchange_id,
        )
        .map_err(|_| "control_busy")?;
        let form = input.form(session_id, interaction_id.clone())?;
        let input =
            crate::interaction_input_from_form(&form).map_err(|_| "invalid_control_input")?;
        let output = self
            .apply_local_interaction_input(&exchange, input)
            .map_err(|_| "control_adapter_unavailable")?;
        let resolution = match output {
            Some(bcode_tool::InteractionOutput::None | bcode_tool::InteractionOutput::Redraw) => {
                return Ok(json_content(&BrowserActionResponse {
                    schema_version: 1,
                    outcome: bcode_session_view_models::SessionViewActionOutcome::None,
                    command: None,
                }));
            }
            Some(bcode_tool::InteractionOutput::Submitted { payload }) => {
                bcode_session_models::ToolExchangeResolution::Responded { payload }
            }
            Some(bcode_tool::InteractionOutput::Cancelled) => {
                bcode_session_models::ToolExchangeResolution::Cancelled
            }
            None => {
                crate::generic_interaction_resolution(&form)
                    .map_err(|_| "invalid_control_input")?
                    .ok_or("control_adapter_unavailable")?
                    .0
            }
        };
        // Keep the shared interaction submission guard through resolution.
        let client = if crate::local_interaction_adapter(&exchange).is_none() {
            self.client
                .clone()
                .with_interaction_adapter(crate::generic_interaction_adapter(&exchange))
        } else {
            self.client.clone()
        };
        let resolved = client
            .resolve_tool_exchange(interaction_id, resolution)
            .await
            .map_err(|_| "control_outcome_unknown")?;
        crate::release_interaction_controller(&self.interaction_controllers, &exchange.exchange_id)
            .map_err(|_| "control_outcome_unknown")?;
        let outcome =
            bcode_session_view_models::SessionViewActionOutcome::InteractionResolved { resolved };
        Ok(json_content(&BrowserActionResponse::outcome(outcome)))
    }
}

impl BrowserActionResponse {
    const fn outcome(outcome: bcode_session_view_models::SessionViewActionOutcome) -> Self {
        Self {
            schema_version: 1,
            outcome,
            command: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn permission_controls_require_unchanged_pending_membership_and_complete_batch() {
        let session_id = bcode_session_models::SessionId::new();
        let permission = bcode_session_view_models::PermissionView {
            permission_id: "p".to_owned(),
            session_id: Some(session_id),
            tool_call_id: "call".to_owned(),
            tool_name: "tool".to_owned(),
            producer_plugin_id: None,
            arguments_json: "{}".to_owned(),
            batch: Some(bcode_session_view_models::PermissionBatchView {
                batch_id: "batch".to_owned(),
                call_index: 0,
                call_count: 1,
            }),
            agent_id: "agent".to_owned(),
            title: None,
            policy_source: None,
            detail: None,
            resolved: false,
            approved: None,
            can_remember: false,
            resources: Vec::new(),
            remember_options: Vec::new(),
            owner: None,
            settlement: None,
        };
        let mut observed = SessionViewSnapshot {
            session_id: Some(session_id),
            ..SessionViewSnapshot::empty()
        };
        observed.permissions.push(permission);
        let mut fresh = observed.clone();
        assert!(
            permission_action(
                &observed,
                &fresh,
                session_id,
                "p".to_owned(),
                true,
                false,
                None
            )
            .is_ok()
        );
        assert!(
            permission_action(
                &observed,
                &fresh,
                session_id,
                "p".to_owned(),
                true,
                true,
                None
            )
            .is_err()
        );
        assert!(batch_action(&observed, &fresh, "batch".to_owned(), true).is_ok());
        fresh.permissions[0].arguments_json = "changed".to_owned();
        assert!(
            permission_action(
                &observed,
                &fresh,
                session_id,
                "p".to_owned(),
                true,
                false,
                None
            )
            .is_err()
        );
        fresh = observed.clone();
        fresh.permissions[0].resolved = true;
        assert!(
            permission_action(
                &observed,
                &fresh,
                session_id,
                "p".to_owned(),
                false,
                false,
                None
            )
            .is_err()
        );
        observed.permissions[0].batch.as_mut().unwrap().call_count = 2;
        assert!(batch_action(&observed, &observed, "batch".to_owned(), true).is_err());
    }

    #[tokio::test]
    async fn untrusted_origin_rejects_control_before_body_or_backend_access() {
        let state = HyperChadAppState::new(bcode_client::BcodeClient::default_endpoint(), "secret")
            .with_browser_origins(&["https://embed.example".into()])
            .unwrap();
        let mut request = RouteRequest::from_path(
            "/api/tui/control?token=secret",
            hyperchad::router::RequestInfo::default(),
        );
        request
            .headers
            .insert("origin".into(), "https://evil.example".into());
        let Content::Raw { data, .. } = Box::pin(state.browser_control(request)).await else {
            panic!("authorization error envelope");
        };
        let value: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(value["error"], "unauthorized");
    }

    #[test]
    fn cancellation_requires_exact_observed_and_current_turn() {
        let mut observed = SessionViewSnapshot::empty();
        observed.runtime.active_turn_id = Some("turn-first".into());
        let mut fresh = observed.clone();
        assert_eq!(
            validate_cancel_turn(&observed, &fresh, "turn-first"),
            Ok(())
        );
        assert_eq!(
            validate_cancel_turn(&observed, &fresh, ""),
            Err("invalid_control_identity")
        );
        assert_eq!(
            validate_cancel_turn(&observed, &fresh, "turn-other"),
            Err("stale_control")
        );
        fresh.runtime.active_turn_id = Some("turn-next".into());
        assert_eq!(
            validate_cancel_turn(&observed, &fresh, "turn-first"),
            Err("stale_control")
        );
        assert_eq!(
            validate_cancel_turn(&observed, &fresh, "turn-next"),
            Err("stale_control")
        );
        fresh.runtime.active_turn_id = None;
        assert_eq!(
            validate_cancel_turn(&observed, &fresh, "turn-first"),
            Err("stale_control")
        );
        let control: Control =
            serde_json::from_str(r#"{"type":"cancel_turn","turn_id":"turn-first"}"#).unwrap();
        assert!(matches!(control, Control::CancelTurn { turn_id } if turn_id == "turn-first"));
        assert!(
            serde_json::from_str::<Control>(
                r#"{"type":"cancel_turn","turn_id":"turn-first","clear_queue":true}"#
            )
            .is_err()
        );
    }

    #[test]
    fn controls_reject_unbounded_authority_and_host_owned_resolutions() {
        for json in [
            r#"{"type":"submit_message","text":"shell"}"#,
            r#"{"type":"permission","permission_id":"p","approved":true,"remember":false,"execution":{}}"#,
            r#"{"type":"interaction","interaction_id":"i","input":{"type":"tick","elapsed_ms":1}}"#,
            r#"{"type":"interaction","interaction_id":"i","resolution":{"type":"failed"}}"#,
            r#"{"type":"set_model","provider_plugin_id":"p","model_id":"m","extra":1}"#,
            r#"{"type":"run_command","input":"/compact","allow_terminal":true}"#,
        ] {
            assert!(serde_json::from_str::<Control>(json).is_err(), "{json}");
        }
    }

    fn sample_controls_catalog() -> SessionControlsCatalog {
        use bcode_session_view_models::controls::{
            AgentChoiceView, EffortChoiceView, WebCommandChoiceView, WebCommandSource,
        };
        SessionControlsCatalog {
            models: vec![
                ModelChoiceView {
                    provider_plugin_id: "bcode.fake".into(),
                    provider_name: Some("Fake".into()),
                    model_id: "m1".into(),
                    display_name: "M1".into(),
                    account_reference: None,
                    external_auth_binding: None,
                    current: true,
                    available: true,
                    unavailable_reason: None,
                },
                ModelChoiceView {
                    provider_plugin_id: "bcode.fake".into(),
                    provider_name: Some("Fake".into()),
                    model_id: "denied".into(),
                    display_name: "Denied".into(),
                    account_reference: None,
                    external_auth_binding: None,
                    current: false,
                    available: false,
                    unavailable_reason: Some("Not available on this account.".into()),
                },
            ],
            agents: vec![AgentChoiceView {
                agent_id: "plan".into(),
                name: "Plan".into(),
                description: String::new(),
                aliases: vec!["plan".into()],
                read_only: true,
                current: false,
                available: true,
                unavailable_reason: None,
            }],
            efforts: vec![EffortChoiceView {
                value: "high".into(),
                current: false,
                is_default: false,
                available: true,
                unavailable_reason: None,
            }],
            can_compact: true,
            can_rename: true,
            commands: vec![
                WebCommandChoiceView {
                    name: "compact".into(),
                    aliases: Vec::new(),
                    usage: "/compact".into(),
                    description: "Compact".into(),
                    takes_arguments: false,
                    source: WebCommandSource::Builtin,
                },
                WebCommandChoiceView {
                    name: "stop".into(),
                    aliases: Vec::new(),
                    usage: "/stop".into(),
                    description: "Stop".into(),
                    takes_arguments: false,
                    source: WebCommandSource::Builtin,
                },
                WebCommandChoiceView {
                    name: "model".into(),
                    aliases: vec!["models".into(), "set-model".into()],
                    usage: "/model <id>".into(),
                    description: "Model".into(),
                    takes_arguments: true,
                    source: WebCommandSource::Builtin,
                },
                WebCommandChoiceView {
                    name: "provider".into(),
                    aliases: Vec::new(),
                    usage: "/provider <id>".into(),
                    description: "Provider".into(),
                    takes_arguments: true,
                    source: WebCommandSource::Builtin,
                },
                WebCommandChoiceView {
                    name: "agent".into(),
                    aliases: vec!["plan".into()],
                    usage: "/agent <id>".into(),
                    description: "Agent".into(),
                    takes_arguments: true,
                    source: WebCommandSource::Builtin,
                },
                WebCommandChoiceView {
                    name: "thinking".into(),
                    aliases: vec!["effort".into()],
                    usage: "/thinking <effort>".into(),
                    description: "Thinking".into(),
                    takes_arguments: true,
                    source: WebCommandSource::Builtin,
                },
            ],
            summary_values: vec!["concise".into(), "detailed".into()],
            ..SessionControlsCatalog::default()
        }
    }

    #[test]
    fn session_controls_validate_against_observed_and_fresh_catalogs() {
        let catalog = sample_controls_catalog();

        // Model: listed & available passes; unavailable or unlisted rejected.
        assert!(
            validate_set_model(Some(&catalog), &catalog, "bcode.fake", "m1", None, None).is_ok()
        );
        assert_eq!(
            validate_set_model(Some(&catalog), &catalog, "bcode.fake", "denied", None, None),
            Err("stale_control")
        );
        assert_eq!(
            validate_set_model(
                Some(&catalog),
                &catalog,
                "bcode.fake",
                "unlisted",
                None,
                None
            ),
            Err("stale_control")
        );
        assert_eq!(
            validate_set_model(None, &catalog, "bcode.fake", "m1", None, None),
            Err("stale_control")
        );

        // Agent: listed passes; unlisted rejected.
        assert_eq!(validate_set_agent(Some(&catalog), &catalog, "plan"), Ok(()));
        assert_eq!(
            validate_set_agent(Some(&catalog), &catalog, "unknown"),
            Err("stale_control")
        );

        // Reasoning effort: listed or None passes; unlisted rejected.
        assert_eq!(
            validate_set_reasoning(Some(&catalog), &catalog, Some("high")),
            Ok(())
        );
        assert_eq!(
            validate_set_reasoning(Some(&catalog), &catalog, None),
            Ok(())
        );
        assert_eq!(
            validate_set_reasoning(Some(&catalog), &catalog, Some("extreme")),
            Err("stale_control")
        );

        // Compact: allowed when idle & can_compact; rejected during active turn.
        let idle = SessionViewSnapshot::empty();
        let mut busy = SessionViewSnapshot::empty();
        busy.runtime.active_turn_id = Some("turn-1".into());
        assert_eq!(
            validate_compact_context(&idle, &idle, Some(&catalog), &catalog),
            Ok(())
        );
        assert_eq!(
            validate_compact_context(&idle, &busy, Some(&catalog), &catalog),
            Err("stale_control")
        );

        // Rename: trims & validates control characters.
        assert_eq!(
            validate_rename_session(Some(&catalog), &catalog, Some("  My Session  ")),
            Ok(Some("My Session".to_owned()))
        );
        assert_eq!(
            validate_rename_session(Some(&catalog), &catalog, Some("bad\nname")),
            Err("invalid_control_input")
        );

        // RunCommand: only listed web commands pass; unlisted/terminal-only/non-slash rejected.
        assert_eq!(
            validate_run_command(&idle, &idle, Some(&catalog), &catalog, "/compact"),
            Ok(FencedSlashCommand::Dispatch)
        );
        assert_eq!(
            validate_run_command(&idle, &busy, Some(&catalog), &catalog, "/compact"),
            Err("stale_control")
        );
        assert_eq!(
            validate_run_command(&idle, &idle, Some(&catalog), &catalog, "/theme"),
            Err("stale_control")
        );
        assert_eq!(
            validate_run_command(&idle, &idle, Some(&catalog), &catalog, "plain text"),
            Err("invalid_control_input")
        );
    }

    #[test]
    fn mutating_slash_commands_reject_replaced_turns_and_replaced_choices() {
        let catalog = sample_controls_catalog();
        let idle = SessionViewSnapshot::empty();
        let mut turn_a = SessionViewSnapshot::empty();
        turn_a.runtime.active_turn_id = Some("turn-a".into());
        let mut turn_b = SessionViewSnapshot::empty();
        turn_b.runtime.active_turn_id = Some("turn-b".into());

        // /stop cancels exact observed turn, and rejects turn replacement or newly started turn.
        assert_eq!(
            validate_run_command(&turn_a, &turn_a, Some(&catalog), &catalog, "/stop"),
            Ok(FencedSlashCommand::CancelExactTurn("turn-a".into()))
        );
        assert_eq!(
            validate_run_command(&turn_a, &turn_b, Some(&catalog), &catalog, "/stop"),
            Err("stale_control")
        );
        assert_eq!(
            validate_run_command(&idle, &turn_b, Some(&catalog), &catalog, "/stop"),
            Err("stale_control")
        );
        assert_eq!(
            validate_run_command(&idle, &idle, Some(&catalog), &catalog, "/stop"),
            Ok(FencedSlashCommand::NoActiveTurnToCancel)
        );

        // /model rejects when the resolved account/connection changed between observation and dispatch.
        let mut replaced_model = catalog.clone();
        replaced_model.models[0].account_reference = Some("acct-new".into());
        assert_eq!(
            validate_run_command(&idle, &idle, Some(&catalog), &catalog, "/model m1"),
            Ok(FencedSlashCommand::Dispatch)
        );
        assert_eq!(
            validate_run_command(&idle, &idle, Some(&catalog), &replaced_model, "/model m1"),
            Err("stale_control")
        );
        assert_eq!(
            validate_run_command(
                &idle,
                &idle,
                Some(&catalog),
                &replaced_model,
                "/provider bcode.fake"
            ),
            Err("stale_control")
        );

        // /agent and /thinking reject when availability changed between observation and dispatch.
        let mut no_plan = catalog.clone();
        no_plan.agents[0].available = false;
        assert_eq!(
            validate_run_command(&idle, &idle, Some(&catalog), &no_plan, "/plan"),
            Err("stale_control")
        );
        let mut no_high = catalog.clone();
        no_high.efforts.clear();
        assert_eq!(
            validate_run_command(&idle, &idle, Some(&catalog), &no_high, "/thinking high"),
            Err("stale_control")
        );
        assert_eq!(
            validate_run_command(
                &idle,
                &idle,
                Some(&catalog),
                &catalog,
                "/thinking summary concise"
            ),
            Ok(FencedSlashCommand::Dispatch)
        );
        assert_eq!(
            validate_run_command(
                &idle,
                &idle,
                Some(&catalog),
                &catalog,
                "/thinking summary unknown"
            ),
            Err("stale_control")
        );
    }
}
