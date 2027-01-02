#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Single source of truth for statically bundled Bcode plugins.

// Each implementation owns one shared definition, used both here and by the
// generated dynamic wrappers. The registrations below pair that definition
// with its trusted declaration and host-owned distribution policy.
include!(concat!(env!("OUT_DIR"), "/shared_definitions.rs"));

#[cfg(test)]
#[path = "../registry_generation.rs"]
mod registry_generation;

/// The interaction adapters that the plugins of this static bundle declare for `platform_id`.
#[must_use]
pub fn interaction_adapters(
    platform_id: &str,
) -> Vec<bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability> {
    static MANIFESTS: std::sync::LazyLock<Vec<bcode_plugin::PluginManifest>> =
        std::sync::LazyLock::new(|| {
            let plugins = static_bundled_plugins();
            let manifests = plugins
                .iter()
                .filter_map(|plugin| toml::from_str(plugin.manifest_toml).ok());
            manifests
                .filter(|manifest: &bcode_plugin::PluginManifest| {
                    !manifest.interaction_adapters.is_empty()
                })
                .collect()
        });
    MANIFESTS
        .iter()
        .flat_map(|manifest| manifest.interaction_adapters(platform_id))
        .collect()
}

/// Select the highest-priority renderer interaction adapter for an opaque exchange.
///
/// Only plugins of this static bundle are known here, whatever the configuration selects.
#[must_use]
pub fn interaction_adapter(
    producer_id: &str,
    schema: &str,
    schema_version: u32,
    platform_id: &str,
) -> Option<bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability> {
    let adapters = interaction_adapters(platform_id);
    bcode_plugin_sdk::interaction::select_interaction_adapter(
        &adapters,
        producer_id,
        schema,
        schema_version,
        platform_id,
    )
    .cloned()
}

/// Return a renderer-neutral interaction registry for one enabled statically bundled plugin.
///
/// "Enabled" means compiled in by this crate's features; runtime plugin selection is not
/// consulted.
#[must_use]
#[allow(clippy::missing_const_for_fn)]
pub fn interaction_registry(
    plugin_id: &str,
) -> Option<bcode_plugin_sdk::interaction::PluginInteractionRegistry> {
    match plugin_id {
        #[cfg(feature = "static-bundled-question-plugin")]
        "bcode.question" => Some(bcode_question_plugin::question_interaction_registry()),
        _ => None,
    }
}

/// Return statically bundled plugin registrations enabled by this crate's feature set.
#[must_use]
pub fn static_bundled_plugins() -> Vec<bcode_plugin::StaticBundledPlugin> {
    let mut plugins = Vec::new();
    append_static_bundled_plugins(&mut plugins);
    plugins
}

// One feature-gated line per bundled plugin; splitting the list would only scatter it.
#[allow(clippy::too_many_lines)]
fn append_static_bundled_plugins(plugins: &mut Vec<bcode_plugin::StaticBundledPlugin>) {
    #[cfg(feature = "static-bundled-antigravity-harness-plugin")]
    plugins.push(antigravity_harness_plugin());
    #[cfg(feature = "static-bundled-claude-code-plugin")]
    plugins.push(claude_code_plugin());
    #[cfg(feature = "static-bundled-codex-harness-plugin")]
    plugins.push(codex_harness_plugin());
    #[cfg(feature = "static-bundled-harness-plugin")]
    plugins.push(harness_plugin());
    #[cfg(feature = "static-bundled-opencode-harness-plugin")]
    plugins.push(opencode_harness_plugin());
    plugins.reserve(0);
    #[cfg(feature = "static-bundled-bedrock-provider-plugin")]
    plugins.push(bedrock_provider_plugin());
    #[cfg(feature = "static-bundled-blims-plugin")]
    plugins.push(blims_plugin());
    #[cfg(feature = "static-bundled-code-review-plugin")]
    plugins.push(code_review_plugin());
    #[cfg(feature = "static-bundled-default-agents-plugin")]
    plugins.push(default_agents_plugin());
    #[cfg(feature = "static-bundled-prompt-profile-plugin")]
    plugins.push(prompt_profile_plugin());
    #[cfg(feature = "static-bundled-document-plugin")]
    plugins.push(document_plugin());
    #[cfg(feature = "static-bundled-page-plugin")]
    plugins.push(bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_page_plugin::PLUGIN_MANIFEST,
        bcode_page_plugin::plugin_definition,
    ));
    #[cfg(feature = "static-bundled-eval-plugin")]
    plugins.push(eval_plugin());
    #[cfg(feature = "static-bundled-usage-plugin")]
    plugins.push(usage_plugin());
    #[cfg(feature = "static-bundled-feedback-plugin")]
    plugins.push(feedback_plugin());
    #[cfg(feature = "static-bundled-workflow-plugin")]
    plugins.push(workflow_plugin());
    #[cfg(feature = "static-bundled-metrics-plugin")]
    plugins.push(metrics_plugin());
    #[cfg(feature = "static-bundled-inbox-plugin")]
    plugins.push(inbox_plugin());
    #[cfg(feature = "static-bundled-recap-plugin")]
    plugins.push(recap_plugin());
    #[cfg(feature = "static-bundled-vox-plugin")]
    plugins.push(vox_plugin());
    #[cfg(feature = "static-bundled-bmux-plugin")]
    plugins.push(bmux_plugin());
    #[cfg(feature = "static-bundled-ocr-plugin")]
    plugins.push(ocr_plugin());
    #[cfg(feature = "static-bundled-fake-provider-plugin")]
    plugins.push(fake_provider_plugin());
    #[cfg(feature = "static-bundled-file-references-plugin")]
    plugins.push(file_references_plugin());
    #[cfg(feature = "static-bundled-filesystem-plugin")]
    plugins.push(filesystem_plugin());
    #[cfg(feature = "static-bundled-git-plugin")]
    plugins.push(git_plugin());
    #[cfg(feature = "static-bundled-github-review-publisher-plugin")]
    plugins.push(github_review_publisher_plugin());
    #[cfg(feature = "static-bundled-graphite-plugin")]
    plugins.push(bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_graphite_plugin::PLUGIN_MANIFEST,
        bcode_graphite_plugin::plugin_definition,
    ));
    #[cfg(feature = "static-bundled-model-plugin")]
    plugins.push(model_plugin());
    #[cfg(feature = "static-bundled-jev-provider-plugin")]
    plugins.push(jev_provider_plugin());
    #[cfg(feature = "static-bundled-auth-broker-plugin")]
    plugins.push(auth_broker_plugin());
    #[cfg(feature = "static-bundled-auth-broker-provider-plugin")]
    plugins.push(auth_broker_provider_plugin());
    #[cfg(feature = "static-bundled-broker-plugin")]
    plugins.push(broker_plugin());
    #[cfg(feature = "static-bundled-fly-broker-plugin")]
    plugins.push(fly_broker_plugin());
    #[cfg(feature = "static-bundled-boat-plugin")]
    plugins.push(boat_plugin());
    #[cfg(feature = "static-bundled-codespaces-plugin")]
    plugins.push(codespaces_plugin());
    #[cfg(feature = "static-bundled-github-agents-plugin")]
    plugins.push(github_agents_plugin());
    #[cfg(feature = "static-bundled-github-machines-plugin")]
    plugins.push(github_machines_plugin());
    #[cfg(feature = "static-bundled-oracle-plugin")]
    plugins.push(oracle_plugin());
    #[cfg(feature = "static-bundled-s3-store-plugin")]
    plugins.push(s3_store_plugin());
    #[cfg(feature = "static-bundled-e2b-plugin")]
    plugins.push(e2b_plugin());
    #[cfg(feature = "static-bundled-sprites-plugin")]
    plugins.push(sprites_plugin());
    #[cfg(feature = "static-bundled-ssh-plugin")]
    plugins.push(ssh_plugin());
    #[cfg(feature = "static-bundled-bmux-machines-plugin")]
    plugins.push(bmux_machines_plugin());
    #[cfg(feature = "static-bundled-machines-plugin")]
    plugins.push(machines_plugin());
    #[cfg(feature = "static-bundled-openai-compatible-provider-plugin")]
    plugins.push(openai_compatible_provider_plugin());
    #[cfg(feature = "static-bundled-claude-code-session-import-plugin")]
    plugins.push(claude_code_session_import_plugin());
    #[cfg(feature = "static-bundled-codex-session-import-plugin")]
    plugins.push(codex_session_import_plugin());
    #[cfg(feature = "static-bundled-opencode-session-import-plugin")]
    plugins.push(opencode_session_import_plugin());
    #[cfg(feature = "static-bundled-pi-session-import-plugin")]
    plugins.push(pi_session_import_plugin());
    #[cfg(feature = "static-bundled-sdk-session-import-plugin")]
    plugins.push(sdk_session_import_plugin());
    #[cfg(feature = "static-bundled-question-plugin")]
    plugins.push(question_plugin());
    #[cfg(feature = "static-bundled-loop-plugin")]
    plugins.push(static_loop_plugin());
    #[cfg(feature = "static-bundled-read-plugin")]
    plugins.push(read_plugin());
    #[cfg(feature = "static-bundled-open-plugin")]
    plugins.push(open_plugin());
    #[cfg(feature = "static-bundled-session-derivation-plugin")]
    plugins.push(session_derivation_plugin());
    #[cfg(feature = "static-bundled-xray-plugin")]
    plugins.push(xray_plugin());
    #[cfg(feature = "static-bundled-session-milestones-plugin")]
    plugins.push(session_milestones_plugin());
    #[cfg(feature = "static-bundled-shell-plugin")]
    plugins.push(shell_plugin());
    #[cfg(feature = "static-bundled-compressed-session-search-plugin")]
    plugins.push(compressed_session_search_plugin());
    #[cfg(feature = "static-bundled-tantivy-session-search-plugin")]
    plugins.push(tantivy_session_search_plugin());
    #[cfg(feature = "static-bundled-skills-plugin")]
    plugins.push(skills_plugin());
    #[cfg(feature = "static-bundled-vim-edit-plugin")]
    plugins.push(vim_edit_plugin());
    #[cfg(feature = "static-bundled-web-search-plugin")]
    plugins.push(web_search_plugin());
    #[cfg(feature = "static-bundled-workflow-js-plugin")]
    plugins.push(workflow_js_plugin());
    #[cfg(feature = "static-bundled-workflow-lua-plugin")]
    plugins.push(workflow_lua_plugin());
    #[cfg(feature = "static-bundled-worktree-plugin")]
    plugins.push(worktree_plugin());
}

#[cfg(feature = "static-bundled-recap-plugin")]
fn recap_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_recap_plugin::PLUGIN_MANIFEST,
        bcode_recap_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-bmux-plugin")]
fn bmux_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_bmux_plugin::PLUGIN_MANIFEST,
        bcode_bmux_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-vox-plugin")]
fn vox_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_vox_plugin::PLUGIN_MANIFEST,
        bcode_vox_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-auth-broker-plugin")]
fn auth_broker_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_auth_broker_plugin::PLUGIN_MANIFEST,
        bcode_auth_broker_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-auth-broker-provider-plugin")]
fn auth_broker_provider_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_auth_broker_provider_plugin::PLUGIN_MANIFEST,
        bcode_auth_broker_provider_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-broker-plugin")]
fn broker_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_broker_plugin::PLUGIN_MANIFEST,
        bcode_broker_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-fly-broker-plugin")]
fn fly_broker_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_fly_broker_plugin::PLUGIN_MANIFEST,
        bcode_fly_broker_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-boat-plugin")]
fn boat_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_boat_plugin::PLUGIN_MANIFEST,
        bcode_boat_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-codespaces-plugin")]
fn codespaces_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_codespaces_plugin::PLUGIN_MANIFEST,
        bcode_codespaces_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-github-agents-plugin")]
fn github_agents_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_github_agents_plugin::PLUGIN_MANIFEST,
        bcode_github_agents_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-github-machines-plugin")]
fn github_machines_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_github_machines_plugin::PLUGIN_MANIFEST,
        bcode_github_machines_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-oracle-plugin")]
fn oracle_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_oracle_plugin::PLUGIN_MANIFEST,
        bcode_oracle_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-s3-store-plugin")]
fn s3_store_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_s3_store_plugin::PLUGIN_MANIFEST,
        bcode_s3_store_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-e2b-plugin")]
fn e2b_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_e2b_plugin::PLUGIN_MANIFEST,
        bcode_e2b_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-sprites-plugin")]
fn sprites_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_sprites_plugin::PLUGIN_MANIFEST,
        bcode_sprites_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-ssh-plugin")]
fn ssh_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_ssh_plugin::PLUGIN_MANIFEST,
        bcode_ssh_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-bmux-machines-plugin")]
fn bmux_machines_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_bmux_machines_plugin::PLUGIN_MANIFEST,
        bcode_bmux_machines_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-machines-plugin")]
fn machines_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_machines_plugin::PLUGIN_MANIFEST,
        bcode_machines_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-xray-plugin")]
fn xray_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_xray_plugin::PLUGIN_MANIFEST,
        bcode_xray_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-antigravity-harness-plugin")]
fn antigravity_harness_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_antigravity_harness_plugin::PLUGIN_MANIFEST,
        bcode_antigravity_harness_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-claude-code-plugin")]
fn claude_code_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_claude_code_plugin::PLUGIN_MANIFEST,
        bcode_claude_code_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-codex-harness-plugin")]
fn codex_harness_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_codex_harness_plugin::PLUGIN_MANIFEST,
        bcode_codex_harness_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-harness-plugin")]
fn harness_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_harness_plugin::PLUGIN_MANIFEST,
        bcode_harness_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-feedback-plugin")]
fn feedback_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_feedback_plugin::PLUGIN_MANIFEST,
        bcode_feedback_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-workflow-plugin")]
fn workflow_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_workflow_plugin::PLUGIN_MANIFEST,
        bcode_workflow_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-usage-plugin")]
fn usage_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_usage_plugin::PLUGIN_MANIFEST,
        bcode_usage_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-bedrock-provider-plugin")]
fn bedrock_provider_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_bedrock_provider_plugin::PLUGIN_MANIFEST,
        bcode_bedrock_provider_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-blims-plugin")]
fn blims_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_blims_plugin::PLUGIN_MANIFEST,
        bcode_blims_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-code-review-plugin")]
fn code_review_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_code_review_plugin::PLUGIN_MANIFEST,
        bcode_code_review_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-prompt-profile-plugin")]
fn prompt_profile_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_prompt_profile_plugin::PLUGIN_MANIFEST,
        bcode_prompt_profile_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-default-agents-plugin")]
fn default_agents_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_default_agents_plugin::PLUGIN_MANIFEST,
        bcode_default_agents_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-document-plugin")]
fn document_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_document_plugin::PLUGIN_MANIFEST,
        bcode_document_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-eval-plugin")]
fn eval_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_eval_plugin::PLUGIN_MANIFEST,
        bcode_eval_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-metrics-plugin")]
fn metrics_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_metrics_plugin::PLUGIN_MANIFEST,
        bcode_metrics_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-inbox-plugin")]
fn inbox_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_inbox_plugin::PLUGIN_MANIFEST,
        bcode_inbox_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-ocr-plugin")]
fn ocr_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_ocr_plugin::PLUGIN_MANIFEST,
        bcode_ocr_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-fake-provider-plugin")]
fn fake_provider_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_fake_provider_plugin::PLUGIN_MANIFEST,
        bcode_fake_provider_plugin::plugin_definition,
    )
    // Its models only simulate answers. Tests and evals name it in their configuration.
    .with_default_activation(bcode_plugin::PluginDefaultActivation::Disabled)
}

#[cfg(feature = "static-bundled-file-references-plugin")]
fn file_references_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_file_references_plugin::PLUGIN_MANIFEST,
        bcode_file_references_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-filesystem-plugin")]
fn filesystem_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_filesystem_plugin::PLUGIN_MANIFEST,
        bcode_filesystem_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-git-plugin")]
fn git_plugin() -> bcode_plugin::StaticBundledPlugin {
    let registration = bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_git_plugin::PLUGIN_MANIFEST,
        bcode_git_plugin::plugin_definition,
    );
    // The command is the git client.
    #[cfg(not(feature = "git-ui"))]
    let registration = registration.without_cli_commands();
    registration
}

#[cfg(feature = "static-bundled-github-review-publisher-plugin")]
fn github_review_publisher_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_github_review_publisher_plugin::PLUGIN_MANIFEST,
        bcode_github_review_publisher_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-model-plugin")]
fn model_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_model_plugin::PLUGIN_MANIFEST,
        bcode_model_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-jev-provider-plugin")]
fn jev_provider_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_jev_provider_plugin::PLUGIN_MANIFEST,
        bcode_jev_provider_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-openai-compatible-provider-plugin")]
fn openai_compatible_provider_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_openai_compatible_provider_plugin::PLUGIN_MANIFEST,
        bcode_openai_compatible_provider_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-claude-code-session-import-plugin")]
fn claude_code_session_import_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_claude_code_session_import_plugin::PLUGIN_MANIFEST,
        bcode_claude_code_session_import_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-codex-session-import-plugin")]
fn codex_session_import_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_codex_session_import_plugin::PLUGIN_MANIFEST,
        bcode_codex_session_import_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-opencode-harness-plugin")]
fn opencode_harness_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_opencode_harness_plugin::PLUGIN_MANIFEST,
        bcode_opencode_harness_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-opencode-session-import-plugin")]
fn opencode_session_import_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_opencode_session_import_plugin::PLUGIN_MANIFEST,
        bcode_opencode_session_import_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-pi-session-import-plugin")]
fn pi_session_import_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_pi_session_import_plugin::PLUGIN_MANIFEST,
        bcode_pi_session_import_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-sdk-session-import-plugin")]
fn sdk_session_import_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_sdk_session_import_plugin::PLUGIN_MANIFEST,
        bcode_sdk_session_import_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-question-plugin")]
fn question_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_question_plugin::PLUGIN_MANIFEST,
        bcode_question_plugin::plugin_definition,
    )
}

/// Return the static registration of the bundled `bcode.loop` plugin, with its CLI command.
///
/// [`static_bundled_plugins`] already includes this registration.
#[cfg(feature = "static-bundled-loop-plugin")]
#[must_use]
pub fn static_loop_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_loop_plugin::PLUGIN_MANIFEST,
        bcode_loop_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-read-plugin")]
fn read_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_read_plugin::PLUGIN_MANIFEST,
        bcode_read_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-open-plugin")]
fn open_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_open_plugin::PLUGIN_MANIFEST,
        bcode_open_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-session-derivation-plugin")]
fn session_derivation_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_session_derivation_plugin::PLUGIN_MANIFEST,
        bcode_session_derivation_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-session-milestones-plugin")]
fn session_milestones_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_session_milestones_plugin::PLUGIN_MANIFEST,
        bcode_session_milestones_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-shell-plugin")]
fn shell_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_shell_plugin::PLUGIN_MANIFEST,
        bcode_shell_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-compressed-session-search-plugin")]
fn compressed_session_search_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_compressed_session_search_plugin::PLUGIN_MANIFEST,
        bcode_compressed_session_search_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-tantivy-session-search-plugin")]
fn tantivy_session_search_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_tantivy_session_search_plugin::PLUGIN_MANIFEST,
        bcode_tantivy_session_search_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-skills-plugin")]
fn skills_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_skills_plugin::PLUGIN_MANIFEST,
        bcode_skills_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-vim-edit-plugin")]
fn vim_edit_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_vim_edit_plugin::PLUGIN_MANIFEST,
        bcode_vim_edit_plugin::plugin_definition,
    )
    .with_default_activation(bcode_plugin::PluginDefaultActivation::Disabled)
}

#[cfg(feature = "static-bundled-web-search-plugin")]
fn web_search_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_web_search_plugin::PLUGIN_MANIFEST,
        bcode_web_search_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-workflow-js-plugin")]
fn workflow_js_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_workflow_js_plugin::PLUGIN_MANIFEST,
        bcode_workflow_js_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-workflow-lua-plugin")]
fn workflow_lua_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_workflow_lua_plugin::PLUGIN_MANIFEST,
        bcode_workflow_lua_plugin::plugin_definition,
    )
}

#[cfg(feature = "static-bundled-worktree-plugin")]
fn worktree_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        bcode_worktree_plugin::PLUGIN_MANIFEST,
        bcode_worktree_plugin::plugin_definition,
    )
}

#[cfg(test)]
mod host_tests;
#[cfg(test)]
mod test_host;

#[cfg(test)]
mod tests {
    /// A bundled plugin loaded as a frontend from its own registration, as the terminal
    /// interface deploys it.
    struct Frontend {
        selected: bcode_plugin_sdk::definition::SelectedProductFrontend,
        component: bcode_plugin::LoadedPlugin,
        _runtime: tokio::runtime::Runtime,
    }

    impl Frontend {
        fn load(plugin_id: &str) -> Self {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime");
            let entered = runtime.enter();
            let bundles = super::static_bundled_plugins();
            let (manifest, registration) = bcode_plugin::filter_selected_static_registrations(
                &bundles,
                &bcode_plugin::PluginSelection::all_enabled(),
            )
            .expect("bundle manifests")
            .into_iter()
            .find(|(manifest, _)| manifest.id == plugin_id)
            .unwrap_or_else(|| panic!("{plugin_id} is not bundled"));
            let host = super::test_host::load_selected(&[(manifest.clone(), registration)])
                .unwrap_or_else(|error| panic!("{plugin_id}: {error}"));
            let config = host.loaded_plugins()[0].config().clone();
            let component = bcode_plugin::PluginRuntimeHost::from(host)
                .load_frontend_component(
                    manifest,
                    bcode_plugin::FrontendDeployment::Static(registration.definition()()),
                    config,
                )
                .unwrap_or_else(|error| panic!("{plugin_id} as a frontend: {error}"));
            let selected = runtime
                .block_on(
                    component
                        .frontend_extensions()
                        .expect("frontend extensions")
                        .resolve_frontend(None),
                )
                .unwrap_or_else(|error| panic!("{plugin_id} registers no frontend: {error:?}"));
            drop(entered);
            Self {
                selected,
                component,
                _runtime: runtime,
            }
        }

        fn registry(&self) -> &bcode_plugin_sdk::tui::PluginTuiRegistry {
            self.selected.registry().expect("active frontend")
        }
    }

    impl Drop for Frontend {
        fn drop(&mut self) {
            let deactivated = self.component.deactivate();
            if !std::thread::panicking() {
                deactivated.expect("frontend deactivation");
            }
        }
    }

    #[cfg(feature = "static-bundled-recap-plugin")]
    #[test]
    fn recap_definition_only_selection_preserves_registration_and_disableability() {
        let bundles = super::static_bundled_plugins();
        let selection = bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled: std::collections::BTreeSet::from(["bcode.recap".into()]),
            disabled: std::collections::BTreeSet::default(),
        };
        let selected =
            bcode_plugin::filter_selected_static_registrations(&bundles, &selection).unwrap();
        assert_eq!(selected.len(), 1);
        let (manifest, registration) = &selected[0];
        assert_eq!(manifest.id, "bcode.recap");
        assert_eq!(
            registration.default_activation(),
            bcode_plugin::PluginDefaultActivation::Enabled
        );
        let disabled = bcode_plugin::PluginSelection {
            disabled: std::collections::BTreeSet::from(["bcode.recap".into()]),
            ..selection
        };
        assert!(
            bcode_plugin::filter_selected_static_registrations(&bundles, &disabled)
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(feature = "static-bundled-default-agents-plugin")]
    #[test]
    fn default_agents_definition_matches_registered_declaration() {
        let registration = super::default_agents_plugin();
        let definition = bcode_default_agents_plugin::plugin_definition();
        assert_eq!(definition.metadata.plugin_id, "bcode.default-agents");
        let mut embedded: toml::Value =
            toml::from_str(definition.metadata.manifest_toml.as_deref().unwrap()).unwrap();
        // The served agent-profile contract adds its checked-frame identity and the schema
        // JSON callers are bridged through.
        let declared = embedded.as_table_mut().unwrap();
        assert!(declared.remove("modeled_service_contracts").is_some());
        assert!(declared.remove("service_schemas").is_some());
        let mut registered: toml::Value = toml::from_str(registration.manifest_toml).unwrap();
        // Shared declarations add generic dispatch facts without changing any
        // product-owned fields, including the complete default-agent policy.
        let service = registered["services"][0].as_table_mut().unwrap();
        service.insert(
            "capability".into(),
            toml::Value::String("bcode.product".into()),
        );
        service.insert("kind".into(), toml::Value::String("command".into()));
        assert_eq!(embedded, registered);
        let selected = bcode_plugin::filter_selected_static_registrations(
            &[registration],
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: std::collections::BTreeSet::from(["bcode.default-agents".into()]),
                disabled: std::collections::BTreeSet::default(),
            },
        )
        .unwrap();
        let mut host = super::test_host::load_selected(&selected).unwrap();
        assert_eq!(host.loaded_plugins().len(), 1);
        assert_eq!(
            host.loaded_plugins()[0].manifest().id,
            "bcode.default-agents"
        );
        host.deactivate_all().unwrap();
    }
    #[test]
    fn production_registry_and_shared_inventory_have_the_same_logical_ids() {
        let shared: std::collections::BTreeSet<_> = super::bundled_plugin_definitions()
            .into_iter()
            .map(|definition| definition.metadata.plugin_id)
            .collect();
        let production: std::collections::BTreeSet<_> = super::static_bundled_plugins()
            .into_iter()
            .map(|plugin| {
                let declaration: toml::Value = toml::from_str(plugin.manifest_toml).unwrap();
                declaration["id"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(shared, production);
    }

    #[test]
    fn shared_bundled_definitions_have_unique_logical_ids_and_declarations() {
        let definitions = super::bundled_plugin_definitions();
        let mut ids = std::collections::BTreeSet::new();
        for definition in definitions {
            assert!(ids.insert(definition.metadata.plugin_id.clone()));
            assert_ne!(
                definition.metadata.roles,
                [] as [bmux_plugin_sdk::ComponentRole; 0]
            );
            assert!(definition.metadata.manifest_toml.is_some());
        }
    }
    #[cfg(feature = "static-bundled-recap-plugin")]
    #[test]
    fn recap_selection_loads_commands_and_disabled_selection_removes_them() {
        let bundles = super::static_bundled_plugins();
        let selection = bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled: std::collections::BTreeSet::from(["bcode.recap".into()]),
            disabled: std::collections::BTreeSet::new(),
        };
        let selected =
            bcode_plugin::filter_selected_static_registrations(&bundles, &selection).unwrap();
        let mut host = super::test_host::load_selected(&selected).unwrap();
        let commands = host.registered_command_contributions(&bcode_command::CommandSurface::Slash);
        // create, refine, export, inspect and resume.
        assert_eq!(commands.len(), 5);
        assert!(
            commands
                .iter()
                .all(|command| command.id.starts_with("recap."))
        );
        host.deactivate_all().unwrap();
        let disabled = bcode_plugin::PluginSelection {
            enabled: std::collections::BTreeSet::new(),
            disabled: std::collections::BTreeSet::from(["bcode.recap".into()]),
            ..selection
        };
        let selected =
            bcode_plugin::filter_selected_static_registrations(&bundles, &disabled).unwrap();
        let mut host = super::test_host::load_selected(&selected).unwrap();
        assert_eq!(
            host.registered_command_contributions(&bcode_command::CommandSurface::Slash),
            Vec::<bcode_command::CommandContribution>::new()
        );
        host.deactivate_all().unwrap();
    }

    #[cfg(feature = "static-bundled-vox-plugin")]
    #[test]
    fn vox_loads_with_command_routing_but_daemon_actions_still_fail_closed() {
        let bundles = super::static_bundled_plugins();
        let selected = bcode_plugin::filter_selected_static_registrations(
            &bundles,
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: std::collections::BTreeSet::from(["bcode.vox".into()]),
                disabled: std::collections::BTreeSet::new(),
            },
        )
        .unwrap();
        let mut host = super::test_host::load_selected(&selected)
            .expect("Vox command declarations must permit plugin activation");
        let commands = host.registered_command_contributions(&bcode_command::CommandSurface::Slash);
        assert_eq!(commands.len(), bcode_vox_plugin::commands().len());
        let response = host
            .invoke_service(
                "bcode.vox",
                bcode_command::contract::INTERFACE_ID_STR,
                bcode_command::contract::OP_INVOKE.as_str(),
                bcode_plugin_sdk::command_service::invoke_payload(
                    bcode_command::InvokeCommandRequest {
                        command_id: "vox.start".into(),
                        args: std::collections::BTreeMap::new(),
                        context: None,
                    },
                )
                .unwrap(),
            )
            .unwrap();
        assert_eq!(response.error.unwrap().code, "local_frontend_required");
        host.deactivate_all().unwrap();
    }

    #[test]
    fn bundled_plugins_activate_alone_and_with_each_peer_disabled() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let _entered = runtime.enter();
        let bundles = super::static_bundled_plugins();
        let all = bcode_plugin::filter_selected_static_registrations(
            &bundles,
            &bcode_plugin::PluginSelection::all_enabled(),
        )
        .expect("bundle manifests");
        let mut baseline =
            super::test_host::load_selected(&all).expect("baseline plugins activate");
        let catalogs = tool_catalogs(&baseline);
        baseline.deactivate_all().expect("baseline deactivation");
        for (manifest, registration) in &all {
            let mut isolated =
                super::test_host::load_selected(&[(manifest.clone(), *registration)])
                    .unwrap_or_else(|error| panic!("{} alone: {error}", manifest.id));
            assert_eq!(isolated.loaded_plugins().len(), 1);
            for (id, catalog) in tool_catalogs(&isolated) {
                assert_eq!(Some(&catalog), catalogs.get(&id), "{id} alone");
            }
            isolated.deactivate_all().expect("isolated deactivation");

            let selection = bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::All,
                enabled: std::collections::BTreeSet::new(),
                disabled: std::collections::BTreeSet::from([manifest.id.clone()]),
            };
            let selected = bcode_plugin::filter_selected_static_registrations(&bundles, &selection)
                .expect("disabled selection");
            let mut host = super::test_host::load_selected(&selected)
                .unwrap_or_else(|error| panic!("without {}: {error}", manifest.id));
            let actual = host
                .loaded_plugins()
                .iter()
                .map(|plugin| plugin.manifest().id.clone())
                .collect::<std::collections::BTreeSet<_>>();
            let expected = all
                .iter()
                .map(|(candidate, _)| candidate.id.clone())
                .filter(|id| id != &manifest.id)
                .collect::<std::collections::BTreeSet<_>>();
            assert_eq!(actual, expected, "without {}", manifest.id);
            for (id, catalog) in tool_catalogs(&host) {
                assert_eq!(
                    Some(&catalog),
                    catalogs.get(&id),
                    "{id} without {}",
                    manifest.id
                );
            }
            host.deactivate_all().expect("remaining plugins deactivate");
        }
    }

    /// Every model-callable tool a bundled plugin registers must reach real models through the
    /// default profiles, or be deliberately withheld with a reason. Tools a profile does not
    /// offer are invisible to the model even though the plugin answers calls to them.
    #[cfg(feature = "static-bundled-plugins")]
    #[test]
    fn default_profiles_offer_every_bundled_tool_unless_withheld() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let _entered = runtime.enter();
        let bundles = super::static_bundled_plugins();
        let all = bcode_plugin::filter_selected_static_registrations(
            &bundles,
            &bcode_plugin::PluginSelection::all_enabled(),
        )
        .expect("bundle manifests");
        let mut host = super::test_host::load_selected(&all).expect("bundled plugins activate");
        let registered = tool_catalogs(&host)
            .into_iter()
            .flat_map(|(plugin_id, catalog)| {
                serde_json::from_value::<bcode_tool::ToolList>(catalog)
                    .expect("catalog round-trip")
                    .tools
                    .into_iter()
                    .map(move |tool| (tool.name, plugin_id.clone()))
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        host.deactivate_all().expect("bundled plugins deactivate");
        assert!(
            !registered.is_empty(),
            "bundled tool catalogs should be discoverable"
        );

        let config = bcode_default_agents_plugin::default_config();
        let build = bcode_agent_policy::active_tools_for(&bcode_agent_policy::agent_config(
            &config,
            bcode_agent_policy::BUILD_AGENT,
        ))
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
        let withheld = bcode_default_agents_plugin::withheld_tools();

        let unoffered = registered
            .iter()
            .filter(|(tool, _)| !build.contains(*tool) && !withheld.contains_key(*tool))
            .map(|(tool, plugin_id)| format!("{tool} ({plugin_id})"))
            .collect::<Vec<_>>();
        assert!(
            unoffered.is_empty(),
            "bundled tools neither offered by the default build profile nor withheld with a \
             reason in the default-agents manifest: {unoffered:#?}"
        );
        let stale = withheld
            .keys()
            .filter(|tool| !registered.contains_key(*tool))
            .collect::<Vec<_>>();
        assert!(
            stale.is_empty(),
            "withheld tools no bundled plugin registers: {stale:#?}"
        );
        let offered_and_withheld = withheld
            .keys()
            .filter(|tool| build.contains(*tool))
            .collect::<Vec<_>>();
        assert!(
            offered_and_withheld.is_empty(),
            "tools both offered by default and withheld: {offered_and_withheld:#?}"
        );
    }

    fn tool_catalogs(
        host: &bcode_plugin::PluginHost,
    ) -> std::collections::BTreeMap<String, serde_json::Value> {
        host.loaded_plugins()
            .iter()
            .filter(|plugin| {
                plugin
                    .manifest()
                    .services
                    .iter()
                    .any(|service| service.interface_id == bcode_tool::contract::INTERFACE_ID_STR)
            })
            .map(|plugin| {
                let catalog = plugin
                    .invoke_endpoint::<bcode_tool::contract::client::ListToolsEndpoint>(&())
                    .unwrap_or_else(|error| panic!("{} catalog: {error}", plugin.manifest().id));
                (
                    plugin.manifest().id.clone(),
                    serde_json::to_value(catalog).expect("catalog serialization"),
                )
            })
            .collect()
    }

    /// The terminal interface leaves out a bundled plugin that declares a surface without a
    /// frontend, so its surfaces would be missing from every release.
    #[test]
    fn bundled_plugins_with_surfaces_load_as_frontends() {
        let bundles = super::static_bundled_plugins();
        let all = bcode_plugin::filter_selected_static_registrations(
            &bundles,
            &bcode_plugin::PluginSelection::all_enabled(),
        )
        .expect("bundle manifests");
        for (manifest, _) in all {
            if !manifest.tui_surfaces.is_empty() {
                drop(Frontend::load(&manifest.id));
            }
        }
    }

    #[test]
    fn bundled_tui_registries_cover_every_manifest_declared_visual_schema() {
        let static_plugins = super::static_bundled_plugins();
        let selected = bcode_plugin::filter_selected_static_registrations(
            &static_plugins,
            &bcode_plugin::PluginSelection::all_enabled(),
        )
        .expect("static plugin manifests parse");
        let service_interface = bcode_plugin_sdk::tui_visual::contract::INTERFACE_ID_STR;
        for (manifest, _) in &selected {
            // Adapters declared on the serialized visual-adapter service render through the
            // plugin's daemon service (as Atlas asks for them), not a frontend registry.
            let (served, native): (Vec<_>, Vec<_>) = manifest
                .visual_adapters
                .iter()
                .partition(|declaration| declaration.service_interface_id == service_interface);
            if !served.is_empty() {
                assert!(
                    manifest
                        .services
                        .iter()
                        .any(|service| service.interface_id == service_interface),
                    "{} declares {service_interface} visual adapters without serving it",
                    manifest.id
                );
            }
            if native.is_empty() {
                continue;
            }
            let frontend = Frontend::load(&manifest.id);
            let registry = frontend.registry();
            assert_eq!(
                registry.visual_adapter_count(),
                native.len(),
                "{} must register exactly its manifest-declared native visual adapter IDs",
                manifest.id
            );

            for declaration in native {
                assert!(
                    declaration.surfaces.iter().any(|surface| surface == "tui"),
                    "{}/{} does not declare TUI support",
                    manifest.id,
                    declaration.id
                );
                assert!(
                    registry.supports_visual_adapter(&declaration.id, &declaration.schema),
                    "{}/{} does not support manifest schema {}",
                    manifest.id,
                    declaration.id,
                    declaration.schema
                );
                assert!(
                    registry
                        .render_visual(
                            &declaration.id,
                            &declaration.schema,
                            &serde_json::Value::Object(serde_json::Map::new()),
                            &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                                80,
                                bcode_plugin_sdk::tui::PluginTuiDiffLayout::Unified,
                                None,
                            ),
                            None
                        )
                        .map(|visual| visual.projection.rows)
                        .is_some(),
                    "{}/{} cannot route its manifest schema {} through native rendering",
                    manifest.id,
                    declaration.id,
                    declaration.schema
                );
            }
        }
    }

    #[test]
    fn bundled_plugin_sources_gate_dynamic_abi_exports() {
        let mut offenders = Vec::new();
        for source in plugin_source_paths() {
            let contents = std::fs::read_to_string(&source)
                .unwrap_or_else(|error| panic!("failed to read {}: {error}", source.display()));
            for export_macro in ["export_plugin!", "export_concurrent_plugin!"] {
                let mut search_start = 0;
                while let Some(relative_index) = contents[search_start..].find(export_macro) {
                    let index = search_start + relative_index;
                    let preceding = &contents[..index];
                    let immediately_preceding = preceding
                        .rsplit_once('\n')
                        .map_or(preceding, |(before_line, _)| before_line)
                        .rsplit_once('\n')
                        .map_or(preceding, |(_, line)| line)
                        .trim();
                    let allowed_guards = [
                        "#[cfg(not(feature = \"static-bundled\"))]",
                        "#[cfg(all(feature = \"dynamic-export\", not(feature = \"static-bundled\")))]",
                    ];
                    if !allowed_guards.contains(&immediately_preceding) {
                        offenders.push(format!("{}:{export_macro}", source.display()));
                    }
                    search_start = index + export_macro.len();
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "static bundled plugins must not export duplicate dynamic ABI symbols: {offenders:#?}"
        );
    }

    fn plugin_source_paths() -> Vec<std::path::PathBuf> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
        let mut paths = std::fs::read_dir(root)
            .expect("plugin root should be readable")
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("src/lib.rs"))
            .filter(|path| path.is_file())
            .collect::<Vec<_>>();
        paths.sort();
        paths
    }

    #[cfg(feature = "static-bundled-session-derivation-plugin")]
    #[test]
    fn session_derivation_plugin_is_first_class_and_disableable() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let _entered = runtime.enter();
        let static_plugins = super::static_bundled_plugins();
        let selected = bcode_plugin::filter_selected_static_registrations(
            &static_plugins,
            &bcode_plugin::PluginSelection::all_enabled(),
        )
        .expect("enabled manifest selection");
        let mut host = super::test_host::load_selected(&selected).expect("enabled host");
        let slash = host.registered_command_contributions(&bcode_command::CommandSurface::Slash);
        assert!(
            slash
                .iter()
                .any(|command| command.slash_name() == Some("fork"))
        );
        assert!(
            slash
                .iter()
                .any(|command| command.slash_name() == Some("clone"))
        );

        host.deactivate_all()
            .expect("enabled derivation host deactivates");
        let selection = bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::All,
            enabled: std::collections::BTreeSet::new(),
            disabled: std::collections::BTreeSet::from(["bcode.session-derivation".to_owned()]),
        };
        let selected =
            bcode_plugin::filter_selected_static_registrations(&static_plugins, &selection)
                .expect("disabled manifest selection");
        let mut host = super::test_host::load_selected(&selected).expect("disabled host");
        let slash = host.registered_command_contributions(&bcode_command::CommandSurface::Slash);
        assert!(
            slash
                .iter()
                .all(|command| !matches!(command.slash_name(), Some("fork" | "clone")))
        );
        host.deactivate_all()
            .expect("disabled derivation host deactivates");
    }

    #[cfg(feature = "static-bundled-loop-plugin")]
    #[test]
    fn disabling_loop_removes_all_manifest_contributions() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test Tokio runtime");
        let _guard = runtime.enter();
        let static_plugins = super::static_bundled_plugins();
        let selected = bcode_plugin::filter_selected_static_registrations(
            &static_plugins,
            &bcode_plugin::PluginSelection::all_enabled(),
        )
        .expect("static plugin manifests parse");
        let loop_manifest = selected
            .iter()
            .find_map(|(manifest, _)| (manifest.id == "bcode.loop").then_some(manifest))
            .expect("loop plugin is included in the static bundle");
        assert_ne!(
            loop_manifest.services,
            [] as [bcode_plugin::PluginService; 0]
        );
        let mut host = super::test_host::load_selected(&selected)
            .expect("enabled static plugin host should load");
        host.deactivate_all()
            .expect("enabled loop host deactivates");
        let selection = bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::All,
            enabled: std::collections::BTreeSet::new(),
            disabled: std::collections::BTreeSet::from(["bcode.loop".to_owned()]),
        };
        let selected =
            bcode_plugin::filter_selected_static_registrations(&static_plugins, &selection)
                .expect("disabled static plugin selection should parse");

        assert!(
            selected
                .iter()
                .all(|(manifest, _)| manifest.id != "bcode.loop")
        );
        let mut host = super::test_host::load_selected(&selected)
            .expect("disabled static plugin host should load");
        assert!(
            host.loaded_plugins()
                .iter()
                .flat_map(|plugin| plugin
                    .manifest()
                    .services
                    .iter()
                    .map(move |service| (&plugin.manifest().id, service)))
                .all(|(plugin_id, _)| plugin_id != "bcode.loop")
        );
        host.deactivate_all()
            .expect("disabled loop host deactivates");
    }

    #[test]
    fn bundled_plugins_can_all_be_disabled() {
        let plugins = super::static_bundled_plugins();
        let selected = bcode_plugin::filter_selected_static_registrations(
            &plugins,
            &bcode_plugin::PluginSelection::default(),
        )
        .expect("explicit empty selection");
        assert!(selected.is_empty());
    }

    #[cfg(feature = "static-bundled-question-plugin")]
    #[test]
    fn question_bundle_provides_platform_interaction_registry() {
        let registry = super::interaction_registry("bcode.question")
            .expect("question interaction registry is available");
        assert!(registry.supports("bcode.question"));
        let mut adapters = super::interaction_adapters("tui");
        assert_eq!(adapters.len(), 1);
        let adapter = adapters.pop().expect("question adapter");
        assert_eq!(adapter.producer_id, "bcode.question");
        assert_eq!(adapter.platform_id, "tui");
        assert_eq!(adapter.priority, 100);
        assert_eq!(adapter.min_schema_version, 1);
        assert_eq!(adapter.max_schema_version, 1);
        assert!(adapter.supports("bcode.question.request", 1));
        assert_eq!(adapter.interaction_kind, "bcode.question");
        assert_eq!(
            adapter.tui_surface_kind.as_deref(),
            Some("bcode.question.inline")
        );

        let web = super::interaction_adapter("bcode.question", "bcode.question.request", 1, "web")
            .expect("web question adapter");
        assert_eq!(web.platform_id, "web");
        assert_eq!(web.interaction_kind, adapter.interaction_kind);
        assert_eq!(web.tui_surface_kind, None);
        assert_eq!(super::interaction_adapters("unknown-platform"), []);
    }

    #[cfg(all(
        feature = "static-bundled-tantivy-session-search-plugin",
        feature = "static-bundled-compressed-session-search-plugin"
    ))]
    #[test]
    fn session_search_providers_have_safe_distribution_defaults() {
        let static_plugins = super::static_bundled_plugins();
        let all_ids = bcode_plugin::static_bundled_plugin_ids(&static_plugins)
            .expect("static plugin manifests parse");
        let default_ids = bcode_plugin::static_bundled_default_plugin_ids(&static_plugins)
            .expect("static plugin manifests parse");

        assert!(
            all_ids
                .iter()
                .any(|id| id == "bcode.tantivy-session-search")
        );
        assert!(
            all_ids
                .iter()
                .any(|id| id == "bcode.compressed-session-search")
        );
        assert!(
            default_ids
                .iter()
                .any(|id| id == "bcode.tantivy-session-search")
        );
        assert!(
            default_ids
                .iter()
                .any(|id| id == "bcode.compressed-session-search")
        );

        let default_selection = bcode_config::plugin_selection_with_default_plugin_ids(
            &bcode_config::BcodeConfig::default(),
            &default_ids,
        );
        assert!(default_selection.is_enabled("bcode.tantivy-session-search"));
        assert!(default_selection.is_enabled("bcode.compressed-session-search"));

        let compressed_config = bcode_config::BcodeConfig {
            plugins: bcode_config::PluginConfig {
                disabled: std::collections::BTreeSet::from([
                    "bcode.compressed-session-search".to_owned()
                ]),
                ..bcode_config::PluginConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        };
        let compressed_selection = bcode_config::plugin_selection_with_default_plugin_ids(
            &compressed_config,
            &default_ids,
        );
        assert!(!compressed_selection.is_enabled("bcode.compressed-session-search"));

        let disabled_config = bcode_config::BcodeConfig {
            plugins: bcode_config::PluginConfig {
                disabled: std::collections::BTreeSet::from([
                    "bcode.tantivy-session-search".to_owned()
                ]),
                ..bcode_config::PluginConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        };
        let disabled_selection =
            bcode_config::plugin_selection_with_default_plugin_ids(&disabled_config, &default_ids);
        assert!(!disabled_selection.is_enabled("bcode.tantivy-session-search"));

        let all_config = bcode_config::BcodeConfig {
            plugins: bcode_config::PluginConfig {
                default: bcode_config::PluginDefaultMode::All,
                disabled: std::collections::BTreeSet::from([
                    "bcode.compressed-session-search".to_owned()
                ]),
                ..bcode_config::PluginConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        };
        let all_selection =
            bcode_config::plugin_selection_with_default_plugin_ids(&all_config, &default_ids);
        assert!(all_selection.is_enabled("bcode.tantivy-session-search"));
        assert!(!all_selection.is_enabled("bcode.compressed-session-search"));
    }

    #[cfg(all(
        feature = "static-bundled-antigravity-harness-plugin",
        feature = "static-bundled-claude-code-plugin",
        feature = "static-bundled-codex-harness-plugin",
        feature = "static-bundled-harness-plugin",
        feature = "static-bundled-opencode-harness-plugin"
    ))]
    #[test]
    fn managed_harness_distribution_defaults_remain_individually_disableable() {
        let plugins = super::static_bundled_plugins();
        let defaults = bcode_plugin::static_bundled_default_plugin_ids(&plugins)
            .expect("bundled manifests parse");
        let ids = [
            "bcode.antigravity-harness",
            "bcode.claude-code",
            "bcode.codex-harness",
            "bcode.harness",
            "bcode.opencode-harness",
        ];
        let selection = bcode_config::plugin_selection_with_default_plugin_ids(
            &bcode_config::BcodeConfig::default(),
            &defaults,
        );
        for id in ids {
            assert!(selection.is_enabled(id));
            let config = bcode_config::BcodeConfig {
                plugins: bcode_config::PluginConfig {
                    disabled: std::collections::BTreeSet::from([id.to_owned()]),
                    ..bcode_config::PluginConfig::default()
                },
                ..bcode_config::BcodeConfig::default()
            };
            let selection =
                bcode_config::plugin_selection_with_default_plugin_ids(&config, &defaults);
            let selected = bcode_plugin::filter_selected_static_registrations(&plugins, &selection)
                .expect("bundle selection succeeds");
            let selected_ids = selected
                .iter()
                .map(|(manifest, _)| manifest.id.as_str())
                .collect::<Vec<_>>();
            assert!(!selected_ids.contains(&id));
            for other in ids.into_iter().filter(|other| *other != id) {
                assert!(selected_ids.contains(&other));
            }
        }
    }

    #[cfg(all(
        feature = "static-bundled-antigravity-harness-plugin",
        feature = "static-bundled-claude-code-plugin",
        feature = "static-bundled-codex-harness-plugin",
        feature = "static-bundled-harness-plugin",
        feature = "static-bundled-opencode-harness-plugin"
    ))]
    #[test]
    fn managed_harness_plugins_declare_tool_queue_and_managed_tools_metadata() {
        const TOOL_QUEUE_INTERFACE: &str = "harness-tool-queue/v1";
        let plugins = super::static_bundled_plugins();
        let harness_ids = [
            "bcode.claude-code",
            "bcode.codex-harness",
            "bcode.antigravity-harness",
            "bcode.opencode-harness",
        ];
        let selection = bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled: harness_ids.iter().map(|id| (*id).to_owned()).collect(),
            disabled: std::collections::BTreeSet::new(),
        };
        let selected = bcode_plugin::filter_selected_static_registrations(&plugins, &selection)
            .expect("bundled harness plugin manifests parse");
        let mut host = super::test_host::load_selected(&selected)
            .expect("all bundled harness plugins activate");

        let manifest_for = |host: &bcode_plugin::PluginHost, plugin_id: &str| {
            host.loaded_plugins()
                .iter()
                .find(|plugin| plugin.manifest().id == plugin_id)
                .map_or_else(
                    || panic!("expected loaded manifest for {plugin_id}"),
                    |plugin| plugin.manifest().clone(),
                )
        };

        let covers = |manifest: &bcode_plugin::PluginManifest, tool: &str| {
            manifest
                .managed_tools
                .covered_tools
                .iter()
                .any(|entry| entry == tool)
        };

        for plugin_id in harness_ids {
            let manifest = manifest_for(&host, plugin_id);
            assert!(
                manifest
                    .services
                    .iter()
                    .any(|service| service.interface_id == TOOL_QUEUE_INTERFACE),
                "{plugin_id} must declare {TOOL_QUEUE_INTERFACE}"
            );
            assert_ne!(
                manifest.managed_tools.covered_tools,
                Vec::<String>::new(),
                "{plugin_id} must declare non-empty [managed_tools].covered_tools"
            );
            assert!(
                covers(&manifest, "shell.run"),
                "{plugin_id} must cover shell.run"
            );
            assert!(
                !covers(&manifest, "ocr.extract"),
                "{plugin_id} must not cover Bcode-unique ocr.extract"
            );
            assert!(
                !covers(&manifest, "harness.delegate"),
                "{plugin_id} must not cover Bcode-unique harness.delegate"
            );
        }

        let claude = manifest_for(&host, "bcode.claude-code");
        assert_eq!(
            claude.managed_tools.bridge_tool_prefix.as_deref(),
            Some("mcp__bcode-tools__")
        );
        assert!(covers(&claude, "filesystem.read"));

        let codex = manifest_for(&host, "bcode.codex-harness");
        assert_eq!(codex.managed_tools.bridge_tool_prefix, None);
        assert!(!covers(&codex, "filesystem.read"));
        assert!(covers(&codex, "filesystem.write"));

        let antigravity = manifest_for(&host, "bcode.antigravity-harness");
        assert_eq!(
            antigravity.managed_tools.bridge_tool_prefix.as_deref(),
            Some("mcp__bcode-tools__")
        );
        assert!(covers(&antigravity, "filesystem.read"));

        let opencode = manifest_for(&host, "bcode.opencode-harness");
        assert_eq!(
            opencode.managed_tools.bridge_tool_prefix.as_deref(),
            Some("bcode-tools_")
        );
        assert!(covers(&opencode, "filesystem.read"));
        host.deactivate_all().expect("deactivate harness plugins");
    }

    #[cfg(all(
        feature = "static-bundled-antigravity-harness-plugin",
        feature = "static-bundled-claude-code-plugin",
        feature = "static-bundled-codex-harness-plugin",
        feature = "static-bundled-harness-plugin",
        feature = "static-bundled-opencode-harness-plugin"
    ))]
    #[test]
    fn disabling_one_managed_harness_preserves_peer_tool_queue_declarations() {
        const TOOL_QUEUE_INTERFACE: &str = "harness-tool-queue/v1";
        let plugins = super::static_bundled_plugins();
        let harness_ids = [
            "bcode.claude-code",
            "bcode.codex-harness",
            "bcode.antigravity-harness",
            "bcode.opencode-harness",
        ];

        for disabled_id in harness_ids {
            let isolated_selection = bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: harness_ids.iter().map(|id| (*id).to_owned()).collect(),
                disabled: std::collections::BTreeSet::from([disabled_id.to_owned()]),
            };
            let selected =
                bcode_plugin::filter_selected_static_registrations(&plugins, &isolated_selection)
                    .expect("isolated selection parses");
            let mut isolated_host = super::test_host::load_selected(&selected)
                .expect("remaining harness plugins activate");
            assert!(
                isolated_host
                    .loaded_plugins()
                    .iter()
                    .all(|plugin| plugin.manifest().id != disabled_id)
            );
            for other in harness_ids
                .into_iter()
                .filter(|other| *other != disabled_id)
            {
                let manifest = isolated_host
                    .loaded_plugins()
                    .iter()
                    .find(|plugin| plugin.manifest().id == other)
                    .map_or_else(
                        || panic!("expected loaded manifest for {other}"),
                        |plugin| plugin.manifest().clone(),
                    );
                assert!(
                    manifest
                        .services
                        .iter()
                        .any(|service| service.interface_id == TOOL_QUEUE_INTERFACE)
                );
                assert_ne!(manifest.managed_tools.covered_tools, Vec::<String>::new());
            }
            isolated_host
                .deactivate_all()
                .expect("deactivate remaining harness plugins");
        }
    }

    #[cfg(feature = "static-bundled-vim-edit-plugin")]
    #[test]
    fn vim_edit_is_available_but_not_a_distribution_default() {
        let static_plugins = super::static_bundled_plugins();
        let all_ids = bcode_plugin::static_bundled_plugin_ids(&static_plugins)
            .expect("static plugin manifests parse");
        let default_ids = bcode_plugin::static_bundled_default_plugin_ids(&static_plugins)
            .expect("static plugin manifests parse");

        assert!(all_ids.iter().any(|id| id == "bcode.vim-edit"));
        assert!(!default_ids.iter().any(|id| id == "bcode.vim-edit"));

        let default_selection = bcode_config::plugin_selection_with_default_plugin_ids(
            &bcode_config::BcodeConfig::default(),
            &default_ids,
        );
        let selected =
            bcode_plugin::filter_selected_static_registrations(&static_plugins, &default_selection)
                .expect("default static plugin selection parses");
        assert!(
            selected
                .iter()
                .all(|(manifest, _)| manifest.id != "bcode.vim-edit")
        );
        let default_host = super::test_host::load_selected(&selected)
            .expect("default-selected static plugins load");
        assert!(
            !default_host
                .loaded_plugins()
                .iter()
                .any(|plugin| plugin.manifest().id == "bcode.vim-edit")
        );
        assert!(default_host.loaded_plugins().iter().all(|plugin| {
            plugin
                .manifest()
                .services
                .iter()
                .all(|service| service.interface_id != "tool/v2")
                || plugin.manifest().id != "bcode.vim-edit"
        }));
        assert!(
            default_host
                .visual_adapter(
                    "bcode.vim-edit.request.preview",
                    1,
                    "tui",
                    Some("bcode.vim-edit")
                )
                .is_none()
        );
    }

    #[cfg(feature = "static-bundled-vim-edit-plugin")]
    #[test]
    fn vim_edit_explicit_selection_respects_disabling() {
        let static_plugins = super::static_bundled_plugins();
        let default_ids = bcode_plugin::static_bundled_default_plugin_ids(&static_plugins)
            .expect("manifests parse");
        let mut explicitly_enabled_config = bcode_config::BcodeConfig::default();
        explicitly_enabled_config
            .plugins
            .enabled
            .insert("bcode.vim-edit".to_owned());
        let explicitly_enabled = bcode_config::plugin_selection_with_default_plugin_ids(
            &explicitly_enabled_config,
            &default_ids,
        );
        let selected = bcode_plugin::filter_selected_static_registrations(
            &static_plugins,
            &explicitly_enabled,
        )
        .expect("explicit static plugin selection parses");
        assert!(
            selected
                .iter()
                .any(|(manifest, _)| manifest.id == "bcode.vim-edit")
        );
        let explicitly_enabled_host = super::test_host::load_selected(&selected)
            .expect("explicitly selected Vim plugin loads");
        assert!(
            explicitly_enabled_host
                .loaded_plugins()
                .iter()
                .any(|plugin| plugin.manifest().id == "bcode.vim-edit")
        );
        assert!(
            explicitly_enabled_host
                .loaded_plugins()
                .iter()
                .find(|plugin| plugin.manifest().id == "bcode.vim-edit")
                .expect("Vim plugin is loaded")
                .manifest()
                .services
                .iter()
                .any(|service| service.interface_id == "tool/v2")
        );
        assert!(
            explicitly_enabled_host
                .visual_adapter(
                    "bcode.vim-edit.request.preview",
                    1,
                    "tui",
                    Some("bcode.vim-edit")
                )
                .is_some()
        );

        let all_config = bcode_config::BcodeConfig {
            plugins: bcode_config::PluginConfig {
                default: bcode_config::PluginDefaultMode::All,
                ..bcode_config::PluginConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        };
        let all_selection =
            bcode_config::plugin_selection_with_default_plugin_ids(&all_config, &default_ids);
        let selected =
            bcode_plugin::filter_selected_static_registrations(&static_plugins, &all_selection)
                .expect("all static plugin selection parses");
        assert!(
            selected
                .iter()
                .any(|(manifest, _)| manifest.id == "bcode.vim-edit")
        );

        let disabled_config = bcode_config::BcodeConfig {
            plugins: bcode_config::PluginConfig {
                default: bcode_config::PluginDefaultMode::All,
                enabled: std::collections::BTreeSet::from(["bcode.vim-edit".to_owned()]),
                disabled: std::collections::BTreeSet::from(["bcode.vim-edit".to_owned()]),
                ..bcode_config::PluginConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        };
        let disabled_selection =
            bcode_config::plugin_selection_with_default_plugin_ids(&disabled_config, &default_ids);
        let selected = bcode_plugin::filter_selected_static_registrations(
            &static_plugins,
            &disabled_selection,
        )
        .expect("disabled static plugin selection parses");
        assert!(
            selected
                .iter()
                .all(|(manifest, _)| manifest.id != "bcode.vim-edit")
        );
    }

    #[cfg(feature = "static-bundled-fake-provider-plugin")]
    #[test]
    fn the_fake_provider_is_offered_only_when_the_configuration_names_it() {
        const FAKE: &str = "bcode.fake-provider";
        let plugins = super::static_bundled_plugins();
        let defaults = bcode_plugin::static_bundled_default_plugin_ids(&plugins)
            .expect("bundled manifests parse");
        let selected = |config: &bcode_config::BcodeConfig| {
            let selection =
                bcode_config::plugin_selection_with_default_plugin_ids(config, &defaults);
            bcode_plugin::filter_selected_static_registrations(&plugins, &selection)
                .expect("selected bundled plugins")
                .iter()
                .any(|(manifest, _)| manifest.id == FAKE)
        };

        assert!(!selected(&bcode_config::BcodeConfig::default()));
        assert!(selected(&bcode_config::BcodeConfig {
            plugins: bcode_config::PluginConfig {
                enabled: std::collections::BTreeSet::from([FAKE.to_owned()]),
                ..bcode_config::PluginConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        }));
        assert!(selected(&bcode_config::BcodeConfig {
            model: bcode_config::ModelConfig {
                provider_plugin_id: Some(FAKE.to_owned()),
                ..bcode_config::ModelConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        }));
    }

    #[cfg(feature = "static-bundled-file-references-plugin")]
    #[test]
    fn file_references_default_activation_and_explicit_disable() {
        let plugins = super::static_bundled_plugins();
        let defaults = bcode_plugin::static_bundled_default_plugin_ids(&plugins)
            .expect("bundled manifests parse");
        assert!(defaults.iter().any(|id| id == "bcode.file-references"));
        let config = bcode_config::BcodeConfig::default();
        let selection = bcode_config::plugin_selection_with_default_plugin_ids(&config, &defaults);
        let selected = bcode_plugin::filter_selected_static_registrations(&plugins, &selection)
            .expect("selected bundled plugins");
        let host = super::test_host::load_selected(&selected).expect("default plugin activation");
        assert!(
            bcode_plugin::plugin_composer_contributions(
                &host
                    .loaded_plugins()
                    .iter()
                    .map(|plugin| bcode_plugin::RegisteredPlugin {
                        library_path: None,
                        manifest_path: std::path::PathBuf::new(),
                        manifest: plugin.manifest().clone()
                    })
                    .collect::<Vec<_>>()
            )
            .iter()
            .any(|route| route.plugin_id == "bcode.file-references")
        );
        let frontend = Frontend::load("bcode.file-references");
        let document = bcode_plugin_sdk::composer::ComposerDocument {
            document_id: "bundle-test".into(),
            revision: 0,
            text: "@src".into(),
            cursor: 4,
            selection: None,
        };
        assert!(
            frontend
                .registry()
                .composer_registry()
                .activate(bcode_file_references_plugin::ACTIVATION_KIND, &document,)
                .expect("valid bundled activation")
                .is_some()
        );
        let mut config = config;
        config
            .plugins
            .disabled
            .insert("bcode.file-references".into());
        let selection = bcode_config::plugin_selection_with_default_plugin_ids(&config, &defaults);
        let selected = bcode_plugin::filter_selected_static_registrations(&plugins, &selection)
            .expect("disabled bundled plugins");
        let host = super::test_host::load_selected(&selected).expect("disabled plugin selection");
        assert!(
            bcode_plugin::plugin_composer_contributions(
                &host
                    .loaded_plugins()
                    .iter()
                    .map(|plugin| bcode_plugin::RegisteredPlugin {
                        library_path: None,
                        manifest_path: std::path::PathBuf::new(),
                        manifest: plugin.manifest().clone()
                    })
                    .collect::<Vec<_>>()
            )
            .iter()
            .all(|route| route.plugin_id != "bcode.file-references")
        );
    }

    #[cfg(all(
        feature = "static-bundled-vim-edit-plugin",
        feature = "static-bundled-filesystem-plugin"
    ))]
    #[test]
    fn ordinary_bundled_plugins_remain_distribution_defaults() {
        let static_plugins = super::static_bundled_plugins();
        let default_ids = bcode_plugin::static_bundled_default_plugin_ids(&static_plugins)
            .expect("static plugin manifests parse");

        assert!(default_ids.iter().any(|id| id == "bcode.filesystem"));
        assert!(!default_ids.iter().any(|id| id == "bcode.vim-edit"));
    }

    #[cfg(feature = "static-bundled-vim-edit-plugin")]
    #[test]
    fn vim_edit_bundle_provides_playback_visual_without_interaction_registry() {
        let frontend = Frontend::load("bcode.vim-edit");
        let registry = frontend.registry();
        assert!(registry.supports_visual("bcode.vim-edit.playback"));
        assert!(registry.supports_visual("bcode.vim-edit.request-draft.preview"));
        assert!(registry.supports_visual("bcode.vim-edit.request-draft.apply"));
        assert!(super::interaction_registry("bcode.vim-edit").is_none());
    }

    /// A plugin's manifest names its commands to a program that does not load it, so it must say
    /// what the commands themselves do.
    #[test]
    fn manifests_name_the_commands_of_their_plugins() {
        let mut wrong = Vec::new();
        for plugin in super::static_bundled_plugins() {
            let manifest = bcode_plugin::static_bundled_manifests(&[plugin])
                .expect("static plugin manifests parse")
                .remove(0);
            let commands = plugin
                .cli_registrations()
                .expect("plugin definition")
                .iter()
                .map(|registration| {
                    let command = (registration.command)();
                    bcode_plugin::PluginCliCommandDeclaration {
                        name: command.get_name().to_owned(),
                        aliases: command.get_all_aliases().map(str::to_owned).collect(),
                        about: command.get_about().map(ToString::to_string),
                        hidden: command.is_hide_set(),
                    }
                })
                .collect::<Vec<_>>();
            if commands != manifest.cli_commands {
                let expected = std::collections::BTreeMap::from([("cli_commands", commands)]);
                let expected = toml::to_string(&expected).expect("command declarations");
                wrong.push(format!("# {}\n{expected}", manifest.id));
            }
        }
        assert!(
            wrong.is_empty(),
            "bcode-plugin.toml should say:\n{}",
            wrong.join("\n")
        );
    }

    #[cfg(feature = "static-bundled-read-plugin")]
    #[test]
    fn read_bundle_contributes_local_cli_command() {
        let static_plugins = super::static_bundled_plugins();
        let plugin = static_plugins
            .iter()
            .find(|plugin| plugin.manifest_toml.contains("bcode.read"))
            .expect("read plugin is included in the static bundle");
        let registration = plugin
            .cli_registrations()
            .expect("read plugin definition")
            .remove(0);

        assert_eq!((registration.command)().get_name(), "read");
        let matches = (registration.command)()
            .try_get_matches_from(["read"])
            .expect("read defaults parse");
        assert!(!(registration.requires_daemon)(&matches));
    }

    #[cfg(feature = "static-bundled-open-plugin")]
    #[test]
    fn open_bundle_contributes_local_cli_command() {
        let static_plugins = super::static_bundled_plugins();
        let plugin = static_plugins
            .iter()
            .find(|plugin| plugin.manifest_toml.contains("id      = \"bcode.open\"\n"))
            .expect("open plugin is included in the static bundle");
        let registration = plugin
            .cli_registrations()
            .expect("open plugin definition")
            .remove(0);

        assert_eq!((registration.command)().get_name(), "open");
        let matches = (registration.command)()
            .try_get_matches_from(["open", "page.html"])
            .expect("open parses a target");
        assert!(!(registration.requires_daemon)(&matches));
    }

    #[cfg(feature = "static-bundled-openai-compatible-provider-plugin")]
    #[test]
    fn openai_compatible_bundle_registers_api_key_auth_providers() {
        let static_plugins = super::static_bundled_plugins();
        let selected = bcode_plugin::filter_selected_static_registrations(
            &static_plugins,
            &bcode_plugin::PluginSelection::all_enabled(),
        )
        .expect("static plugin manifests parse");
        let mut host =
            super::test_host::load_selected(&selected).expect("selected shared plugins activate");
        let openai = host.auth_provider("openai").expect("OpenAI auth provider");
        assert_eq!(openai.plugin_id, "bcode.openai-compatible");
        assert_eq!(openai.contribution.methods[0].method_id(), "api_key");
        assert_eq!(openai.contribution.methods[1].method_id(), "chatgpt");
        assert_eq!(openai.contribution.methods[2].method_id(), "device");
        let xai = host.auth_provider("xai").expect("xAI auth provider");
        assert_eq!(xai.plugin_id, "bcode.openai-compatible");
        assert_eq!(xai.contribution.methods.len(), 1);
        assert_eq!(xai.contribution.methods[0].method_id(), "api_key");
        host.deactivate_all().expect("deactivate static plugins");
    }

    #[cfg(feature = "static-bundled-web-search-plugin")]
    #[test]
    fn web_search_is_a_disableable_distribution_default() {
        let static_plugins = super::static_bundled_plugins();
        let default_ids = bcode_plugin::static_bundled_default_plugin_ids(&static_plugins)
            .expect("static plugin manifests parse");
        assert!(default_ids.iter().any(|id| id == "bcode.web-search"));

        let default_selection = bcode_config::plugin_selection_with_default_plugin_ids(
            &bcode_config::BcodeConfig::default(),
            &default_ids,
        );
        assert!(default_selection.is_enabled("bcode.web-search"));

        let disabled_config = bcode_config::BcodeConfig {
            plugins: bcode_config::PluginConfig {
                disabled: std::collections::BTreeSet::from(["bcode.web-search".to_owned()]),
                ..bcode_config::PluginConfig::default()
            },
            ..bcode_config::BcodeConfig::default()
        };
        let disabled_selection =
            bcode_config::plugin_selection_with_default_plugin_ids(&disabled_config, &default_ids);
        assert!(!disabled_selection.is_enabled("bcode.web-search"));
    }

    #[cfg(feature = "static-bundled-web-search-plugin")]
    #[test]
    fn disabled_web_search_bundle_does_not_register_exa_auth_provider() {
        let static_plugins = super::static_bundled_plugins();
        let selection = bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::All,
            enabled: std::collections::BTreeSet::new(),
            disabled: std::collections::BTreeSet::from(["bcode.web-search".to_owned()]),
        };
        let selected =
            bcode_plugin::filter_selected_static_registrations(&static_plugins, &selection)
                .expect("static plugin manifests parse");
        let host =
            super::test_host::load_selected(&selected).expect("selected shared plugins activate");
        assert!(host.auth_provider("exa").is_none());
    }

    #[cfg(feature = "static-bundled-web-search-plugin")]
    #[test]
    fn web_search_bundle_registers_exa_auth_provider() {
        let static_plugins = super::static_bundled_plugins();
        let selected = bcode_plugin::filter_selected_static_registrations(
            &static_plugins,
            &bcode_plugin::PluginSelection::all_enabled(),
        )
        .expect("static plugin manifests parse");
        let mut host =
            super::test_host::load_selected(&selected).expect("selected shared plugins activate");
        let provider = host.auth_provider("exa").expect("Exa auth provider");
        assert_eq!(provider.plugin_id, "bcode.web-search");
        assert_eq!(provider.contribution.methods.len(), 1);
        assert_eq!(provider.contribution.methods[0].method_id(), "api_key");
        host.deactivate_all().expect("deactivate static plugins");
    }

    #[cfg(feature = "static-bundled-filesystem-plugin")]
    #[test]
    fn filesystem_bundle_provides_tui_file_change_visual_adapter() {
        let static_plugins = super::static_bundled_plugins();
        let selected = bcode_plugin::filter_selected_static_registrations(
            &static_plugins,
            &bcode_plugin::PluginSelection::all_enabled(),
        )
        .expect("static plugin manifests parse");
        assert!(
            selected
                .iter()
                .any(|(manifest, _)| manifest.id == "bcode.filesystem"),
            "filesystem plugin is included in the static bundle"
        );

        let host =
            super::test_host::load_selected(&selected).expect("selected shared plugins activate");
        let route = host
            .visual_adapter(
                "bcode.filesystem.change",
                1,
                "tui",
                Some("bcode.filesystem"),
            )
            .expect("filesystem file-change visual adapter route");
        assert_eq!(route.plugin_id, "bcode.filesystem");

        let frontend = Frontend::load(&route.plugin_id);
        let registry = frontend.registry();
        let payload = serde_json::json!({
            "path": "src/lib.rs",
            "old_text": "before\n",
            "new_text": "after\n"
        });
        let context = bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
            80,
            bcode_plugin_sdk::tui::PluginTuiDiffLayout::Auto { breakpoint: 120 },
            None,
        );
        let rows = registry
            .render_visual(&route.adapter_id, &route.schema, &payload, &context, None)
            .map(|visual| visual.projection.rows)
            .expect("filesystem TUI visual adapter renders file change payload");
        assert_ne!(rows, Vec::new());
    }

    #[cfg(feature = "static-bundled-bmux-plugin")]
    #[test]
    fn bmux_bundle_exposes_service_tool_and_prompt_contribution_and_can_be_disabled() {
        let static_plugins = super::static_bundled_plugins();
        let selection = bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled: std::collections::BTreeSet::from(["bcode.bmux".to_owned()]),
            disabled: std::collections::BTreeSet::new(),
        };
        let selected =
            bcode_plugin::filter_selected_static_registrations(&static_plugins, &selection)
                .expect("bmux manifest parses");
        let mut host = super::test_host::load_selected(&selected).expect("bmux plugin activates");
        let plugin = host
            .loaded_plugins()
            .iter()
            .find(|plugin| plugin.manifest().id == "bcode.bmux")
            .expect("bcode.bmux loaded");

        // 1. bmux/v1 service endpoint round-trips through PluginHost.
        let context = plugin
            .invoke_endpoint::<bcode_bmux_plugin::contract::client::DetectContextEndpoint>(
                &bcode_bmux_plugin::contract::client::DetectContextRequest {
                    request: bcode_bmux_plugin::contract::DetectContextRequest {
                        probe_server: false,
                        target: None,
                    },
                },
            )
            .expect("bmux/v1 detect-context succeeds");
        assert!(context.capabilities.context_detection);
        assert_eq!(context.capabilities.list_sessions, cfg!(unix));
        assert_eq!(context.capabilities.list_tabs, cfg!(unix));
        assert_eq!(context.capabilities.list_pane_agents, cfg!(unix));
        assert!(context.capabilities.tui_status_reporting);
        assert!(context.availability.is_none());

        // 2. tool/v2 exposes read-only bmux.context and prepares/invokes cleanly.
        let catalog = plugin
            .invoke_endpoint::<bcode_tool::contract::client::ListToolsEndpoint>(&())
            .expect("bmux tool catalog");
        assert!(catalog.is_runtime_stable());
        assert!(catalog.tools.iter().any(|tool| tool.name == "bmux.context"));

        let prepared = plugin
            .invoke_endpoint::<bcode_tool::contract::client::PrepareToolEndpoint>(
                &bcode_tool::contract::client::PrepareToolRequest {
                    request: bcode_tool::ToolPreparationRequest {
                        invocation: bcode_tool::ToolInvocationDescriptor {
                            invocation_id: "inv-bmux".to_owned(),
                            tool_name: "bmux.context".to_owned(),
                            arguments: serde_json::json!({"include_live": false}),
                        },
                        host_context: Vec::new(),
                    },
                },
            )
            .expect("bmux.context prepares");
        let invoked = plugin
            .invoke_endpoint::<bcode_tool::contract::client::InvokeToolEndpoint>(
                &bcode_tool::contract::client::InvokeToolRequest {
                    request: bcode_tool::ToolInvocationRequest {
                        tool_call_id: "call-bmux".to_owned(),
                        name: "bmux.context".to_owned(),
                        arguments: serde_json::json!({"include_live": false}),
                        preparation_descriptor: prepared.descriptor,
                    },
                },
            )
            .expect("bmux.context invokes");
        assert!(!invoked.is_error, "{}", invoked.output);

        // 3. prompt-contribution/v1 answers cleanly.
        let contributed = plugin
            .invoke_endpoint::<bcode_plugin_sdk::prompt_contribution::contract::client::ContributeEndpoint>(
                &bcode_plugin_sdk::prompt_contribution::contract::client::ContributeRequest {
                    request: bcode_plugin_sdk::prompt_contribution::PromptContributionRequest {
                        session_id: "session-bmux".to_owned(),
                        offered_tools: vec!["bmux.context".to_owned()],
                        ..Default::default()
                    },
                },
            )
            .expect("bmux prompt-contribution succeeds");
        assert!(contributed.sections.len() <= 1);
        host.deactivate_all().expect("deactivate bmux plugin");

        // 4. Disabling bcode.bmux removes it cleanly.
        let disabled_selection = bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::All,
            enabled: std::collections::BTreeSet::new(),
            disabled: std::collections::BTreeSet::from(["bcode.bmux".to_owned()]),
        };
        let without_bmux = bcode_plugin::filter_selected_static_registrations(
            &static_plugins,
            &disabled_selection,
        )
        .expect("selection without bcode.bmux parses");
        assert!(
            !without_bmux
                .iter()
                .any(|(manifest, _)| manifest.id == "bcode.bmux")
        );
    }

    #[cfg(all(
        feature = "static-bundled-bmux-plugin",
        feature = "static-bundled-default-agents-plugin"
    ))]
    #[test]
    fn bmux_live_inspection_requires_authorization_while_env_context_stays_read_only() {
        let evaluate_with_config = |config: &bcode_agent_policy::AgentPermissionConfig,
                                    agent_id: &str,
                                    args: serde_json::Value| {
            let prep = bcode_bmux_plugin::tools::prepare(&bcode_tool::ToolPreparationRequest {
                invocation: bcode_tool::ToolInvocationDescriptor {
                    invocation_id: "inv-policy".to_owned(),
                    tool_name: bcode_bmux_plugin::tools::BMUX_CONTEXT_TOOL.to_owned(),
                    arguments: args,
                },
                host_context: Vec::new(),
            })
            .expect("bmux.context prepares");
            let metadata = bcode_agent_profile::tool_policy_authorization_metadata(
                &prep.authorization,
                bcode_bmux_plugin::tools::BMUX_CONTEXT_TOOL,
            )
            .expect("decode standard policy authorization metadata");
            let agent = bcode_agent_policy::agent_config(config, agent_id);
            bcode_agent_policy::evaluate_tool_call(
                &agent,
                &bcode_agent_profile::EvaluateToolCallRequest {
                    client_profile: None,
                    session_id: serde_json::from_value(serde_json::json!(
                        "00000000-0000-0000-0000-000000000001"
                    ))
                    .expect("session id"),
                    agent_id: agent_id.to_owned(),
                    tool_name: bcode_bmux_plugin::tools::BMUX_CONTEXT_TOOL.to_owned(),
                    operation: metadata.operation,
                    aliases: metadata.aliases,
                    requires_permission: metadata.requires_permission,
                    claimed: false,
                    policy_profile: None,
                    cwd: Some("/tmp".to_owned()),
                    effective_config_toml: None,
                },
                std::path::Path::new("/tmp"),
            )
            .response
            .decision
        };

        let defaults = bcode_default_agents_plugin::default_config();
        assert_eq!(
            evaluate_with_config(
                &defaults,
                bcode_agent_policy::PLAN_AGENT,
                serde_json::json!({})
            ),
            bcode_agent_profile::AgentDecision::Allow,
            "environment-only bmux.context stays read-only under plan"
        );
        assert_eq!(
            evaluate_with_config(
                &defaults,
                bcode_agent_policy::PLAN_AGENT,
                serde_json::json!({"include_live": true})
            ),
            bcode_agent_profile::AgentDecision::Ask,
            "live bmux.context requires authorization before spawning bmux under plan"
        );
        assert_eq!(
            evaluate_with_config(
                &defaults,
                bcode_agent_policy::BUILD_AGENT,
                serde_json::json!({})
            ),
            bcode_agent_profile::AgentDecision::Allow,
            "environment-only bmux.context runs without prompting under build"
        );
        assert_eq!(
            evaluate_with_config(
                &defaults,
                bcode_agent_policy::BUILD_AGENT,
                serde_json::json!({"include_live": true})
            ),
            bcode_agent_profile::AgentDecision::Ask,
            "live bmux.context requires authorization before spawning bmux under build"
        );

        // Explicit deny policy blocks live inspection before execution.
        let mut denied_config = defaults;
        let mut denied_agent =
            bcode_agent_policy::agent_config(&denied_config, bcode_agent_policy::BUILD_AGENT);
        denied_agent.permission.tools.insert(
            bcode_bmux_plugin::tools::BMUX_CONTEXT_TOOL.to_owned(),
            bcode_agent_policy::Action::Deny,
        );
        denied_config
            .agent
            .insert("denied".to_owned(), denied_agent);
        assert_eq!(
            evaluate_with_config(
                &denied_config,
                "denied",
                serde_json::json!({"include_live": true})
            ),
            bcode_agent_profile::AgentDecision::Deny,
            "explicit deny policy blocks live bmux.context before execution"
        );
    }
}
