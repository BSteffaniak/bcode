//! Exact-intent recovery evidence and resume selection; never reconstruct release from
//! Close Ack and never adopt a most-recent native session.
#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
use super::{
    HARNESS_SCHEMA_VERSION, HarnessControlRequest, HarnessFailure, HarnessInstance,
    HarnessOpenRequest, HarnessPreparedSession, HarnessRequest, HarnessRequestKind,
    HarnessSessionTarget, InstanceConfig, PluginState, Process, retained_target_matches,
};
use bcode_harness_models::{
    HARNESS_RECOVERY_SCHEMA_VERSION, HarnessRecoveryRequest, HarnessRecoveryRequestKind,
    HarnessRecoveryResponse, HarnessRecoveryResponseKind,
};

/// How many closed processes are remembered after they made room for others.
const MAX_RELEASED: usize = 256;

/// What is left of a closed and reaped process that made room for another conversation. The host
/// asks for the proof of the release only after the close, and cannot resume without it.
pub struct Released {
    instance: HarnessInstance,
    prepared: HarnessPreparedSession,
    target: HarnessSessionTarget,
    open_id: String,
    close: HarnessControlRequest,
}

/// The proof that a process was closed and reaped.
pub struct ReleasedClose<'a> {
    /// The latest close.
    pub(super) close: &'a mut HarnessControlRequest,
    open_id: &'a String,
}

impl PluginState {
    /// Keep the proof that `process`, which goes away, was closed.
    pub(super) fn remember_released(&mut self, process: Process) {
        let Some(close) = process.released_close else {
            return;
        };
        let Ok(target) = (process.stream.lock()).map(|stream| stream.normalizer.target.clone())
        else {
            return;
        };
        if self.released.len() >= MAX_RELEASED {
            self.released.pop_front();
        }
        self.released.push_back(Released {
            instance: process.instance,
            prepared: process.prepared,
            target,
            open_id: process.open.open_id,
            close,
        });
    }

    /// The close of the process of `target`, if it was closed and reaped, whether or not it made
    /// room for another since.
    pub(super) fn released_close(
        &mut self,
        instance: &HarnessInstance,
        target: &HarnessSessionTarget,
    ) -> Option<ReleasedClose<'_>> {
        if self.retained_process(instance, target).is_ok() {
            let process = self.processes.get_mut(target.session_id())?;
            return Some(ReleasedClose {
                close: process.released_close.as_mut()?,
                open_id: &process.open.open_id,
            });
        }
        let released = self.released.iter_mut().rev().find(|released| {
            released.instance == *instance
                && retained_target_matches(&released.target, &released.prepared, target)
        })?;
        Some(ReleasedClose {
            close: &mut released.close,
            open_id: &released.open_id,
        })
    }

    /// Exact retained evidence for `request`, which the caller validated.
    pub(super) fn recovery_evidence(
        &mut self,
        request: HarnessRecoveryRequest,
        selected: &InstanceConfig,
    ) -> Result<HarnessRecoveryResponse, HarnessFailure> {
        let kind = match request.kind {
            HarnessRecoveryRequestKind::PrepareResume { request: open } => {
                validate_resume(&request.instance, &open, selected)?;
                HarnessRecoveryResponseKind::ResumeValidated { request: open }
            }
            HarnessRecoveryRequestKind::ReleaseTransport { request: control } => {
                // No stop, no native request, no synthesized Close, no mutation replay.
                // Host independently proves canonical Close; this adapter proves its retained reap.
                selected.inspection_options(&request.instance)?;
                let released = self
                    .released_close(&request.instance, &control.target)
                    .ok_or(HarnessFailure::Uncertain)?;
                validate_release(released.close, &control)?;
                HarnessRecoveryResponseKind::TransportReleased {
                    target: control.target,
                    mutation_id: control.mutation_id,
                    reap_id: released.open_id.clone(),
                }
            }
        };
        Ok(HarnessRecoveryResponse {
            schema_version: HARNESS_RECOVERY_SCHEMA_VERSION,
            request_id: request.request_id,
            kind,
        })
    }
}

fn validate_release(
    retained: &HarnessControlRequest,
    requested: &HarnessControlRequest,
) -> Result<(), HarnessFailure> {
    if retained == requested {
        Ok(())
    } else {
        Err(HarnessFailure::Uncertain)
    }
}

/// Validate exact resume selection for a host-published recovery intent.
///
/// The resumed process is launched with `--resume=<native id>` (never `--continue` or
/// most-recent selection) and with stdin input only: the native CLI sends nothing until
/// the host submits a new turn. The resumed normalizer starts with `fresh = false`, so
/// execution coverage stays unknown for the life of that process; unresolved
/// prior work is never replayed or certified from identity alone.
/// # Errors
/// Rejects invalid selection, mismatched instance/generation or an unusable native version.
pub fn validate_resume(
    instance: &HarnessInstance,
    open: &HarnessOpenRequest,
    selected: &InstanceConfig,
) -> Result<(), HarnessFailure> {
    validate_resume_selection(instance, open, selected)
}

/// Whether a retained binding's native version can be resumed by this configuration.
///
/// Bindings record the probed executable version, which may differ from the configured
/// expected version after an upgrade. Any well-formed native version (or the exact
/// configured value) is resumable; the resumed binding keeps its recorded version, and the
/// newly probed one only gates verified features.
pub fn resumable_version(version: &str, selected: &InstanceConfig) -> bool {
    version == selected.exact_version
        || bcode_claude_code::parse_version(version.as_bytes())
            .is_ok_and(|parsed| parsed == version)
}

fn validate_resume_selection(
    instance: &HarnessInstance,
    open: &HarnessOpenRequest,
    selected: &InstanceConfig,
) -> Result<(), HarnessFailure> {
    let request = HarnessRequest {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: open.open_id.clone(),
        instance: instance.clone(),
        kind: HarnessRequestKind::Open {
            request: open.clone(),
        },
    };
    request
        .validate()
        .map_err(|_| HarnessFailure::InvalidRequest)?;
    let binding = open.resume.as_ref().ok_or(HarnessFailure::InvalidRequest)?;
    // Host constructs the prospective N+1 binding before preflight and CAS. Never increment or
    // normalize here: the entire binding must already match the requested generation.
    if !resumable_version(&binding.native_version, selected) {
        return Err(HarnessFailure::Conflict);
    }
    if binding.generation != open.generation || binding.instance_id != instance.instance_id {
        return Err(HarnessFailure::Conflict);
    }
    bcode_claude_code::validate_session_uuid(&binding.native_session_id)
        .map_err(|_| HarnessFailure::InvalidRequest)?;
    // Pure launch validation only: does not fetch credentials, run --version, or spawn.
    selected.inspection_options(instance)?;
    if !std::path::Path::new(&open.working_directory).is_absolute() {
        return Err(HarnessFailure::Policy);
    }
    Ok(())
}
