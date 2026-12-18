//! Committing typed plan edits to a block task's plan.

use bcode_workflow_models::{
    CommitRecord, Diagnostic, DocumentRecord, DocumentScope, PlanDocument, PlanEdit, RunId,
    StepKey, TaskRecord, TaskState, WakeReason,
};

use super::core::Core;
use crate::error::{EngineError, Refusal};
use crate::plan::apply_edit;
use crate::steps::{BLOCK_KIND, block};
use crate::storage::{Authority, CommitBatch, CommitOutcome};
use crate::validate::{Scope, validate_plan};

const MAX_ATTEMPTS: usize = 8;

/// Validate an edited plan of `task` as the definition validator validates a block.
fn validate_edited(
    core: &Core,
    task: &TaskRecord,
    edited: &PlanDocument,
) -> Result<(), EngineError> {
    let scope = task
        .input
        .get("scope")
        .map_or_else(Scope::root, Scope::of_block_scope);
    let invalid: Vec<Diagnostic> = validate_plan(
        &edited.steps,
        edited.output_from.as_ref(),
        task.step_key.as_ref().map(StepKey::as_str),
        &scope,
        &*core.expressions,
    )
    .into_iter()
    .filter(Diagnostic::is_error)
    .collect();
    if invalid.is_empty() {
        Ok(())
    } else {
        Err(EngineError::Validation(invalid))
    }
}

/// Apply `edit` to the plan of its target block, waking the block if it waits.
pub async fn edit_plan(core: &Core, run: &RunId, edit: PlanEdit) -> Result<(), EngineError> {
    let owned = core
        .owned_run(run)
        .await
        .ok_or_else(|| EngineError::NotOwner(run.clone()))?;
    let target = edit.target.unwrap_or(owned.run.root_task);
    for _ in 0..MAX_ATTEMPTS {
        let task = core
            .storage
            .task(run, target)
            .await?
            .ok_or(EngineError::TaskNotFound(target))?;
        if task.kind != BLOCK_KIND {
            return Err(EngineError::PlanEdit(format!(
                "task {} is a {} task, not a block",
                crate::models::task_label(target),
                task.kind
            )));
        }
        if !matches!(
            task.state,
            TaskState::Pending { .. } | TaskState::Running { .. } | TaskState::Waiting { .. }
        ) || task.abort_requested
        {
            return Err(EngineError::PlanEdit(format!(
                "task {} is no longer accepting plan edits",
                crate::models::task_label(target)
            )));
        }
        let id = block::plan_document_id(target);
        let stored = core.storage.document(run, &id).await?;
        let (plan, base) = match &stored {
            Some(document) => (
                serde_json::from_value::<PlanDocument>(document.value.clone())
                    .map_err(|error| EngineError::Invalid(error.to_string()))?,
                Some(document.revision),
            ),
            None => (
                block::initial_plan(&*core.storage, &task.input)
                    .await
                    .map_err(|error| EngineError::PlanEdit(error.message))?,
                None,
            ),
        };
        let edited = apply_edit(&plan, &edit.ops).map_err(EngineError::PlanEdit)?;
        validate_edited(core, &task, &edited)?;
        let mut records = vec![
            CommitRecord::Document(DocumentRecord {
                run_id: run.clone(),
                id,
                scope: DocumentScope::Task { task: target },
                kind: PlanDocument::KIND.into(),
                version: 1,
                value: serde_json::to_value(&edited)
                    .map_err(|error| EngineError::Invalid(error.to_string()))?,
                retired: false,
                revision: base.map_or(1, |base| base + 1),
            }),
            CommitRecord::PlanEdited(edit.clone()),
        ];
        if let TaskState::Waiting { checkpoint, .. } = &task.state {
            let mut woken = task.clone();
            woken.state = TaskState::Pending {
                checkpoint: checkpoint.clone(),
                wake: Some(WakeReason::PlanEdited),
            };
            woken.revision += 1;
            records.push(CommitRecord::Task(Box::new(woken)));
        }
        let outcome = core
            .commit(CommitBatch {
                run_id: run.clone(),
                authority: Authority::Lease(owned.lease.clone()),
                preconditions: Vec::new(),
                records,
                deliveries: Vec::new(),
                at: core.clock.now(),
            })
            .await?;
        match outcome {
            CommitOutcome::Stored { .. } => return Ok(()),
            CommitOutcome::Refused(Refusal::Conflict(_)) => {}
            CommitOutcome::Refused(Refusal::StaleLease { .. }) => {
                core.forget(run).await;
                return Err(EngineError::NotOwner(run.clone()));
            }
            CommitOutcome::Refused(refusal) => return Err(refusal.into()),
        }
    }
    Err(EngineError::PlanEdit(
        "the plan kept changing; try again".into(),
    ))
}
