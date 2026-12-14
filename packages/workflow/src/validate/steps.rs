//! Per-step checks: common fields, each kind's fields, and nested bodies.

use std::collections::BTreeSet;

use bcode_workflow_models::{
    AgentResponse, Body, Diagnostic, Exhaustion, Step, StepKind, TimeoutBehavior,
};

use super::{ExprSite, Scope, Validator, step_path};

/// Plugin names reserved for the engine's own task kinds.
const RESERVED_PLUGINS: [&str; 1] = ["bcode"];

fn is_hash(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_name(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|character| character.is_alphanumeric() || matches!(character, '-' | '_'))
}

impl Validator<'_> {
    /// Check `step` of the block at `prefix`. `block` and `available` are the block's keys and
    /// the steps settled before this one runs; both are `None` for a body step, which sees no
    /// step outputs.
    pub(super) fn step(
        &mut self,
        step: &Step,
        prefix: Option<&str>,
        scope: &Scope,
        block: Option<&BTreeSet<String>>,
        available: Option<&BTreeSet<String>>,
    ) {
        let path = step_path(prefix, &step.key);
        let site = |field: &'static str| ExprSite {
            step: Some(&path),
            field,
            scope,
            block,
            available,
        };
        if block.is_none() && !step.needs.is_empty() {
            self.push(
                Diagnostic::error(
                    "body_step_needs",
                    "a map or loop body step runs alone and cannot need other steps",
                )
                .at_step(path.clone())
                .on_field("needs"),
            );
        }
        if let Some(when) = &step.when {
            self.expression(when, &site("when"));
        }
        if let Some(input) = &step.input {
            self.expression(input, &site("input"));
        }
        if let Some(partition) = &step.partition {
            self.expression(&partition.key, &site("partition.key"));
        }
        if let Some(output) = &step.output {
            self.schema(Some(&path), "output", output);
        }
        if let Some(retry) = &step.retry {
            self.retry(Some(&path), "retry", retry);
        }
        if step.timeout_ms == Some(0) {
            self.push(
                Diagnostic::error("invalid_timeout", "timeout_ms must be at least 1")
                    .at_step(path.clone())
                    .on_field("timeout_ms"),
            );
        }
        self.kind(step, &path, scope, &site);
    }

    #[allow(clippy::too_many_lines)]
    fn kind<'s>(
        &mut self,
        step: &'s Step,
        path: &'s str,
        scope: &Scope,
        site: &dyn Fn(&'static str) -> ExprSite<'s>,
    ) {
        let error = |code: &str, field: &str, message: String| {
            Diagnostic::error(code, message)
                .at_step(path)
                .on_field(field)
        };
        match &step.kind {
            StepKind::Agent(agent) => {
                if agent.prompt.trim().is_empty() {
                    self.push(error(
                        "empty_prompt",
                        "prompt",
                        "an agent step needs a prompt".into(),
                    ));
                }
                if let AgentResponse::Schema { schema, .. } = &agent.response {
                    self.schema(Some(path), "response.schema", schema);
                }
                if agent
                    .tools
                    .as_ref()
                    .is_some_and(|tools| !tools.deny.is_empty())
                {
                    self.push(error(
                        "agent_tools_deny_unsupported",
                        "tools.deny",
                        "agent sessions take a tool allow list only; list the tools the agent \
                         may use in `tools.allow` instead of denying some"
                            .into(),
                    ));
                }
                if let AgentResponse::Contribute { field } = &agent.response
                    && field.trim().is_empty()
                {
                    self.push(error(
                        "invalid_response",
                        "response.field",
                        "a contribute response names the field the agent fills".into(),
                    ));
                }
            }
            StepKind::Call(call) => {
                if call.workflow.trim().is_empty() {
                    self.push(error(
                        "invalid_call",
                        "workflow",
                        "a call step names the workflow it runs".into(),
                    ));
                }
                if let Some(hash) = &call.hash
                    && !is_hash(hash)
                {
                    self.push(error(
                        "invalid_hash",
                        "hash",
                        format!("{hash:?} is not a lowercase hex SHA-256 content hash"),
                    ));
                }
                if let Some(params) = &call.params {
                    self.expression(params, &site("params"));
                }
            }
            StepKind::Map(map) => {
                self.expression(&map.over, &site("over"));
                if map.concurrency == Some(0) {
                    self.push(error(
                        "invalid_concurrency",
                        "concurrency",
                        "concurrency must be at least 1".into(),
                    ));
                }
                self.body(&map.body, path, &scope.extend(&["item", "index"]));
            }
            StepKind::Loop(looped) => {
                let body_scope = scope.extend(&["iteration", "previous"]);
                if looped.max == Some(0) {
                    self.push(error("invalid_max", "max", "max must be at least 1".into()));
                }
                if looped.until.is_none() && looped.max.is_none() {
                    self.push(
                        Diagnostic::warning(
                            "unbounded_loop",
                            "the loop has neither until nor max; only run limits stop it",
                        )
                        .at_step(path)
                        .on_field("until"),
                    );
                }
                if looped.on_exhausted == Exhaustion::Emit && looped.max.is_none() {
                    self.push(
                        Diagnostic::warning(
                            "unused_on_exhausted",
                            "on_exhausted applies only when max is set",
                        )
                        .at_step(path)
                        .on_field("on_exhausted"),
                    );
                }
                if let Some(until) = &looped.until {
                    self.expression(
                        until,
                        &ExprSite {
                            step: Some(path),
                            field: "until",
                            scope: &body_scope.extend(&["output"]),
                            block: None,
                            available: None,
                        },
                    );
                }
                self.body(&looped.body, path, &body_scope);
            }
            StepKind::Wait(wait) => {
                if wait.signal.trim().is_empty() || wait.signal.contains('/') {
                    self.push(error(
                        "invalid_signal",
                        "signal",
                        "a wait step names its signal, without /".into(),
                    ));
                }
                match &wait.schema {
                    Some(schema) => self.schema(Some(path), "schema", schema),
                    None => self.push(error(
                        "missing_signal_schema",
                        "schema",
                        format!("declare the schema of the {:?} signal's value", wait.signal),
                    )),
                }
                if let Some(signal_key) = &wait.signal_key {
                    self.expression(signal_key, &site("signal_key"));
                }
                if let Some(prompt) = &wait.prompt {
                    self.expression(prompt, &site("prompt"));
                }
                if wait.on_timeout == TimeoutBehavior::Complete && step.timeout_ms.is_none() {
                    self.push(
                        Diagnostic::warning(
                            "unused_on_timeout",
                            "on_timeout applies only when timeout_ms is set",
                        )
                        .at_step(path)
                        .on_field("on_timeout"),
                    );
                }
            }
            StepKind::Sleep(sleep) => {
                match (&sleep.duration_ms, &sleep.until) {
                    (Some(_), Some(_)) | (None, None) => self.push(error(
                        "invalid_sleep",
                        "duration_ms",
                        "a sleep step sets exactly one of duration_ms and until".into(),
                    )),
                    _ => {}
                }
                if let Some(until) = &sleep.until {
                    self.expression(until, &site("until"));
                }
            }
            StepKind::Script(script) => {
                if script.runtime.trim().is_empty() || script.entry.trim().is_empty() {
                    self.push(error(
                        "invalid_script",
                        "entry",
                        "a script step names its runtime and entry point".into(),
                    ));
                }
            }
            StepKind::Plugin(plugin) => {
                if !is_name(&plugin.plugin) || !is_name(&plugin.op.replace('.', "_")) {
                    self.push(error(
                        "invalid_plugin_step",
                        "plugin",
                        format!(
                            "{:?} is not a valid <plugin>.<op> step kind",
                            plugin.task_kind()
                        ),
                    ));
                } else if RESERVED_PLUGINS.contains(&plugin.plugin.as_str()) {
                    self.push(error(
                        "reserved_plugin",
                        "plugin",
                        format!("the plugin name {:?} is reserved", plugin.plugin),
                    ));
                }
                if plugin.version == 0 {
                    self.push(error(
                        "invalid_plugin_step",
                        "version",
                        "plugin step contract versions start at 1".into(),
                    ));
                }
            }
        }
    }

    fn body(&mut self, body: &Body, path: &str, scope: &Scope) {
        match body {
            Body::Step(step) => self.step(step, Some(path), scope, None, None),
            Body::Block(block) => {
                if block.steps.is_empty() {
                    self.push(
                        Diagnostic::error("empty_body", "the body block has no steps")
                            .at_step(path)
                            .on_field("body"),
                    );
                }
                self.block(&block.steps, block.output_from.as_ref(), Some(path), scope);
            }
        }
    }
}
