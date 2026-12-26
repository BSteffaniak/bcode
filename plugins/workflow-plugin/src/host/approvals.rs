//! What a run's agents will likely ask a person about, read before the run is launched
//! (`run.preview_approvals`).
//!
//! The definition's agent steps are read statically (scripts start agents a static read cannot
//! see; they are previewed as the default agent), grouped by profile and tool allowlist, and the
//! agent-profile owner (`agent-profile/v1`, `preview-tool-approvals`) says which of each
//! agent's tools its rules make ask. Nothing here grants anything: the person chooses what to
//! pre-approve, and the launch records exactly that choice.

use std::sync::Arc;
use std::time::Duration;

use bcode_agent_profile::contract::{self, client};
use bcode_agent_profile::{
    PreviewToolApprovalsRequest, PreviewToolApprovalsResponse, ToolApprovalLikelihood,
};
use bcode_workflow::models::{Body, Step, StepKind, Workflow};
use bcode_workflow::{PluginCall, PluginServices};
use bcode_workflow_plugin_models::approvals::{
    AgentApprovals, ApprovalLikelihood, ApprovalPreview, ApprovalTool,
};

/// Longest one policy-owner call may take.
const PREVIEW_TIMEOUT: Duration = Duration::from_secs(10);

/// The agents `workflow`'s steps use, each once with the steps using it; then whether it has
/// script steps, which may start agents too (the default agent is then listed), and whether it
/// has `call` steps.
///
/// Called workflows are not walked: their runs are not pre-approved.
#[must_use]
pub fn agent_uses(workflow: &Workflow) -> (Vec<AgentApprovals>, bool, bool) {
    let mut agents = Vec::new();
    let mut dynamic = false;
    let mut calls = false;
    walk(&workflow.steps, &mut agents, &mut dynamic, &mut calls);
    if dynamic
        && !agents
            .iter()
            .any(|agent: &AgentApprovals| agent.profile.is_none() && agent.tool_allowlist.is_none())
    {
        agents.push(AgentApprovals {
            steps: Vec::new(),
            profile: None,
            tool_allowlist: None,
            tools: Vec::new(),
        });
    }
    (agents, dynamic, calls)
}

fn walk(steps: &[Step], agents: &mut Vec<AgentApprovals>, dynamic: &mut bool, calls: &mut bool) {
    for step in steps {
        match &step.kind {
            StepKind::Agent(agent) => {
                let tool_allowlist = agent
                    .tools
                    .as_ref()
                    .filter(|tools| !tools.allow.is_empty())
                    .map(|tools| tools.allow.clone());
                if let Some(known) = agents.iter_mut().find(|known| {
                    known.profile == agent.profile && known.tool_allowlist == tool_allowlist
                }) {
                    known.steps.push(step.key.clone());
                } else {
                    agents.push(AgentApprovals {
                        steps: vec![step.key.clone()],
                        profile: agent.profile.clone(),
                        tool_allowlist,
                        tools: Vec::new(),
                    });
                }
            }
            StepKind::Map(map) => walk_body(&map.body, agents, dynamic, calls),
            StepKind::Loop(repeat) => walk_body(&repeat.body, agents, dynamic, calls),
            StepKind::Script(_) => *dynamic = true,
            StepKind::Call(_) => *calls = true,
            StepKind::Wait(_) | StepKind::Sleep(_) | StepKind::Plugin(_) => {}
        }
    }
}

fn walk_body(body: &Body, agents: &mut Vec<AgentApprovals>, dynamic: &mut bool, calls: &mut bool) {
    match body {
        Body::Step(step) => walk(std::slice::from_ref(step), agents, dynamic, calls),
        Body::Block(block) => walk(&block.steps, agents, dynamic, calls),
    }
}

/// The preview for `workflow`, asking the agent-profile owner among `services`.
pub async fn preview(
    services: Option<&Arc<dyn PluginServices>>,
    workflow: &Workflow,
) -> ApprovalPreview {
    let (mut agents, dynamic_agents, calls) = agent_uses(workflow);
    let mut notes = Vec::new();
    if calls {
        notes.push(
            "`call` steps run other workflows; their runs are not pre-approved and ask as usual"
                .to_owned(),
        );
    }
    if agents.is_empty() {
        return ApprovalPreview {
            agents,
            dynamic_agents,
            notes,
        };
    }
    let owner = services.and_then(|services| {
        services
            .providers(contract::INTERFACE_ID_STR)
            .into_iter()
            .next()
            .map(|plugin| (services, plugin))
    });
    let Some((services, plugin_id)) = owner else {
        notes.push("no agent policy is available to say which tools ask".to_owned());
        return ApprovalPreview {
            agents,
            dynamic_agents,
            notes,
        };
    };
    for agent in &mut agents {
        let request = PreviewToolApprovalsRequest {
            agent_id: agent.profile.clone(),
            tool_allowlist: agent.tool_allowlist.clone(),
            effective_config_toml: None,
        };
        // The request crosses as the generated request frame's JSON, which the host bridges to
        // the contract's checked frame.
        let answer = match serde_json::to_value(client::PreviewToolApprovalsRequest { request }) {
            Ok(payload) => services
                .call(PluginCall {
                    plugin_id: plugin_id.clone(),
                    interface_id: contract::INTERFACE_ID_STR.to_owned(),
                    operation: contract::OP_PREVIEW_TOOL_APPROVALS.as_str().to_owned(),
                    payload,
                    timeout: PREVIEW_TIMEOUT,
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|value| {
                    serde_json::from_value::<PreviewToolApprovalsResponse>(value)
                        .map_err(|error| error.to_string())
                }),
            Err(error) => Err(error.to_string()),
        };
        match answer {
            Ok(response) => {
                agent.tools = response
                    .tools
                    .into_iter()
                    .map(|tool| ApprovalTool {
                        tool: tool.tool,
                        likelihood: match tool.likelihood {
                            ToolApprovalLikelihood::Asks => ApprovalLikelihood::Asks,
                            ToolApprovalLikelihood::MayAsk => ApprovalLikelihood::MayAsk,
                        },
                        reason: tool.reason,
                    })
                    .collect();
            }
            Err(error) => notes.push(format!(
                "the agent policy could not preview {}: {error}",
                agent.profile.as_deref().unwrap_or("the default agent")
            )),
        }
    }
    ApprovalPreview {
        agents,
        dynamic_agents,
        notes,
    }
}
