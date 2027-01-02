#![cfg(feature = "native")]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! What permission rules see of the artifact tools, and which files those reach.

use bcode_agent_policy::evaluate_tool_call;
use bcode_agent_policy_models::{Action, AgentConfig, PermissionConfig};
use bcode_agent_profile::{
    AgentDecision, EvaluateToolCallRequest, tool_policy_authorization_metadata,
};
use bcode_filesystem_plugin::FilesystemPlugin;
use bcode_tool::contract::v2::Tool as _;
use bcode_tool::{ToolHostContextEntry, ToolInvocationDescriptor, ToolPreparationRequest};
use bmux_plugin_sdk::author::Call;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const TOOLS: [&str; 3] = ["artifact.metadata", "artifact.read", "artifact.grep"];

struct Session {
    _directory: tempfile::TempDir,
    /// Holds `workspace`, and the artifacts of this session and of another one.
    root: PathBuf,
}

impl Session {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("directory");
        let root = directory.path().canonicalize().expect("real directory");
        for name in ["workspace", "artifacts/own", "artifacts/other"] {
            std::fs::create_dir_all(root.join(name)).expect("directory");
        }
        for name in [
            "workspace/notes.txt",
            "artifacts/own/output.txt",
            "artifacts/other/output.txt",
        ] {
            std::fs::write(root.join(name), "text").expect("file");
        }
        Self {
            _directory: directory,
            root,
        }
    }

    fn workspace(&self) -> PathBuf {
        self.root.join("workspace")
    }

    /// The decision of an agent with these rules, or why the tool does not take the call.
    fn decide(
        &self,
        tool: &str,
        path: &Path,
        permission: &PermissionConfig,
    ) -> Result<AgentDecision, String> {
        let context = |schema: &str, schema_version, payload: Value| ToolHostContextEntry {
            schema: schema.to_owned(),
            schema_version,
            payload,
        };
        let request = ToolPreparationRequest {
            invocation: ToolInvocationDescriptor {
                invocation_id: "artifact".to_owned(),
                tool_name: tool.to_owned(),
                arguments: json!({"path": path, "pattern": "text"}),
            },
            host_context: vec![
                context(
                    bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA,
                    bcode_tool::TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
                    json!({"working_directory": self.workspace()}),
                ),
                context(
                    bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA,
                    bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION,
                    json!({"root": self.root.join("artifacts/own")}),
                ),
            ],
        };
        let plugin = FilesystemPlugin::default();
        let call = Call::detached();
        let prepared = futures::executor::block_on(plugin.prepare_tool(&call, request))
            .map_err(|error| format!("{error:?}"))?;
        let metadata =
            tool_policy_authorization_metadata(&prepared.authorization, tool).expect("metadata");
        let config = AgentConfig {
            accent: None,
            tools: BTreeMap::from([(tool.to_owned(), true)]),
            permission: permission.clone(),
        };
        let request = EvaluateToolCallRequest {
            client_profile: None,
            claimed: false,
            session_id: bcode_session_models::SessionId::new(),
            agent_id: "build".to_owned(),
            tool_name: tool.to_owned(),
            operation: metadata.operation,
            aliases: metadata.aliases,
            requires_permission: metadata.requires_permission,
            policy_profile: None,
            cwd: Some(self.workspace().display().to_string()),
            authorized_worktree: None,
            effective_config_toml: None,
        };
        Ok(evaluate_tool_call(&config, &request, &self.workspace())
            .response
            .decision)
    }
}

#[test]
fn read_rules_decide_about_artifacts() {
    let session = Session::new();
    let artifact = session.root.join("artifacts/own/output.txt");
    let decisions = [
        (Action::Allow, AgentDecision::Allow),
        (Action::Ask, AgentDecision::Ask),
        (Action::Deny, AgentDecision::Deny),
    ];
    for tool in TOOLS {
        for (action, expected) in decisions {
            let rules = PermissionConfig {
                external_directory: Action::Deny,
                read: BTreeMap::from([(artifact.display().to_string(), action)]),
                ..PermissionConfig::default()
            };
            assert_eq!(
                session.decide(tool, &artifact, &rules),
                Ok(expected),
                "{tool}"
            );
            let outside = PermissionConfig {
                external_directory: action,
                ..PermissionConfig::default()
            };
            assert_eq!(
                session.decide(tool, &artifact, &outside),
                Ok(AgentDecision::Allow),
                "the session's own directory is not external: {tool}"
            );
        }
    }
}

#[test]
fn artifact_tools_reach_only_the_artifacts_of_their_session() {
    let session = Session::new();
    let own = session.root.join("artifacts/own");
    let allowed = PermissionConfig::default();
    let mut others = vec![
        session.root.join("workspace/notes.txt"),
        PathBuf::from("notes.txt"),
        session.root.join("artifacts/other/output.txt"),
        own.join("../other/output.txt"),
        session.root.join("missing.txt"),
        own.join("missing/output.txt"),
    ];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(session.workspace().join("notes.txt"), own.join("link"))
            .expect("link");
        std::os::unix::fs::symlink(session.root.join("missing"), own.join("dangling"))
            .expect("link");
        others.extend([own.join("link"), own.join("dangling")]);
    }
    for tool in TOOLS {
        for path in &others {
            let error = session.decide(tool, path, &allowed).expect_err("refused");
            assert!(
                error.contains("filesystem.read"),
                "{tool} {path:?}: {error}"
            );
        }
        // Tools say themselves that one of the session's artifacts is gone.
        for name in ["output.txt", "gone.txt"] {
            assert_eq!(
                session.decide(tool, &own.join(name), &allowed),
                Ok(AgentDecision::Allow),
                "{tool} {name}"
            );
        }
    }
}
