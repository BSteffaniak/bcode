//! WASM entrypoint. The JS owner must serialize calls and await presentation.
use std::{
    cell::{RefCell, RefMut},
    rc::Rc,
};
use wasm_bindgen::prelude::*;

use bmux_tui::damage::Damage;
use bmux_web_renderer::CanvasRenderer;

use crate::SessionSurface;
use crate::bindings::CapturedKeys;
use crate::input_context::{InputContext, InputOwner};

/// One browser-local session. Async rendering takes ownership of the surface,
/// so reentrant calls fail closed rather than borrowing mutable state over await.
#[wasm_bindgen]
pub struct BrowserSession {
    surface: Rc<RefCell<Option<SessionSurface>>>,
    canvas: Rc<RefCell<Option<CanvasRenderer>>>,
    /// Kept beside the surface: the browser asks for it at any time, a presentation included.
    captured: CapturedKeys,
    disposed: bool,
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = error)]
    fn report_panic(message: &str);
}

fn error(message: &str) -> JsValue {
    JsValue::from_str(message)
}

#[wasm_bindgen]
impl BrowserSession {
    /// Bind to an explicitly supplied session and existing canvas.
    ///
    /// # Errors
    /// Rejects invalid identities, cell budgets, metrics or missing Canvas.
    #[wasm_bindgen(constructor)]
    pub fn new(
        session: String,
        canvas_id: &str,
        width: u16,
        height: u16,
        cell_width: f64,
        cell_height: f64,
    ) -> Result<Self, JsValue> {
        std::panic::set_hook(Box::new(|info| {
            report_panic(&info.to_string());
        }));
        Ok(Self {
            surface: Rc::new(RefCell::new(Some(
                SessionSurface::new(session, width, height).map_err(error)?,
            ))),
            canvas: Rc::new(RefCell::new(Some(CanvasRenderer::new(
                canvas_id,
                cell_width,
                cell_height,
            )?))),
            captured: CapturedKeys::default(),
            disposed: false,
        })
    }

    /// Accept the original response bytes as UTF-8; JS must not parse/reencode u64s.
    ///
    /// # Errors
    /// Rejects disposed/busy state or invalid/stale semantic observations.
    pub fn accept_snapshot(&mut self, json: &str) -> Result<bool, JsValue> {
        let (accepted, captured) = {
            let mut surface = self.surface()?;
            let accepted = surface.accept_snapshot(json).map_err(error);
            (accepted, surface.captured_keys())
        };
        self.captured = captured;
        accepted
    }

    /// Revision of the installed presentation policy, named in snapshot requests so an
    /// unchanged policy is omitted; `None` before one is installed.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn policy_revision(&mut self) -> Result<Option<String>, JsValue> {
        Ok(self.surface()?.policy_revision().map(str::to_owned))
    }

    /// Body of the next live poll against the live route, carrying the resume cursor.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn live_request(&mut self) -> Result<String, JsValue> {
        self.surface()?.live_request().map_err(error)
    }

    /// Accept the original live batch bytes; true requests a redraw. A gap reloads the tail of
    /// a live window.
    ///
    /// # Errors
    /// Rejects disposed/busy state, error envelopes and malformed or unknown batches.
    pub fn accept_live(&mut self, json: &str) -> Result<bool, JsValue> {
        self.surface()?.accept_live(json).map_err(error)
    }

    /// Claim the next bounded history read the engine needs: `{"claim","route","body"}`.
    /// JS posts the opaque body to the route and answers with the response bytes.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn next_host_request(&mut self) -> Result<Option<String>, JsValue> {
        self.surface()?.next_host_request().map_err(error)
    }

    /// Answer one history claim with the original response bytes, typed error envelopes
    /// included (Rust retries other failures and degrades on `history_event_too_large`);
    /// true requests a redraw.
    ///
    /// # Errors
    /// Rejects disposed/busy state and claims that are not in flight.
    pub fn accept_history_page(&mut self, claim: &str, json: &str) -> Result<bool, JsValue> {
        self.surface()?
            .accept_history_page(claim, json)
            .map_err(error)
    }

    /// Release one history claim after a transport failure; Rust schedules the retry.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn fail_history_page(&mut self, claim: &str) -> Result<(), JsValue> {
        self.surface()?.fail_history_page(claim);
        Ok(())
    }

    /// Milliseconds until `advance` and a redraw are due; `undefined` when idle.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn next_deadline(&mut self) -> Result<Option<f64>, JsValue> {
        Ok(self.surface()?.next_deadline_ms())
    }

    /// Fire due transcript timers; true requests a redraw.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn advance(&mut self) -> Result<bool, JsValue> {
        Ok(self.surface()?.advance())
    }

    /// Monotonic milliseconds from the platform clock, before the next input. Multi-tap
    /// bindings never activate until a time is supplied.
    ///
    /// # Errors
    /// Rejects disposed/busy state and negative, non-finite or too large times.
    pub fn set_event_time(&mut self, millis: f64) -> Result<(), JsValue> {
        if !millis.is_finite() || millis < 0.0 || millis > 9_007_199_254_740_991.0 {
            return Err(error("invalid monotonic event time"));
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        self.surface()?.set_event_time(millis as u64);
        Ok(())
    }

    /// A normalized BMUX bridge event. Pointer coordinates are cell coordinates. `context` is
    /// what `input_context` returned for the frame shown when the event was made. True requests
    /// a submit.
    ///
    /// # Errors
    /// Rejects disposed/busy state or malformed/oversized browser input.
    pub fn input(&mut self, json: &str, context: Option<String>) -> Result<bool, JsValue> {
        let mut surface = self.surface()?;
        match context {
            Some(context) => surface.input_from(json, &context),
            None => surface.input(json),
        }
        .map_err(error)
    }

    /// Remove the editable `selection` of the frame that `context` belongs to.
    ///
    /// # Errors
    /// Rejects disposed/busy state or malformed contexts.
    pub fn delete_selection(&mut self, context: &str) -> Result<(), JsValue> {
        self.surface()?.delete_selection(context).map_err(error)
    }

    /// What owns the input in the last committed frame, opaque to JS.
    ///
    /// # Errors
    /// Rejects disposed/busy state or serialization failure.
    pub fn input_context(&mut self) -> Result<String, JsValue> {
        self.surface()?.input_context().map_err(error)
    }

    /// Whether a bridge key event belongs to a supported command while `context` is shown, and
    /// is to be taken from the browser. Works during a presentation.
    #[must_use]
    pub fn captures_key(&self, json: &str, context: Option<String>) -> bool {
        let owner = context
            .and_then(|context| InputContext::parse(&context).ok())
            .map_or(InputOwner::Composer, |context| context.owner);
        self.captured.captures_event(json, &owner)
    }

    /// What the reader selected in the last committed frame, as `{"text","editable"}`.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn selection(&mut self) -> Result<Option<String>, JsValue> {
        Ok(self.surface()?.selection())
    }

    /// Drain bounded semantic host work after input; never executes platform work.
    ///
    /// # Errors
    /// Rejects disposed/busy state or serialization failure.
    pub fn take_intents(&mut self) -> Result<String, JsValue> {
        self.surface()?.take_intents().map_err(error)
    }

    /// Accessible metadata from the last successfully committed BMUX scene. Its text is
    /// withheld while any policy style is `hidden`.
    ///
    /// # Errors
    /// Rejects disposed/busy state or serialization failure.
    pub fn accessibility(&mut self) -> Result<String, JsValue> {
        self.surface()?.accessibility().map_err(error)
    }

    /// Resize cells and physical pixel metrics after the previous render settles.
    ///
    /// # Errors
    /// Rejects disposed/busy state, invalid metrics or excessive cell budgets.
    pub fn resize(
        &mut self,
        width: u16,
        height: u16,
        cell_width: f64,
        cell_height: f64,
        font: String,
        baseline: f64,
    ) -> Result<(), JsValue> {
        if self.disposed {
            return Err(error("surface disposed"));
        }
        self.canvas
            .borrow_mut()
            .as_mut()
            .ok_or_else(|| error("presentation in progress"))?
            .set_metrics(cell_width, cell_height, font, baseline)?;
        self.surface()?.resize(width, height).map_err(error)
    }

    /// Paint actual BMUX components directly to Canvas, without frame decoding.
    ///
    /// Returns a promise that resolves to `false` when the frame was unchanged.
    ///
    /// # Errors
    /// Rejects disposed/busy state; the promise rejects on presentation limits or Canvas
    /// output failure.
    pub fn present(&mut self) -> Result<JsValue, JsValue> {
        if self.disposed {
            return Err(error("surface disposed"));
        }
        let surface = self
            .surface
            .borrow_mut()
            .take()
            .ok_or_else(|| error("presentation in progress"))?;
        let Some(canvas) = self.canvas.borrow_mut().take() else {
            self.surface.borrow_mut().replace(surface);
            return Err(error("presentation in progress"));
        };
        let surface_slot = Rc::clone(&self.surface);
        let canvas_slot = Rc::clone(&self.canvas);
        // Return an owned future: no wasm-bindgen exported-object borrow crosses
        // await. Reentrant calls see empty slots and fail closed until restoration.
        Ok(wasm_bindgen_futures::future_to_promise(async move {
            let mut surface = surface;
            let mut canvas = canvas;
            let checkpoint = surface.stage_question();
            surface.prepare();
            let inner = &mut surface.inner;
            let result = surface
                .local
                .present_canvas(&mut canvas, Damage::Full, |cx| inner.paint(cx))
                .await;
            surface.settle_question(&result, checkpoint);
            surface_slot.borrow_mut().replace(surface);
            canvas_slot.borrow_mut().replace(canvas);
            result.map(JsValue::from)
        })
        .into())
    }

    /// Capture a submission identity generated once by browser crypto.randomUUID.
    /// If an operation remains unresolved, returns its exact original payload.
    ///
    /// # Errors
    /// Rejects disposed/busy state, invalid identity, a missing observation, empty or oversized
    /// drafts and incomplete `/native` commands.
    pub fn prepare_submission(&mut self, identity: String) -> Result<String, JsValue> {
        self.surface()?.prepare_submission(identity).map_err(error)
    }

    /// Read the real BMUX editor source for host accessibility and diagnostics.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn draft(&mut self) -> Result<String, JsValue> {
        Ok(self.surface()?.draft().to_owned())
    }

    /// Configure bounded explicit browser application key overrides, in the form
    /// [`SessionSurface::configure_bindings`] describes.
    ///
    /// # Errors
    /// Rejects disposed/busy state or malformed configuration.
    pub fn configure_bindings(&mut self, json: &str) -> Result<(), JsValue> {
        let captured = {
            let mut surface = self.surface()?;
            surface.configure_bindings(json).map_err(error)?;
            surface.captured_keys()
        };
        self.captured = captured;
        Ok(())
    }

    /// Take an explicitly requested canonical source clipboard payload.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn take_clipboard(&mut self) -> Result<Option<String>, JsValue> {
        Ok(self.surface()?.take_clipboard())
    }

    /// Whether this retained input requires non-mutating backend preparation.
    /// # Errors
    /// Rejects disposed or busy state.
    pub fn submission_needs_preparation(&mut self) -> Result<bool, JsValue> {
        Ok(self.surface()?.inner.semantic.needs_preparation())
    }

    /// Capture the managed target before any send and preserve it for exact retries.
    /// This rewrites the retained payload, so send what `retry_submission` returns afterwards.
    /// Returns `false` when the message cannot be sent, such as one that turned out too long: it
    /// is a draft again then, and an intent tells the user.
    /// # Errors
    /// Rejects disposed/busy state and unexpected, mismatched or malformed preparation.
    pub fn accept_submission_preparation(&mut self, json: &str) -> Result<bool, JsValue> {
        self.surface()?.accept_preparation(json).map_err(error)
    }

    /// The backend refused the preparation with this error code. Returns `true` when that is
    /// final: the message is a draft again then, and an intent tells the user.
    /// # Errors
    /// Rejects disposed/busy state and a missing or already prepared submission.
    pub fn refuse_submission_preparation(&mut self, code: &str) -> Result<bool, JsValue> {
        self.surface()?.refuse_preparation(code).map_err(error)
    }

    /// Whether the draft can be sent now. One that is too long is refused with an intent.
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn admit_submission(&mut self) -> Result<bool, JsValue> {
        Ok(self.surface()?.admit_submission())
    }

    /// Take the draft of the prepared submission out of the composer.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn detach_draft(&mut self) -> Result<(), JsValue> {
        self.surface()?.detach_draft();
        Ok(())
    }

    /// Return the detached draft after its submission failed, unless a next one was begun.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn restore_draft(&mut self) -> Result<(), JsValue> {
        self.surface()?.restore_draft();
        Ok(())
    }

    /// Exact retry payload, never a regenerated identity.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn retry_submission(&mut self) -> Result<Option<String>, JsValue> {
        Ok(self.surface()?.inner.semantic.retry_submission())
    }

    /// Clear only the draft corresponding to a verified durable receipt. Returns `false` when the
    /// message certainly was not taken: it is a draft again then, and an intent tells the user.
    ///
    /// # Errors
    /// Rejects disposed/busy state, malformed responses or unmatched receipts.
    pub fn settle_submission(&mut self, json: &str) -> Result<bool, JsValue> {
        self.surface()?.settle_submission(json).map_err(error)
    }

    /// Page frames to place over the canvas after the last presentation (JSON array of
    /// `{key, source, x, y, width, height, clipped_top, rows, title, streaming, predecessor?}`
    /// in cells).
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn page_overlays(&mut self) -> Result<String, JsValue> {
        Ok(self.surface()?.page_overlays())
    }

    /// The sandboxed document of a page frame; `None` when its block changed, or a complete
    /// (not streaming) page has no HTML or its libraries are not all loaded.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn page_document(&mut self, key: &str, source: &str) -> Result<Option<String>, JsValue> {
        Ok(self.surface()?.page_document(key, source))
    }

    /// The page written so far to post to a streaming page frame; `None` when its block
    /// changed.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn page_stream_html(&mut self, key: &str, source: &str) -> Result<Option<String>, JsValue> {
        Ok(self.surface()?.page_stream_html(key, source))
    }

    /// The next bounded artifact request for a page frame's libraries; `None` once they are
    /// loaded or when its block changed.
    ///
    /// # Errors
    /// Rejects disposed/busy state and a missing observation.
    pub fn page_library_request(
        &mut self,
        key: &str,
        source: &str,
    ) -> Result<Option<String>, JsValue> {
        self.surface()?
            .page_library_request(key, source)
            .map_err(error)
    }

    /// Accept one library range (the artifact route's response) of a page frame.
    ///
    /// # Errors
    /// Rejects disposed/busy state, stale frames and ranges that do not verify.
    pub fn accept_page_library(
        &mut self,
        key: &str,
        source: &str,
        json: &str,
    ) -> Result<(), JsValue> {
        self.surface()?
            .accept_page_library(key, source, json)
            .map_err(error)
    }

    /// A page frame's measured height in rows; returns whether the transcript must be
    /// presented again.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn accept_page_rows(
        &mut self,
        key: &str,
        source: &str,
        rows: u32,
    ) -> Result<bool, JsValue> {
        Ok(self.surface()?.accept_page_rows(key, source, rows))
    }

    /// The text of the message a page frame proposes with its `bcode.send` payload, or `None`
    /// when the frame is stale.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn page_message(
        &mut self,
        key: &str,
        source: &str,
        payload: &str,
    ) -> Result<Option<String>, JsValue> {
        Ok(self.surface()?.page_message(key, source, payload))
    }

    /// Put `text` into the empty composer, without submitting it; `false` when a draft is there.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn fill_composer(&mut self, text: &str) -> Result<bool, JsValue> {
        Ok(self.surface()?.fill_composer(text))
    }

    /// Prepare a canonical artifact image, retaining only an async generation token.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn prepare_image(&mut self, item_id: &str, reference: &str) -> Result<bool, JsValue> {
        Ok(self.surface()?.prepare_image(item_id, reference))
    }

    /// Admit decoded RGBA pixels (at most 2048 a side and 4 MiB) through shared generation
    /// checks.
    ///
    /// # Errors
    /// Rejects disposed/busy state; stale or invalid pixels return false.
    pub fn accept_image(
        &mut self,
        bytes: Vec<u8>,
        width: u32,
        height: u32,
    ) -> Result<bool, JsValue> {
        Ok(self.surface()?.accept_image(bytes, width, height))
    }

    /// The next card to ask the web process for: `{"claim","request_json"}`.
    /// JS transports the opaque `request_json` only.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn next_card(&mut self, now_ms: u64) -> Result<Option<String>, JsValue> {
        Ok(self.surface()?.next_card(now_ms))
    }

    /// The card request brought no answer; returns the milliseconds after which to look for the
    /// next one, if it is to be made again.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn fail_card(&mut self, claim: &str, now_ms: u64) -> Result<Option<u32>, JsValue> {
        Ok(self
            .surface()?
            .fail_card(claim, now_ms)
            .map(|pause| u32::try_from(pause).unwrap_or(u32::MAX)))
    }

    /// Take the original response bytes for one card request; true requests redraw.
    ///
    /// # Errors
    /// Rejects disposed/busy state, a claim that is not under way and a response that is no
    /// answer.
    pub fn accept_card(&mut self, claim: &str, json: &str, now_ms: u64) -> Result<bool, JsValue> {
        self.surface()?
            .accept_card(claim, json, now_ms)
            .map_err(error)
    }

    /// Claim one Rust-selected producer artifact page: `{"claim","request_json"}`.
    /// JS transports the opaque `request_json` only.
    ///
    /// # Errors
    /// Rejects disposed/busy state, unavailable observations and artifact request failures.
    pub fn next_visual_artifact(&mut self, now_ms: u64) -> Result<Option<String>, JsValue> {
        self.surface()?.next_visual_artifact(now_ms).map_err(error)
    }

    /// Release an exact failed transport claim; bounded retry is scheduled by Rust.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn fail_visual_artifact(&mut self, claim: &str, now_ms: u64) -> Result<(), JsValue> {
        self.surface()?.fail_visual_artifact(claim, now_ms);
        Ok(())
    }

    /// Accept the original response bytes for one live claim; true requests redraw.
    ///
    /// # Errors
    /// Rejects disposed/busy state, expired/foreign claims, stale geometry and invalid range
    /// metadata.
    pub fn accept_visual_artifact_claim(
        &mut self,
        claim: &str,
        json: &str,
        now_ms: u64,
    ) -> Result<bool, JsValue> {
        self.surface()?
            .accept_visual_artifact_claim(claim, json, now_ms)
            .map_err(error)
    }

    /// Prepare an observation-fenced producer visual range through the narrow artifact port.
    ///
    /// # Errors
    /// Rejects disposed/busy state, stale references and ranges that are empty or over 64 KiB.
    pub fn prepare_visual_artifact(
        &mut self,
        item_id: &str,
        reference_key: &str,
        offset: u64,
        length: u32,
    ) -> Result<String, JsValue> {
        self.surface()?
            .prepare_visual_artifact(item_id, reference_key, offset, length)
            .map_err(error)
    }

    /// Accept exact canonical range bytes into the registered producer implementation.
    ///
    /// # Errors
    /// Rejects disposed/busy state, stale identities, resize/config changes and malformed
    /// ranges.
    pub fn accept_visual_artifact(&mut self, json: &str) -> Result<bool, JsValue> {
        self.surface()?.accept_visual_artifact(json).map_err(error)
    }

    /// Prepare a bounded canonical artifact range from an accepted semantic reference.
    ///
    /// # Errors
    /// Rejects disposed, stale or unsupported artifact references and invalid bounds (an empty
    /// range, one over 128 KiB or an offset past the end).
    pub fn prepare_artifact(
        &mut self,
        item_id: &str,
        reference_key: &str,
        offset: u64,
        length: u32,
    ) -> Result<String, JsValue> {
        self.surface()?
            .prepare_artifact(item_id, reference_key, offset, length)
            .map_err(error)
    }

    /// Validate one explicit pending control against accepted application state.
    ///
    /// # Errors
    /// Rejects disposed/busy state, a missing observation, stale identities, unsupported
    /// actions and oversized payloads.
    pub fn prepare_control(&mut self, json: &str) -> Result<String, JsValue> {
        self.surface()?
            .inner
            .semantic
            .prepare_control(json)
            .map_err(error)
    }

    /// Acknowledge a refreshed unknown control without replaying it.
    ///
    /// # Errors
    /// Rejects disposed or busy presentation state.
    pub fn acknowledge_control(&mut self) -> Result<(), JsValue> {
        self.surface()?.acknowledge_control();
        Ok(())
    }

    /// Verify the outcome matches the exact control sent by this host.
    ///
    /// # Errors
    /// Rejects disposed/busy state and malformed or unrelated responses; does not automatically
    /// retry.
    pub fn accept_control(&mut self, action: &str, response: &str) -> Result<(), JsValue> {
        self.surface()?
            .inner
            .semantic
            .accept_control(action, response)
            .map_err(error)
    }

    /// Export only bounded caller-owned draft/selection and unresolved action state.
    ///
    /// # Errors
    /// Rejects disposed/busy state or oversized recovery.
    pub fn export_recovery(&mut self) -> Result<String, JsValue> {
        self.surface()?.export_recovery().map_err(error)
    }

    /// Restore into a fresh surface without observations or interaction geometry.
    ///
    /// # Errors
    /// Rejects disposed/busy state or invalid recovery.
    pub fn restore_recovery(&mut self, json: &str) -> Result<(), JsValue> {
        self.surface()?.restore_recovery(json).map_err(error)
    }

    /// Cancel browser capture before focus loss or disposal.
    ///
    /// # Errors
    /// Rejects disposed/busy state.
    pub fn cancel_pointer(&mut self) -> Result<(), JsValue> {
        self.surface()?.cancel_pointer();
        Ok(())
    }

    /// Call after queued presentation settles; JS must abort fetches and remove
    /// bridge listeners first. This releases retained plugin/semantic snapshots.
    ///
    /// # Errors
    /// Rejects disposal while a presentation is in progress.
    pub fn dispose(&mut self) -> Result<(), JsValue> {
        if self.disposed {
            return Ok(());
        }
        self.surface()?.cancel_pointer();
        self.surface.borrow_mut().take();
        self.canvas.borrow_mut().take();
        self.disposed = true;
        Ok(())
    }
}

impl BrowserSession {
    fn surface(&mut self) -> Result<RefMut<'_, SessionSurface>, JsValue> {
        if self.disposed {
            return Err(error("surface disposed"));
        }
        RefMut::filter_map(self.surface.borrow_mut(), Option::as_mut)
            .map_err(|_| error("presentation in progress"))
    }
}
