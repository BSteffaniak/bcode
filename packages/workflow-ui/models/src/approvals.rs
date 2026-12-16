//! What a run's agents will likely ask a person about, shown before launch.
//!
//! The person can then pre-approve those tools for that run only
//! (`StartRunRequest::pre_approved_tools` of the workflow service, [`crate::StartRun`] here).
//!
//! The preview is best effort and grants nothing: the policy owner lists the tools whose rules
//! make them ask for each distinct agent (profile and tool allowlist) the definition's agent
//! steps use. Agents a script or a later plan revision starts use the default agent.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Read what `definition`'s agents will likely ask about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewApprovalsRequest {
    /// The catalog entry's name, as for a start.
    pub definition: String,
    /// The workspace the catalog is resolved in. Must be absolute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
}

/// How likely a tool is to ask, from its rules alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalLikelihood {
    /// Its fallback rule asks: most calls ask.
    Asks,
    /// A rule for particular commands, paths or URLs asks.
    MayAsk,
}

/// One tool that will likely ask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalTool {
    /// Exact tool name: what `--pre-approve` takes.
    pub tool: String,
    /// How likely it asks.
    pub likelihood: ApprovalLikelihood,
    /// Why, in a short phrase from the policy owner.
    pub reason: String,
}

/// One distinct agent the run's agent steps use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentApprovals {
    /// The steps using it (their keys); empty for agents only scripts start.
    pub steps: Vec<String>,
    /// The agent profile the steps name; the default agent when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The steps' tool allowlist; every tool the agent enables when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_allowlist: Option<Vec<String>>,
    /// The tools that will likely ask, in tool-name order.
    pub tools: Vec<ApprovalTool>,
}

/// What a run's agents will likely ask about.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalPreview {
    /// The distinct agents, in step order.
    pub agents: Vec<AgentApprovals>,
    /// Whether scripts start agents the definition does not name statically.
    #[serde(default)]
    pub dynamic_agents: bool,
    /// Why the preview may be incomplete (no policy owner answered, a `call` step runs another
    /// workflow, ...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl ApprovalPreview {
    /// Every listed tool once, in name order: what `--pre-approve-listed` pre-approves.
    #[must_use]
    pub fn tools(&self) -> Vec<String> {
        self.agents
            .iter()
            .flat_map(|agent| agent.tools.iter().map(|tool| tool.tool.clone()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Each listed tool once with its strongest likelihood and the first reason given.
    #[must_use]
    pub fn distinct_tools(&self) -> Vec<ApprovalTool> {
        let mut tools: Vec<ApprovalTool> = Vec::new();
        for tool in self.agents.iter().flat_map(|agent| &agent.tools) {
            match tools.iter_mut().find(|known| known.tool == tool.tool) {
                Some(known) => known.likelihood = known.likelihood.min(tool.likelihood),
                None => tools.push(tool.clone()),
            }
        }
        tools.sort_by(|left, right| left.tool.cmp(&right.tool));
        tools
    }

    /// The preview as lines for a terminal or a chat reply. `relaunch` is the command that
    /// launches the same run with the listed tools pre-approved, when the caller can name one.
    #[must_use]
    pub fn lines(&self, relaunch: Option<&str>) -> Vec<String> {
        let tools = self.distinct_tools();
        let mut lines = Vec::new();
        if tools.is_empty() {
            lines.push(
                "Permission preview: no tool this run's agents use is expected to ask (other tools that change things may still ask)."
                    .to_owned(),
            );
        } else {
            lines.push(
                "Permission preview: this run's agents will likely ask before using:".to_owned(),
            );
            for tool in &tools {
                let likelihood = match tool.likelihood {
                    ApprovalLikelihood::Asks => "asks",
                    ApprovalLikelihood::MayAsk => "may ask",
                };
                lines.push(format!("  {} ({likelihood}: {})", tool.tool, tool.reason));
            }
            lines.push(
                "Other tools that change things may also ask. A pre-approval covers every call of the tool in this run's agent sessions (a pre-approved shell.run runs any command your rules do not deny)."
                    .to_owned(),
            );
            if let Some(relaunch) = relaunch {
                lines.push(format!("To pre-approve them for this run only: {relaunch}"));
            }
        }
        if self.dynamic_agents {
            lines.push(
                "Scripts start agents too; they are previewed as the default agent.".to_owned(),
            );
        }
        lines.extend(self.notes.iter().map(|note| format!("Note: {note}")));
        lines
    }
}

/// The exact tool names `requested` gives (`--pre-approve a,b --pre-approve c`): splits
/// comma-separated values, trims, drops empties and duplicates, keeps first-seen order.
#[must_use]
pub fn parse_tool_list<S: AsRef<str>>(requested: &[S]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    requested
        .iter()
        .flat_map(|value| value.as_ref().split(','))
        .map(str::trim)
        .filter(|tool| !tool.is_empty())
        .filter(|tool| seen.insert((*tool).to_owned()))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, likelihood: ApprovalLikelihood) -> ApprovalTool {
        ApprovalTool {
            tool: name.to_owned(),
            likelihood,
            reason: "by rule".to_owned(),
        }
    }

    #[test]
    fn listed_tools_are_distinct_with_their_strongest_likelihood() {
        let preview = ApprovalPreview {
            agents: vec![
                AgentApprovals {
                    steps: vec!["plan".to_owned()],
                    profile: Some("plan".to_owned()),
                    tool_allowlist: None,
                    tools: vec![tool("shell.run", ApprovalLikelihood::MayAsk)],
                },
                AgentApprovals {
                    steps: vec!["implement".to_owned()],
                    profile: None,
                    tool_allowlist: None,
                    tools: vec![
                        tool("shell.run", ApprovalLikelihood::Asks),
                        tool("filesystem.write", ApprovalLikelihood::Asks),
                    ],
                },
            ],
            dynamic_agents: false,
            notes: Vec::new(),
        };
        assert_eq!(preview.tools(), vec!["filesystem.write", "shell.run"]);
        let distinct = preview.distinct_tools();
        assert_eq!(distinct.len(), 2);
        assert_eq!(distinct[1].likelihood, ApprovalLikelihood::Asks);
        let lines = preview.lines(Some("bcode goal --pre-approve-listed ..."));
        assert!(lines.iter().any(|line| line.contains("shell.run (asks")));
        assert!(
            lines.last().unwrap().contains("--pre-approve-listed"),
            "{lines:?}"
        );
        let old: ApprovalPreview = serde_json::from_str(r#"{"agents":[]}"#).unwrap();
        assert_eq!(old, ApprovalPreview::default());
    }

    #[test]
    fn tool_lists_split_commas_and_drop_duplicates() {
        assert_eq!(
            parse_tool_list(&["shell.run, filesystem.write", "shell.run", " ,web.fetch"]),
            vec!["shell.run", "filesystem.write", "web.fetch"]
        );
    }
}
