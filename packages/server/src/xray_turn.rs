//! Content-free turn diagnostics. Capture is observational, never execution authority.
//!
//! Callers must supply the originating context before crossing a task boundary. This
//! module deliberately owns neither a run registry nor a daemon-global capture hub.
use std::future::Future;
use std::time::Instant;

use bcode_xray::CaptureContext;

/// Construct model-turn diagnostics from immutable admitted turn metadata.
pub fn turn_context(
    state: &crate::ServerState,
    trigger_event: &bcode_session_models::SessionEvent,
) -> CaptureContext {
    state.xray.context(bcode_xray_models::XrayCorrelation {
        session_id: trigger_event.session_id.to_string(),
        turn_id: Some(crate::execution_turn_id(trigger_event)),
        ..Default::default()
    })
}

/// Explicitly carry the originating context into a future, including a spawned future.
pub fn scope<F: Future>(
    context: Option<CaptureContext>,
    future: F,
) -> impl Future<Output = F::Output> {
    // Allocate before constructing the scoped future so every caller stores only a
    // pointer, not a second inline copy of the entire scoped future.
    let future = Box::pin(future);
    async move {
        match context {
            Some(context) => context.scope(future).await,
            None => future.await,
        }
    }
}

/// A bounded producer-side boundary. Dropping it never claims cancellation or success.
///
/// The engine owns nonblocking queue admission, observer filtering and gap accounting.
/// Only fixed operation/outcome names and opaque identities enter this producer.
pub struct Boundary {
    context: Option<CaptureContext>,
    operation: &'static str,
    identity: uuid::Uuid,
    started: Instant,
    finished: bool,
}

impl Boundary {
    #[must_use]
    pub fn new(context: Option<CaptureContext>, operation: &'static str) -> Self {
        let boundary = Self {
            context,
            operation,
            identity: uuid::Uuid::new_v4(),
            started: Instant::now(),
            finished: false,
        };
        boundary.emit("started", "pending");
        boundary
    }

    pub fn finish(mut self, outcome: &'static str) {
        self.finished = true;
        self.emit("finished", outcome);
    }

    fn emit(&self, phase: &'static str, outcome: &'static str) {
        if let Some(context) = self
            .context
            .as_ref()
            .filter(|context| context.capture_active())
        {
            // This producer owns the complete content-free record: generated UUID,
            // static phase/outcome labels and elapsed time, with no payload locations.
            context.emit_with_capture(
                "turn",
                self.operation,
                serde_json::json!({
                    "boundary_id": self.identity.to_string(),
                    "phase": phase,
                    "outcome": outcome,
                    "elapsed_ms": u64::try_from(self.started.elapsed().as_millis())
                        .unwrap_or(u64::MAX),
                }),
                false,
                Some(bcode_xray_models::XrayCaptureAttachments::new(Vec::new())),
            );
        }
    }
}

impl Drop for Boundary {
    fn drop(&mut self) {
        if !self.finished {
            self.emit("finished", "unfinished");
        }
    }
}

/// Emit only a normalized domain fact, never receipt content or arbitrary errors.
pub fn fact(context: Option<&CaptureContext>, name: &str, outcome: &'static str) {
    if let Some(context) = context.filter(|context| context.capture_active()) {
        // Only a normalized static outcome is data; no receipt/error body is copied.
        context.emit_with_capture(
            "turn",
            name,
            serde_json::json!({ "outcome": outcome }),
            false,
            Some(bcode_xray_models::XrayCaptureAttachments::new(Vec::new())),
        );
    }
}
