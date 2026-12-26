//! Managed-harness configuration: which Bcode tools are bridged into external harnesses and
//! which Bcode instructions accompany their own system prompts.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Policy deciding which Bcode tools are exposed through the managed-tool bridge to an external
/// harness.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedToolExposureMode {
    /// Expose Bcode tools that are not covered by the harness plugin's declared `covered_tools`.
    #[default]
    Complement,
    /// Expose all eligible Bcode tools, including those covered by the harness's native tools.
    All,
    /// Do not expose any Bcode tools through the managed-tool bridge.
    None,
}

/// Per-instance override for managed-tool exposure (`[harness.tools.instances.<instance-id>]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessToolExposureOverride {
    /// Optional exposure mode replacing the global `[harness.tools].mode` for this instance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<ManagedToolExposureMode>,
    /// Canonical Bcode tool names explicitly included for this instance (overrides global
    /// `exclude` and `covered_tools`, unless overridden by this instance's own `exclude` or
    /// effective mode `none`).
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub include: BTreeSet<String>,
    /// Canonical Bcode tool names explicitly excluded for this instance (overrides global and
    /// instance `include`).
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub exclude: BTreeSet<String>,
}

/// Resolved exposure policy for one managed harness instance.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveHarnessToolExposure {
    /// Effective exposure mode for the instance.
    pub mode: ManagedToolExposureMode,
    /// Effective explicitly included canonical tool names.
    pub include: BTreeSet<String>,
    /// Effective explicitly excluded canonical tool names.
    pub exclude: BTreeSet<String>,
}

impl EffectiveHarnessToolExposure {
    /// Return whether `canonical_name` is allowed by this exposure policy, given the set of
    /// canonical tool names already covered natively by the target harness plugin.
    #[must_use]
    pub fn allows_tool(&self, canonical_name: &str, covered_by_native: &BTreeSet<String>) -> bool {
        if self.exclude.contains(canonical_name) {
            return false;
        }
        if self.mode == ManagedToolExposureMode::None {
            return false;
        }
        if self.include.contains(canonical_name) {
            return true;
        }
        match self.mode {
            ManagedToolExposureMode::All => true,
            ManagedToolExposureMode::Complement => !covered_by_native.contains(canonical_name),
            ManagedToolExposureMode::None => false,
        }
    }
}

/// Configuration for bridging Bcode tools into managed harnesses (`[harness.tools]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessToolsConfig {
    /// Global managed-tool exposure mode.
    pub mode: ManagedToolExposureMode,
    /// Canonical Bcode tool names explicitly included globally.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub include: BTreeSet<String>,
    /// Canonical Bcode tool names explicitly excluded globally.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub exclude: BTreeSet<String>,
    /// Per-instance overrides keyed by managed harness `instance_id`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub instances: BTreeMap<String, HarnessToolExposureOverride>,
}

impl HarnessToolsConfig {
    /// Resolve the effective tool exposure policy for `instance_id`.
    ///
    /// Merge semantics when an instance override exists:
    /// * `mode` uses `override.mode` when `Some`, otherwise falls back to the global `mode`.
    /// * `include` and `exclude` start from the global sets.
    /// * Each tool in `override.include` is added to `include` and removed from `exclude`,
    ///   allowing an instance to re-enable a globally excluded tool.
    /// * Each tool in `override.exclude` is added to `exclude` and removed from `include`, so
    ///   within an instance override `exclude` takes precedence over `include`.
    #[must_use]
    pub fn effective_for_instance(&self, instance_id: &str) -> EffectiveHarnessToolExposure {
        let mut effective = EffectiveHarnessToolExposure {
            mode: self.mode,
            include: self.include.clone(),
            exclude: self.exclude.clone(),
        };
        if let Some(instance) = self.instances.get(instance_id) {
            if let Some(mode) = instance.mode {
                effective.mode = mode;
            }
            for tool in &instance.include {
                effective.exclude.remove(tool);
                effective.include.insert(tool.clone());
            }
            for tool in &instance.exclude {
                effective.include.remove(tool);
                effective.exclude.insert(tool.clone());
            }
        }
        effective
    }
}

/// Top-level managed-harness configuration (`[harness]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessConfig {
    /// Configuration for bridging Bcode tools into managed harnesses.
    pub tools: HarnessToolsConfig,
    /// Bcode instructions delivered to managed harnesses next to their own system prompts.
    pub context: HarnessContextConfig,
    /// Whether a session goes on by itself after a usage limit of its sign-in was reset. The
    /// daemon reads this when it starts.
    pub continue_after_limit: bool,
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            tools: HarnessToolsConfig::default(),
            context: HarnessContextConfig::default(),
            continue_after_limit: true,
        }
    }
}

/// Whether Bcode instructions accompany a managed harness's own system prompt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessContextMode {
    /// Deliver the enabled sections through the harness's instruction mechanism.
    #[default]
    Append,
    /// Deliver no Bcode instructions.
    Off,
}

/// Which Bcode sections a managed harness receives (`[harness.context.sections]`).
///
/// Harnesses bring their own base prompt, environment and git facts, tool rules and repository
/// instruction files, so only Bcode-specific sections are offered here; they default on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessContextSections {
    /// Sections enabled plugins contribute (`prompt-contribution/v1`), such as page or
    /// feedback guidance.
    pub plugin_contributions: bool,
    /// The user's own `AGENTS.md` in the Bcode configuration directory.
    pub user_instructions: bool,
    /// Bcode's guidance on the user's authority over contextual workflow guidance.
    pub user_authority: bool,
}

impl Default for HarnessContextSections {
    fn default() -> Self {
        Self {
            plugin_contributions: true,
            user_instructions: true,
            user_authority: true,
        }
    }
}

/// Per-instance override of the harness context (`[harness.context.instances.<instance-id>]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessContextOverride {
    /// Mode replacing the global `[harness.context] mode` for this instance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<HarnessContextMode>,
    /// Text replacing the global `[harness.context] text` for this instance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Whether this instance receives plugin-contributed sections.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_contributions: Option<bool>,
    /// Whether this instance receives the user's own instructions file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_instructions: Option<bool>,
    /// Whether this instance receives the user-authority section.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_authority: Option<bool>,
}

/// Bcode instructions for managed harnesses (`[harness.context]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessContextConfig {
    /// Whether instructions are delivered (`append`, the default) or not (`off`).
    pub mode: HarnessContextMode,
    /// The sections delivered.
    pub sections: HarnessContextSections,
    /// Extra instructions appended after the sections.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Most characters delivered. The user's instructions are shortened to what the other
    /// sections leave; other sections that would exceed it are left out whole.
    pub max_chars: usize,
    /// Per-instance overrides keyed by managed harness `instance_id`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub instances: BTreeMap<String, HarnessContextOverride>,
}

/// Default for [`HarnessContextConfig::max_chars`].
pub const DEFAULT_HARNESS_CONTEXT_MAX_CHARS: usize = 16_000;

impl Default for HarnessContextConfig {
    fn default() -> Self {
        Self {
            mode: HarnessContextMode::default(),
            sections: HarnessContextSections::default(),
            text: String::new(),
            max_chars: DEFAULT_HARNESS_CONTEXT_MAX_CHARS,
            instances: BTreeMap::new(),
        }
    }
}

/// Resolved harness context settings for one managed harness instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveHarnessContext {
    /// Effective mode.
    pub mode: HarnessContextMode,
    /// Effective sections.
    pub sections: HarnessContextSections,
    /// Effective extra text.
    pub text: String,
    /// Most characters delivered.
    pub max_chars: usize,
}

impl HarnessContextConfig {
    /// Resolve the settings for `instance_id`: each field an instance override sets replaces
    /// the global value; unset fields keep it.
    #[must_use]
    pub fn effective_for_instance(&self, instance_id: &str) -> EffectiveHarnessContext {
        let mut effective = EffectiveHarnessContext {
            mode: self.mode,
            sections: self.sections,
            text: self.text.clone(),
            max_chars: self.max_chars,
        };
        if let Some(instance) = self.instances.get(instance_id) {
            if let Some(mode) = instance.mode {
                effective.mode = mode;
            }
            if let Some(text) = &instance.text {
                effective.text.clone_from(text);
            }
            if let Some(enabled) = instance.plugin_contributions {
                effective.sections.plugin_contributions = enabled;
            }
            if let Some(enabled) = instance.user_instructions {
                effective.sections.user_instructions = enabled;
            }
            if let Some(enabled) = instance.user_authority {
                effective.sections.user_authority = enabled;
            }
        }
        effective
    }
}

impl crate::ConfigDocSchema for HarnessContextSections {
    fn section_name() -> &'static str {
        "harness.context.sections"
    }

    fn section_description() -> &'static str {
        "Bcode sections delivered to managed harnesses."
    }

    fn field_docs() -> Vec<crate::FieldDoc> {
        vec![
            crate::config_field(
                "plugin_contributions",
                "bool",
                "Sections enabled plugins contribute, such as page or feedback guidance.",
            ),
            crate::config_field(
                "user_instructions",
                "bool",
                "The user's own AGENTS.md in the Bcode configuration directory.",
            ),
            crate::config_field(
                "user_authority",
                "bool",
                "Guidance on the user's authority over contextual workflow guidance.",
            ),
        ]
    }

    fn default_values() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("plugin_contributions".into(), "true".into()),
            ("user_instructions".into(), "true".into()),
            ("user_authority".into(), "true".into()),
        ])
    }
}

impl crate::ConfigDocSchema for HarnessContextOverride {
    fn section_name() -> &'static str {
        "harness.context.instances"
    }

    fn section_description() -> &'static str {
        "Per-instance harness context overrides."
    }

    fn field_docs() -> Vec<crate::FieldDoc> {
        vec![
            crate::config_field("mode", "string", "Optional mode override: append or off."),
            crate::config_field("text", "string", "Optional replacement for the extra text."),
            crate::config_field(
                "plugin_contributions",
                "bool",
                "Optional override for plugin-contributed sections.",
            ),
            crate::config_field(
                "user_instructions",
                "bool",
                "Optional override for the user's own instructions file.",
            ),
            crate::config_field(
                "user_authority",
                "bool",
                "Optional override for the user-authority section.",
            ),
        ]
    }

    fn default_values() -> BTreeMap<String, String> {
        BTreeMap::new()
    }
}

impl crate::ConfigDocSchema for HarnessContextConfig {
    fn section_name() -> &'static str {
        "harness.context"
    }

    fn section_description() -> &'static str {
        "Bcode instructions delivered to managed harnesses next to their own system prompts."
    }

    fn field_docs() -> Vec<crate::FieldDoc> {
        vec![
            crate::config_field(
                "mode",
                "string",
                "append (default) delivers the enabled sections; off delivers nothing.",
            ),
            crate::schema_section_doc::<HarnessContextSections>(
                "sections",
                "Bcode sections delivered to managed harnesses.",
            ),
            crate::config_field(
                "text",
                "string",
                "Extra instructions appended after the sections.",
            ),
            crate::config_field(
                "max_chars",
                "integer",
                "Most characters delivered. The user's instructions are shortened to fit; other sections that would exceed it are left out whole.",
            ),
            crate::dynamic_map_section_doc::<HarnessContextOverride>(
                "instances",
                "Per-instance overrides keyed by managed harness instance_id.",
                "<instance-id>",
            ),
        ]
    }

    fn default_values() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("mode".into(), "append".into()),
            ("text".into(), String::new()),
            (
                "max_chars".into(),
                DEFAULT_HARNESS_CONTEXT_MAX_CHARS.to_string(),
            ),
        ])
    }
}

impl crate::ConfigDocSchema for HarnessToolExposureOverride {
    fn section_name() -> &'static str {
        "harness.tools.instances"
    }

    fn section_description() -> &'static str {
        "Per-instance managed-tool bridge exposure overrides."
    }

    fn field_docs() -> Vec<crate::FieldDoc> {
        vec![
            crate::config_field(
                "mode",
                "string",
                "Optional exposure mode override: complement, all, or none.",
            ),
            crate::config_field(
                "include",
                "array<string>",
                "Canonical Bcode tool names explicitly included for this instance.",
            ),
            crate::config_field(
                "exclude",
                "array<string>",
                "Canonical Bcode tool names explicitly excluded for this instance.",
            ),
        ]
    }

    fn default_values() -> BTreeMap<String, String> {
        BTreeMap::new()
    }
}

impl crate::ConfigDocSchema for HarnessToolsConfig {
    fn section_name() -> &'static str {
        "harness.tools"
    }

    fn section_description() -> &'static str {
        "Managed-tool bridge exposure policy for external harnesses."
    }

    fn field_docs() -> Vec<crate::FieldDoc> {
        vec![
            crate::config_field(
                "mode",
                "string",
                "Which Bcode tools are bridged to external harnesses: complement (default), all, or none.",
            ),
            crate::config_field(
                "include",
                "array<string>",
                "Canonical Bcode tool names explicitly included when bridging.",
            ),
            crate::config_field(
                "exclude",
                "array<string>",
                "Canonical Bcode tool names explicitly excluded when bridging.",
            ),
            crate::dynamic_map_section_doc::<HarnessToolExposureOverride>(
                "instances",
                "Per-instance exposure overrides keyed by managed harness instance_id.",
                "<instance-id>",
            ),
        ]
    }

    fn default_values() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("mode".into(), "complement".into()),
            ("include".into(), "[]".into()),
            ("exclude".into(), "[]".into()),
        ])
    }
}

impl crate::ConfigDocSchema for HarnessConfig {
    fn section_name() -> &'static str {
        "harness"
    }

    fn section_description() -> &'static str {
        "Managed execution harness settings."
    }

    fn field_docs() -> Vec<crate::FieldDoc> {
        vec![
            crate::schema_section_doc::<HarnessToolsConfig>(
                "tools",
                "Managed-tool bridge exposure policy for external harnesses.",
            ),
            crate::schema_section_doc::<HarnessContextConfig>(
                "context",
                "Bcode instructions delivered to managed harnesses next to their own system prompts.",
            ),
        ]
    }

    fn default_values() -> BTreeMap<String, String> {
        BTreeMap::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn defaults_parse_to_complement_with_empty_lists() {
        let config: crate::BcodeConfig = toml::from_str("").expect("empty config parses");
        assert_eq!(
            config.harness.tools.mode,
            ManagedToolExposureMode::Complement
        );
        assert!(config.harness.tools.include.is_empty());
        assert!(config.harness.tools.exclude.is_empty());
        assert!(config.harness.tools.instances.is_empty());
    }

    #[test]
    fn harness_context_defaults_and_instance_overrides() {
        let config: crate::BcodeConfig = toml::from_str("").expect("empty config parses");
        let effective = config.harness.context.effective_for_instance("claude-code");
        assert_eq!(effective.mode, HarnessContextMode::Append);
        assert!(effective.sections.plugin_contributions);
        assert!(effective.sections.user_instructions);
        assert!(effective.sections.user_authority);
        assert_eq!(effective.max_chars, DEFAULT_HARNESS_CONTEXT_MAX_CHARS);

        let config: crate::BcodeConfig = toml::from_str(
            r#"
            [harness.context]
            text = "global"
            [harness.context.sections]
            user_authority = false
            [harness.context.instances.codex]
            mode = "off"
            user_instructions = false
            [harness.context.instances.claude-code]
            text = "claude only"
            user_authority = true
            "#,
        )
        .expect("harness context parses");
        let codex = config.harness.context.effective_for_instance("codex");
        assert_eq!(codex.mode, HarnessContextMode::Off);
        assert_eq!(codex.text, "global");
        assert!(!codex.sections.user_authority);
        assert!(!codex.sections.user_instructions);
        let claude = config.harness.context.effective_for_instance("claude-code");
        assert_eq!(claude.mode, HarnessContextMode::Append);
        assert_eq!(claude.text, "claude only");
        assert!(claude.sections.user_authority);
        assert!(claude.sections.user_instructions);
        assert!(claude.sections.plugin_contributions);
        assert!(
            toml::from_str::<crate::BcodeConfig>("[harness.context]\nmode = \"sometimes\"")
                .is_err()
        );
    }

    #[test]
    fn modes_and_include_exclude_precedence() {
        let covered = set(&["read", "shell"]);

        let complement = EffectiveHarnessToolExposure {
            mode: ManagedToolExposureMode::Complement,
            include: set(&["read"]),
            exclude: set(&["ocr.extract", "read"]),
        };
        // exclude wins over include
        assert!(!complement.allows_tool("read", &covered));
        assert!(!complement.allows_tool("ocr.extract", &covered));
        // native-covered tool omitted in Complement
        assert!(!complement.allows_tool("shell", &covered));
        // uncovered tool allowed in Complement
        assert!(complement.allows_tool("harness.delegate", &covered));

        let complement_include = EffectiveHarnessToolExposure {
            mode: ManagedToolExposureMode::Complement,
            include: set(&["read"]),
            exclude: BTreeSet::new(),
        };
        assert!(complement_include.allows_tool("read", &covered));
        assert!(!complement_include.allows_tool("shell", &covered));

        let all = EffectiveHarnessToolExposure {
            mode: ManagedToolExposureMode::All,
            include: BTreeSet::new(),
            exclude: set(&["shell"]),
        };
        assert!(all.allows_tool("read", &covered));
        assert!(!all.allows_tool("shell", &covered));
        assert!(all.allows_tool("ocr.extract", &covered));

        let none = EffectiveHarnessToolExposure {
            mode: ManagedToolExposureMode::None,
            include: set(&["ocr.extract"]),
            exclude: BTreeSet::new(),
        };
        assert!(!none.allows_tool("ocr.extract", &covered));
        assert!(!none.allows_tool("read", &covered));
    }

    #[test]
    fn instance_override_merges_mode_and_lists_cleanly() {
        let raw = r#"
[harness.tools]
mode = "complement"
include = ["read", "edit"]
exclude = ["web.fetch"]

[harness.tools.instances.claude-primary]
mode = "all"
include = ["web.fetch"]
exclude = ["edit"]

[harness.tools.instances.disabled-harness]
mode = "none"
"#;
        let config: crate::BcodeConfig = toml::from_str(raw).expect("harness config parses");
        let covered = set(&["read", "shell"]);

        let default_eff = config.harness.tools.effective_for_instance("other");
        assert_eq!(default_eff.mode, ManagedToolExposureMode::Complement);
        assert!(default_eff.allows_tool("read", &covered));
        assert!(!default_eff.allows_tool("shell", &covered));
        assert!(!default_eff.allows_tool("web.fetch", &covered));

        let primary = config
            .harness
            .tools
            .effective_for_instance("claude-primary");
        assert_eq!(primary.mode, ManagedToolExposureMode::All);
        // Instance include overrides global exclude
        assert!(primary.allows_tool("web.fetch", &covered));
        // Instance exclude overrides global include
        assert!(!primary.allows_tool("edit", &covered));
        // Mode = All includes covered tools not excluded
        assert!(primary.allows_tool("shell", &covered));

        let disabled = config
            .harness
            .tools
            .effective_for_instance("disabled-harness");
        assert_eq!(disabled.mode, ManagedToolExposureMode::None);
        assert!(!disabled.allows_tool("read", &covered));
        assert!(!disabled.allows_tool("ocr.extract", &covered));
    }

    #[test]
    fn unknown_fields_and_modes_fail_closed() {
        assert!(toml::from_str::<HarnessConfig>("[tools]\nmode = \"partial\"").is_err());
        assert!(toml::from_str::<HarnessConfig>("[tools]\nunknown = true").is_err());
        assert!(toml::from_str::<HarnessConfig>("future = 1").is_err());
    }
}
