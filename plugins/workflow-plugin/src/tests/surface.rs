//! `/workflows`: the command, the surface over a hosted engine, and the run card.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bcode_plugin_sdk::tui::{
    PluginTask, PluginTuiAction, PluginTuiHost, PluginTuiHostError, PluginTuiSurface,
};
use bcode_workflow_ui::keymap::Action;
use bcode_workflow_ui::state::{Area, Modal};
use bcode_workflow_ui_client::{ServiceHost, ServiceHostOptions};
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::event::Event;
use bmux_tui::geometry::Rect;
use serde_json::{Value, json};

use super::{Fixture, REVIEW, agent_session, client, watch_until};
use crate::host::InProcessService;
use crate::tui::{SurfaceHost, WorkflowSurface, card, tui_registry};

/// bcode's side of a surface: spawns on the test runtime, counts redraws, records copies.
#[derive(Clone, Default)]
struct FakeBcode {
    redraws: Arc<AtomicUsize>,
    copied: Arc<Mutex<Vec<String>>>,
}

impl PluginTuiHost for FakeBcode {
    fn retained_product_host(&self) -> Option<Arc<dyn PluginTuiHost>> {
        Some(Arc::new(self.clone()))
    }

    fn spawn(&self, task: PluginTask) {
        drop(tokio::spawn(task));
    }

    fn spawn_blocking(&self, task: Box<dyn FnOnce() + Send + 'static>) {
        drop(tokio::task::spawn_blocking(task));
    }

    fn request_redraw(&self) {
        self.redraws.fetch_add(1, Ordering::SeqCst);
    }

    fn copy_text(&self, text: String) -> Result<(), PluginTuiHostError> {
        self.copied
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(text);
        Ok(())
    }
}

fn surface(
    fixture: &Fixture,
    host: &Arc<crate::host::WorkflowHost>,
    target: Option<&str>,
) -> (WorkflowSurface, Arc<SurfaceHost>) {
    let service = ServiceHost::new(
        bcode_workflow_ui_client::WorkflowClient::new(Arc::new(InProcessService::new(Arc::clone(
            host,
        )))),
        ServiceHostOptions {
            workspace: Some(fixture.workspace.clone()),
            ..ServiceHostOptions::default()
        },
        tokio::runtime::Handle::current(),
    );
    let host = Arc::new(SurfaceHost::new(service));
    (WorkflowSurface::new(Arc::clone(&host), target), host)
}

/// Render `surface` at 120×32 and return its rows.
fn screen(surface: &mut WorkflowSurface, bcode: &FakeBcode) -> String {
    let area = Rect::new(0, 0, 120, 32);
    let mut buffer = bmux_tui::buffer::Buffer::empty(area);
    {
        let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
        let mut cx = bmux_tui::paint::PaintCx::new(&mut frame);
        surface.render_with_host(area, &mut cx, None, bcode);
    }
    (0..area.height)
        .map(|y| {
            buffer
                .row_symbols(y)
                .unwrap_or_default()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Render until `done` holds for the screen.
async fn screen_until(
    surface: &mut WorkflowSurface,
    bcode: &FakeBcode,
    done: impl Fn(&str) -> bool,
) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let _ = surface.poll(bcode);
        let text = screen(surface, bcode);
        if done(&text) {
            return text;
        }
        assert!(Instant::now() < deadline, "never got there:\n{text}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn key(text: &str) -> Event {
    Event::Key(bmux_keyboard::parse_key_stroke(text).expect("key"))
}

#[test]
fn bcode_learns_every_action_the_surface_binds() {
    let registry = tui_registry();
    let contributed = registry.keymap_actions().to_vec();
    assert_eq!(
        contributed,
        Action::ALL
            .iter()
            .map(|action| action.definition())
            .collect::<Vec<_>>()
    );
    let mut keymap = bcode_plugin_sdk::tui::keymap::KeymapRegistry::default();
    keymap
        .register_all(contributed)
        .expect("the actions register without conflicts");
    assert_eq!(registry.visual_adapter_count(), 1);
}

#[test]
fn the_slash_command_opens_the_surface_at_the_named_run() {
    let command = crate::open_command();
    assert_eq!(
        command.slash.as_ref().map(|slash| slash.name.as_str()),
        Some("workflows")
    );
    let invoke = |args: Value| {
        let request = serde_json::from_value(json!({
            "command_id": crate::OPEN_COMMAND,
            "args": args,
        }))
        .expect("command request");
        let response = crate::provider::invoke_command(&request).expect("answer");
        response.effects
    };
    assert_eq!(
        invoke(json!({ "arguments": " run-7 " })),
        vec![bcode_command::CommandEffect::OpenPluginSurface {
            surface_kind: "workflows".into(),
            instance_id: "workflows".into(),
            options: json!({ "target": "run-7" }),
        }]
    );
    assert_eq!(
        invoke(json!({ "arguments": "review" })),
        vec![bcode_command::CommandEffect::OpenPluginSurface {
            surface_kind: "workflows".into(),
            instance_id: "workflows".into(),
            options: json!({ "target": "review" }),
        }]
    );
    assert_eq!(
        invoke(json!({})),
        vec![bcode_command::CommandEffect::OpenPluginSurface {
            surface_kind: "workflows".into(),
            instance_id: "workflows".into(),
            options: json!({}),
        }]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_surface_shows_the_catalog_and_follows_a_run_to_its_session() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    let host = fixture.host("daemon-a");
    let bcode = FakeBcode::default();

    let (mut discover, _) = surface(&fixture, &host, None);
    let text = screen_until(&mut discover, &bcode, |text| text.contains("review")).await;
    assert!(text.contains("Discover"), "{text}");

    let client = client(&host);
    let run = client
        .start(&fixture.start("review"))
        .await
        .expect("start")
        .run_id;
    watch_until(&client, &run, |snapshot| {
        agent_session(snapshot, "review").is_some()
    })
    .await;

    let (mut view, surface_host) = surface(&fixture, &host, Some(run.as_str()));
    let text = screen_until(&mut view, &bcode, |text| text.contains("review")).await;
    assert!(text.contains("Runs"), "{text}");

    // Opening a step's session hands bcode an OpenSession action; bcode returns to the
    // surface when the user leaves the session.
    let session = bcode_session_models::SessionId::new();
    bcode_workflow_ui::WorkflowUiHost::open_session(&*surface_host, session.to_string())
        .await
        .expect("accepted");
    let shown = (view.ui().area(), view.ui().open_run_id().cloned());
    assert_eq!(
        view.poll(&bcode),
        PluginTuiAction::OpenSession {
            session_id: session
        }
    );
    // bcode keeps the surface while the session is open and hands it back when the user
    // leaves the session: the UI is where it was.
    view.session_navigation_finished(session, Ok(()));
    let text = screen(&mut view, &bcode);
    assert!(text.contains("review"), "{text}");
    assert_eq!((view.ui().area(), view.ui().open_run_id().cloned()), shown);
    let refused =
        bcode_workflow_ui::WorkflowUiHost::open_session(&*surface_host, "not-a-session".into())
            .await;
    assert!(refused.is_err());

    // Copying goes through bcode's clipboard.
    let copied = view.handle_event_result(&key("y"), &bcode);
    assert!(!matches!(copied.action, PluginTuiAction::Close { .. }));
    assert!(
        !bcode
            .copied
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty(),
        "the selection's id reached bcode's clipboard"
    );
    let quit = view.handle_event_result(&Event::Key(KeyStroke::simple(KeyCode::Char('q'))), &bcode);
    assert!(matches!(quit.action, PluginTuiAction::Close { .. }));
}

/// Press `keys` in turn; returns what the last one asked of bcode.
fn press(surface: &mut WorkflowSurface, bcode: &FakeBcode, keys: &[&str]) -> PluginTuiAction {
    keys.iter()
        .map(|stroke| surface.handle_event_result(&key(stroke), bcode).action)
        .last()
        .expect("a key")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_editor_saves_a_definition_and_asks_before_unsaved_edits_are_lost() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    let file = fixture
        .workspace
        .join(".bcode/workflows/review.workflow.toml");
    let host = fixture.host("daemon-a");
    let bcode = FakeBcode::default();
    let (mut view, _) = surface(&fixture, &host, None);
    screen_until(&mut view, &bcode, |text| text.contains("review")).await;

    press(&mut view, &bcode, &["e", "a"]);
    assert_eq!(view.ui().area(), Area::Author);
    let asked = press(&mut view, &bcode, &["q"]);
    assert!(!matches!(asked, PluginTuiAction::Close { .. }));
    let text = screen(&mut view, &bcode);
    assert!(text.contains("review has unsaved changes"), "{text}");
    assert_eq!(std::fs::read_to_string(&file).expect("read"), REVIEW);

    press(&mut view, &bcode, &["escape", "ctrl+s"]);
    screen_until(&mut view, &bcode, |text| text.contains("Saved ")).await;
    let saved = std::fs::read_to_string(&file).expect("read");
    let document =
        bcode_workflow::representation::parse(&saved, bcode_workflow::models::Format::Toml)
            .expect("TOML");
    let edited = view.ui().authored().expect("open").steps.len();
    assert_eq!(document.workflow.steps.len(), edited);
    let quit = press(&mut view, &bcode, &["q"]);
    assert!(
        matches!(quit, PluginTuiAction::Close { .. }),
        "nothing is lost now"
    );
}

#[cfg(feature = "js-runtime")]
#[tokio::test(flavor = "multi_thread")]
async fn a_script_opens_read_only_and_its_source_stays() {
    const SCRIPT: &str =
        "// my work\nexport default async function (wf, input) { return input; }\n";
    let fixture = Fixture::new();
    let file = fixture.workspace.join(".bcode/workflows/hello.workflow.js");
    std::fs::write(&file, SCRIPT).expect("write script");
    let host = fixture.host("daemon-a");
    let bcode = FakeBcode::default();
    let (mut view, _) = surface(&fixture, &host, None);
    screen_until(&mut view, &bcode, |text| {
        text.contains("View the definition")
    })
    .await;

    press(&mut view, &bcode, &["e"]);
    let before = view.ui().authored().cloned().expect("shown");
    let text = screen(&mut view, &bcode);
    assert!(text.contains("read-only"), "{text}");
    press(&mut view, &bcode, &["a", "x", "e", "ctrl+s"]);
    let text = screen(&mut view, &bcode);
    assert!(text.contains("Read-only: "), "{text}");
    assert!(view.ui().modal().is_none());
    assert_eq!(view.ui().authored(), Some(&before));
    assert!(!view.ui().has_unsaved_changes());
    assert_eq!(std::fs::read_to_string(&file).expect("read"), SCRIPT);
    let quit = press(&mut view, &bcode, &["q"]);
    assert!(matches!(quit, PluginTuiAction::Close { .. }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_workflow_name_opens_its_launch_form_and_a_run_id_its_run() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    let host = fixture.host("daemon-a");
    let bcode = FakeBcode::default();

    let (mut launch, _) = surface(&fixture, &host, Some("review"));
    screen_until(&mut launch, &bcode, |text| text.contains("Run review")).await;
    assert_eq!(launch.ui().area(), Area::Discover);
    assert!(matches!(
        launch.ui().modal(),
        Some(Modal::Launch { definition, .. }) if definition == "review"
    ));

    let run = client(&host)
        .start(&fixture.start("review"))
        .await
        .expect("start")
        .run_id;
    let (opened, _) = surface(&fixture, &host, Some(run.as_str()));
    assert_eq!(opened.ui().area(), Area::Runs);
    assert_eq!(opened.ui().open_run_id(), Some(&run));
    assert!(opened.ui().modal().is_none());

    // A name that is neither a catalog entry nor a listed run says so.
    let (mut unknown, _) = surface(&fixture, &host, Some("nothing-here"));
    let deadline = Instant::now() + Duration::from_secs(20);
    while unknown.ui().toast().is_none() {
        let _ = unknown.poll(&bcode);
        assert!(Instant::now() < deadline, "the target never resolved");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let toast = unknown.ui().toast().expect("a message");
    assert!(toast.error, "{toast:?}");
    assert!(toast.text.contains("nothing-here"), "{toast:?}");
    assert!(unknown.ui().open_run_id().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_feed_asks_bcode_for_a_frame_without_input() {
    let fixture = Fixture::new();
    fixture.definition("review", REVIEW);
    let host = fixture.host("daemon-a");
    let bcode = FakeBcode::default();
    let (mut view, _) = surface(&fixture, &host, None);
    screen_until(&mut view, &bcode, |text| text.contains("review")).await;

    // Let the first frames' animations finish so later redraws come from the feeds.
    let mut quiet = bcode.redraws.load(Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let now = bcode.redraws.load(Ordering::SeqCst);
        if now == quiet {
            break;
        }
        quiet = now;
        assert!(Instant::now() < deadline, "the surface never settled");
    }

    client(&host)
        .start(&fixture.start("review"))
        .await
        .expect("start");
    let deadline = Instant::now() + Duration::from_secs(20);
    while bcode.redraws.load(Ordering::SeqCst) == quiet {
        assert!(
            Instant::now() < deadline,
            "a new run never asked bcode for a frame"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let text = screen(&mut view, &bcode);
    assert!(text.contains("Discover"), "{text}");
}

#[test]
fn a_run_card_lists_its_steps_with_their_statuses() {
    let style = bcode_tui_components::tool_card::ToolCardStyle::from_component_theme(None);
    let rows = card::rows(
        &json!({
            "run": "run-1",
            "workflow": "review",
            "status": "failed",
            "steps": [
                { "step": "build", "label": "build", "kind": "shell.exec", "status": "completed", "depth": 0 },
                { "step": "review/files[0]", "label": "files[0]", "kind": "agent", "status": "failed", "depth": 1 },
            ],
            "more_steps": 3,
            "error": "step review failed",
        }),
        80,
        &style,
    );
    let text: Vec<String> = rows
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| -> &str { span.content.as_ref() })
                .collect()
        })
        .collect();
    let joined = text.join("\n");
    assert!(joined.contains("Workflow review"), "{joined}");
    assert!(joined.contains("✓ build"), "{joined}");
    assert!(joined.contains("    ✗ files[0]"), "{joined}");
    assert!(joined.contains("3 more steps"), "{joined}");
    assert!(joined.contains("step review failed"), "{joined}");
}

#[test]
fn a_run_card_says_which_steps_are_blocked_on_a_person_and_where_to_act() {
    let style = bcode_tui_components::tool_card::ToolCardStyle::from_component_theme(None);
    let card_text = |payload: &Value| -> String {
        card::rows(payload, 80, &style)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| -> &str { span.content.as_ref() })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let joined = card_text(&json!({
        "run": "run-1",
        "workflow": "work",
        "status": "active",
        "blocked": [{ "step": "work/implement", "waiting_on": "permission" }],
        "steps": [
            { "step": "work/implement", "label": "implement", "kind": "agent", "status": "sleeping", "depth": 1, "waiting_on": "permission" },
        ],
    }));
    assert!(
        joined.contains("⚠ work/implement needs approval · /inbox"),
        "{joined}"
    );
    assert!(joined.contains("    ⚠ implement"), "{joined}");
    // Cards written before steps could be blocked have no such rows.
    let joined = card_text(&json!({
        "run": "run-1",
        "workflow": "work",
        "status": "active",
        "steps": [{ "step": "build", "label": "build", "kind": "agent", "status": "sleeping", "depth": 0 }],
    }));
    assert!(!joined.contains('⚠'), "{joined}");
}

#[tokio::test]
async fn opening_the_inbox_from_the_surface_runs_the_inbox_command() {
    use bcode_workflow_ui::WorkflowUiHost as _;

    let surface_host = SurfaceHost::new(ServiceHost::new(
        bcode_workflow_ui_client::WorkflowClient::new(Arc::new(NoService)),
        ServiceHostOptions::default(),
        tokio::runtime::Handle::current(),
    ));
    surface_host.open_inbox().await.expect("asked for");
    let bcode = FakeBcode::default();
    let mut view = WorkflowSurface::new(Arc::new(surface_host), None);
    assert_eq!(
        view.poll(&bcode),
        crate::tui::open_inbox_action(),
        "the surface asks bcode to run the inbox's own open command"
    );
}

/// A workflow service that answers nothing.
struct NoService;

#[async_trait::async_trait]
impl bcode_workflow_ui_client::WorkflowService for NoService {
    async fn call(
        &self,
        _operation: &str,
        _payload: Vec<u8>,
    ) -> Result<Vec<u8>, bcode_workflow_ui::HostError> {
        Err(bcode_workflow_ui::HostError::failed("no service"))
    }
}
