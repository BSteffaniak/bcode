//! Turning enabled plugins' contributions into the engine's registries.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bcode_workflow_models::contract::{CONTRACT_VERSION, runtime, step, template, trigger};
use bcode_workflow_models::{Diagnostic, Template, TemplateSource};

use super::{
    DisabledRuntime, PluginCallError, PluginServices, PluginStepKind, PluginTriggerKind,
    call_endpoint,
};
use crate::registry::TaskRegistry;
use crate::script::{ScriptKind, ScriptLimits, ScriptRuntime, ScriptRuntimes};
use crate::trigger::TriggerKinds;

/// Step namespaces plugins may not claim.
const RESERVED_NAMESPACES: [&str; 1] = ["bcode"];

/// A script runtime linked into the host's build, with the plugin that provides it.
#[derive(Clone)]
pub struct LinkedRuntime {
    /// The plugin whose `workflow-runtime/v1` service enables the runtime.
    pub plugin_id: String,
    /// The runtime.
    pub runtime: Arc<dyn ScriptRuntime>,
}

impl std::fmt::Debug for LinkedRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkedRuntime")
            .field("plugin_id", &self.plugin_id)
            .field("language", &self.runtime.language())
            .finish()
    }
}

impl LinkedRuntime {
    /// `runtime`, enabled by `plugin_id`.
    #[must_use]
    pub fn new(plugin_id: impl Into<String>, runtime: Arc<dyn ScriptRuntime>) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            runtime,
        }
    }
}

/// Bounds on contributed kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContributionOptions {
    /// Longest a `describe` call may take.
    pub describe_timeout: Duration,
    /// Longest one plugin step call may take.
    pub step_timeout: Duration,
    /// Longest a plugin trigger may wait for an event in one poll.
    pub trigger_wait: Duration,
    /// Limits for script executions.
    pub script_limits: ScriptLimits,
}

impl Default for ContributionOptions {
    fn default() -> Self {
        Self {
            describe_timeout: Duration::from_secs(5),
            step_timeout: Duration::from_secs(300),
            trigger_wait: Duration::from_secs(20),
            script_limits: ScriptLimits::default(),
        }
    }
}

/// What enabled plugins contribute, ready for an engine and for discovery.
#[derive(Debug, Clone)]
pub struct WorkflowContributions {
    /// The host's task kinds plus plugin step kinds and the `bcode.script` kind over
    /// [`Self::runtimes`]. Pass to [`EngineBuilder::registry`](crate::EngineBuilder::registry).
    pub registry: TaskRegistry,
    /// Script runtimes by language: enabled runtimes, and a [`DisabledRuntime`] for each linked
    /// runtime whose plugin is disabled or unusable. Pass to discovery so script files are
    /// cataloged.
    pub runtimes: ScriptRuntimes,
    /// The host's trigger kinds plus plugin trigger kinds. Pass to
    /// [`EngineBuilder::triggers`](crate::EngineBuilder::triggers).
    pub triggers: TriggerKinds,
    /// Templates from `workflow-template/v1` providers, parsed. Pass to discovery, which
    /// catalogs them after every root.
    pub templates: Vec<Template>,
    /// Everything skipped, and why.
    pub diagnostics: Vec<Diagnostic>,
}

fn unavailable(plugin: &str, interface: &str, error: &PluginCallError) -> Diagnostic {
    Diagnostic::warning(
        "contribution_unavailable",
        format!("plugin {plugin} contributes nothing to {interface}: {error}"),
    )
}

fn wrong_version(plugin: &str, interface: &str, version: u32) -> Diagnostic {
    Diagnostic::warning(
        "contract_version_mismatch",
        format!(
            "plugin {plugin} implements {interface} version {version}, not {CONTRACT_VERSION}; \
             its contributions are skipped"
        ),
    )
}

/// Collect what every enabled plugin contributes.
///
/// `registry` and `triggers` hold the host's own kinds, such as the built-ins and the `agent`
/// step; a plugin kind whose name is taken is skipped with a diagnostic, as is the later of two
/// plugins claiming one name (plugins are asked in plugin-id order). A plugin whose `describe`
/// fails contributes nothing and leaves a warning; collection itself never fails.
///
/// Every runtime in `linked` is registered: as itself when its plugin is an enabled provider of
/// `workflow-runtime/v1` describing the same language and contract version, and otherwise as a
/// [`DisabledRuntime`] so scripts in its language report why they cannot run. The registry
/// gets a [`ScriptKind`] over the resulting runtimes.
///
/// Templates are read from every enabled provider of `workflow-template/v1`; a template
/// whose source does not parse is skipped with a warning. Validation is left to discovery,
/// which reports a template's problems on its catalog entry. Findings from reading a source
/// that parses, such as unknown fields, become warnings here; the template stays usable without
/// them.
pub async fn collect_contributions(
    services: &Arc<dyn PluginServices>,
    linked: &[LinkedRuntime],
    mut registry: TaskRegistry,
    mut triggers: TriggerKinds,
    options: ContributionOptions,
) -> WorkflowContributions {
    let mut diagnostics = Vec::new();
    collect_steps(services, &mut registry, options, &mut diagnostics).await;
    collect_triggers(services, &mut triggers, options, &mut diagnostics).await;
    let runtimes = collect_runtimes(services, linked, options, &mut diagnostics).await;
    let templates = collect_templates(services, options, &mut diagnostics).await;
    registry.register(Arc::new(
        ScriptKind::new(runtimes.clone()).with_limits(options.script_limits),
    ));
    WorkflowContributions {
        registry,
        runtimes,
        triggers,
        templates,
        diagnostics,
    }
}

fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

async fn collect_steps(
    services: &Arc<dyn PluginServices>,
    registry: &mut TaskRegistry,
    options: ContributionOptions,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut claimed: BTreeMap<String, String> = BTreeMap::new();
    let interface = step::INTERFACE_ID_STR;
    for plugin in services.providers(interface) {
        let description = match call_endpoint::<step::client::DescribeEndpoint>(
            services,
            &plugin,
            &(),
            options.describe_timeout,
        )
        .await
        {
            Ok(description) => description,
            Err(error) => {
                diagnostics.push(unavailable(&plugin, interface, &error));
                continue;
            }
        };
        if description.contract_version != CONTRACT_VERSION {
            diagnostics.push(wrong_version(
                &plugin,
                interface,
                description.contract_version,
            ));
            continue;
        }
        for descriptor in description.kinds {
            let kind = descriptor.kind();
            let problem = if !is_plain_name(&descriptor.namespace)
                || !is_plain_name(&descriptor.op.replace('.', "_"))
            {
                Some(format!(
                    "{kind:?} is not a valid <namespace>.<op> step kind"
                ))
            } else if RESERVED_NAMESPACES.contains(&descriptor.namespace.as_str()) {
                Some(format!(
                    "the namespace {:?} is reserved",
                    descriptor.namespace
                ))
            } else if descriptor.version == 0 {
                Some("step kind versions start at 1".to_owned())
            } else if let Some(owner) = claimed.get(&kind) {
                Some(format!("plugin {owner} already contributes it"))
            } else if registry.get(&kind).is_some() {
                Some("the host already registers a kind with this name".to_owned())
            } else {
                None
            };
            if let Some(problem) = problem {
                diagnostics.push(Diagnostic::warning(
                    "step_kind_skipped",
                    format!("step kind {kind} from plugin {plugin} is skipped: {problem}"),
                ));
                continue;
            }
            claimed.insert(kind, plugin.clone());
            registry.register(Arc::new(PluginStepKind::new(
                plugin.clone(),
                descriptor,
                Arc::clone(services),
                options.step_timeout,
            )));
        }
    }
}

async fn collect_triggers(
    services: &Arc<dyn PluginServices>,
    triggers: &mut TriggerKinds,
    options: ContributionOptions,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let interface = trigger::INTERFACE_ID_STR;
    for plugin in services.providers(interface) {
        let description = match call_endpoint::<trigger::client::DescribeEndpoint>(
            services,
            &plugin,
            &(),
            options.describe_timeout,
        )
        .await
        {
            Ok(description) => description,
            Err(error) => {
                diagnostics.push(unavailable(&plugin, interface, &error));
                continue;
            }
        };
        if description.contract_version != CONTRACT_VERSION {
            diagnostics.push(wrong_version(
                &plugin,
                interface,
                description.contract_version,
            ));
            continue;
        }
        for descriptor in description.kinds {
            let kind = descriptor.kind.clone();
            let trigger = PluginTriggerKind::new(
                plugin.clone(),
                descriptor,
                Arc::clone(services),
                options.trigger_wait,
            );
            if let Err(error) = triggers.register(Arc::new(trigger)) {
                diagnostics.push(Diagnostic::warning(
                    "trigger_kind_skipped",
                    format!("trigger kind {kind} from plugin {plugin} is skipped: {error}"),
                ));
            }
        }
    }
}

async fn collect_templates(
    services: &Arc<dyn PluginServices>,
    options: ContributionOptions,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<Template> {
    let mut templates = Vec::new();
    let interface = template::INTERFACE_ID_STR;
    for plugin in services.providers(interface) {
        let description = match call_endpoint::<template::client::DescribeEndpoint>(
            services,
            &plugin,
            &(),
            options.describe_timeout,
        )
        .await
        {
            Ok(description) => description,
            Err(error) => {
                diagnostics.push(unavailable(&plugin, interface, &error));
                continue;
            }
        };
        if description.contract_version != CONTRACT_VERSION {
            diagnostics.push(wrong_version(
                &plugin,
                interface,
                description.contract_version,
            ));
            continue;
        }
        for (index, descriptor) in description.templates.into_iter().enumerate() {
            match crate::representation::parse(&descriptor.source, descriptor.format) {
                Ok(document) => {
                    diagnostics.extend(document.diagnostics.iter().map(|finding| {
                        Diagnostic::warning(
                            finding.code.clone(),
                            format!(
                                "template {} from plugin {plugin}: {finding}",
                                document.workflow.name
                            ),
                        )
                    }));
                    templates.push(Template {
                        source: TemplateSource {
                            plugin: plugin.clone(),
                        },
                        workflow: document.workflow,
                    });
                }
                Err(errors) => {
                    let reasons: Vec<String> =
                        errors.into_iter().map(|error| error.message).collect();
                    diagnostics.push(Diagnostic::warning(
                        "template_skipped",
                        format!(
                            "template {index} from plugin {plugin} is skipped: {}",
                            reasons.join("; ")
                        ),
                    ));
                }
            }
        }
    }
    templates
}

async fn collect_runtimes(
    services: &Arc<dyn PluginServices>,
    linked: &[LinkedRuntime],
    options: ContributionOptions,
    diagnostics: &mut Vec<Diagnostic>,
) -> ScriptRuntimes {
    let interface = runtime::INTERFACE_ID_STR;
    let providers = services.providers(interface);
    let mut runtimes = ScriptRuntimes::new();
    for entry in linked {
        let language = entry.runtime.language().to_owned();
        if !providers.contains(&entry.plugin_id) {
            runtimes.register(Arc::new(DisabledRuntime::new(
                Arc::clone(&entry.runtime),
                entry.plugin_id.clone(),
                "is disabled",
            )));
            continue;
        }
        let reason = match call_endpoint::<runtime::client::DescribeEndpoint>(
            services,
            &entry.plugin_id,
            &(),
            options.describe_timeout,
        )
        .await
        {
            Ok(description) if description.contract_version != CONTRACT_VERSION => Some(format!(
                "implements {interface} version {}",
                description.contract_version
            )),
            Ok(description) if description.language != language => Some(format!(
                "describes the language {}, not {language}",
                description.language
            )),
            Ok(_) => None,
            Err(error) => Some(format!("is unavailable: {error}")),
        };
        match reason {
            None => {
                runtimes.register(Arc::clone(&entry.runtime));
            }
            Some(reason) => {
                diagnostics.push(Diagnostic::warning(
                    "runtime_unavailable",
                    format!(
                        "the {language} script runtime from plugin {} {reason}",
                        entry.plugin_id
                    ),
                ));
                runtimes.register(Arc::new(DisabledRuntime::new(
                    Arc::clone(&entry.runtime),
                    entry.plugin_id.clone(),
                    reason,
                )));
            }
        }
    }
    for plugin in providers {
        if !linked.iter().any(|entry| entry.plugin_id == plugin) {
            diagnostics.push(Diagnostic::warning(
                "runtime_not_linked",
                format!(
                    "plugin {plugin} provides {interface}, but script runtimes run in \
                     the host process and this build does not link it"
                ),
            ));
        }
    }
    runtimes
}
