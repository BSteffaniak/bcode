//! Exact-intent recovery evidence and resume selection; never reconstruct release from
//! Close Ack and never adopt a most-recent native session.
#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
use super::{
    HARNESS_SCHEMA_VERSION, HarnessControlRequest, HarnessFailure, HarnessInstance,
    HarnessOpenRequest, HarnessRequest, HarnessRequestKind, InstanceConfig, PluginState,
};
use bcode_harness_models::{
    HARNESS_RECOVERY_SCHEMA_VERSION, HarnessRecoveryRequest, HarnessRecoveryRequestKind,
    HarnessRecoveryResponse, HarnessRecoveryResponseKind,
};

impl PluginState {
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
                let process = self.retained_process(&request.instance, &control.target)?;
                if process.configured_version != selected.exact_version {
                    return Err(HarnessFailure::Conflict);
                }
                validate_release(process.closed, process.released_close.as_ref(), &control)?;
                HarnessRecoveryResponseKind::TransportReleased {
                    target: control.target,
                    mutation_id: control.mutation_id,
                    reap_id: process.open.open_id.clone(),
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
    closed: bool,
    retained: Option<&HarnessControlRequest>,
    requested: &HarnessControlRequest,
) -> Result<(), HarnessFailure> {
    if closed && retained == Some(requested) {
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
/// execution coverage is unknown until native evidence re-establishes it; unresolved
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
