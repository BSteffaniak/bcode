//! The child requests a script's `wf.*` calls make, and the tasks they become.

use bcode_workflow_models::{
    AgentStep, Body, DefinitionRef, EffectClass, Expr, JoinPolicy, MapStep, RetryPolicy, Schema,
    StepKey, TaskError, TimeoutBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::hash::content_hash;
use crate::runtime::{ChildSpec, TaskRuntime};
use crate::steps::{AGENT_KIND, CALL_KIND, MAP_KIND, SLEEP_KIND, WAIT_KIND};

/// What a child call does. Serialized with an `op` tag, the shape script runtimes send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ScriptCall {
    /// `wf.agent(spec)`: a child bcode session.
    Agent {
        /// The agent step: prompt, profile, model, tools, context and response.
        #[serde(flatten)]
        step: AgentStep,
        /// The agent's input.
        #[serde(default)]
        input: Value,
    },
    /// `wf.step(kind, input, options)`: a task of any registered kind except the built-in
    /// `bcode.*` ones, such as a plugin step `shell.exec`.
    Step {
        /// The task kind, `<plugin>.<op>`.
        kind: String,
        /// The step's input.
        #[serde(default)]
        input: Value,
        /// The step's static configuration.
        #[serde(default)]
        config: Value,
        /// The step contract version; the registered version when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u32>,
    },
    /// `wf.call(workflow, input, options)`: a child run of another definition.
    Call {
        /// The definition's name.
        workflow: String,
        /// Its exact content hash; the newest pinned definition of the name when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hash: Option<String>,
        /// The run input.
        #[serde(default)]
        input: Value,
        /// The run parameters.
        #[serde(default)]
        params: Value,
    },
    /// `wf.map(items, spec)`: a durable fan-out of a definition body over `items`.
    Map {
        /// The elements.
        items: Vec<Value>,
        /// What runs per element; its expressions see `item`, `index`, `input` and `params`.
        body: Body,
        /// When the fan-out settles.
        #[serde(default)]
        join: JoinPolicy,
        /// Most elements running at once.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        concurrency: Option<u32>,
    },
    /// `wf.wait(signal, options)`: a gate on a typed signal.
    Wait {
        /// The signal's name, without `/`: such a signal could not be delivered.
        signal: String,
        /// The wait's key within the signal; the child's key when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal_key: Option<String>,
        /// Schema of the signal value.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schema: Option<Schema>,
        /// The text shown to whoever answers the gate.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        /// What happens when `timeout_ms` passes first.
        #[serde(default)]
        on_timeout: TimeoutBehavior,
    },
    /// `wf.sleep(ms | { until })`: a durable timer.
    Sleep {
        /// Sleep this long, in milliseconds, from when the child first runs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        /// Sleep until these epoch milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<u64>,
    },
}

impl ScriptCall {
    /// The kind name shown for the call: `agent`, `step`, `call`, `map`, `wait` or `sleep`.
    #[must_use]
    pub const fn op(&self) -> &'static str {
        match self {
            Self::Agent { .. } => "agent",
            Self::Step { .. } => "step",
            Self::Call { .. } => "call",
            Self::Map { .. } => "map",
            Self::Wait { .. } => "wait",
            Self::Sleep { .. } => "sleep",
        }
    }
}

/// One child call: what it does plus options every call takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnRequest {
    /// What the child does.
    #[serde(flatten)]
    pub call: ScriptCall,
    /// The child's key; when absent, `#<n>`, counting the unkeyed calls of its scope from 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Maximum time the child may take, in milliseconds. For `wait`, its deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Retry policy for transient failures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryPolicy>,
    /// Schema the child's output must match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Schema>,
    /// Overrides the child kind's effect class.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<EffectClass>,
}

impl SpawnRequest {
    /// A request for `call` with no options.
    #[must_use]
    pub const fn new(call: ScriptCall) -> Self {
        Self {
            call,
            key: None,
            timeout_ms: None,
            retry: None,
            output: None,
            effect: None,
        }
    }

    /// Set the key.
    #[must_use]
    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    /// The identity of the request apart from its key. A rerun's call must match the
    /// fingerprint recorded when its key's child was created.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let mut value = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Value::Object(entries) = &mut value {
            entries.remove("key");
        }
        content_hash(&value)
    }

    /// Check what can be checked without storage, against the registered task kinds.
    pub(crate) fn check(&self, has_kind: impl Fn(&str) -> bool) -> Result<(), String> {
        match &self.call {
            ScriptCall::Step { kind, .. } => {
                if kind.starts_with("bcode.") {
                    return Err(format!(
                        "{kind} is a built-in kind; use the matching wf call instead of wf.step"
                    ));
                }
                if !has_kind(kind) {
                    return Err(format!("no task kind named {kind} is registered"));
                }
            }
            ScriptCall::Call { workflow, .. } if workflow.trim().is_empty() => {
                return Err("wf.call needs a workflow name".into());
            }
            ScriptCall::Wait { signal, .. } if signal.trim().is_empty() => {
                return Err("wf.wait needs a signal name".into());
            }
            ScriptCall::Wait { signal, .. } if signal.contains('/') => {
                return Err(format!(
                    "wf.wait cannot wait for the signal {signal:?}: a signal name must not contain /"
                ));
            }
            ScriptCall::Wait {
                signal_key: Some(key),
                ..
            } if key.is_empty() => {
                return Err("wf.wait needs a signal_key that is not empty".into());
            }
            ScriptCall::Sleep {
                duration_ms: None,
                until: None,
            } => return Err("wf.sleep needs a duration or an until time".into()),
            ScriptCall::Sleep {
                duration_ms: Some(_),
                until: Some(_),
            } => return Err("wf.sleep takes a duration or an until time, not both".into()),
            _ => {}
        }
        Ok(())
    }

    /// The child task for this request, executed at `step_key`. `local_key` is the key within
    /// the script; `scope` is what definition bodies see as `input` and `params`.
    ///
    /// # Errors
    ///
    /// * A terminal `definition_not_found` failure when `wf.call` names no pinned definition.
    /// * A transient `storage` failure when looking the definition up fails.
    pub(crate) async fn child_spec(
        &self,
        runtime: &TaskRuntime,
        step_key: StepKey,
        local_key: &str,
        scope: &Value,
    ) -> Result<ChildSpec, TaskError> {
        let (kind, version, input) = match &self.call {
            ScriptCall::Agent { step, input } => (
                AGENT_KIND.to_owned(),
                None,
                json!({ "step": step, "input": input }),
            ),
            ScriptCall::Step {
                kind,
                input,
                config,
                version,
            } => (
                kind.clone(),
                *version,
                json!({ "input": input, "config": config }),
            ),
            ScriptCall::Call {
                workflow,
                hash,
                input,
                params,
            } => {
                let definition = match hash {
                    Some(hash) => DefinitionRef::new(workflow.clone(), hash.clone()),
                    None => runtime
                        .latest_definition(workflow)
                        .await
                        .map_err(|error| TaskError::transient("storage", error.to_string()))?
                        .ok_or_else(|| {
                            TaskError::terminal(
                                "definition_not_found",
                                format!("wf.call: no pinned definition named {workflow}"),
                            )
                        })?,
                };
                (
                    CALL_KIND.to_owned(),
                    None,
                    json!({ "definition": definition, "input": input, "params": params }),
                )
            }
            ScriptCall::Map {
                items,
                body,
                join,
                concurrency,
            } => {
                let map = MapStep {
                    over: Expr::new("items"),
                    body: body.clone(),
                    join: *join,
                    concurrency: *concurrency,
                };
                (
                    MAP_KIND.to_owned(),
                    None,
                    json!({ "map": map, "items": items, "scope": scope }),
                )
            }
            ScriptCall::Wait {
                signal,
                signal_key,
                schema,
                prompt,
                on_timeout,
            } => (
                WAIT_KIND.to_owned(),
                None,
                json!({
                    "signal": signal,
                    "key": signal_key.clone().unwrap_or_else(|| local_key.to_owned()),
                    "timeout_ms": self.timeout_ms,
                    "on_timeout": on_timeout,
                    "schema": schema,
                    "prompt": prompt,
                }),
            ),
            ScriptCall::Sleep { duration_ms, until } => (
                SLEEP_KIND.to_owned(),
                None,
                json!({ "until": until, "duration_ms": duration_ms }),
            ),
        };
        let mut spec = ChildSpec::new(kind, input).with_step_key(step_key);
        spec.version = version;
        spec.effect = self.effect;
        spec.retry = self
            .retry
            .clone()
            .or_else(|| runtime.run().policy.retry.clone());
        spec.output_schema.clone_from(&self.output);
        if !matches!(self.call, ScriptCall::Wait { .. }) {
            spec.timeout_ms = self.timeout_ms;
        }
        Ok(spec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_runtime_shape() {
        let request: SpawnRequest = serde_json::from_value(json!({
            "op": "agent",
            "prompt": "review",
            "input": { "file": "a.rs" },
            "key": "review",
            "timeout_ms": 5,
        }))
        .expect("parse");
        assert_eq!(request.key.as_deref(), Some("review"));
        assert_eq!(request.timeout_ms, Some(5));
        assert!(matches!(
            request.call,
            ScriptCall::Agent { ref step, .. } if step.prompt == "review"
        ));
    }

    #[test]
    fn fingerprint_ignores_the_key() {
        let call = ScriptCall::Sleep {
            duration_ms: Some(5),
            until: None,
        };
        let plain = SpawnRequest::new(call.clone());
        let keyed = SpawnRequest::new(call).with_key("nap");
        assert_eq!(plain.fingerprint(), keyed.fingerprint());
        let other = SpawnRequest::new(ScriptCall::Sleep {
            duration_ms: Some(6),
            until: None,
        });
        assert_ne!(plain.fingerprint(), other.fingerprint());
    }

    #[test]
    fn checks_calls() {
        let step = |kind: &str| {
            SpawnRequest::new(ScriptCall::Step {
                kind: kind.into(),
                input: Value::Null,
                config: Value::Null,
                version: None,
            })
        };
        assert!(
            step("shell.exec")
                .check(|kind| kind == "shell.exec")
                .is_ok()
        );
        assert!(step("shell.exec").check(|_| false).is_err());
        assert!(step("bcode.sleep").check(|_| true).is_err());
        let sleep = SpawnRequest::new(ScriptCall::Sleep {
            duration_ms: None,
            until: None,
        });
        assert!(sleep.check(|_| true).is_err());
    }
}
