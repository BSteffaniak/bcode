//! The delegation work queue behind `harness.enqueue`, `harness.queue`, `harness.dequeue` and
//! `harness.dispatch`.
//!
//! The host keeps the queue as durable state of the calling session and starts queued tasks
//! itself, through the same admission path as `harness.delegate`, whenever a lane is free. This
//! module shapes requests, derives retry-stable task identities and presents bounded results.

use bcode_session_models::delegation::{
    NativeDelegateRequest, NativeWorktreeCreation, SessionDelegationPermissions,
};
use bcode_session_models::delegation_queue::{
    DelegationTaskState, MAX_ENQUEUE_BATCH, MAX_QUEUE_DEPENDENCIES, MAX_QUEUE_LEDGER_REFS,
    MAX_QUEUE_PRIORITY, NativeDequeueAction, NativeDequeueRequest, NativeDispatchRequest,
    NativeEnqueueRequest, NativeEnqueueTask, NativeQueueRequest, NativeQueueResponse,
};
use bcode_session_models::native_delegation_bpdl::native_delegation::client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::delegation::{InvocationScope, ManagedApplication, Outcome};
use crate::native::{NATIVE_TARGET, NativeSettings};

/// Enqueue delegation tasks.
pub const ENQUEUE_TOOL: &str = "harness.enqueue";
/// Read the delegation queue.
pub const QUEUE_TOOL: &str = "harness.queue";
/// Cancel or reprioritize queued tasks.
pub const DEQUEUE_TOOL: &str = "harness.dequeue";
/// Set the target concurrency or pause dispatch.
pub const DISPATCH_TOOL: &str = "harness.dispatch";
/// Finished tasks listed, most recent first; open tasks are always listed.
const LISTED_FINISHED_TASKS: usize = 16;

/// One `harness.enqueue` task: the `harness.delegate` options of a Bcode child, except
/// `cancel_with_turn`, plus queue fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnqueueTaskInput {
    /// Complete, standalone task for the child.
    pub prompt: String,
    /// Key other tasks name in `depends_on`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Higher starts first (default 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    /// Keys of tasks whose children must settle first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// Outcome ledger item references.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ledger_refs: Vec<String>,
    /// Child title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Agent profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Model reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Absolute working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Whether `cwd` must be the top directory of an existing Git checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<bool>,
    /// Create a new worktree with this task name for the child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_name: Option<String>,
    /// Authorization policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<SessionDelegationPermissions>,
    /// Whether this session is notified of the child's outcomes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_parent: Option<bool>,
}

/// `harness.enqueue` input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnqueueInput {
    /// Tasks in enqueue order.
    pub tasks: Vec<EnqueueTaskInput>,
}

/// `harness.queue` input.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueInput {}

/// `harness.dequeue` input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DequeueInput {
    /// Task IDs or keys.
    pub tasks: Vec<String>,
    /// `cancel` or `reprioritize`.
    pub action: NativeDequeueAction,
    /// New priority, for `reprioritize`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
}

/// `harness.dispatch` input.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchInput {
    /// Most children of this session the dispatcher keeps running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_concurrency: Option<u32>,
    /// Pause (`true`) or resume (`false`) dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
}

impl EnqueueInput {
    /// The host request; task identities derive from the invocation, position and prompt.
    ///
    /// # Errors
    ///
    /// * Any invalid task or an invalid batch.
    pub fn request(
        &self,
        scope: &InvocationScope,
        invocation_id: &str,
        settings: NativeSettings,
    ) -> Result<NativeEnqueueRequest, String> {
        for (index, task) in self.tasks.iter().enumerate() {
            crate::delegation::validate_directory_options(
                task.cwd.as_deref(),
                task.worktree,
                task.worktree_name.as_deref(),
            )
            .map_err(|reason| format!("tasks[{index}]: {reason}"))?;
        }
        let tasks = self
            .tasks
            .iter()
            .enumerate()
            .map(|(index, task)| {
                let child_id = crate::delegation::DelegationIdentities::derive(
                    scope,
                    &format!("{invocation_id}#{index}"),
                    NATIVE_TARGET,
                    &task.prompt,
                )
                .session_id;
                NativeEnqueueTask {
                    request: NativeDelegateRequest {
                        child_id,
                        title: task.title.clone(),
                        prompt: task.prompt.clone(),
                        agent: task.agent.clone(),
                        model: task.model.clone(),
                        working_directory: task.cwd.as_ref().map(Into::into),
                        worktree: task.worktree.unwrap_or(false),
                        create_worktree: task
                            .worktree_name
                            .clone()
                            .map(|name| NativeWorktreeCreation { name }),
                        permissions: task.permissions.unwrap_or_default(),
                        cancel_with_turn: false,
                        notify_parent: task.notify_parent.unwrap_or(true),
                        limits: settings.limits,
                    },
                    key: task.key.clone(),
                    priority: task.priority.unwrap_or(0),
                    depends_on: task.depends_on.clone(),
                    ledger_refs: task.ledger_refs.clone(),
                }
            })
            .collect();
        let request = NativeEnqueueRequest {
            tasks,
            default_concurrency: settings
                .queue_concurrency
                .min(settings.limits.max_active_children),
        };
        request.validate()?;
        Ok(request)
    }

    /// Validate the input's shape (identities are not needed for that).
    ///
    /// # Errors
    ///
    /// * Any invalid task or an invalid batch.
    pub fn validate(&self) -> Result<(), String> {
        let scope = InvocationScope {
            parent_session_id: String::new(),
            working_directory: String::new(),
        };
        self.request(&scope, "validate", NativeSettings::default())
            .map(drop)
    }
}

impl DequeueInput {
    fn request(&self) -> Result<NativeDequeueRequest, String> {
        let request = NativeDequeueRequest {
            tasks: self.tasks.clone(),
            action: self.action,
            priority: self.priority,
        };
        request.validate()?;
        Ok(request)
    }

    /// Validate the input.
    ///
    /// # Errors
    ///
    /// * Empty or oversized batches, invalid references, or a priority that does not match the
    ///   action.
    pub fn validate(&self) -> Result<(), String> {
        self.request().map(drop)
    }
}

impl DispatchInput {
    /// Validate the input.
    ///
    /// # Errors
    ///
    /// * Neither field supplied, or a zero target.
    pub fn validate(&self) -> Result<(), String> {
        if self.target_concurrency.is_none() && self.paused.is_none() {
            return Err("supply target_concurrency, paused, or both".into());
        }
        if self.target_concurrency == Some(0) {
            return Err("target_concurrency must be positive; pause dispatch with paused".into());
        }
        Ok(())
    }
}

fn invalid(message: &str) -> Outcome {
    Outcome::error(json!({"status":"failed","reason":"invalid_request","hint":message}))
}

/// The queue as the model reads it: counts, every open task, and the most recent finished ones.
fn present(response: &NativeQueueResponse) -> Value {
    let count = |state| {
        response
            .tasks
            .iter()
            .filter(|task| task.state == state)
            .count()
    };
    let finished = response
        .tasks
        .iter()
        .filter(|task| !task.state.is_open())
        .count();
    let listed = response
        .tasks
        .iter()
        .filter(|task| task.state.is_open())
        .chain(
            response
                .tasks
                .iter()
                .filter(|task| !task.state.is_open())
                .take(LISTED_FINISHED_TASKS),
        )
        .collect::<Vec<_>>();
    let mut output = json!({
        "target_concurrency": response.target_concurrency,
        "paused": response.paused,
        "active_children": response.active_children,
        "counts": {
            "queued": count(DelegationTaskState::Queued),
            "blocked": count(DelegationTaskState::Blocked),
            "started": count(DelegationTaskState::Started),
            "cancelled": count(DelegationTaskState::Cancelled),
        },
        "tasks": listed,
    });
    if finished > LISTED_FINISHED_TASKS {
        output["finished_omitted"] = json!(finished - LISTED_FINISHED_TASKS);
    }
    output
}

/// Enqueue tasks.
#[must_use]
pub fn enqueue(
    app: &dyn ManagedApplication,
    scope: &InvocationScope,
    invocation_id: &str,
    input: &EnqueueInput,
    settings: NativeSettings,
) -> Outcome {
    let request = match input.request(scope, invocation_id, settings) {
        Ok(request) => request,
        Err(message) => return invalid(&message),
    };
    match crate::native::call::<client::EnqueueEndpoint>(app, &request) {
        Ok(response) => {
            let mut output = present(&response);
            output["status"] = json!("enqueued");
            output["enqueued"] = json!(response.enqueued);
            output["next"] = json!(
                "Bcode starts queued tasks as Bcode children whenever this session has fewer active children than target_concurrency, highest priority first, after their dependencies settle. Each start and each blocked task arrives as an automatic message; each child's outcome is reported like a delegated child's. Follow started children with harness.wait or harness.result (a started task's task_id is its child session_id). Keep working meanwhile; use harness.queue to check, harness.dequeue to cancel or reprioritize, and harness.dispatch to change target_concurrency or pause."
            );
            Outcome::ok(output)
        }
        Err(failure) => crate::native::native_failure(None, "enqueue", &failure),
    }
}

/// Read the queue.
#[must_use]
pub fn queue(app: &dyn ManagedApplication, settings: NativeSettings) -> Outcome {
    let request = NativeQueueRequest {
        limits: settings.limits,
    };
    match crate::native::call::<client::QueueEndpoint>(app, &request) {
        Ok(response) if response.target_concurrency == 0 => Outcome::ok(json!({
            "tasks": [],
            "note": "This session has no work queue. harness.enqueue creates one.",
        })),
        Ok(response) => {
            let mut output = present(&response);
            // States of the ledger items the listed tasks reference.
            let references = output["tasks"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|task| task["ledger_refs"].as_array())
                .flatten()
                .filter_map(Value::as_str)
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            let items = crate::ledger::referenced_items(app, &references);
            if !items.is_null() {
                output["ledger_items"] = items;
            }
            Outcome::ok(output)
        }
        Err(failure) => crate::native::native_failure(None, "queue", &failure),
    }
}

/// Cancel or reprioritize tasks.
#[must_use]
pub fn dequeue(app: &dyn ManagedApplication, input: &DequeueInput) -> Outcome {
    let request = match input.request() {
        Ok(request) => request,
        Err(message) => return invalid(&message),
    };
    match crate::native::call::<client::DequeueEndpoint>(app, &request) {
        Ok(response) => {
            let mut output = present(&response);
            if !response.skipped.is_empty() {
                output["skipped"] = json!(response.skipped);
            }
            Outcome::ok(output)
        }
        Err(failure) => crate::native::native_failure(None, "dequeue", &failure),
    }
}

/// Set the target concurrency or pause dispatch.
#[must_use]
pub fn dispatch(
    app: &dyn ManagedApplication,
    input: &DispatchInput,
    settings: NativeSettings,
) -> Outcome {
    if let Err(message) = input.validate() {
        return invalid(&message);
    }
    let request = NativeDispatchRequest {
        target_concurrency: input.target_concurrency,
        paused: input.paused,
        limits: settings.limits,
        default_concurrency: settings
            .queue_concurrency
            .min(settings.limits.max_active_children),
    };
    match crate::native::call::<client::DispatchEndpoint>(app, &request) {
        Ok(response) => Outcome::ok(present(&response)),
        Err(failure) => crate::native::native_failure(None, "dispatch", &failure),
    }
}

/// Model-facing tool descriptions and schemas.
#[must_use]
pub fn definitions(settings: NativeSettings) -> Vec<bcode_tool::ToolDefinition> {
    let mut task_properties = crate::native::delegate_option_properties();
    if let Some(properties) = task_properties.as_object_mut() {
        properties.remove("cancel_with_turn");
        properties.insert(
            "prompt".into(),
            json!({"type":"string", "description":"Complete, standalone task for the child."}),
        );
        properties.insert(
            "key".into(),
            json!({"type":"string", "description":"Optional name for this task, unique in this session's queue; other tasks list it in depends_on, and harness.dequeue accepts it."}),
        );
        properties.insert(
            "priority".into(),
            json!({"type":"integer", "minimum": -MAX_QUEUE_PRIORITY, "maximum": MAX_QUEUE_PRIORITY, "description":"Higher starts first (default 0); equal priorities start in enqueue order."}),
        );
        properties.insert(
            "depends_on".into(),
            json!({"type":"array", "items":{"type":"string"}, "maxItems": MAX_QUEUE_DEPENDENCIES, "description":"Keys of tasks (already queued, or earlier in this call) whose children must settle successfully before this task starts. If one fails, is interrupted or is cancelled, this task becomes blocked instead of starting."}),
        );
        properties.insert(
            "ledger_refs".into(),
            json!({"type":"array", "items":{"type":"string"}, "maxItems": MAX_QUEUE_LEDGER_REFS, "description":"Optional references to the outcomes this task delivers."}),
        );
    }
    vec![
        bcode_tool::ToolDefinition {
            name: ENQUEUE_TOOL.into(),
            description: format!(
                "Queue Bcode child tasks instead of delegating each one yourself. Bcode starts them as children of this session whenever fewer than target_concurrency children are active (default {}, at most {}), highest priority first and only after their depends_on tasks settle, using exactly the admission and limits of harness.delegate. Returns at once; each start and each task that cannot start arrives as an automatic message, and each child's outcome is reported like a delegated child's. Use it to keep many lanes busy without refilling them by hand. Each task takes harness.delegate's Bcode child options (except cancel_with_turn) plus key, priority, depends_on and ledger_refs. Write complete, standalone prompts: children do not see this conversation.",
                settings.queue_concurrency.min(settings.limits.max_active_children),
                settings.limits.max_active_children
            ),
            input_schema: json!({"type":"object", "additionalProperties":false, "required":["tasks"], "properties": {
                "tasks": {"type":"array", "minItems":1, "maxItems": MAX_ENQUEUE_BATCH, "items": {
                    "type":"object", "additionalProperties":false, "required":["prompt"], "properties": task_properties,
                }},
            }}),
        },
        bcode_tool::ToolDefinition {
            name: QUEUE_TOOL.into(),
            description: "Show this session's work queue: target_concurrency, whether dispatch is paused, active children, counts per state, and each task's task_id, key, title, priority, state (queued, blocked with a reason, started with its child_session_id, cancelled) and dependencies.".into(),
            input_schema: json!({"type":"object", "additionalProperties":false, "properties": {}}),
        },
        bcode_tool::ToolDefinition {
            name: DEQUEUE_TOOL.into(),
            description: "Cancel queued or blocked tasks, or change their priority. Reprioritizing a blocked task returns it to the queue (for example after fixing what blocked it). Started tasks are children: stop them with harness.interrupt.".into(),
            input_schema: json!({"type":"object", "additionalProperties":false, "required":["tasks","action"], "properties": {
                "tasks": {"type":"array", "items":{"type":"string"}, "minItems":1, "maxItems": MAX_ENQUEUE_BATCH, "description":"Task IDs or keys."},
                "action": {"type":"string", "enum":["cancel","reprioritize"]},
                "priority": {"type":"integer", "minimum": -MAX_QUEUE_PRIORITY, "maximum": MAX_QUEUE_PRIORITY, "description":"New priority; required for reprioritize."},
            }}),
        },
        bcode_tool::ToolDefinition {
            name: DISPATCH_TOOL.into(),
            description: format!(
                "Control how this session's work queue starts tasks: target_concurrency is the most children of this session kept running (1 to {}), paused stops (true) or resumes (false) starting queued tasks; running children are unaffected.",
                settings.limits.max_active_children
            ),
            input_schema: json!({"type":"object", "additionalProperties":false, "properties": {
                "target_concurrency": {"type":"integer", "minimum":1, "maximum": settings.limits.max_active_children},
                "paused": {"type":"boolean"},
            }}),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delegation::CallFailure;
    use bcode_session_models::SessionId;
    use std::cell::RefCell;

    struct Recorder {
        calls: RefCell<Vec<(String, Value)>>,
        reply: Value,
    }

    impl ManagedApplication for Recorder {
        fn call(&self, operation: &str, payload: Value) -> Result<Value, CallFailure> {
            self.calls
                .borrow_mut()
                .push((operation.to_owned(), payload));
            Ok(self.reply.clone())
        }
    }

    fn scope() -> InvocationScope {
        InvocationScope {
            parent_session_id: SessionId::new().to_string(),
            working_directory: "/repo".into(),
        }
    }

    fn task(prompt: &str) -> EnqueueTaskInput {
        serde_json::from_value(json!({"prompt": prompt})).unwrap()
    }

    fn empty_queue() -> Value {
        json!({"target_concurrency": 4, "paused": false, "active_children": 0, "tasks": []})
    }

    #[test]
    fn enqueued_tasks_get_retry_stable_distinct_identities() {
        let scope = scope();
        let recorder = Recorder {
            calls: RefCell::default(),
            reply: empty_queue(),
        };
        let mut second = task("same prompt");
        second.key = Some("b".into());
        second.depends_on = vec!["a".into()];
        let mut first = task("same prompt");
        first.key = Some("a".into());
        first.priority = Some(5);
        let input = EnqueueInput {
            tasks: vec![first, second],
        };
        let settings = NativeSettings::default();
        let outcome = enqueue(&recorder, &scope, "call-1", &input, settings);
        assert!(!outcome.is_error, "{}", outcome.output);
        let _ = enqueue(&recorder, &scope, "call-1", &input, settings);
        let calls = recorder.calls.borrow();
        let tasks = &calls[0].1["request"]["tasks"];
        assert_eq!(
            calls[0].0,
            bcode_session_models::native_delegation_bpdl::native_delegation::OP_ENQUEUE.as_str()
        );
        // Identical prompts in one call still get distinct tasks; a retry derives the same ones.
        assert_ne!(
            tasks[0]["request"]["child_id"],
            tasks[1]["request"]["child_id"]
        );
        assert_eq!(tasks, &calls[1].1["request"]["tasks"]);
        assert_eq!(tasks[0]["priority"], 5);
        assert_eq!(tasks[1]["depends_on"][0], "a");
        assert_eq!(tasks[0]["request"]["cancel_with_turn"], false);
        assert_eq!(calls[0].1["request"]["default_concurrency"], 4);
    }

    #[test]
    fn invalid_queue_inputs_are_refused_before_the_host() {
        let recorder = Recorder {
            calls: RefCell::default(),
            reply: empty_queue(),
        };
        let mut bad = task("t");
        bad.priority = Some(MAX_QUEUE_PRIORITY + 1);
        let outcome = enqueue(
            &recorder,
            &scope(),
            "call",
            &EnqueueInput { tasks: vec![bad] },
            NativeSettings::default(),
        );
        assert_eq!(outcome.output["reason"], "invalid_request");
        let outcome = dispatch(
            &recorder,
            &DispatchInput::default(),
            NativeSettings::default(),
        );
        assert_eq!(outcome.output["reason"], "invalid_request");
        let outcome = dequeue(
            &recorder,
            &DequeueInput {
                tasks: vec!["a".into()],
                action: NativeDequeueAction::Reprioritize,
                priority: None,
            },
        );
        assert_eq!(outcome.output["reason"], "invalid_request");
        assert!(recorder.calls.borrow().is_empty());
        // cancel_with_turn is not a queue option.
        assert!(
            serde_json::from_value::<EnqueueTaskInput>(
                json!({"prompt":"t","cancel_with_turn":true})
            )
            .is_err()
        );
    }

    #[test]
    fn rejected_enqueue_arguments_name_the_field_and_the_reason() {
        let refusal = |arguments: Value| {
            crate::delegation::SimpleInvocation::parse(ENQUEUE_TOOL, &arguments).unwrap_err()
        };
        let wrong_type =
            refusal(json!({"tasks":[{"prompt":"a"},{"prompt":"b","priority":"high"}]}));
        assert!(wrong_type.contains("tasks[1].priority"), "{wrong_type}");
        assert!(wrong_type.contains("expected i32"), "{wrong_type}");
        let missing = refusal(json!({"tasks":[{"title":"no prompt"}]}));
        assert!(missing.contains("tasks[0]"), "{missing}");
        assert!(missing.contains("missing field `prompt`"), "{missing}");
        let unknown = refusal(json!({"tasks":[{"prompt":"a","working_dir":"/x"}]}));
        assert!(unknown.contains("unknown field `working_dir`"), "{unknown}");
        let relative = refusal(json!({"tasks":[{"prompt":"a"},{"prompt":"b","cwd":"x"}]}));
        assert_eq!(relative, "tasks[1]: cwd must be an absolute path");
        let mixed = refusal(json!({"tasks":[{"prompt":"a","cwd":"/x","worktree_name":"n"}]}));
        assert!(
            mixed.starts_with("tasks[0]: worktree_name creates a new worktree"),
            "{mixed}"
        );
        let title = refusal(json!({"tasks":[{"prompt":"a","title":" padded "}]}));
        assert!(title.starts_with("tasks[0]: invalid title"), "{title}");
        let long = refusal(json!({"tasks": "x".repeat(4096)}));
        assert!(long.len() <= 512, "{long}");
    }

    #[test]
    fn queues_list_open_tasks_and_recent_finished_ones() {
        let view = |state: &str, order: usize| json!({"task_id": SessionId::new(), "priority": 0, "state": state, "key": format!("t{order}")});
        let mut tasks = vec![view("queued", 0), view("blocked", 1)];
        tasks.extend((0..20).map(|index| view("started", index + 2)));
        let recorder = Recorder {
            calls: RefCell::default(),
            reply: json!({"target_concurrency": 2, "paused": true, "active_children": 1, "tasks": tasks}),
        };
        let outcome = queue(&recorder, NativeSettings::default());
        assert!(!outcome.is_error);
        assert_eq!(outcome.output["counts"]["started"], 20);
        assert_eq!(outcome.output["counts"]["blocked"], 1);
        assert_eq!(
            outcome.output["tasks"].as_array().unwrap().len(),
            2 + LISTED_FINISHED_TASKS
        );
        assert_eq!(outcome.output["finished_omitted"], 4);
        assert_eq!(outcome.output["paused"], true);
    }

    #[test]
    fn sessions_without_a_queue_say_so() {
        let recorder = Recorder {
            calls: RefCell::default(),
            reply: json!({"target_concurrency": 0, "paused": false, "active_children": 0, "tasks": []}),
        };
        let outcome = queue(&recorder, NativeSettings::default());
        assert!(
            outcome.output["note"]
                .as_str()
                .unwrap()
                .contains("no work queue")
        );
    }
}
