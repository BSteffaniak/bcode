//! How a session steps into and out of permission bypass at runtime.

use serde::{Deserialize, Serialize};

/// When stepping a session out of permission bypass takes effect.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BypassStepOut {
    /// At the running turn's next tool call.
    #[default]
    Immediate,
    /// From the next turn; the running turn finishes as it started.
    NextTurn,
}

/// What stepping a session into permission bypass does with the permission prompts it is
/// already waiting on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BypassWaitingPrompts {
    /// Approve them (once each), so the running turn goes on.
    Approve,
    /// Offer to approve them.
    #[default]
    Ask,
    /// Leave them to be answered one by one.
    Leave,
}

/// Runtime permission bypass behavior (`[permissions]`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionsConfig {
    /// When stepping out of bypass takes effect.
    pub bypass_step_out: BypassStepOut,
    /// What stepping into bypass does with prompts already waiting.
    pub bypass_waiting_prompts: BypassWaitingPrompts,
}

impl crate::ConfigDocSchema for PermissionsConfig {
    fn section_name() -> &'static str {
        "permissions"
    }
    fn section_description() -> &'static str {
        "Stepping sessions into and out of permission bypass at runtime."
    }
    fn field_docs() -> Vec<crate::FieldDoc> {
        vec![
            crate::config_field(
                "bypass_step_out",
                "string",
                "When stepping out of bypass applies: immediate (the running turn's next tool \
                 call) or next_turn; defaults immediate.",
            ),
            crate::config_field(
                "bypass_waiting_prompts",
                "string",
                "What stepping into bypass does with prompts already waiting: approve, ask, or \
                 leave; defaults ask.",
            ),
        ]
    }
    fn default_values() -> std::collections::BTreeMap<String, String> {
        std::collections::BTreeMap::from([
            ("bypass_step_out".into(), "immediate".into()),
            ("bypass_waiting_prompts".into(), "ask".into()),
        ])
    }
}

impl crate::BcodeConfig {
    /// Apply a client's restrictions to this server policy, keeping unrelated client
    /// settings. Returns false if any requested authority could not be reproduced.
    /// In that case the client value still receives the complete server policy.
    #[must_use]
    pub fn constrain_permissions(&self, client: &mut Self) -> bool {
        use bcode_agent_policy_models::Action;
        let mut agents = self.agent.clone();
        for (name, requested) in &client.agent {
            // Creating a new profile can replace the fallback rules of its base agent.
            if !agents.contains_key(name)
                && !matches!(
                    name.as_str(),
                    bcode_agent_policy_models::BUILD_AGENT | bcode_agent_policy_models::PLAN_AGENT
                )
            {
                continue;
            }
            let agent = agents.entry(name.clone()).or_default();
            agent.accent.clone_from(&requested.accent);
            for (tool, enabled) in &requested.tools {
                if !enabled {
                    agent.tools.insert(tool.clone(), false);
                }
            }
            let rules = &mut agent.permission;
            let extra = &requested.permission;
            if extra.refuse_instead_of_asking == Some(true) {
                rules.refuse_instead_of_asking = Some(true);
            }
            if extra.external_directory == Action::Deny {
                rules.external_directory = Action::Deny;
            }
            // Never infer equivalence or an ordering between patterns or rule layers.
            for (base, overlay) in [
                (&mut rules.command, &extra.command),
                (&mut rules.command_patterns, &extra.command_patterns),
                (&mut rules.tools, &extra.tools),
                (&mut rules.read, &extra.read),
                (&mut rules.write, &extra.write),
                (&mut rules.edit, &extra.edit),
                (&mut rules.web, &extra.web),
            ] {
                for (pattern, action) in overlay {
                    if *action == Action::Deny {
                        base.insert(pattern.clone(), *action);
                    }
                }
            }
        }
        let compatible = client.agent == agents
            && client.permissions == self.permissions
            && (client.tools.default == self.tools.default
                || client.tools.default == crate::ToolDefaultMode::None)
            && client.tools.enabled.is_subset(&self.tools.enabled)
            && (!client.tools.question.enabled || self.tools.question.enabled)
            && client.tools.disabled.is_superset(&self.tools.disabled);
        client.agent = agents;
        client.permissions = self.permissions;
        if client.tools.default != crate::ToolDefaultMode::None {
            client.tools.default = self.tools.default;
        }
        client
            .tools
            .enabled
            .retain(|name| self.tools.enabled.contains(name));
        client.tools.question.enabled &= self.tools.question.enabled;
        client
            .tools
            .disabled
            .extend(self.tools.disabled.iter().cloned());
        compatible
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stepping_out_is_immediate_and_waiting_prompts_are_offered_by_default() {
        let config: PermissionsConfig = toml::from_str("").unwrap();
        assert_eq!(config.bypass_step_out, BypassStepOut::Immediate);
        assert_eq!(config.bypass_waiting_prompts, BypassWaitingPrompts::Ask);
        let config: PermissionsConfig =
            toml::from_str("bypass_step_out = \"next_turn\"\nbypass_waiting_prompts = \"leave\"")
                .unwrap();
        assert_eq!(config.bypass_step_out, BypassStepOut::NextTurn);
        assert_eq!(config.bypass_waiting_prompts, BypassWaitingPrompts::Leave);
        assert!(toml::from_str::<PermissionsConfig>("bypass_step_out = \"later\"").is_err());
        assert!(toml::from_str::<PermissionsConfig>("future = true").is_err());
    }

    #[test]
    fn clients_can_add_restrictions_but_cannot_replace_grants_or_bypass_settings() {
        let server: crate::BcodeConfig = toml::from_str(
            r#"
            [agent.build.permission]
            command = { "*" = "ask", "git push" = "deny" }
            [tools]
            disabled = ["write"]
        "#,
        )
        .unwrap();
        let mut client: crate::BcodeConfig = toml::from_str(
            r#"
            [agent.build.permission]
            command = { "*" = "ask", "git push" = "deny", "echo *" = "deny" }
            [tools]
            disabled = ["write", "read"]
        "#,
        )
        .unwrap();
        assert!(server.constrain_permissions(&mut client));
        let mut changed: crate::BcodeConfig = toml::from_str(
            r#"
            [agent.build.permission]
            command = { "*" = "allow" }
            [permissions]
            bypass_step_out = "next_turn"
        "#,
        )
        .unwrap();
        assert!(!client.constrain_permissions(&mut changed));
        assert_eq!(changed.agent, client.agent);
        assert_eq!(changed.tools.disabled, client.tools.disabled);
        assert_eq!(changed.permissions, client.permissions);
    }
}
