use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bcode_plugin_sdk::tui::{PluginTuiRegistry, PluginTuiSessionStatus, PluginTuiStatusReporter};
use bcode_session_models::{ModelTurnOutcome, SessionEvent, SessionEventKind, SessionId};
use bmux_tui::geometry::Rect;
use bmux_tui::terminal::Terminal;
use bmux_tui_runtime::{Presenter as _, Program as _};

use crate::activity::ActivityState;
use crate::interactive_surface::InteractiveSurfaceState;
use crate::plugin_tui::PluginTuiPresentation;
use crate::root_program::{
    BcodeRuntimeMessage, BcodeRuntimeModel, bcode_runtime_presenter, review_test_model,
};
use crate::session_flow::ChatSessionAttachment;

/// A plugin whose frontend declares nothing but a status reporter.
mod status_plugin {
    use super::{Arc, PluginTuiRegistry, PluginTuiSessionStatus, PluginTuiStatusReporter};

    struct Reporter;

    impl PluginTuiStatusReporter for Reporter {
        fn report(&self, status: Option<&PluginTuiSessionStatus>) -> Vec<u8> {
            format!("<{:?}>", status.map(|status| &status.state)).into_bytes()
        }
    }

    pub fn registry() -> PluginTuiRegistry {
        let mut registry = PluginTuiRegistry::default();
        registry.register_status_reporter(Arc::new(Reporter));
        registry
    }

    #[derive(Default)]
    pub struct StatusPlugin;

    impl bmux_plugin_sdk::author::Plugin for StatusPlugin {
        fn declare(_: &mut bmux_plugin_sdk::author::Declarations<Self>) {}
    }

    bcode_plugin_sdk::declared_plugin!(
        StatusPlugin,
        manifest = r#"
id           = "test.status"
name         = "Status fixture"
tui_frontend = true
version      = "0.0.1"

[runtime]
abi_version = 5
library     = "unused"
type        = "native"
"#,
        provides = [],
        frontend =
            bcode_plugin_sdk::definition::ProductRegistrations::default().with_frontend(registry),
    );
}

/// The terminal of a program that shows Bcode. It never answers, and it can break.
#[derive(Default)]
pub struct Listener {
    bytes: Vec<u8>,
    broken: Arc<AtomicBool>,
}

impl Write for Listener {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.broken.load(Ordering::Relaxed) {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Reports in `output`.
fn reports(output: &str) -> Vec<String> {
    output
        .split('<')
        .skip(1)
        .filter_map(|rest| rest.split_once('>'))
        .map(|(report, _)| report.to_owned())
        .filter(|report| report.starts_with("Some(") || report == "None")
        .collect()
}

fn presentation(registry: PluginTuiRegistry) -> Arc<PluginTuiPresentation> {
    Arc::new(crate::plugin_tui::tests::presentation_with_registry(registry).0)
}

fn model() -> BcodeRuntimeModel {
    let mut model = review_test_model(SessionId::new(), &[]);
    model
        .chat
        .app
        .set_plugin_presentation(presentation(status_plugin::registry()));
    model
}

/// Update the program and present its frame. Returns what was written.
pub fn frame(model: &mut BcodeRuntimeModel, terminal: &mut Terminal<&mut Listener>) -> String {
    model
        .update(bmux_tui_runtime::RuntimeEvent::Message(
            BcodeRuntimeMessage::TelemetryFlushDue,
        ))
        .expect("update");
    let _ = bcode_runtime_presenter(terminal).present(model);
    String::from_utf8_lossy(&std::mem::take(&mut terminal.writer_mut().bytes)).into_owned()
}

fn step(model: &mut BcodeRuntimeModel, terminal: &mut Terminal<&mut Listener>) -> Vec<String> {
    reports(&frame(model, terminal))
}

pub fn permission() -> bcode_session_view_models::PermissionView {
    serde_json::from_value(serde_json::json!({
        "permission_id": "p1",
        "tool_call_id": "call",
        "tool_name": "shell.run",
        "arguments_json": "{\"command\":\"secret\"}",
        "title": null,
        "resolved": false,
        "approved": null,
        "can_remember": false,
    }))
    .expect("permission view")
}

struct QuestionSurface;

impl bcode_plugin_sdk::tui::PluginTuiSurface for QuestionSurface {
    fn id(&self) -> &'static str {
        "question"
    }

    fn title(&self) -> &'static str {
        "Question"
    }

    fn render(&mut self, _area: Rect, _frame: &mut bmux_tui::paint::PaintCx<'_, '_>) {}

    fn handle_event(
        &mut self,
        _event: &bmux_tui::event::Event,
        _host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
    ) -> bcode_plugin_sdk::tui::PluginTuiAction {
        bcode_plugin_sdk::tui::PluginTuiAction::None
    }
}

/// The open form of the question `q1`, which the session waits for.
fn question_surface() -> InteractiveSurfaceState {
    InteractiveSurfaceState::from_surface_for_test(
        "q1",
        Box::new(QuestionSurface),
        &crate::keymap::BmuxKeyMap::from_config(&bcode_config::TuiConfig::default()),
    )
}

/// A required question, as the session lists it before and while its form is open.
fn question() -> bcode_session_view_models::InteractionViewSummary {
    serde_json::from_value(serde_json::json!({
        "interaction_id": "q1",
        "kind": "question",
        "tool_call_id": "call",
        "title": "Which port?",
        "required": true,
        "snapshot": null,
    }))
    .expect("interaction view")
}

fn turn_finished(outcome: ModelTurnOutcome, message: Option<&str>) -> SessionEvent {
    SessionEvent {
        schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
        sequence: 1,
        timestamp_ms: 1,
        session_id: SessionId::new(),
        provenance: None,
        kind: SessionEventKind::ModelTurnFinished {
            turn_id: "turn".to_owned(),
            outcome,
            message: message.map(str::to_owned),
        },
    }
}

#[tokio::test]
async fn each_change_is_written_once_and_not_for_each_frame() {
    let mut listener = Listener::default();
    let mut terminal = Terminal::new(&mut listener, Rect::new(0, 0, 80, 24));
    let mut model = model();
    assert_eq!(step(&mut model, &mut terminal), ["Some(Idle)"]);
    assert_eq!(step(&mut model, &mut terminal), [""; 0]);

    model
        .chat
        .app
        .set_activity_for_test(ActivityState::PreparingModelRequest);
    assert_eq!(step(&mut model, &mut terminal), ["Some(Working)"]);
    for chars in 1..20 {
        model
            .chat
            .app
            .set_activity_for_test(ActivityState::Streaming { chars });
        assert_eq!(step(&mut model, &mut terminal), [""; 0], "still working");
    }

    // The request holds up work that also counts as running, and its arguments stay here.
    model
        .chat
        .app
        .set_pending_permission_views(vec![permission()]);
    assert_eq!(
        step(&mut model, &mut terminal),
        [r#"Some(Waiting { reason: "Approval needed: shell.run" })"#]
    );
    model.chat.app.set_pending_permission_views(Vec::new());
    assert_eq!(step(&mut model, &mut terminal), ["Some(Working)"]);
    model.chat.app.set_activity_for_test(ActivityState::Idle);
    assert_eq!(step(&mut model, &mut terminal), ["Some(Idle)"]);

    // While another session opens, the last report stays.
    model.chat.attachment = ChatSessionAttachment::Opening {
        session_id: SessionId::new(),
        anchor_sequence: None,
    };
    model
        .chat
        .app
        .set_activity_for_test(ActivityState::PreparingModelRequest);
    assert_eq!(step(&mut model, &mut terminal), [""; 0]);
    drop(terminal);
}

#[tokio::test]
async fn a_question_that_work_goes_on_without_does_not_hide_a_later_approval() {
    let mut listener = Listener::default();
    let mut terminal = Terminal::new(&mut listener, Rect::new(0, 0, 80, 24));
    let mut model = model();
    model
        .chat
        .app
        .set_activity_for_test(ActivityState::PreparingModelRequest);
    assert_eq!(step(&mut model, &mut terminal), ["Some(Working)"]);

    model.chat.app.set_pending_interactions(vec![question()]);
    assert_eq!(step(&mut model, &mut terminal), [""; 0], "form not open");
    model
        .loop_state
        .install_interactive_surface_for_test(question_surface().session_owned_for_test());
    assert_eq!(step(&mut model, &mut terminal), [""; 0], "work goes on");

    model
        .chat
        .app
        .set_pending_permission_views(vec![permission()]);
    assert_eq!(
        step(&mut model, &mut terminal),
        [r#"Some(Waiting { reason: "Approval needed: shell.run" })"#]
    );
    model.chat.app.set_pending_permission_views(Vec::new());
    assert_eq!(step(&mut model, &mut terminal), ["Some(Working)"]);

    // With the work done, the question is all that is left.
    model.chat.app.set_activity_for_test(ActivityState::Idle);
    assert_eq!(
        step(&mut model, &mut terminal),
        [r#"Some(Waiting { reason: "Which port?" })"#]
    );
    drop(model);
    drop(terminal);
}

#[tokio::test]
async fn a_question_that_work_waits_for_is_reported_once_its_form_is_open() {
    let mut listener = Listener::default();
    let mut terminal = Terminal::new(&mut listener, Rect::new(0, 0, 80, 24));
    let mut model = model();
    model
        .chat
        .app
        .set_activity_for_test(ActivityState::RunningTool {
            name: "question".to_owned(),
        });
    model.chat.app.set_pending_interactions(vec![question()]);
    assert_eq!(step(&mut model, &mut terminal), ["Some(Working)"]);

    model
        .loop_state
        .install_interactive_surface_for_test(question_surface());
    assert_eq!(
        step(&mut model, &mut terminal),
        [r#"Some(Waiting { reason: "Which port?" })"#]
    );

    model.chat.app.set_pending_interactions(Vec::new());
    model
        .loop_state
        .complete_interactive_surface_resolution(true);
    assert_eq!(step(&mut model, &mut terminal), ["Some(Working)"]);
    drop(model);
    drop(terminal);
}

#[tokio::test]
async fn only_a_turn_that_failed_is_reported_as_failed() {
    for (outcome, message, expected) in [
        (ModelTurnOutcome::Completed, None, "Some(Idle)"),
        (ModelTurnOutcome::Cancelled, None, "Some(Idle)"),
        (
            ModelTurnOutcome::Error,
            Some("no quota"),
            r#"Some(Failed { reason: "no quota" })"#,
        ),
        (
            ModelTurnOutcome::ProviderUnavailable,
            None,
            r#"Some(Failed { reason: "provider unavailable" })"#,
        ),
    ] {
        let mut listener = Listener::default();
        let mut terminal = Terminal::new(&mut listener, Rect::new(0, 0, 80, 24));
        let mut model = model();
        model
            .chat
            .app
            .absorb_session_event(&turn_finished(outcome, message));
        assert_eq!(step(&mut model, &mut terminal), [expected]);
        drop(terminal);
    }
}

#[tokio::test]
async fn an_exit_is_reported_with_the_last_frame() {
    let mut listener = Listener::default();
    let mut terminal = Terminal::new(&mut listener, Rect::new(0, 0, 80, 24));
    let mut model = model();
    assert_eq!(step(&mut model, &mut terminal), ["Some(Idle)"]);
    model.exit_requested = true;
    assert_eq!(step(&mut model, &mut terminal), ["None"]);
    assert_eq!(step(&mut model, &mut terminal), [""; 0]);
    drop(model);
    drop(terminal);
}

#[tokio::test]
async fn a_listener_that_breaks_leaves_the_session_as_it_is() {
    let mut listener = Listener::default();
    let broken = Arc::clone(&listener.broken);
    let mut terminal = Terminal::new(&mut listener, Rect::new(0, 0, 80, 24));
    let mut model = model();
    assert_eq!(step(&mut model, &mut terminal), ["Some(Idle)"]);
    broken.store(true, Ordering::Relaxed);
    model
        .chat
        .app
        .set_activity_for_test(ActivityState::PreparingModelRequest);
    assert_eq!(step(&mut model, &mut terminal), [""; 0]);
    assert_eq!(
        *model.chat.app.activity(),
        ActivityState::PreparingModelRequest
    );
    broken.store(false, Ordering::Relaxed);
    model.chat.app.set_activity_for_test(ActivityState::Idle);
    assert_eq!(step(&mut model, &mut terminal), ["Some(Idle)"]);
    drop(terminal);
}

#[tokio::test]
async fn reloaded_plugins_take_over_and_disabled_ones_take_their_report_back() {
    let mut listener = Listener::default();
    let mut terminal = Terminal::new(&mut listener, Rect::new(0, 0, 80, 24));
    let mut model = model();
    assert_eq!(step(&mut model, &mut terminal), ["Some(Idle)"]);
    model
        .chat
        .app
        .set_plugin_presentation(presentation(status_plugin::registry()));
    assert_eq!(step(&mut model, &mut terminal), ["None", "Some(Idle)"]);
    model
        .chat
        .app
        .set_plugin_presentation(presentation(PluginTuiRegistry::default()));
    assert_eq!(step(&mut model, &mut terminal), ["None"]);
    model
        .chat
        .app
        .set_activity_for_test(ActivityState::PreparingModelRequest);
    assert_eq!(step(&mut model, &mut terminal), [""; 0]);
    drop(terminal);
}

#[tokio::test(flavor = "current_thread")]
async fn a_frontend_that_only_reports_is_deployed_while_its_plugin_is_enabled() {
    for (disabled, reporters) in [(false, 1), (true, 0)] {
        let presentation = tokio::task::spawn_blocking(move || {
            let mut selection = bcode_plugin::PluginSelection::all_enabled();
            if disabled {
                selection.disabled.insert("test.status".to_owned());
            }
            crate::plugin_tui::load_default_presentation_with_static_bundled(
                &selection,
                bcode_config::TuiVisualAdapterConfig::default(),
                &[bcode_plugin::StaticBundledPlugin::from_definition(
                    status_plugin::PLUGIN_MANIFEST,
                    status_plugin::plugin_definition,
                )],
            )
        })
        .await
        .expect("worker")
        .expect("plugins load");
        assert_eq!(presentation.status_reporters().len(), reporters);
        drop(presentation);
    }
}
