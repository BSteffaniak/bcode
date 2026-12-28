//! Optional `harness-recovery/v1` evidence: whether a conversation can be resumed as asked, and
//! that the process of a closed one is gone.
use crate::server::{OpenCodeError, is_supported};
use crate::{OpenCodeHarness, config, confirmed};
use bcode_harness_models::{
    HARNESS_RECOVERY_SCHEMA_VERSION, HarnessOpenRequest, HarnessRecoveryRequest,
    HarnessRecoveryRequestKind, HarnessRecoveryResponse, HarnessRecoveryResponseKind,
};
use bcode_plugin_sdk::ProductInvocationContext;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long an ended process may take to be gone.
pub const REAP_WAIT: Duration = Duration::from_secs(3);

impl OpenCodeHarness {
    /// Serve one `harness-recovery/v1` request.
    ///
    /// # Errors
    /// * `Uncertain` if the server of the closed conversation is not known to be gone.
    /// * `Unsupported` for a conversation of a version that this adapter does not work with.
    /// * `Protocol` for an invalid request, and `Configuration` for unusable paths.
    pub fn recovery_evidence(
        &self,
        operation: &str,
        request: HarnessRecoveryRequest,
        context: &ProductInvocationContext,
    ) -> Result<HarnessRecoveryResponse, OpenCodeError> {
        request.validate().map_err(|_| OpenCodeError::Protocol)?;
        let config = config::Config::from_context(context)?;
        config.validate_instance(&request.instance)?;
        let kind = match (request.kind, operation) {
            (HarnessRecoveryRequestKind::PrepareResume { request: open }, "prepare_resume") => {
                config.launch(&request.instance, &open.working_directory)?;
                validate_resume(&open)?;
                HarnessRecoveryResponseKind::ResumeValidated { request: open }
            }
            (
                HarnessRecoveryRequestKind::ReleaseTransport { request: control },
                "release_transport",
            ) => {
                let entry = self.entry(&request.instance, confirmed(&control.target)?)?;
                // The wait runs without the lock.
                let released = entry.lock()?.released.clone();
                let reaped = released
                    .filter(|(close, _)| *close == control)
                    .map(|(_, reaped)| reaped)
                    .ok_or(OpenCodeError::Uncertain)?;
                if !wait_reaped(&reaped, Instant::now() + REAP_WAIT) {
                    return Err(OpenCodeError::Uncertain);
                }
                HarnessRecoveryResponseKind::TransportReleased {
                    target: control.target,
                    mutation_id: control.mutation_id,
                    reap_id: entry.open.open_id.clone(),
                }
            }
            _ => return Err(OpenCodeError::Protocol),
        };
        Ok(HarnessRecoveryResponse {
            schema_version: HARNESS_RECOVERY_SCHEMA_VERSION,
            request_id: request.request_id,
            kind,
        })
    }
}

fn validate_resume(open: &HarnessOpenRequest) -> Result<(), OpenCodeError> {
    let binding = open.resume.as_ref().ok_or(OpenCodeError::Unsupported)?;
    if !Path::new(&open.working_directory).is_absolute() {
        return Err(OpenCodeError::Configuration);
    }
    semver::Version::parse(&binding.native_version)
        .is_ok_and(|version| is_supported(&version))
        .then_some(())
        .ok_or(OpenCodeError::Unsupported)
}

/// Whether the process of `reaped` is gone by `deadline`.
pub fn wait_reaped(reaped: &AtomicBool, deadline: Instant) -> bool {
    while !reaped.load(Ordering::SeqCst) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}
