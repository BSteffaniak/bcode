//! Optional `harness-recovery/v1` evidence: exact resume preflight and physical
//! transport release. Never reconstructs release from a Close acknowledgement alone and never
//! adopts a most-recent or unrelated native session.
use crate::transport::{AcpError, Clock};
use crate::{AntigravityHarness, PLUGIN_ID, config::Config};
use bcode_harness_models::{
    HARNESS_RECOVERY_SCHEMA_VERSION, HarnessControlRequest, HarnessInstance, HarnessOpenRequest,
    HarnessRecoveryRequest, HarnessRecoveryRequestKind, HarnessRecoveryResponse,
    HarnessRecoveryResponseKind, HarnessSessionTarget,
};
use bcode_plugin_sdk::NativeServiceContext;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Bounded wait for the supervisor to reap a just-released native process.
pub const REAP_WAIT: Duration = Duration::from_secs(3);

impl AntigravityHarness {
    pub(crate) fn recovery_evidence(
        &self,
        operation: &str,
        request: HarnessRecoveryRequest,
        context: &NativeServiceContext,
    ) -> Result<HarnessRecoveryResponse, AcpError> {
        if request.validate().is_err() || request.instance.plugin_id != PLUGIN_ID {
            return Err(AcpError::Protocol);
        }
        let configuration = Config::from_context(context)?;
        configuration.validate_instance(&request.instance)?;
        let kind = match request.kind {
            HarnessRecoveryRequestKind::PrepareResume { request: open } => {
                if operation != "prepare_resume" {
                    return Err(AcpError::Protocol);
                }
                let expected = configuration
                    .instances
                    .get(&request.instance.instance_id)
                    .map(|selected| selected.exact_version.as_str());
                validate_resume(&request.instance, &open, expected)?;
                HarnessRecoveryResponseKind::ResumeValidated { request: open }
            }
            HarnessRecoveryRequestKind::ReleaseTransport { request: control } => {
                if operation != "release_transport" {
                    return Err(AcpError::Protocol);
                }
                let HarnessSessionTarget::Confirmed { session: binding } = &control.target else {
                    return Err(AcpError::Unsupported);
                };
                // Gather evidence under the lock; the bounded reap wait runs without it.
                let (released, reap_id) = self
                    .state
                    .lock()
                    .map_err(|_| AcpError::Uncertain)
                    .and_then(|state| {
                        let owner = state
                            .owners
                            .get(&binding.session_id)
                            .ok_or(AcpError::Uncertain)?;
                        if owner.instance != request.instance || owner.session.is_some() {
                            return Err(AcpError::Uncertain);
                        }
                        Ok((owner.released.clone(), owner.open.open_id.clone()))
                    })?;
                validate_release(released, &control, &self.clock)?;
                HarnessRecoveryResponseKind::TransportReleased {
                    target: control.target,
                    mutation_id: control.mutation_id,
                    reap_id,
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

fn validate_resume(
    instance: &HarnessInstance,
    open: &HarnessOpenRequest,
    expected_version: Option<&str>,
) -> Result<(), AcpError> {
    let Some(binding) = &open.resume else {
        return Err(AcpError::Unsupported);
    };
    binding.validate().map_err(|_| AcpError::Protocol)?;
    if binding.session_id != open.session_id
        || binding.instance_id != instance.instance_id
        || binding.generation != open.generation
        || !Path::new(&open.working_directory).is_absolute()
    {
        return Err(AcpError::Configuration);
    }
    if let Some(version) = expected_version
        && binding.native_version != version
    {
        return Err(AcpError::Unsupported);
    }
    Ok(())
}

fn validate_release(
    released: Option<(HarnessControlRequest, Arc<AtomicBool>)>,
    requested: &HarnessControlRequest,
    clock: &Clock,
) -> Result<(), AcpError> {
    let Some((close, reaped)) = released else {
        return Err(AcpError::Uncertain);
    };
    if close != *requested {
        return Err(AcpError::Uncertain);
    }
    let deadline = clock.now() + REAP_WAIT;
    if wait_reaped(&reaped, || clock.now() >= deadline) {
        Ok(())
    } else {
        Err(AcpError::Uncertain)
    }
}

/// Whether the supervisor reaped the process of `reaped` before the wait `expired`.
pub fn wait_reaped(reaped: &AtomicBool, expired: impl Fn() -> bool) -> bool {
    while !reaped.load(Ordering::SeqCst) {
        if expired() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_harness_models::{
        HARNESS_SCHEMA_VERSION, HarnessContractError, HarnessSessionBinding, MAX_HARNESS_WIRE_BYTES,
    };

    use crate::tests::instance;

    fn open() -> HarnessOpenRequest {
        HarnessOpenRequest {
            context: None,
            open_id: "resume-open".into(),
            session_id: "session".into(),
            generation: 2,
            working_directory: "/work".into(),
            resume: Some(HarnessSessionBinding {
                schema_version: HARNESS_SCHEMA_VERSION,
                session_id: "session".into(),
                instance_id: "antigravity".into(),
                native_session_id: "native".into(),
                native_version: "1.5.15".into(),
                generation: 2,
            }),
            parent_assistance: None,
            bridged_tools: Vec::new(),
        }
    }

    #[test]
    fn an_oversized_recovery_request_is_refused() {
        let context = NativeServiceContext {
            plugin_id: PLUGIN_ID.into(),
            request: bcode_plugin_sdk::ServiceRequest {
                interface_id: String::new(),
                operation: String::new(),
                payload: Vec::new(),
            },
            config: bcode_plugin_sdk::PluginConfigContext::default(),
            events: bcode_plugin_sdk::ServiceEventEmitter::default(),
            cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
            bridge: bcode_plugin_sdk::ServiceBridge::default(),
            host: bcode_plugin_sdk::InvocationHostPort::default(),
            transient_progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
        };
        let evidence = |working_directory: String| {
            let request = HarnessRecoveryRequest {
                schema_version: HARNESS_RECOVERY_SCHEMA_VERSION,
                request_id: "recovery".into(),
                instance: instance(),
                kind: HarnessRecoveryRequestKind::PrepareResume {
                    request: HarnessOpenRequest {
                        working_directory,
                        ..open()
                    },
                },
            };
            let bounds = request.validate();
            let answer = AntigravityHarness::default()
                .recovery_evidence("prepare_resume", request, &context)
                .map(|response| response.request_id);
            (bounds, answer)
        };
        assert_eq!(evidence("/work".into()), (Ok(()), Ok("recovery".into())));
        // The same request, over the contract's limit by its size alone.
        assert_eq!(
            evidence(format!("/{}", "w".repeat(MAX_HARNESS_WIRE_BYTES))),
            (
                Err(HarnessContractError::BoundsExceeded),
                Err(AcpError::Protocol)
            )
        );
    }
}
