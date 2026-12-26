//! Turning one trigger event into a run and a cursor advance, atomically.

use bcode_workflow_models::{
    BindingId, Expr, Lease, Submission, SubmissionTarget, TriggerCursor, TriggerEventOutcome,
    TriggerEventSummary,
};
use serde_json::{Value, json};

use super::binding::Bound;
use super::{TriggerError, TriggerEvent};
use crate::engine::admission;
use crate::engine::core::Core;
use crate::error::{EngineError, Refusal};
use crate::expr::Variables;
use crate::storage::{AdmitOutcome, AdvanceOutcome, TriggerAdvance};
use crate::validate;

/// How often an advance is retried when another writer moved the cursor in between. Only
/// writers without a lease (signal emitters) race; a binding's owner is otherwise alone.
const ADVANCE_ATTEMPTS: usize = 16;

/// The input variables of a binding's mapping for `event`.
fn variables(bound: &Bound, event: &TriggerEvent) -> Variables {
    let trigger = &bound.trigger;
    Variables::from([
        ("event".to_owned(), event.payload.clone()),
        (
            "trigger".to_owned(),
            json!({
                "binding": trigger.id.as_str(),
                "workflow": trigger.workflow,
                "kind": trigger.binding.kind,
                "event_id": event.event_id,
            }),
        ),
    ])
}

/// What an event maps to: the run's input, parameters and working directory.
type Mapped = (Value, Value, Option<std::path::PathBuf>);

/// What `event` maps to, or why it has no run. The input is the event's payload, the
/// parameters `null` and the working directory unset unless the binding maps them.
fn map_event(core: &Core, bound: &Bound, event: &TriggerEvent) -> Result<Mapped, String> {
    let binding = &bound.trigger.binding;
    let variables = variables(bound, event);
    let map = |what: &str, mapping: Option<&Expr>, absent: Value| {
        mapping.map_or(Ok(absent), |mapping| {
            core.expressions
                .evaluate(mapping.source(), &variables)
                .map_err(|error| format!("{what} mapping failed: {error}"))
        })
    };
    let input = map("input", binding.input.as_ref(), event.payload.clone())?;
    let params = map("params", binding.params.as_ref(), Value::Null)?;
    let working_directory = match map(
        "working_directory",
        binding.working_directory.as_ref(),
        Value::Null,
    )? {
        Value::Null => None,
        Value::String(path) if std::path::Path::new(&path).is_absolute() => Some(path.into()),
        other => {
            return Err(format!(
                "working_directory mapping must give an absolute path, not {other}"
            ));
        }
    };
    Ok((input, params, working_directory))
}

/// The cursor after the stored one, at `value`.
async fn next_cursor(
    core: &Core,
    binding: &BindingId,
    value: Value,
    event: Option<&str>,
) -> Result<TriggerCursor, TriggerError> {
    let stored = core.storage.trigger_cursor(binding.as_str()).await?;
    Ok(TriggerCursor {
        binding: binding.as_str().to_owned(),
        cursor: value,
        updated_at: core.clock.now(),
        revision: stored.as_ref().map_or(1, |cursor| cursor.revision + 1),
        last_event: event
            .map(str::to_owned)
            .or_else(|| stored.and_then(|cursor| cursor.last_event)),
    })
}

/// Map a refusal of a fenced write: retry on a moved cursor, otherwise fail.
fn refused(binding: &BindingId, refusal: Refusal) -> Result<(), TriggerError> {
    match refusal {
        Refusal::Conflict(_) => Ok(()),
        Refusal::StaleLease { .. } | Refusal::LeaseBusy { .. } => {
            Err(TriggerError::Fenced(binding.clone()))
        }
        other => Err(TriggerError::Engine(other.into())),
    }
}

fn exhausted(binding: &BindingId) -> TriggerError {
    TriggerError::Failed(format!(
        "the cursor of {binding} kept moving under concurrent writers"
    ))
}

/// Advance a binding's cursor without admitting a run.
pub async fn advance_cursor(
    core: &Core,
    binding: &BindingId,
    value: Value,
    event: Option<&str>,
    lease: Option<&Lease>,
) -> Result<(), TriggerError> {
    for _ in 0..ADVANCE_ATTEMPTS {
        let cursor = next_cursor(core, binding, value.clone(), event).await?;
        let advance = TriggerAdvance {
            cursor,
            lease: lease.cloned(),
        };
        match core.storage.advance_trigger_cursor(advance).await? {
            AdvanceOutcome::Advanced => return Ok(()),
            AdvanceOutcome::Refused(refusal) => refused(binding, refusal)?,
        }
    }
    Err(exhausted(binding))
}

/// Admit `event` for `bound` and advance its cursor in one transaction.
///
/// An event whose run already exists only advances the cursor. An event whose input or
/// parameters mapping fails, or whose input or parameters the workflow rejects, is consumed:
/// the cursor advances without a run.
pub async fn admit_event(
    core: &Core,
    bound: &Bound,
    event: TriggerEvent,
    lease: Option<&Lease>,
) -> Result<TriggerEventOutcome, TriggerError> {
    if event.event_id.is_empty() {
        return Err(TriggerError::Engine(EngineError::Invalid(
            "a trigger event needs an identity".into(),
        )));
    }
    let id = &bound.trigger.id;
    let key = id.idempotency_key(&event.event_id);
    let outcome = if let Some(run_id) = core.storage.submission(&key).await? {
        advance_cursor(
            core,
            id,
            event.cursor_after.clone(),
            Some(&event.event_id),
            lease,
        )
        .await?;
        TriggerEventOutcome::Existing { run_id }
    } else {
        let prepared = match map_event(core, bound, &event) {
            Err(reason) => Err(reason),
            Ok((input, params, working_directory)) => {
                let submission = Submission {
                    target: SubmissionTarget::Reference {
                        definition: bound.trigger.definition.clone(),
                    },
                    input,
                    params,
                    idempotency_key: Some(key),
                    policy: None,
                    partition_key: None,
                    session: None,
                    working_directory,
                    // A trigger is not a person choosing: its runs never carry pre-approvals.
                    pre_approved_tools: Vec::new(),
                    launch_context: None,
                };
                match admission::prepare(core, submission).await {
                    Ok(admission) => Ok(admission),
                    Err(EngineError::Validation(diagnostics)) => Err(format!(
                        "the run input or parameters are invalid: {}",
                        validate::summarize(&diagnostics)
                    )),
                    Err(other) => return Err(other.into()),
                }
            }
        };
        match prepared {
            Err(reason) => {
                advance_cursor(
                    core,
                    id,
                    event.cursor_after.clone(),
                    Some(&event.event_id),
                    lease,
                )
                .await?;
                TriggerEventOutcome::Rejected { reason }
            }
            Ok(admission) => admit_with_cursor(core, id, admission, &event, lease).await?,
        }
    };
    core.triggers.record_event(
        id,
        TriggerEventSummary {
            event_id: event.event_id,
            at: core.clock.now(),
            outcome: outcome.clone(),
        },
    );
    Ok(outcome)
}

async fn admit_with_cursor(
    core: &Core,
    id: &BindingId,
    admission: crate::storage::Admission,
    event: &TriggerEvent,
    lease: Option<&Lease>,
) -> Result<TriggerEventOutcome, TriggerError> {
    for _ in 0..ADVANCE_ATTEMPTS {
        let cursor =
            next_cursor(core, id, event.cursor_after.clone(), Some(&event.event_id)).await?;
        let mut attempt = admission.clone();
        attempt.trigger = Some(TriggerAdvance {
            cursor,
            lease: lease.cloned(),
        });
        match admission::store(core, attempt).await? {
            AdmitOutcome::Admitted(run) => {
                return Ok(TriggerEventOutcome::Admitted { run_id: run.id });
            }
            AdmitOutcome::Existing(run) => {
                return Ok(TriggerEventOutcome::Existing { run_id: run.id });
            }
            AdmitOutcome::Refused(refusal) => refused(id, refusal)?,
        }
    }
    Err(exhausted(id))
}
