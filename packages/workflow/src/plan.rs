//! Plan validation and plan edits.
//!
//! A plan is a block's list of steps. Steps are keyed uniquely, depend only on steps of the
//! same block, and form no cycle. Edits may add steps and may replace, remove or rewire steps
//! that have neither started nor been skipped.

use std::collections::{BTreeMap, BTreeSet};

use bcode_workflow_models::{PlanDocument, PlanOp, Step};

/// Check that a step key can be embedded in step paths.
///
/// # Errors
///
/// * The key is empty or contains `/`, `[`, `]` or `#`.
pub fn validate_key(key: &str) -> Result<(), String> {
    if key.is_empty() || key.contains(['/', '[', ']', '#']) {
        return Err(format!(
            "step key {key:?} must be non-empty and contain none of / [ ] #"
        ));
    }
    Ok(())
}

/// Check that `steps` have valid unique keys, known dependencies and no cycle.
///
/// # Errors
///
/// * A description of the first problem found.
pub fn validate_steps(steps: &[Step]) -> Result<(), String> {
    let mut keys = BTreeSet::new();
    for step in steps {
        validate_key(&step.key)?;
        if !keys.insert(step.key.as_str()) {
            return Err(format!("duplicate step key {:?}", step.key));
        }
    }
    let mut needs: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for step in steps {
        for need in &step.needs {
            if !keys.contains(need.as_str()) {
                return Err(format!("step {:?} needs unknown step {need:?}", step.key));
            }
        }
        needs.insert(
            step.key.as_str(),
            step.needs.iter().map(String::as_str).collect(),
        );
    }
    let mut done = BTreeSet::new();
    let mut visiting = BTreeSet::new();
    for key in keys {
        visit(key, &needs, &mut visiting, &mut done)?;
    }
    Ok(())
}

fn visit<'a>(
    key: &'a str,
    needs: &BTreeMap<&'a str, Vec<&'a str>>,
    visiting: &mut BTreeSet<&'a str>,
    done: &mut BTreeSet<&'a str>,
) -> Result<(), String> {
    if done.contains(key) {
        return Ok(());
    }
    if !visiting.insert(key) {
        return Err(format!("dependency cycle through step {key:?}"));
    }
    for need in needs.get(key).into_iter().flatten() {
        visit(need, needs, visiting, done)?;
    }
    visiting.remove(key);
    done.insert(key);
    Ok(())
}

/// Apply `ops` to `plan`, returning the edited plan.
///
/// # Errors
///
/// * An op names a missing step, touches a started or skipped step, or adds a duplicate key.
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
                if position(&edited.steps, &step.key).is_some() {
                    return Err(format!("step {:?} already exists", step.key));
                }
                edited.steps.push((**step).clone());
            }
            PlanOp::ReplaceStep { step } => {
                untouched(&step.key)?;
                let index = position(&edited.steps, &step.key)
                    .ok_or_else(|| format!("no step {:?}", step.key))?;
                edited.steps[index] = (**step).clone();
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
                PlanOp::AddStep {
                    step: Box::new(step("d", &["a", "b"])),
                },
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
        assert!(
            apply_edit(
                &plan,
                &[PlanOp::ReplaceStep {
                    step: Box::new(step("a", &[]))
                }]
            )
            .is_err()
        );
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
