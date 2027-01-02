//! Terminal-only author codec. Static and dynamic frontends use the same surface factories.
//! Scene data is exclusively BMUX's embedded plugin surface; product actions retain their owned
//! sum.

use super::{
    BoxedPluginTuiSurface, FocusedTextFieldEdit, FocusedTextFieldSnapshot, PluginTuiAction,
    PluginTuiEventResult, PluginTuiFocusedTextFieldEditResult, PluginTuiPresentationConfiguration,
    PluginTuiRegistry, PluginTuiRegistryFactory, PluginTuiSessionStatus,
    PluginTuiSurfaceOpenRequest, PluginTuiSurfaceUpdate, PluginTuiSurfaceUpdateSender,
    PluginTuiTextInputResolver, PluginTuiTheme, TokioPluginTuiHost,
};
use crate::composer::{ComposerActivation, ComposerDocument};
use crate::definition::{
    FRONTEND_ENDED, PluginCallContext, PluginCreateContext, PluginFuture, PluginResult,
    ProductComponentExtension,
};
use crate::keymap;
use bcode_session_models::SessionId;
use bmux_keyboard::KeyStroke;
use bmux_plugin::surface::embedded::{EmbeddedSurface, EmbeddedSurfaceLimits};
use bmux_plugin_sdk::PluginCommandError;
use bmux_text_edit::{TextEditCommand, TextMotion};
use bmux_tui::{damage::Damage, presentation::PresentationState};
use bmux_tui::{event::Event, geometry::Rect};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::mpsc;

mod codec;
mod scene;
mod visual;

pub use visual::visual;
pub use visual::{
    ContentPositions, RenderedVisual, VisualEvent, VisualEventOutcome, VisualRequest,
    VisualViewport,
};

/// Optional correlated response settlement; does not alter `tui-frontend` encoding.
pub mod settlement;
mod settlement_dispatch;

#[cfg(test)]
mod tests;

/// The terminal surface operation contract generated from `bpdl/tui-frontend.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/tui_frontend.rs"));
}

/// Interface identity, operations and endpoints of `tui-frontend/v11`.
pub use bpdl::tui_frontend as contract;

/// Independently negotiated terminal surface operation contract, `tui-frontend/v11`
/// ([`contract`]).
///
/// A component extension call carries the generated client's invocation of one operation
/// ([`Request::call`]); its answer is that operation's response frame ([`Response::frame`]).
/// [`Request`] and [`Response`] are the routing types on each side. Producer and consumer
/// share this codec.
/// Deferred edits use one in-flight edit per resource and `EditStatus` polling;
/// peers lacking that operation reject it rather than replaying an admitted edit.
/// Unknown edit outcomes remain explicitly unsettled and never authorize fallback.
///
/// Version 3 adds [`Response::Stale`]: input naming a superseded revision is
/// reported as not applied, distinctly from handled input, so the host can
/// re-deliver it against the current revision. Version 2 silently consumed such
/// input and is not accepted.
///
/// Version 4 carries each projection as a BMUX embedded plugin surface
/// (`bmux.surface.embedded.v1`) instead of the removed portable presentation.
///
/// Version 5 adds page surfaces: a [`Projection`] may carry the page its surface mounts
/// ([`super::PluginTuiPageSurface`]), which hosts render natively, keeping the projected
/// scene as the renderer-neutral fallback; [`Request::PageMessage`] delivers what the page
/// sends. Every version 4 operation keeps its meaning; a projection without a page is a
/// version 4 projection. Producers and consumers share this codec, so version 4 peers are
/// not accepted (the contract identity names the version).
///
/// Version 6 carries BMUX terminal input, the resolved [`Bindings`] and an input's event
/// outcome as declared types (BMUX's terminal input contract, `bmux.tui_input`, imported
/// into the schema) instead of JSON. Every version 5 operation keeps its meaning; version 5
/// peers are not accepted.
///
/// Version 7 answers [`Request::DrainText`] with messages for the user beside the text
/// ([`Response::Text`]). A command that refuses is answered as run, and its reason is such a
/// message: hosts must not replay a failed operation, so they stop at one. Version 6 peers
/// are not accepted.
///
/// Version 8 adds [`Request::ReportStatus`], the status reporter of a registry
/// ([`PluginTuiRegistry::register_status_reporter`]), and [`Request::ActivateComposer`], its
/// composer contributors ([`PluginTuiRegistry::register_composer_contributor`]), and
/// [`Request::OpenInteraction`], the surfaces that present a durable interaction
/// ([`PluginTuiRegistry::register_canonical_interactive_surface`]). What a registry has is known from its
/// [`Descriptor`] alone, so this is a version of the contract and not one beside it. Version 7
/// peers are not accepted.
///
/// Version 9 adds [`Request::RenderVisual`], the visual adapters of a registry
/// ([`PluginTuiRegistry::register_visual_adapter`]). Its answer is everything an adapter shows
/// for one payload, so rows, correspondence, header and sections never come from different
/// states. [`Request::VisualArtifact`], [`Request::VisualEvent`] and [`Request::VisualViewport`]
/// are what an adapter gets besides payloads. Version 8 peers are not accepted.
///
/// Version 10 sends the cells of a projected scene as runs of one style. Before, each cell was
/// sent with its whole style, and the scene of a large terminal did not fit one answer. Version 9
/// peers are not accepted.
pub const TUI_FRONTEND_CONTRACT: &str = contract::INTERFACE_ID_STR;
/// Registered version of the terminal surface operation contract.
pub const TUI_FRONTEND_VERSION: u32 = 10;
/// Owner named by the plugin surfaces a frontend projects. Hosts scope every
/// identity to the activation they trust, never to this producer-supplied name.
const FRONTEND_SURFACE_OWNER: &str = "bcode.frontend";
const MAX_SURFACES: usize = 128;
/// Bounds of the messages of one drain; the oldest and longer rests are left out.
const MAX_MESSAGES: usize = 32;
const MAX_MESSAGE_BYTES: usize = 1024;
/// Most bytes of a status report and of the one for leaving. A longer one is refused: cut, it
/// would end within a control sequence.
pub const MAX_STATUS_REPORT_BYTES: usize = 64 * 1024;
const MAX_BYTES: usize = crate::MAX_SERVICE_RESPONSE_BYTES;

/// One configured keymap lookup, including an explicit unbound override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub scope: String,
    pub stroke: KeyStroke,
    pub action: Option<String>,
    pub overridden: bool,
}

/// Renderer-local host intent resolved before delivery, never inferred by the producer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bindings {
    /// Scope, action ID and bound keys of each action.
    pub labels: Vec<(String, String, Vec<String>)>,
    pub actions: Vec<Binding>,
    pub edit: Option<TextEditCommand>,
    pub selection: Option<TextMotion>,
    pub submits: bool,
}
impl PluginTuiTextInputResolver for Bindings {
    fn action(&self, scope: &str, stroke: KeyStroke) -> Option<String> {
        self.actions
            .iter()
            .find(|binding| binding.scope == scope && binding.stroke == stroke)
            .and_then(|binding| binding.action.clone())
    }
    fn is_overridden(&self, scope: &str, stroke: KeyStroke) -> bool {
        self.actions
            .iter()
            .any(|binding| binding.scope == scope && binding.stroke == stroke && binding.overridden)
    }
    fn keys(&self, scope: &str, action: &str) -> Vec<String> {
        self.labels
            .iter()
            .find(|(owner, id, _)| owner == scope && id == action)
            .map_or_else(Vec::new, |(_, _, keys)| keys.clone())
    }
    fn edit_command(&self, _: KeyStroke) -> Option<TextEditCommand> {
        self.edit.clone()
    }
    fn selection_motion(&self, _: KeyStroke) -> Option<TextMotion> {
        self.selection
    }
    fn submits(&self, _: KeyStroke) -> bool {
        self.submits
    }
}

/// Author registry declaration. No executable pointers or native layout cross the wire.
#[derive(Debug, Clone)]
pub struct Descriptor {
    pub surfaces: Vec<String>,
    /// The interaction kinds that surfaces present durably, by surface kind.
    pub interactions: BTreeMap<String, String>,
    pub commands: Vec<String>,
    pub actions: Vec<keymap::KeymapAction>,
    /// Whether the registry has a status reporter.
    pub reports_status: bool,
    /// Activation kinds of the registry's composer contributors.
    pub composer: Vec<String>,
    /// The registry's visual adapters by id, with the artifact references each of them takes.
    pub visuals: BTreeMap<String, Vec<super::PluginTuiArtifactReferences>>,
}

/// One renderer-owned viewport request. Source and destination geometry stay terminal-local.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewport {
    pub width: u16,
    pub height: u16,
    pub logical_row_offset: u16,
    pub theme: Option<PluginTuiTheme>,
}

/// Exact surface operations, each sent as its `tui-frontend/v11` operation. Resource handles
/// are activation-local, never credentials.
#[derive(Debug, Clone)]
pub enum Request {
    Describe,
    Open {
        kind: String,
        request: PluginTuiSurfaceOpenRequest,
    },
    Prepare {
        resource: uuid::Uuid,
        /// Boxed because the optional theme makes the viewport far larger than every
        /// other request.
        viewport: Box<Viewport>,
        bindings: Bindings,
    },
    Input {
        resource: uuid::Uuid,
        expected_revision: u64,
        event: Event,
        bindings: Bindings,
        focused: bool,
    },
    Update {
        resource: uuid::Uuid,
        update: PluginTuiSurfaceUpdate,
    },
    Edit {
        resource: uuid::Uuid,
        expected_revision: u64,
        /// Boxed for the same size reason as `Prepare::viewport`.
        edit: Box<FocusedTextFieldEdit>,
    },
    /// Poll the single admitted edit for this resource without replaying it.
    EditStatus {
        resource: uuid::Uuid,
    },
    NavigationFinished {
        resource: uuid::Uuid,
        session_id: SessionId,
        result: Result<(), String>,
    },
    Effects {
        resource: uuid::Uuid,
    },
    /// A message the surface's mounted page sent (version 5).
    PageMessage {
        resource: uuid::Uuid,
        message: super::PluginTuiPageMessage,
    },
    Close {
        resource: uuid::Uuid,
    },
    Configure {
        configuration: PluginTuiPresentationConfiguration,
    },
    Command {
        id: String,
    },
    DrainText,
    /// Report the shown session's status (version 8). Needs no turn among the operations of
    /// surfaces and commands.
    ReportStatus {
        status: PluginTuiSessionStatus,
    },
    /// Open the presentation of a durable interaction (version 8).
    OpenInteraction {
        kind: String,
        snapshot: serde_json::Value,
    },
    /// Show the state the host recorded for the interaction.
    ShowInteraction {
        resource: uuid::Uuid,
        snapshot: serde_json::Value,
    },
    /// Take the oldest input for the interaction.
    TakeInteractionInput {
        resource: uuid::Uuid,
    },
    /// Ask the composer contributors about one revision of the text (version 8). Needs no
    /// turn among the operations of surfaces and commands.
    ActivateComposer {
        document: Arc<ComposerDocument>,
    },
    /// Everything a visual adapter shows for one payload (version 9). Needs no turn among the
    /// operations of surfaces and commands.
    RenderVisual(Arc<VisualRequest>),
    /// Bytes of an artifact for a visual adapter, in order (version 9). Like the others about
    /// visuals, it needs no turn; a host sends all of them one after the other.
    VisualArtifact {
        adapter: String,
        chunk: Arc<super::PluginTuiArtifactChunk>,
    },
    /// Input for the content of a visual (version 9).
    VisualEvent(Arc<VisualEvent>),
    /// The space of a running invocation (version 9).
    VisualViewport(Arc<VisualViewport>),
}

/// Full scene and controller observations produced outside the receiving frame loop.
#[derive(Debug, Clone)]
pub struct Projection {
    pub action: PluginTuiAction,
    pub resource: uuid::Uuid,
    pub revision: u64,
    pub scene: EmbeddedSurface,
    pub logical_height: u16,
    pub focused_rows: Option<std::ops::Range<u16>>,
    pub field: Option<FocusedTextFieldSnapshot>,
    /// The page the surface mounts (version 5); `scene` stays its renderer-neutral fallback.
    pub page: Option<super::PluginTuiPageSurface>,
}

/// A surface operation's answer; [`Response::frame`] sends it as its operation's response.
/// `Applied` answers `prepare` when nothing changed, and every operation answering `unit`.
#[derive(Debug, Clone)]
pub enum Response {
    Descriptor(Descriptor),
    Opened {
        resource: uuid::Uuid,
        id: String,
        title: String,
    },
    Projection(Box<Projection>),
    Event(PluginTuiEventResult),
    Edit(PluginTuiFocusedTextFieldEditResult),
    Action(PluginTuiAction),
    /// What frontend commands produced.
    Text {
        /// Final literal text for the focused editor.
        text: Vec<String>,
        /// Safe messages for the user, at most 32 of 1 KiB each.
        messages: Vec<String>,
    },
    /// Terminal control sequences, at most [`MAX_STATUS_REPORT_BYTES`] each.
    StatusReport {
        /// Reports the status asked about.
        output: Vec<u8>,
        /// Reports that the session leaves the terminal, for whenever it does.
        leave: Vec<u8>,
    },
    /// The input that [`Request::TakeInteractionInput`] took.
    InteractionInput(Option<crate::interaction::InteractionInput>),
    /// The activations of a text by contributor kind. Hosts validate each against the text.
    ComposerActivations(BTreeMap<String, ComposerActivation>),
    /// What the visual adapter shows, if it shows such a payload.
    Visual(Option<Box<RenderedVisual>>),
    /// Whether the visual adapter took the bytes, or why they were wrong.
    VisualArtifact(Result<bool, String>),
    /// What the visual adapter made of input.
    VisualEvent(VisualEventOutcome),
    /// The input that tells the invocation of its space, if it needs any.
    VisualViewport(Option<Box<bcode_tool::ToolInvocationInput>>),
    EditStatus(Option<PluginTuiFocusedTextFieldEditResult>),
    Applied,
    /// Plain input named a revision the surface has already superseded. Nothing was
    /// applied; `revision` is the surface's current revision, which the host may name
    /// when re-delivering the same input. Fenced operations such as focused text field
    /// edits never use this outcome: they reject as stale instead.
    Stale {
        revision: u64,
    },
}

/// Typed host outcome when a surface's frontend is of no more use.
///
/// Hosts surface it as the `outcome` of a closing [`PluginTuiAction::Close`]. It is no answer
/// of the plugin: a host must not hand it to who waits for one. Once an input is lost, later
/// input would apply out of order, so the surface fails closed visibly instead of silently
/// dropping a keystroke.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum SurfaceFailure {
    /// The frontend stopped, or an operation of the surface failed.
    FrontendUnavailable,
    /// Stale input was re-delivered `attempts` times while the surface kept advancing.
    FrontendInputReplayExhausted {
        /// Re-deliveries attempted after the original delivery.
        attempts: u32,
        /// The surface revision reported by the final stale response.
        revision: u64,
    },
    /// More input arrived than the host's bounded per-surface backlog admits.
    FrontendInputBacklogExceeded {
        /// The backlog bound that was exceeded.
        capacity: usize,
    },
}

impl SurfaceFailure {
    /// The failure that the `outcome` of a closing action reports, if it does.
    #[must_use]
    pub fn from_outcome(outcome: Option<&serde_json::Value>) -> Option<Self> {
        Self::deserialize(outcome?).ok()
    }
}

struct Surface {
    implementation: BoxedPluginTuiSurface,
    host: TokioPluginTuiHost,
    redraw: mpsc::Receiver<()>,
    updates: PluginTuiSurfaceUpdateSender,
    scene: PresentationState,
    revision: u64,
    dirty: bool,
    viewport: Option<Viewport>,
    bindings: Option<Bindings>,
    edit_pending: bool,
}

impl Surface {
    fn deliver_update(&mut self, update: PluginTuiSurfaceUpdate) -> PluginResult<Response> {
        match self.updates.try_send(update) {
            // A surface that never attached its update stream (the trait
            // default drops it) declines updates; delivery is a no-op, exactly
            // as for the same surface linked statically.
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                return Err(failure("frontend update queue full; refresh required"));
            }
        }
        self.dirty = true;
        Ok(Response::Applied)
    }
}
/// Why a frontend that panicked with `payload` ended.
fn panic_reason(what: &str, payload: &(dyn std::any::Any + Send)) -> String {
    let message = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
    message.map_or_else(
        || format!("{what} panicked"),
        |message| format!("{what} panicked: {message}"),
    )
}

/// Leave out the oldest messages over the bound.
fn keep_latest(messages: &mut Vec<String>) {
    messages.drain(..messages.len().saturating_sub(MAX_MESSAGES));
}

/// What operations on surfaces and commands change, one operation at a time.
#[derive(Default)]
struct State {
    surfaces: BTreeMap<uuid::Uuid, Surface>,
    /// Reasons of refused commands, until the next drain.
    refusals: Vec<String>,
}

pub(super) struct AuthorTasks {
    handles: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    failed: AtomicBool,
    /// Why the first task that panicked did.
    panicked: std::sync::OnceLock<String>,
    closing: AtomicBool,
    context: Option<Arc<settlement::ResponseContext>>,
}
impl Default for AuthorTasks {
    fn default() -> Self {
        Self::new()
    }
}
impl AuthorTasks {
    const fn new() -> Self {
        Self {
            handles: std::sync::Mutex::new(Vec::new()),
            failed: AtomicBool::new(false),
            panicked: std::sync::OnceLock::new(),
            closing: AtomicBool::new(false),
            context: None,
        }
    }
    fn reap(&self) -> PluginResult<()> {
        let mut handles = self
            .handles
            .lock()
            .map_err(|_| failure("frontend tasks unavailable"))?;
        let mut outcomes = Vec::new();
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        let mut index = 0;
        while index < handles.len() {
            if handles[index].is_finished() {
                match std::future::Future::poll(std::pin::Pin::new(&mut handles[index]), &mut cx) {
                    std::task::Poll::Ready(outcome) => {
                        drop(handles.swap_remove(index));
                        outcomes.push(outcome);
                    }
                    std::task::Poll::Pending => {
                        index += 1;
                    }
                }
            } else {
                index += 1;
            }
        }
        drop(handles);
        if let Some(error) = outcomes.into_iter().find_map(Result::err) {
            if let Ok(payload) = error.try_into_panic() {
                let _ = self
                    .panicked
                    .set(panic_reason("a task of it", payload.as_ref()));
            }
            self.failed.store(true, Ordering::Release);
            return Err(failure("a task of the frontend panicked"));
        }
        Ok(())
    }
    /// Why the frontend cannot go on, if a task of it panicked or could not start.
    fn ended(&self) -> Option<String> {
        if self.reap().is_ok() && !self.failed.load(Ordering::Acquire) {
            return None;
        }
        let panicked = self.panicked.get().cloned();
        Some(panicked.unwrap_or_else(|| "a task of it could not start".to_owned()))
    }
    pub(super) fn spawn(&self, handle: &tokio::runtime::Handle, task: super::PluginTask) {
        if self.reap().is_err() || self.closing.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut handles) = self.handles.lock() else {
            self.failed.store(true, Ordering::Release);
            return;
        };
        if self.closing.load(Ordering::Acquire) || handles.len() >= 32 {
            self.failed.store(true, Ordering::Release);
            return;
        }
        let Ok(lineage) = self
            .context
            .as_ref()
            .map(settlement::ResponseContext::reserve_task)
            .transpose()
        else {
            self.failed.store(true, Ordering::Release);
            return;
        };
        handles.push(handle.spawn(async move {
            task.await;
            if let Some(lineage) = lineage {
                lineage.finish();
            }
        }));
    }
    pub(super) fn spawn_blocking(
        &self,
        handle: &tokio::runtime::Handle,
        task: Box<dyn FnOnce() + Send + 'static>,
    ) {
        if self.reap().is_err() || self.closing.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut handles) = self.handles.lock() else {
            self.failed.store(true, Ordering::Release);
            return;
        };
        if self.closing.load(Ordering::Acquire) || handles.len() >= 32 {
            self.failed.store(true, Ordering::Release);
            return;
        }
        // Track the blocking operation itself, not an abortable observer future.
        let Ok(lineage) = self
            .context
            .as_ref()
            .map(settlement::ResponseContext::reserve_task)
            .transpose()
        else {
            self.failed.store(true, Ordering::Release);
            return;
        };
        handles.push(handle.spawn_blocking(move || {
            task();
            if let Some(lineage) = lineage {
                lineage.finish();
            }
        }));
    }
    fn seal_joined_publication(&self) -> PluginResult<bool> {
        self.reap()?;
        let handles = self
            .handles
            .lock()
            .map_err(|_| failure("frontend tasks unavailable"))?;
        if !handles.is_empty() {
            return Ok(false);
        }
        // The same lock used for spawn admission fences the final empty observation.
        self.closing.store(true, Ordering::Release);
        if let Some(context) = &self.context {
            context.seal();
        }
        drop(handles);
        Ok(true)
    }

    pub(in crate::tui) fn settle(&self) -> PluginResult<()> {
        self.closing.store(true, Ordering::Release);
        self.reap()?;
        let handles = self
            .handles
            .lock()
            .map_err(|_| failure("frontend tasks unavailable"))?;
        let empty = handles.is_empty();
        drop(handles);
        if empty && !self.failed.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(failure(
                "frontend author work still settling; retry cleanup",
            ))
        }
    }
}

struct SettlementSession {
    session_id: uuid::Uuid,
    ledger: settlement::ResponseLedger,
    responses: BTreeMap<u64, SettlementWork>,
    callbacks: Arc<super::host::RetainedCallbacks>,
}
struct SettlementWork {
    context: Arc<settlement::ResponseContext>,
    tasks: Arc<AuthorTasks>,
    failed: bool,
    effects_required: bool,
    resource: Option<uuid::Uuid>,
    published_in: Option<settlement::ResponseId>,
}

/// An activation-owned adapter. Destruction waits for admitted work; no global registry state.
pub struct AuthorFrontend {
    context: PluginCreateContext,
    factory: PluginTuiRegistryFactory,
    /// The author registry, built by the first operation. Operations that need only it do not
    /// wait for the turn of `state`.
    registry: std::sync::Mutex<Option<Arc<PluginTuiRegistry>>>,
    /// Held for the whole of an operation, also while author work in it waits. Operations of
    /// independent surfaces and commands arrive at the same time and take turns, in order.
    state: tokio::sync::Mutex<State>,
    /// Counts the changes of what the visual adapters keep.
    visual_revision: AtomicU64,
    closed: AtomicBool,
    /// Why it cannot go on, once an operation panicked.
    panicked: std::sync::OnceLock<String>,
    executor: RetainedExecutor,
    tasks: Arc<AuthorTasks>,
    retained_session:
        std::sync::Mutex<Option<Arc<crate::definition::host_session::RetainedProductHostSession>>>,
    callbacks: std::sync::Mutex<Option<Arc<super::host::RetainedCallbacks>>>,
    recovery_session:
        std::sync::Mutex<Option<Arc<crate::definition::host_session::RetainedProductHostSession>>>,
    settlement: std::sync::Mutex<Option<SettlementSession>>,
    settlement_busy: AtomicBool,
}

/// The author executor, started by the first operation that needs it. A start that failed is
/// tried again by the next operation.
struct RetainedExecutor {
    /// Held while starting, so concurrent first operations start one executor.
    starting: std::sync::Mutex<()>,
    executor: std::sync::OnceLock<AuthorExecutor>,
    start: fn() -> Result<AuthorExecutor, String>,
}

impl RetainedExecutor {
    const fn starting_with(start: fn() -> Result<AuthorExecutor, String>) -> Self {
        Self {
            starting: std::sync::Mutex::new(()),
            executor: std::sync::OnceLock::new(),
            start,
        }
    }

    fn get(&self) -> Result<&AuthorExecutor, String> {
        if let Some(executor) = self.executor.get() {
            return Ok(executor);
        }
        let _starting = self
            .starting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(executor) = self.executor.get() {
            return Ok(executor);
        }
        let executor = (self.start)()?;
        Ok(self.executor.get_or_init(|| executor))
    }
}

/// The runtimes of this linked SDK image for author code, on one worker.
struct AuthorExecutor {
    context: crate::library_runtime::Context,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl AuthorExecutor {
    fn new() -> Result<Self, String> {
        let (ready, receive) = std::sync::mpsc::sync_channel(1);
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("bcode-frontend-author".to_owned())
            .spawn(move || {
                let mut builder = tokio::runtime::Builder::new_current_thread();
                builder.max_blocking_threads(1);
                match crate::library_runtime::LibraryRuntime::start(builder) {
                    Ok(runtime) => {
                        if ready.send(Ok(runtime.context())).is_ok() {
                            runtime.block_on(async {
                                let _ = stopped.await;
                            });
                        }
                    }
                    Err(_) => {
                        let _ = ready.send(Err("frontend author executor unavailable".to_owned()));
                    }
                }
            })
            .map_err(|_| "frontend author worker unavailable".to_owned())?;
        if let Ok(Ok(context)) = receive.recv() {
            Ok(Self {
                context,
                shutdown: Some(shutdown),
                worker: Some(worker),
            })
        } else {
            let _ = worker.join();
            Err("frontend author executor initialization failed".to_owned())
        }
    }
}
impl Drop for AuthorExecutor {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(worker) = self.worker.take() {
            // The worker owns runtime destruction, outside any caller runtime.
            // Joining keeps author code resident through executor shutdown.
            let _ = worker.join();
        }
    }
}

/// Attach this exact adapter to the frontend component's extension registrations.
/// Factory invocation is delayed until the admitted component runs in its host executor.
#[must_use]
pub fn extension(
    factory: PluginTuiRegistryFactory,
    context: PluginCreateContext,
) -> Arc<dyn ProductComponentExtension> {
    author(factory, context)
}

fn author(factory: PluginTuiRegistryFactory, context: PluginCreateContext) -> Arc<AuthorFrontend> {
    Arc::new(AuthorFrontend {
        factory,
        executor: RetainedExecutor::starting_with(AuthorExecutor::new),
        tasks: Arc::new(AuthorTasks::new()),
        retained_session: std::sync::Mutex::new(None),
        callbacks: std::sync::Mutex::new(None),
        recovery_session: std::sync::Mutex::new(None),
        settlement: std::sync::Mutex::new(None),
        settlement_busy: AtomicBool::new(false),
        registry: std::sync::Mutex::new(None),
        state: tokio::sync::Mutex::new(State::default()),
        visual_revision: AtomicU64::new(1),
        closed: AtomicBool::new(context.role != crate::definition::ComponentRole::Frontend),
        panicked: std::sync::OnceLock::new(),
        context,
    })
}

/// Optional dispatcher handle sharing the exact ordinary frontend author instance.
/// It is not installed or advertised by ordinary `extension`.
pub struct SettlementExtension(Arc<AuthorFrontend>);
impl ProductComponentExtension for SettlementExtension {
    fn invoke(
        &self,
        call: PluginCallContext,
        payload: Vec<u8>,
    ) -> PluginFuture<'_, PluginResult<Vec<u8>>> {
        self.0.invoke_settlement(call, payload)
    }
    fn close(&self) -> PluginResult<()> {
        self.0.close()
    }
}

/// Build two dispatch handles over one actual author, without advertising either contract.
/// Installation must remain disabled until the product consumer settlement path is complete.
#[must_use]
pub fn extensions_with_settlement(
    factory: PluginTuiRegistryFactory,
    context: PluginCreateContext,
) -> (
    Arc<dyn ProductComponentExtension>,
    Arc<dyn ProductComponentExtension>,
) {
    let author = author(factory, context);
    (author.clone(), Arc::new(SettlementExtension(author)))
}

fn describe(registry: &PluginTuiRegistry) -> Descriptor {
    Descriptor {
        surfaces: registry.factories.keys().cloned().collect(),
        interactions: registry
            .factories
            .iter()
            .filter_map(|(surface, factory)| {
                let interaction = factory.canonical_interaction_kind()?;
                Some((surface.clone(), interaction.to_owned()))
            })
            .collect(),
        commands: registry.frontend_commands.keys().cloned().collect(),
        actions: registry.keymap_actions.clone(),
        reports_status: registry.status_reporter.is_some(),
        composer: registry
            .composer_registry
            .kinds()
            .map(str::to_owned)
            .collect(),
        visuals: registry.visual_adapters().clone(),
    }
}

fn report_status(
    registry: &PluginTuiRegistry,
    status: &PluginTuiSessionStatus,
) -> PluginResult<Response> {
    let reporter = registry
        .status_reporter
        .as_ref()
        .ok_or_else(|| failure("frontend reports no status"))?;
    Ok(Response::StatusReport {
        output: reporter.report(Some(status)),
        leave: reporter.report(None),
    })
}

/// A contributor that answers with an invalid activation takes nothing, as in the host.
fn activate_composer(registry: &PluginTuiRegistry, document: &ComposerDocument) -> Response {
    let composer = &registry.composer_registry;
    Response::ComposerActivations(
        composer
            .kinds()
            .filter_map(|kind| {
                let activation = composer.activate(kind, document).ok()??;
                Some((kind.to_owned(), activation))
            })
            .collect(),
    )
}

fn failure(message: &str) -> PluginCommandError {
    PluginCommandError::failed(message)
}

impl AuthorFrontend {
    /// Refuse an operation once something of the frontend panicked: what that left half done must
    /// not be used.
    fn ensure_running(&self) -> PluginResult<()> {
        self.panicked
            .get()
            .cloned()
            .or_else(|| self.tasks.ended())
            .map_or(Ok(()), |reason| {
                Err(PluginCommandError::new(FRONTEND_ENDED, reason))
            })
    }

    /// Poll author work. If it panics, the frontend ends, and the operation says why.
    fn end_if_it_panics<T>(
        &self,
        poll: impl FnOnce() -> std::task::Poll<PluginResult<T>>,
    ) -> std::task::Poll<PluginResult<T>> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(poll)).unwrap_or_else(|payload| {
            let reason = panic_reason("it", payload.as_ref());
            let reason = self.panicked.get_or_init(|| reason).clone();
            std::task::Poll::Ready(Err(PluginCommandError::new(FRONTEND_ENDED, reason)))
        })
    }

    /// Capture the actual independent recovery-V2 capability while this origin is live.
    /// This is separate from ordinary `tui-frontend`'s retained-V1 session; neither substitutes
    /// for the other. Publish the recovery owner before any negotiation await.
    ///
    /// # Errors
    /// Missing/rejected V2 acquisition fails closed without V1 fallback. Poisoned state
    /// requires recovery and never replaces the original retained negotiation identity.
    pub fn capture_settlement_session(
        &self,
        call: &PluginCallContext,
    ) -> PluginResult<Arc<crate::definition::host_session::RetainedProductHostSession>> {
        let mut slot = self
            .recovery_session
            .lock()
            .map_err(|_| failure("frontend V2 recovery owner unavailable"))?;
        if let Some(session) = slot.as_ref() {
            return Ok(Arc::clone(session));
        }
        if self.closed.load(Ordering::Acquire) || call.cancellation.is_cancelled() {
            return Err(failure("frontend V2 capture admission closed"));
        }
        let session = crate::definition::host_session::open_retained_session_v2(
            self.context.clone(),
            call,
            Arc::new(crate::definition::host_session::retained::TokioRetainedSessionWait),
        )
        .map_err(|_| failure("frontend requires actual recovery-V2 capability; no V1 fallback"))?;
        *slot = Some(Arc::clone(&session));
        drop(slot);
        Ok(session)
    }

    /// Advance a correlated response's callback retirement after product consumer commitment.
    ///
    /// This author-side entry point is not advertised as a frontend extension. It requires
    /// the actual response-local task owner; ordinary `tui-frontend` tasks cannot use it.
    /// Product dispatch must additionally negotiate generic lookup-V2 before admitting this mode.
    ///
    /// # Errors
    /// Rejects mismatched/unbound response lineage, unjoined tasks, missing consumer commitment,
    /// absent callback authority, uncertain replies and unresolved callback effects.
    pub async fn settle_response(
        &self,
        ledger: &settlement::ResponseLedger,
        context: &settlement::ResponseContext,
    ) -> PluginResult<bool> {
        if !self
            .tasks
            .context
            .as_ref()
            .is_some_and(|bound| std::ptr::eq(bound.as_ref(), context))
        {
            return Err(failure(
                "frontend response task ownership unavailable; recovery required",
            ));
        }
        let callbacks = self
            .callbacks
            .lock()
            .map_err(|_| failure("frontend retained callbacks unavailable"))?
            .clone()
            .ok_or_else(|| failure("frontend retained callback authority unavailable"))?;
        callbacks
            .settle_response(&self.tasks, ledger, context)
            .await
            .map_err(|_| failure("frontend callback settlement requires recovery"))
    }

    fn capture_retained(
        &self,
        call: &crate::definition::PluginCallContext,
    ) -> PluginResult<Option<Arc<crate::definition::host_session::RetainedProductHostSession>>>
    {
        // Capture only an independent opener while the origin invocation is valid.
        // Missing authority remains fail-closed; request-local services are never retained.
        {
            let mut retained = self
                .retained_session
                .lock()
                .map_err(|_| failure("frontend retained capability unavailable"))?;
            if retained.is_none() {
                *retained = match crate::definition::host_session::open_retained_session(
                    self.context.clone(),
                    call,
                    Arc::new(crate::definition::host_session::retained::TokioRetainedSessionWait),
                ) {
                    Ok(session) => Some(session),
                    Err(crate::definition::host_session::HostSessionClientError::Unsupported) => {
                        None
                    }
                    Err(_) => {
                        return Err(failure("frontend retained capability requires recovery"));
                    }
                };
            }
        }
        let retained = self
            .retained_session
            .lock()
            .map_err(|_| failure("frontend retained capability unavailable"))?
            .clone();
        Ok(retained)
    }
    async fn execute_retained(
        &self,
        request: Request,
        retained: Option<Arc<crate::definition::host_session::RetainedProductHostSession>>,
    ) -> PluginResult<Response> {
        let existing = self
            .callbacks
            .lock()
            .map_err(|_| failure("frontend retained callbacks unavailable"))?
            .clone();
        let callbacks = if let Some(callbacks) = existing {
            Some(callbacks)
        } else if let Some(retained) = retained {
            let client = retained
                .negotiate()
                .await
                .map_err(|_| failure("frontend retained negotiation requires recovery"))?;
            let callbacks = super::host::RetainedCallbacks::new(client);
            *self
                .callbacks
                .lock()
                .map_err(|_| failure("frontend retained callbacks unavailable"))? =
                Some(callbacks.clone());
            Some(callbacks)
        } else {
            None
        };
        self.execute_with_host(request, callbacks.map(|callbacks| callbacks.services()))
            .await
    }

    /// The author registry, built on first use.
    fn registry(&self) -> PluginResult<Arc<PluginTuiRegistry>> {
        let mut registry = self
            .registry
            .lock()
            .map_err(|_| failure("frontend registry unavailable"))?;
        if self.closed.load(Ordering::Acquire) {
            return Err(failure("frontend activation closed"));
        }
        Ok(Arc::clone(
            registry.get_or_insert_with(|| Arc::new((self.factory)())),
        ))
    }

    #[cfg(test)]
    async fn execute(&self, request: Request) -> PluginResult<Response> {
        self.execute_with_host(request, None).await
    }

    fn bind_surfaces(
        state: &mut State,
        services: Option<&bmux_plugin_sdk::definition::PluginHostServices>,
    ) {
        for surface in state.surfaces.values_mut() {
            surface.host.set_product_host(services.cloned());
        }
    }

    async fn execute_with_host(
        &self,
        request: Request,
        services: Option<bmux_plugin_sdk::definition::PluginHostServices>,
    ) -> PluginResult<Response> {
        self.execute_with_tasks(request, services, Arc::clone(&self.tasks))
            .await
    }

    async fn execute_with_tasks(
        &self,
        request: Request,
        services: Option<bmux_plugin_sdk::definition::PluginHostServices>,
        tasks: Arc<AuthorTasks>,
    ) -> PluginResult<Response> {
        if self.context.role != crate::definition::ComponentRole::Frontend
            || self.closed.load(Ordering::Acquire)
        {
            return Err(failure("frontend activation closed"));
        }
        let registry = self.registry()?;
        match &request {
            Request::Describe => return Ok(Response::Descriptor(describe(&registry))),
            Request::ReportStatus { status } => return report_status(&registry, status),
            Request::ActivateComposer { document } => {
                return Ok(activate_composer(&registry, document));
            }
            _ => {
                if let Some(response) = self.visual_operation(&registry, &request) {
                    return Ok(response);
                }
            }
        }
        let mut turn = self.state.lock().await;
        let state = &mut *turn;
        if self.closed.load(Ordering::Acquire) {
            return Err(failure("frontend activation closed"));
        }
        Self::bind_surfaces(state, services.as_ref());
        for surface in state.surfaces.values_mut() {
            surface.host = surface.host.clone().with_author_tasks(Arc::clone(&tasks));
        }
        let response = match request {
            Request::Open { kind, request } => {
                self.open_surface(state, registry.open(&kind, request), services, tasks)
                    .await
            }
            Request::OpenInteraction { kind, snapshot } => {
                let opening = registry.open_canonical(&kind, snapshot);
                self.open_surface(state, opening, services, tasks).await
            }
            Request::Configure { configuration } => {
                configuration
                    .validate()
                    .map_err(|_| failure("invalid frontend configuration"))?;
                registry
                    .configure(&configuration)
                    .map_err(|_| failure("frontend configuration rejected"))?;
                self.visual_revision.fetch_add(1, Ordering::AcqRel);
                for surface in state.surfaces.values_mut() {
                    surface.dirty = true;
                }
                Ok(Response::Applied)
            }
            Request::Command { id } => {
                let command = registry
                    .frontend_command(&id)
                    .ok_or_else(|| failure("frontend command unavailable"))?;
                if let Err(reason) = command.invoke() {
                    state.refusals.push(reason);
                    keep_latest(&mut state.refusals);
                }
                Ok(Response::Applied)
            }
            Request::DrainText => {
                let text = registry
                    .drain_frontend_text()
                    .map_err(|_| failure("frontend text unavailable"))?;
                let mut messages = std::mem::take(&mut state.refusals);
                messages.extend(registry.drain_frontend_messages());
                Ok(Response::Text { text, messages })
            }
            Request::Close { resource } => {
                if let Some(callbacks) = self
                    .callbacks
                    .lock()
                    .map_err(|_| failure("frontend retained cleanup unavailable"))?
                    .as_ref()
                {
                    callbacks.ensure_settled().map_err(|_| {
                        failure("frontend retained outcomes require explicit settlement")
                    })?;
                }
                state
                    .surfaces
                    .remove(&resource)
                    .ok_or_else(|| failure("unknown frontend surface"))?;
                Ok(Response::Applied)
            }
            request => Self::execute_surface(state, request).await,
        };
        drop(turn);
        response
    }

    /// The operations about visuals, or `None` if `request` is another one.
    fn visual_operation(
        &self,
        registry: &PluginTuiRegistry,
        request: &Request,
    ) -> Option<Response> {
        Some(match request {
            Request::RenderVisual(request) => {
                Response::Visual(self.render_visual(registry, request))
            }
            Request::VisualArtifact { adapter, chunk } => {
                let taken = registry.visual_artifact_chunk(adapter, chunk);
                self.visual_revision.fetch_add(1, Ordering::AcqRel);
                Response::VisualArtifact(taken)
            }
            Request::VisualEvent(event) => {
                let host = visual::VisualHost(&event.bindings);
                let input =
                    registry.visual_content_invocation_input(&event.identity, &event.event, &host);
                let outcome = match input {
                    Some(input) => VisualEventOutcome::Input(Box::new(input)),
                    None if !event.input_only
                        && registry.visual_content_event_with_host(
                            &event.identity,
                            &event.event,
                            &host,
                        ) =>
                    {
                        VisualEventOutcome::Handled
                    }
                    None => VisualEventOutcome::Ignored,
                };
                self.visual_revision.fetch_add(1, Ordering::AcqRel);
                Response::VisualEvent(outcome)
            }
            Request::VisualViewport(viewport) => Response::VisualViewport(
                registry
                    .visual_viewport_input(
                        &viewport.adapter,
                        &viewport.invocation_id,
                        &viewport.schema,
                        viewport.columns,
                        viewport.rows,
                    )
                    .map(Box::new),
            ),
            _ => return None,
        })
    }

    fn render_visual(
        &self,
        registry: &PluginTuiRegistry,
        request: &VisualRequest,
    ) -> Option<Box<RenderedVisual>> {
        if request.positions.clear {
            registry.clear_visual_content_positions();
        }
        for (identity, offset) in &request.positions.retain {
            registry.retain_visual_content_position(identity, *offset);
        }
        // Read first: a change meanwhile makes the visual out of date rather than unnoticed.
        let revision = self.visual_revision.load(Ordering::Acquire);
        let shown = registry.render_visual(
            &request.adapter,
            &request.schema,
            &request.payload,
            &request.context,
            Some(&visual::VisualHost(&request.bindings)),
        )?;
        Some(Box::new(RenderedVisual {
            revision,
            visual: shown,
        }))
    }

    async fn open_surface(
        &self,
        state: &mut State,
        opening: impl Future<
            Output = Result<BoxedPluginTuiSurface, Box<dyn std::error::Error + Send + Sync>>,
        > + Send,
        services: Option<bmux_plugin_sdk::definition::PluginHostServices>,
        tasks: Arc<AuthorTasks>,
    ) -> PluginResult<Response> {
        if state.surfaces.len() >= MAX_SURFACES {
            return Err(failure("frontend resource budget exceeded"));
        }
        let mut surface = opening
            .await
            .map_err(|_| failure("frontend surface open failed"))?;
        let id = surface.id().to_owned();
        let title = surface.title().to_owned();
        let resource = uuid::Uuid::new_v4();
        let (redraw_sender, redraw) = mpsc::channel(1);
        let (updates, receiver) = mpsc::channel(32);
        surface.attach_updates(receiver);
        let mut host = TokioPluginTuiHost::current(redraw_sender).with_author_tasks(tasks);
        host.set_product_host(services);
        state.surfaces.insert(
            resource,
            Surface {
                implementation: surface,
                host,
                redraw,
                updates,
                scene: PresentationState::new(Rect::new(0, 0, 1, 1)),
                revision: 0,
                dirty: true,
                viewport: None,
                bindings: None,
                edit_pending: false,
            },
        );
        Ok(Response::Opened {
            resource,
            id,
            title,
        })
    }

    async fn execute_surface(state: &mut State, request: Request) -> PluginResult<Response> {
        let resource = match &request {
            Request::Prepare { resource, .. }
            | Request::Input { resource, .. }
            | Request::Update { resource, .. }
            | Request::ShowInteraction { resource, .. }
            | Request::TakeInteractionInput { resource }
            | Request::Edit { resource, .. }
            | Request::EditStatus { resource }
            | Request::NavigationFinished { resource, .. }
            | Request::PageMessage { resource, .. }
            | Request::Effects { resource } => *resource,
            _ => return Err(failure("invalid surface operation")),
        };
        let surface = state
            .surfaces
            .get_mut(&resource)
            .ok_or_else(|| failure("unknown frontend surface"))?;
        match request {
            Request::Prepare {
                viewport, bindings, ..
            } => Self::prepare(surface, resource, *viewport, bindings),
            Request::Input {
                expected_revision,
                event,
                bindings,
                focused,
                ..
            } => {
                if expected_revision < surface.revision {
                    // Report rather than consume: the host re-delivers plain input
                    // against the current revision instead of losing it.
                    return Ok(Response::Stale {
                        revision: surface.revision,
                    });
                }
                if expected_revision != surface.revision {
                    return Err(failure("frontend input names an unprepared revision"));
                }
                surface.host.set_text_input_resolver(Arc::new(bindings));
                let result = if focused {
                    let editor = surface
                        .implementation
                        .focused_text_field_event(&event, &surface.host);
                    if editor.outcome == bmux_tui::event::EventOutcome::Ignored {
                        surface
                            .implementation
                            .handle_event_result(&event, &surface.host)
                    } else {
                        editor
                    }
                } else {
                    surface
                        .implementation
                        .handle_event_result(&event, &surface.host)
                };
                surface.dirty = true;
                Ok(Response::Event(result))
            }
            Request::Update { update, .. } => surface.deliver_update(update),
            Request::ShowInteraction { snapshot, .. } => {
                surface
                    .implementation
                    .apply_canonical_snapshot(snapshot)
                    .map_err(|_| failure("frontend rejected an interaction snapshot"))?;
                surface.dirty = true;
                Ok(Response::Applied)
            }
            Request::TakeInteractionInput { .. } => Ok(Response::InteractionInput(
                surface.implementation.take_canonical_input(),
            )),
            Request::Edit {
                expected_revision,
                edit,
                ..
            } => Ok(Self::edit(surface, expected_revision, &edit)),
            Request::EditStatus { .. } => Self::edit_status(surface),
            Request::NavigationFinished {
                session_id, result, ..
            } => {
                surface
                    .implementation
                    .session_navigation_finished(session_id, result);
                surface.dirty = true;
                Ok(Response::Applied)
            }
            Request::PageMessage { message, .. } => {
                let action = surface.implementation.page_message(&message, &surface.host);
                surface.dirty = true;
                Ok(Response::Action(action))
            }
            Request::Effects { .. } => {
                let action = surface.implementation.drain_effects(&surface.host).await;
                if !matches!(action, PluginTuiAction::None) {
                    surface.dirty = true;
                }
                Ok(Response::Action(action))
            }
            _ => Err(failure("invalid surface operation")),
        }
    }

    /// Apply one focused text field edit against the displayed revision.
    fn edit(
        surface: &mut Surface,
        expected_revision: u64,
        edit: &FocusedTextFieldEdit,
    ) -> Response {
        if surface.edit_pending || surface.revision != expected_revision {
            return Response::Edit(PluginTuiFocusedTextFieldEditResult::rejected(
                bcode_plugin_models::composer::ComposerValidationError::Stale,
            ));
        }
        let result = surface
            .implementation
            .apply_focused_text_field_edit_result(edit, &surface.host);
        surface.edit_pending = matches!(
            result.edit_result,
            super::FocusedTextFieldEditResult::Pending | super::FocusedTextFieldEditResult::Unknown
        );
        surface.dirty = true;
        Response::Edit(result)
    }

    /// Observe the sole admitted edit without repeating its mutation or effects.
    fn edit_status(surface: &mut Surface) -> PluginResult<Response> {
        if !surface.edit_pending {
            return Err(failure("no admitted frontend edit"));
        }
        let result = surface.implementation.take_focused_text_field_edit_result();
        if let Some(result) = &result {
            surface.edit_pending = matches!(
                result.edit_result,
                super::FocusedTextFieldEditResult::Pending
                    | super::FocusedTextFieldEditResult::Unknown
            );
            surface.dirty = true;
        }
        Ok(Response::EditStatus(result))
    }

    fn prepare(
        surface: &mut Surface,
        resource: uuid::Uuid,
        viewport: Viewport,
        bindings: Bindings,
    ) -> PluginResult<Response> {
        if viewport.width == 0
            || viewport.height == 0
            || viewport.height > 512
            || usize::from(viewport.width) * usize::from(viewport.height) > 131_072
        {
            return Err(failure("frontend viewport exceeds budget"));
        }
        if surface.bindings.as_ref() != Some(&bindings) {
            surface.dirty = true;
        }
        surface
            .host
            .set_text_input_resolver(Arc::new(bindings.clone()));
        let action = surface.implementation.poll(&surface.host);
        if !matches!(action, PluginTuiAction::None) {
            surface.dirty = true;
        }
        while surface.redraw.try_recv().is_ok() {
            surface.dirty = true;
        }
        if !surface.dirty && surface.viewport.as_ref() == Some(&viewport) {
            return Ok(Response::Applied);
        }
        surface.implementation.prepare_keymap(&surface.host);
        let logical_height = surface
            .implementation
            .preferred_height(viewport.width)
            .min(4096);
        let focused_rows = surface.implementation.focused_row_range(viewport.width);
        let area = Rect::new(0, 0, viewport.width, viewport.height);
        if surface.viewport.as_ref().is_none_or(|previous| {
            previous.width != viewport.width || previous.height != viewport.height
        }) {
            surface.scene.resize(area);
        }
        let mut prepared = surface
            .scene
            .prepare(Damage::Full, |cx| {
                if viewport.logical_row_offset == 0 && logical_height <= viewport.height {
                    surface.implementation.render_with_host(
                        area,
                        cx,
                        viewport.theme.as_ref(),
                        &surface.host,
                    );
                } else {
                    surface.implementation.render_slice_with_host(
                        logical_height,
                        viewport.logical_row_offset,
                        area,
                        cx,
                        &surface.host,
                    );
                }
            })
            .ok_or_else(|| failure("frontend did not prepare output"))?;
        prepared
            .set_selection_text(surface.implementation.retained_selection_text())
            .map_err(|_| failure("frontend selection source unavailable"))?;
        if !prepared.set_modal_scopes(&surface.implementation.retained_modal_scopes()) {
            return Err(failure("invalid frontend modal declarations"));
        }
        let revision = surface
            .revision
            .checked_add(1)
            .ok_or_else(|| failure("frontend revision exhausted"))?;
        let scene = EmbeddedSurface::from_prepared(
            bmux_plugin::surface::PluginSurfaceId::new(
                FRONTEND_SURFACE_OWNER,
                resource.to_string(),
                // bmux identifies surfaces by its own UUID type; hand it the bytes.
                *resource.as_bytes(),
            ),
            revision,
            &prepared,
        );
        scene
            .validate(EmbeddedSurfaceLimits::default())
            .map_err(|error| failure(&format!("invalid rich frontend projection: {error}")))?;
        // This commit is producer-local only. Receiving input is still fenced by the frontend's
        // successful displayed embedded surface lease, not this offscreen preparation.
        surface
            .scene
            .present_prepared(Some(prepared), |_, _| Ok::<(), ()>(()))
            .map_err(|()| failure("frontend preparation commit failed"))?;
        surface.revision = revision;
        surface.dirty = false;
        surface.viewport = Some(viewport);
        surface.bindings = Some(bindings);
        Ok(Response::Projection(Box::new(Projection {
            action,
            resource,
            revision: surface.revision,
            scene,
            logical_height,
            focused_rows,
            field: surface.implementation.focused_text_field(),
            page: surface.implementation.page_surface(),
        })))
    }
}

impl ProductComponentExtension for AuthorFrontend {
    fn invoke(
        &self,
        call: PluginCallContext,
        payload: Vec<u8>,
    ) -> PluginFuture<'_, PluginResult<Vec<u8>>> {
        Box::pin(async move {
            if call.cancellation.is_cancelled() {
                return Err(failure("frontend operation cancelled"));
            }
            if payload.len() > crate::MAX_SERVICE_REQUEST_BYTES {
                return Err(failure("frontend request exceeds budget"));
            }
            self.ensure_running()?;
            let request = Request::decode_call(&payload)
                .ok_or_else(|| failure("invalid frontend operation"))?;
            let operation = request.operation();
            let executor = self.executor.get().map_err(|message| failure(&message))?;
            let retained = self.capture_retained(&call)?;
            let mut execution = std::pin::pin!(self.execute_retained(request, retained));
            // Enter on every poll: runtime TLS is image-local and a future
            // may resume on another host thread. Never block_on a caller thread.
            // The borrowed adapter and its turn stay inside this admitted future;
            // cancellation drops it rather than detaching effectful work.
            let response = std::future::poll_fn(|cx| {
                if call.cancellation.is_cancelled() {
                    return std::task::Poll::Ready(Err(failure("frontend operation cancelled")));
                }
                let _entered = executor.context.enter();
                self.end_if_it_panics(|| std::future::Future::poll(execution.as_mut(), cx))
            })
            .await?;
            let bytes = response.frame(operation.as_str())?;
            if bytes.len() > MAX_BYTES || !crate::fits_one_operation(&bytes) {
                return Err(failure(
                    "frontend response exceeds budget; do not replay mutation",
                ));
            }
            Ok(bytes)
        })
    }
    fn close(&self) -> PluginResult<()> {
        if self.settlement_busy.load(Ordering::Acquire) {
            return Err(failure(
                "frontend settlement work admitted; cleanup requires recovery",
            ));
        }
        if let Some(session) = self
            .settlement
            .lock()
            .map_err(|_| failure("frontend settlement state unavailable"))?
            .as_ref()
            && !session.responses.is_empty()
        {
            return Err(failure("frontend correlated responses remain unsettled"));
        }
        self.closed.store(true, Ordering::Release);
        if let Some(callbacks) = self
            .callbacks
            .lock()
            .map_err(|_| failure("frontend retained cleanup unavailable"))?
            .as_ref()
        {
            callbacks
                .ensure_settled()
                .map_err(|_| failure("frontend retained outcomes require explicit settlement"))?;
        }
        let mut state = self
            .state
            .try_lock()
            .map_err(|_| failure("frontend operation in progress; cleanup required"))?;
        self.tasks.settle()?;
        state.surfaces.clear();
        let registry = self
            .registry
            .lock()
            .map_err(|_| failure("frontend registry unavailable"))?
            .take();
        if let Some(registry) = registry {
            registry.shutdown_frontend_commands();
        }
        drop(state);
        self.tasks.settle()
    }
}
