//! Plan validation and plan edits.
//!
//! A plan is a block's list of steps. Steps are keyed uniquely, depend only on steps of the
//! same block, and form no cycle. Edits may add steps and may replace, remove or rewire steps
//! that have neither started nor been skipped. The engine validates an edited plan with the
//! definition validator before committing it.

use bcode_workflow_models::{PlanDocument, PlanOp, Step};

/// Check that a step key can be embedded in step paths.
///
/// # Errors
///
/// * The key is empty, contains whitespace, or contains `/`, `[`, `]` or `#`.
pub fn validate_key(key: &str) -> Result<(), String> {
    crate::validate::key_problem(key).map_or(Ok(()), Err)
}

/// Check that `steps` have valid unique keys, known dependencies and no cycle.
///
/// # Errors
///
/// * A description of every structural problem found.
pub fn validate_steps(steps: &[Step]) -> Result<(), String> {
    let problems = crate::validate::structure_problems(steps);
    if problems.is_empty() {
        Ok(())
    } else {
        Err(crate::validate::summarize(&problems))
    }
}

/// Apply `ops` to `plan`, returning the edited plan.
///
/// # Errors
///
/// * An op names a missing step, touches a started or skipped step, adds a duplicate key, or
///   carries a step that does not decode.
/// * The edited steps fail [`validate_steps`].
pub fn apply_edit(plan: &PlanDocument, ops: &[PlanOp]) -> Result<PlanDocument, String> {
    let mut edited = plan.clone();
    let position = |steps: &[Step], key: &str| steps.iter().position(|step| step.key == key);
    let untouched = |key: &str| {
        if plan.is_settled_or_started(key) {
            Err(format!("step {key:?} has already started"))
        } else {
            Ok(())
        }
    };
    for op in ops {
        match op {
            PlanOp::AddStep { step } => {
                let step = decode_step(step)?;
                if position(&edited.steps, &step.key).is_some() {
                    return Err(format!("step {:?} already exists", step.key));
                }
                edited.steps.push(step);
            }
            PlanOp::ReplaceStep { step } => {
                let step = decode_step(step)?;
                untouched(&step.key)?;
                let index = position(&edited.steps, &step.key)
                    .ok_or_else(|| format!("no step {:?}", step.key))?;
                edited.steps[index] = step;
            }
            PlanOp::RemoveStep { key } => {
                untouched(key)?;
                let index =
                    position(&edited.steps, key).ok_or_else(|| format!("no step {key:?}"))?;
                edited.steps.remove(index);
            }
            PlanOp::SetNeeds { key, needs } => {
                untouched(key)?;
                let index =
                    position(&edited.steps, key).ok_or_else(|| format!("no step {key:?}"))?;
                edited.steps[index].needs.clone_from(needs);
            }
        }
    }
    validate_steps(&edited.steps)?;
    Ok(edited)
}

/// A plan edit's step, which the edit carries in the canonical definition model's JSON.
fn decode_step(step: &serde_json::Value) -> Result<Step, String> {
    serde_json::from_value(step.clone()).map_err(|error| format!("invalid step: {error}"))
}

#[cfg(test)]
mod tests {
    use bcode_workflow_models::{SleepStep, StepKind, TaskId};

    use super::*;

    fn step(key: &str, needs: &[&str]) -> Step {
        Step::new(key.into(), StepKind::Sleep(SleepStep::default()))
            .with_needs(needs.iter().copied())
    }

    #[test]
    fn rejects_bad_keys_duplicates_unknown_needs_and_cycles() {
        assert!(validate_steps(&[step("a/b", &[])]).is_err());
        assert!(validate_steps(&[step("a", &[]), step("a", &[])]).is_err());
        assert!(validate_steps(&[step("a", &["x"])]).is_err());
        assert!(validate_steps(&[step("a", &["b"]), step("b", &["a"])]).is_err());
        assert!(validate_steps(&[step("a", &[]), step("b", &["a"])]).is_ok());
    }

    #[test]
    fn edits_only_unstarted_steps() {
        let mut plan = PlanDocument {
            steps: vec![step("a", &[]), step("b", &["a"]), step("c", &[])],
            ..PlanDocument::default()
        };
        plan.started.insert("a".into(), TaskId(2));
        let edited = apply_edit(
            &plan,
            &[
                PlanOp::add_step(&step("d", &["a", "b"])),
                PlanOp::RemoveStep { key: "c".into() },
                PlanOp::SetNeeds {
                    key: "b".into(),
                    needs: vec![],
                },
            ],
        )
        .expect("edit");
        let keys: Vec<_> = edited.steps.iter().map(|step| step.key.as_str()).collect();
        assert_eq!(keys, ["a", "b", "d"]);
        assert!(apply_edit(&plan, &[PlanOp::RemoveStep { key: "a".into() }]).is_err());
        assert!(apply_edit(&plan, &[PlanOp::replace_step(&step("a", &[]))]).is_err());
        assert!(apply_edit(&plan, &[PlanOp::RemoveStep { key: "a".into() }]).is_err());
        assert!(
            apply_edit(
                &plan,
                &[PlanOp::SetNeeds {
                    key: "c".into(),
                    needs: vec!["c".into()]
                }]
            )
            .is_err()
        );
    }
}
