//! Edits of a definition's top-level steps: the editor's model operations.
//!
//! Every operation works on the canonical [`Workflow`] and keeps it consistent: step keys stay
//! unique, `needs` only name existing steps, removing or renaming a step leaves no expression
//! reading `steps.<key>` of a step that is gone, and connecting never creates a cycle. Steps
//! inside `map` and `loop` bodies are shown but not edited here; their expressions see no
//! outputs of the top-level steps.

use std::collections::{BTreeMap, BTreeSet};

use super::references;

use bcode_workflow_models::{
    AgentContext, AgentResponse, AgentStep, Expr, Step, StepKind, Workflow, step_key_problem,
};

/// Why an edit was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditError {
    /// No top-level step has this key.
    UnknownStep(String),
    /// A step with this key exists already.
    DuplicateKey(String),
    /// The key is not a valid step key; the message says why.
    InvalidKey {
        /// The refused key.
        key: String,
        /// Why it is refused.
        problem: String,
    },
    /// The link would make a step depend on itself.
    Cycle {
        /// The upstream step.
        from: String,
        /// The downstream step.
        to: String,
    },
    /// Expressions still read the step's output.
    InUse {
        /// The step.
        key: String,
        /// Where it is read, such as `deploy (when)`.
        readers: Vec<String>,
    },
    /// A field value is not valid.
    Field {
        /// The field.
        field: &'static str,
        /// Why.
        message: String,
    },
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownStep(key) => write!(f, "no step named {key}"),
            Self::DuplicateKey(key) => write!(f, "a step named {key} exists already"),
            Self::InvalidKey { problem, .. } => f.write_str(problem),
            Self::Cycle { from, to } => {
                write!(
                    f,
                    "{to} → {from} already exists, so {from} → {to} would loop"
                )
            }
            Self::InUse { key, readers } => {
                write!(f, "{key} is still read by {}", readers.join(", "))
            }
            Self::Field { field, message } => write!(f, "{field}: {message}"),
        }
    }
}

impl std::error::Error for EditError {}

fn position(workflow: &Workflow, key: &str) -> Result<usize, EditError> {
    workflow
        .steps
        .iter()
        .position(|step| step.key == key)
        .ok_or_else(|| EditError::UnknownStep(key.to_owned()))
}

/// The expressions of `step` that see the outputs of the steps beside it, with their fields.
/// Those of a `map` or `loop` body, and a loop's `until`, see none of them.
fn step_expressions(step: &mut Step) -> Vec<(&'static str, &mut Expr)> {
    let mut found: Vec<(&'static str, Option<&mut Expr>)> = vec![
        ("when", step.when.as_mut()),
        ("input", step.input.as_mut()),
        (
            "partition",
            step.partition.as_mut().map(|partition| &mut partition.key),
        ),
    ];
    match &mut step.kind {
        StepKind::Call(call) => found.push(("params", call.params.as_mut())),
        StepKind::Map(map) => found.push(("over", Some(&mut map.over))),
        StepKind::Wait(wait) => {
            found.push(("signal_key", wait.signal_key.as_mut()));
            found.push(("prompt", wait.prompt.as_mut()));
        }
        StepKind::Sleep(sleep) => found.push(("until", sleep.until.as_mut())),
        StepKind::Agent(_) | StepKind::Loop(_) | StepKind::Script(_) | StepKind::Plugin(_) => {}
    }
    found
        .into_iter()
        .filter_map(|(field, expr)| Some((field, expr?)))
        .collect()
}

/// A new agent step with an empty prompt.
#[must_use]
pub const fn agent_step(key: String) -> Step {
    Step::new(
        key,
        StepKind::Agent(AgentStep {
            prompt: String::new(),
            profile: None,
            model: None,
            tools: None,
            context: AgentContext::Fresh,
            response: AgentResponse::Text,
        }),
    )
}

/// Add an agent step with a fresh key (`step`, `step_2`, …); returns its key.
pub fn add_step(workflow: &mut Workflow) -> String {
    let taken: BTreeSet<&str> = workflow.steps.iter().map(|s| s.key.as_str()).collect();
    // One more candidate than there are steps: at least one is free.
    let key = (1..=workflow.steps.len() + 1)
        .map(|n| {
            if n == 1 {
                "step".to_owned()
            } else {
                format!("step_{n}")
            }
        })
        .find(|key| !taken.contains(key.as_str()))
        .unwrap_or_else(|| "step".to_owned());
    workflow.steps.push(agent_step(key.clone()));
    key
}

/// Remove step `key` and every `needs` entry naming it.
///
/// # Errors
///
/// * [`EditError::UnknownStep`] when no top-level step has that key.
/// * [`EditError::InUse`] when an expression of another step, or the workflow's output, reads
///   `steps.<key>`. Nothing changes then.
pub fn remove_step(workflow: &mut Workflow, key: &str) -> Result<Step, EditError> {
    let index = position(workflow, key)?;
    let mut readers = Vec::new();
    for step in &mut workflow.steps {
        if step.key == key {
            continue;
        }
        let reader = step.key.clone();
        for (field, expr) in step_expressions(step) {
            if references::reads(expr.source(), key) {
                readers.push(format!("{reader} ({field})"));
            }
        }
    }
    if workflow
        .output_from
        .as_ref()
        .is_some_and(|expr| references::reads(expr.source(), key))
    {
        readers.push("the workflow's output_from".to_owned());
    }
    if !readers.is_empty() {
        return Err(EditError::InUse {
            key: key.to_owned(),
            readers,
        });
    }
    let removed = workflow.steps.remove(index);
    for step in &mut workflow.steps {
        step.needs.retain(|need| need != key);
    }
    Ok(removed)
}

/// Whether `to` is reachable from `from` along `needs` (downstream).
fn reaches(workflow: &Workflow, from: &str, to: &str) -> bool {
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for step in &workflow.steps {
        for need in &step.needs {
            dependents.entry(need.as_str()).or_default().push(&step.key);
        }
    }
    let mut seen = BTreeSet::new();
    let mut stack = vec![from];
    while let Some(key) = stack.pop() {
        if key == to {
            return true;
        }
        if seen.insert(key) {
            stack.extend(dependents.get(key).into_iter().flatten().copied());
        }
    }
    false
}

/// Make `to` need `from`; returns whether the link is new.
///
/// # Errors
///
/// * [`EditError::UnknownStep`] when either is not a top-level step.
/// * [`EditError::Cycle`] when `from` already depends on `to` (or they are the same step).
pub fn connect(workflow: &mut Workflow, from: &str, to: &str) -> Result<bool, EditError> {
    position(workflow, from)?;
    let target = position(workflow, to)?;
    if from == to || reaches(workflow, to, from) {
        return Err(EditError::Cycle {
            from: from.to_owned(),
            to: to.to_owned(),
        });
    }
    let needs = &mut workflow.steps[target].needs;
    if needs.iter().any(|need| need == from) {
        return Ok(false);
    }
    needs.push(from.to_owned());
    Ok(true)
}

/// Rename step `old` to `new`, updating every `needs` entry and every expression that reads
/// `steps.<old>`. A read by a computed key (`steps[name]`) is left as it is.
///
/// # Errors
///
/// * [`EditError::UnknownStep`] when no top-level step is keyed `old`.
/// * [`EditError::InvalidKey`] when `new` is not a valid step key.
/// * [`EditError::DuplicateKey`] when another step is keyed `new`.
pub fn rename_step(workflow: &mut Workflow, old: &str, new: &str) -> Result<(), EditError> {
    let index = position(workflow, old)?;
    if old == new {
        return Ok(());
    }
    if let Some(problem) = step_key_problem(new) {
        return Err(EditError::InvalidKey {
            key: new.to_owned(),
            problem,
        });
    }
    if workflow.steps.iter().any(|step| step.key == new) {
        return Err(EditError::DuplicateKey(new.to_owned()));
    }
    new.clone_into(&mut workflow.steps[index].key);
    for step in &mut workflow.steps {
        for need in &mut step.needs {
            if need == old {
                new.clone_into(need);
            }
        }
        for (_, expr) in step_expressions(step) {
            if let Some(source) = references::renamed(expr.source(), old, new) {
                *expr = Expr::new(source);
            }
        }
    }
    if let Some(expr) = workflow.output_from.as_mut()
        && let Some(source) = references::renamed(expr.source(), old, new)
    {
        *expr = Expr::new(source);
    }
    Ok(())
}

/// One editable field of a step, with its current text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepField {
    /// Stable field id.
    pub id: &'static str,
    /// Label.
    pub label: &'static str,
    /// The current value as text.
    pub value: String,
    /// What the field takes.
    pub help: &'static str,
}

const fn field(
    id: &'static str,
    label: &'static str,
    value: String,
    help: &'static str,
) -> StepField {
    StepField {
        id,
        label,
        value,
        help,
    }
}

fn expr_text(expr: Option<&Expr>) -> String {
    expr.map_or_default(|e| e.source().to_owned())
}

/// The editable fields of `step`: the common ones, then the kind's own.
#[must_use]
pub fn step_fields(step: &Step) -> Vec<StepField> {
    let mut fields = vec![
        field("key", "Key", step.key.clone(), "unique among the steps"),
        field(
            "needs",
            "Needs",
            step.needs.join(", "),
            "comma-separated step keys",
        ),
        field("when", "When", expr_text(step.when.as_ref()), "CEL guard"),
        field(
            "input",
            "Input",
            expr_text(step.input.as_ref()),
            "CEL expression",
        ),
        field(
            "timeout_ms",
            "Timeout (ms)",
            step.timeout_ms.map_or_default(|t| t.to_string()),
            "whole milliseconds",
        ),
    ];
    match &step.kind {
        StepKind::Agent(agent) => {
            fields.push(field(
                "prompt",
                "Prompt",
                agent.prompt.clone(),
                "what the agent does",
            ));
            fields.push(field(
                "model",
                "Model",
                agent.model.clone().unwrap_or_default(),
                "empty for the default",
            ));
        }
        StepKind::Sleep(sleep) => fields.push(field(
            "duration_ms",
            "Duration (ms)",
            sleep.duration_ms.map_or_default(|d| d.to_string()),
            "whole milliseconds",
        )),
        StepKind::Wait(wait) => {
            fields.push(field(
                "signal",
                "Signal",
                wait.signal.clone(),
                "signal name",
            ));
        }
        StepKind::Call(call) => {
            fields.push(field(
                "workflow",
                "Workflow",
                call.workflow.clone(),
                "called definition",
            ));
        }
        StepKind::Map(_) | StepKind::Loop(_) | StepKind::Script(_) | StepKind::Plugin(_) => {}
    }
    fields
}

fn optional_expr(value: &str) -> Option<Expr> {
    let value = value.trim();
    (!value.is_empty()).then(|| Expr::new(value))
}

fn optional_millis(field: &'static str, value: &str) -> Result<Option<u64>, EditError> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    value.parse().map(Some).map_err(|_| EditError::Field {
        field,
        message: format!("{value:?} is not a whole number of milliseconds"),
    })
}

/// Apply edited field values (by field id) to step `key` and return its key, which may be
/// new.
///
/// Nothing changes when it fails. It checks only for the errors below: an expression may be
/// malformed or read a step that does not exist. A field absent from `values` stays as it
/// is, and ids that [`step_fields`] does not list for the step are ignored. A new key renames
/// as [`rename_step`] does.
///
/// # Errors
///
/// * [`EditError`] for an unknown step, an invalid or duplicate key, unknown `needs`, a cycle,
///   a malformed number, or an empty signal name on a wait step.
pub fn apply_fields(
    workflow: &mut Workflow,
    key: &str,
    values: &BTreeMap<&str, String>,
) -> Result<String, EditError> {
    let mut edited = workflow.clone();
    let index = position(&edited, key)?;
    let mut current = key.to_owned();
    if let Some(new_key) = values.get("key") {
        let new_key = new_key.trim();
        rename_step(&mut edited, key, new_key)?;
        new_key.clone_into(&mut current);
    }
    let get = |id: &str| values.get(id).map(String::as_str);
    if let Some(needs) = get("needs") {
        let needs: Vec<String> = needs
            .split(',')
            .map(str::trim)
            .filter(|need| !need.is_empty())
            .map(str::to_owned)
            .collect();
        edited.steps[index].needs.clear();
        for need in &needs {
            connect(&mut edited, need, &current)?;
        }
    }
    let step = &mut edited.steps[index];
    if let Some(when) = get("when") {
        step.when = optional_expr(when);
    }
    if let Some(input) = get("input") {
        step.input = optional_expr(input);
    }
    if let Some(timeout) = get("timeout_ms") {
        step.timeout_ms = optional_millis("timeout_ms", timeout)?;
    }
    match &mut step.kind {
        StepKind::Agent(agent) => {
            if let Some(prompt) = get("prompt") {
                prompt.clone_into(&mut agent.prompt);
            }
            if let Some(model) = get("model") {
                let model = model.trim();
                agent.model = (!model.is_empty()).then(|| model.to_owned());
            }
        }
        StepKind::Sleep(sleep) => {
            if let Some(duration) = get("duration_ms") {
                sleep.duration_ms = optional_millis("duration_ms", duration)?;
            }
        }
        StepKind::Wait(wait) => {
            if let Some(signal) = get("signal") {
                if signal.trim().is_empty() {
                    return Err(EditError::Field {
                        field: "signal",
                        message: "a wait step needs a signal name".to_owned(),
                    });
                }
                signal.trim().clone_into(&mut wait.signal);
            }
        }
        StepKind::Call(call) => {
            if let Some(name) = get("workflow") {
                name.trim().clone_into(&mut call.workflow);
            }
        }
        StepKind::Map(_) | StepKind::Loop(_) | StepKind::Script(_) | StepKind::Plugin(_) => {}
    }
    *workflow = edited;
    Ok(current)
}

#[cfg(test)]
mod tests {
    use bcode_workflow_models::SleepStep;

    use super::*;

    fn sleep(key: &str) -> Step {
        Step::new(key.into(), StepKind::Sleep(SleepStep::default()))
    }

    fn workflow() -> Workflow {
        Workflow::new(
            "ship",
            vec![
                sleep("build"),
                sleep("test").with_needs(["build"]),
                sleep("deploy"),
            ],
        )
    }

    #[test]
    fn connecting_adds_needs_once_and_refuses_cycles() {
        let mut wf = workflow();
        assert_eq!(connect(&mut wf, "test", "deploy"), Ok(true));
        assert_eq!(connect(&mut wf, "test", "deploy"), Ok(false));
        assert_eq!(wf.steps[2].needs, ["test"]);
        assert!(matches!(
            connect(&mut wf, "deploy", "build"),
            Err(EditError::Cycle { .. })
        ));
        assert!(matches!(
            connect(&mut wf, "build", "build"),
            Err(EditError::Cycle { .. })
        ));
        assert_eq!(
            connect(&mut wf, "nope", "build"),
            Err(EditError::UnknownStep("nope".into()))
        );
    }

    #[test]
    fn removing_a_step_drops_it_from_needs() {
        let mut wf = workflow();
        remove_step(&mut wf, "build").unwrap();
        assert_eq!(wf.steps.len(), 2);
        assert!(wf.steps.iter().all(|s| s.needs.is_empty()));
    }

    #[test]
    fn renaming_applies_the_definition_step_key_rule() {
        for bad in ["", "a/b", "a[0]", "#1", "two words"] {
            let mut wf = workflow();
            let refused = rename_step(&mut wf, "build", bad);
            assert!(
                matches!(&refused, Err(EditError::InvalidKey { key, .. }) if key == bad),
                "{bad:?}: {refused:?}"
            );
            assert_eq!(wf, workflow(), "{bad:?} changed nothing");
        }
        let mut wf = workflow();
        rename_step(&mut wf, "build", "compile-1").unwrap();
        assert_eq!(wf.steps[1].needs, ["compile-1"]);
    }

    #[test]
    fn expressions_follow_a_renamed_step_and_keep_a_read_one() {
        let mut wf = workflow().with_output_from("{'built': steps.build.output}");
        wf.steps[1].when = Some(Expr::new("steps['build'].output.ok"));
        wf.steps[2] = Step::new(
            "deploy".into(),
            StepKind::Map(bcode_workflow_models::MapStep {
                over: Expr::new("steps.build.output.targets"),
                body: bcode_workflow_models::Body::Step(Box::new(
                    sleep("one").with_input("steps.build.output"),
                )),
                join: bcode_workflow_models::JoinPolicy::default(),
                concurrency: None,
            }),
        );
        let before = wf.clone();
        assert_eq!(
            remove_step(&mut wf, "build"),
            Err(EditError::InUse {
                key: "build".into(),
                readers: vec![
                    "test (when)".into(),
                    "deploy (over)".into(),
                    "the workflow's output_from".into(),
                ],
            })
        );
        assert_eq!(wf, before);

        rename_step(&mut wf, "build", "compile-1").unwrap();
        assert_eq!(
            wf.steps[1].when,
            Some(Expr::new("steps['compile-1'].output.ok"))
        );
        assert_eq!(
            wf.output_from,
            Some(Expr::new("{'built': steps['compile-1'].output}"))
        );
        let StepKind::Map(map) = &wf.steps[2].kind else {
            panic!("a map step");
        };
        assert_eq!(map.over, Expr::new("steps['compile-1'].output.targets"));
        // A body does not see the outer steps: what it reads is not this step.
        assert_eq!(map.body, {
            let StepKind::Map(map) = &before.steps[2].kind else {
                panic!("a map step");
            };
            map.body.clone()
        });

        wf.steps[1].when = None;
        wf.steps.remove(2);
        wf.output_from = None;
        remove_step(&mut wf, "compile-1").unwrap();
    }

    #[test]
    fn added_steps_get_fresh_keys() {
        let mut wf = workflow();
        assert_eq!(add_step(&mut wf), "step");
        assert_eq!(add_step(&mut wf), "step_2");
        assert!(matches!(wf.steps[3].kind, StepKind::Agent(_)));
    }

    #[test]
    fn applying_fields_renames_through_needs_and_rejects_bad_values_atomically() {
        let mut wf = workflow();
        let values = BTreeMap::from([
            ("key", "compile".to_owned()),
            ("timeout_ms", "1500".to_owned()),
            ("when", " input.fast ".to_owned()),
        ]);
        assert_eq!(apply_fields(&mut wf, "build", &values).unwrap(), "compile");
        assert_eq!(wf.steps[0].key, "compile");
        assert_eq!(wf.steps[0].timeout_ms, Some(1500));
        assert_eq!(wf.steps[0].when, Some(Expr::new("input.fast")));
        assert_eq!(wf.steps[1].needs, ["compile"]);

        let before = wf.clone();
        let bad = BTreeMap::from([
            ("key", "renamed".to_owned()),
            ("timeout_ms", "soon".to_owned()),
        ]);
        assert!(matches!(
            apply_fields(&mut wf, "compile", &bad),
            Err(EditError::Field {
                field: "timeout_ms",
                ..
            })
        ));
        assert_eq!(wf, before);
        let duplicate = BTreeMap::from([("key", "test".to_owned())]);
        assert_eq!(
            apply_fields(&mut wf, "compile", &duplicate),
            Err(EditError::DuplicateKey("test".into()))
        );
    }
}
