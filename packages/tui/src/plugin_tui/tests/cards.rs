//! Tool cards of a plugin look and behave the same, whether its frontend is part of this program
//! or a dynamic library.

use super::slots::{answered, hello};
use super::*;
use crate::app::BmuxApp;
use crate::history_flow::SessionStreamUpdate;
use crate::transcript_v2_host::TranscriptV2Host;
use crate::transcript_v2_host::test_fixtures::{
    REGION, attached_with_events, conversation, event, paint_in,
};
use bcode_ipc::Event as BcodeEvent;
use bcode_session_models::{
    SessionEvent, SessionEventKind, SessionId, SessionLiveEvent, SessionLiveEventKind,
    ToolArtifact, ToolInvocationResult, ToolInvocationResultRecord,
};
use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::{Point, Rect};
use std::time::Duration;

/// The presentation of a bundled plugin, its frontend from `artifact` if `installed`.
fn plugin(plugin: StaticBundledPlugin, artifact: &str, installed: bool) -> PluginTuiPresentation {
    if !installed {
        return super::fixture::presentation(&[plugin]);
    }
    let artifact = std::env::var_os(artifact)
        .unwrap_or_else(|| panic!("package the plugin fixtures, which sets {artifact}"))
        .into();
    let selection = bcode_plugin::PluginSelection::all_enabled();
    let runtime = super::fixture::runtime(&selection, &[plugin]).expect("backend");
    let manifest = runtime
        .registry()
        .manifests()
        .values()
        .next()
        .expect("a manifest")
        .clone();
    let config = super::fixture::config(&manifest.id);
    // Loading waits for the frontend.
    tokio::task::block_in_place(|| {
        PluginTuiPresentation::with_selected_frontend_deployments(
            runtime,
            bcode_config::TuiVisualAdapterConfig::default(),
            vec![SelectedFrontendDeployment {
                manifest,
                deployment: bcode_plugin::FrontendDeployment::Native(artifact),
                config,
            }],
            None,
        )
    })
    .expect("the packaged frontend")
}

/// The git plugin's own frontend, from its dynamic library if `installed`.
pub fn git(installed: bool) -> PluginTuiPresentation {
    let bundled = StaticBundledPlugin::from_definition(
        include_str!("../../../../../plugins/git-plugin/bcode-plugin.toml"),
        bcode_git_plugin::plugin_definition,
    );
    plugin(bundled, "BCODE_GIT_FRONTEND_ARTIFACT", installed)
}

/// Whether a card of `text` waits for its frontend.
fn waits(text: &str) -> bool {
    text.lines().any(|line| line.trim() == "\u{2026}")
}

/// A session whose transcript shows the cards of one presentation.
struct Transcript {
    session: SessionId,
    host: TranscriptV2Host,
    app: BmuxApp,
    region: Rect,
    presentation: Arc<PluginTuiPresentation>,
    now: Instant,
}

impl Transcript {
    fn new(presentation: PluginTuiPresentation, events: Vec<SessionEvent>) -> Self {
        let now = Instant::now();
        let session = events[0].session_id;
        let presentation = Arc::new(presentation);
        let mut app = BmuxApp::new_with_history(Some(session), &[], &[]);
        app.set_plugin_presentation(Arc::clone(&presentation));
        Self {
            session,
            host: attached_with_events(session, events, now),
            app,
            region: Rect {
                width: 80,
                height: 30,
                ..REGION
            },
            presentation,
            now,
        }
    }

    /// One update and frame, as it is now.
    fn frame(&mut self) -> bmux_tui::buffer::Buffer {
        self.host.sync_geometry(self.region, self.now);
        let _ = self.host.sync_render_inputs(&mut self.app, self.now);
        paint_in(self.region, &mut self.host, self.now, Duration::ZERO).buffer
    }

    fn text(&mut self) -> String {
        let frame = self.frame();
        (self.region.y..self.region.bottom())
            .filter_map(|row| frame.row_symbols(row))
            .map(|row| row.trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Updates and frames until every card is up to date.
    async fn settle(&mut self) {
        loop {
            let _ = self.frame();
            if self.presentation.remote_frontends.visuals_are_settled() {
                return;
            }
            answered(&self.presentation).await;
        }
    }

    fn live(&mut self, revision: u64, payload: serde_json::Value) {
        let update = SessionLiveEvent {
            session_id: self.session,
            kind: SessionLiveEventKind::ToolPresentationUpdated {
                update: bcode_tool::ToolPresentationUpdate {
                    invocation_id: "call".to_owned(),
                    producer_id: "bcode.shell".to_owned(),
                    generation: 1,
                    revision,
                    identity: bcode_tool::ToolPresentationIdentity::Primary,
                    retention: bcode_tool::ToolPresentationRetention::ActiveOnly,
                    schema: "bcode.tool.request.shell.run".to_owned(),
                    schema_version: 1,
                    artifact: None,
                    payload,
                },
            },
        };
        let update = SessionStreamUpdate::Event(Box::new(BcodeEvent::SessionLive(update)));
        let _ = self.host.ingest_stream_update(&update, false, self.now);
    }

    fn scroll(&mut self, direction: MouseEventKind, rows: usize) {
        let event = MouseEvent::new(direction, Point::new(1, self.region.y));
        let _ = self.host.handle_mouse(event, rows, None, self.now);
    }

    /// Everything that is visible, what of it reacts to the pointer, and what is copied from it
    /// scrolled up by `rows`.
    fn look(&mut self, rows: usize) -> (String, Vec<(Rect, String)>, Option<String>) {
        self.scroll(MouseEventKind::ScrollUp, rows);
        let mouse = |kind, x, y| MouseEvent::new(kind, Point::new(x, y));
        let frame = self.frame();
        let targets = self.host.committed_visual_targets();
        let (right, bottom) = (self.region.right() - 1, self.region.bottom() - 1);
        for event in [
            mouse(MouseEventKind::Down(MouseButton::Left), 0, self.region.y),
            mouse(MouseEventKind::Drag(MouseButton::Left), right, bottom),
            mouse(MouseEventKind::Up(MouseButton::Left), right, bottom),
        ] {
            let _ = self.host.handle_mouse(event, 0, None, self.now);
        }
        let copied = self.host.selected_text();
        self.host.clear_selection();
        self.scroll(MouseEventKind::ScrollDown, rows);
        (format!("{:?}", frame.cells()), targets, copied)
    }
}

fn requested(
    session: SessionId,
    sequence: u64,
    (call, plugin, tool, arguments): (&str, &str, &str, &serde_json::Value),
) -> SessionEvent {
    event(
        session,
        sequence,
        SessionEventKind::ToolCallRequested {
            tool_call_id: call.to_owned(),
            producer_plugin_id: Some(plugin.to_owned()),
            tool_name: tool.to_owned(),
            arguments_json: arguments.to_string(),
            working_directory: None,
        },
    )
}

fn result(
    session: SessionId,
    sequence: u64,
    (call, plugin, schema): (&str, &str, &str),
    metadata: serde_json::Value,
) -> SessionEvent {
    event(
        session,
        sequence,
        SessionEventKind::ToolInvocationResultRecorded {
            record: ToolInvocationResultRecord {
                invocation_id: call.to_owned(),
                model_output: "done".to_owned(),
                is_error: false,
                presentation: None,
                result: Some(ToolInvocationResult::Artifact {
                    artifact: Box::new(ToolArtifact {
                        artifact_id: call.to_owned(),
                        producer_plugin_id: plugin.to_owned(),
                        schema: schema.to_owned(),
                        schema_version: 1,
                        title: None,
                        tool_call_id: Some(call.to_owned()),
                        metadata,
                        refs: Vec::new(),
                    }),
                }),
                content: Vec::new(),
            },
        },
    )
}

/// Some conversation with several clones in it, the last one running.
fn clones(session: SessionId) -> Vec<SessionEvent> {
    let mut events = conversation(session, 2);
    for clone in 0..12 {
        let call = format!("clone-{clone}");
        let arguments = serde_json::json!({
            "url": format!("https://example.org/owner/repository-{clone}"), "ref": "main",
        });
        let next = u64::try_from(events.len()).unwrap() + 1;
        events.push(requested(
            session,
            next,
            (&call, "bcode.git", "git.clone", &arguments),
        ));
        if clone == 11 {
            break;
        }
        let cloned = serde_json::json!({
            "owner": "owner", "repo": format!("repository-{clone}"), "git_ref": "main",
            "path": format!("/a/rather/long/directory/for/repositories/repository-{clone}"),
            "commit": "0123456789abcdef", "already_exists": clone % 2 == 0,
        });
        events.push(result(
            session,
            next + 1,
            (&call, "bcode.git", "bcode.git.clone_result"),
            cloned,
        ));
    }
    events
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_cards_look_the_same_bundled_and_installed() {
    let session = SessionId::new();
    let mut looks = Vec::new();
    for installed in [false, true] {
        let mut transcript = Transcript::new(git(installed), clones(session));
        if installed {
            let first = transcript.text();
            assert!(waits(&first), "waits for the frontend:\n{first}");
        }
        transcript.settle().await;
        let mut seen = vec![transcript.text()];
        assert!(seen[0].contains("repository-10"), "{}", seen[0]);
        for width in [80, 34, 61] {
            transcript.region.width = width;
            // What was shown stays while the frontend renders the new width.
            let resized = transcript.text();
            assert!(resized.contains("/a/rather/long"), "{resized}");
            assert!(!waits(&resized), "{resized}");
            transcript.settle().await;
            for rows in [1, 7, 40] {
                seen.push(format!("{:?}", transcript.look(rows)));
            }
        }
        looks.push(seen);
        drop(transcript);
    }
    let (installed, bundled) = (looks.pop().unwrap(), looks.pop().unwrap());
    for (installed, bundled) in installed.iter().zip(&bundled) {
        assert_eq!(installed, bundled);
    }
}

fn command(text: &str) -> serde_json::Value {
    serde_json::json!({ "arguments": { "command": text } })
}

fn running(session: SessionId) -> Vec<SessionEvent> {
    let mut events = conversation(session, 1);
    let arguments = serde_json::json!({ "command": "first" });
    events.push(requested(
        session,
        4,
        ("call", "bcode.shell", "shell.run", &arguments),
    ));
    events
}

/// A streaming card moves on with every answer, and never back to nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_streaming_card_never_flickers_bundled_and_installed() {
    for installed in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let session = SessionId::new();
        let mut transcript = Transcript::new(hello(installed, root.path()).await, running(session));
        transcript.live(1, command("step 1."));
        transcript.settle().await;
        assert!(transcript.text().contains("hello dynamic step 1."));
        let mut shown = 1;
        for step in 2..=40 {
            transcript.live(step, command(&format!("step {step}.")));
            let text = transcript.text();
            let (_, now) = text
                .split_once("hello dynamic step ")
                .unwrap_or_else(|| panic!("the card left (installed: {installed}):\n{text}"));
            let now: u64 = now.split_once('.').unwrap().0.parse().unwrap();
            assert!((shown..=step).contains(&now), "{now} after {shown}");
            assert!(installed || now == step, "a bundled card is up to date");
            shown = now;
        }
        // The last state is shown without any further event.
        transcript.settle().await;
        assert!(transcript.text().contains("hello dynamic step 40."));
        // The result is another adapter's card of the same tool.
        let finished = serde_json::json!({ "command": "finished" });
        let update = SessionStreamUpdate::Event(Box::new(BcodeEvent::Session(result(
            session,
            5,
            ("call", "bcode.shell", "bcode.shell.run"),
            finished,
        ))));
        let _ = transcript
            .host
            .ingest_stream_update(&update, false, transcript.now);
        let text = transcript.text();
        assert!(text.contains("hello dynamic"), "{text}");
        transcript.settle().await;
        let text = transcript.text();
        assert!(text.contains("hello dynamic finished"), "{text}");
        drop(transcript);
    }
}

/// A card that does not fit into an answer shows as it would without the plugin, and so do all
/// of a frontend that is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_card_falls_back_and_leaves_the_others() {
    let root = tempfile::tempdir().unwrap();
    let session = SessionId::new();
    let mut events = conversation(session, 1);
    let long = "x".repeat(bcode_plugin_sdk::MAX_SERVICE_REQUEST_BYTES);
    for (sequence, (call, command)) in (4..).zip([("short", "first"), ("long", &long)]) {
        events.push(result(
            session,
            sequence,
            (call, "bcode.shell", "bcode.shell.run"),
            serde_json::json!({ "command": command }),
        ));
    }
    let mut transcript = Transcript::new(hello(true, root.path()).await, events);
    transcript.settle().await;
    let text = transcript.text();
    assert!(text.contains("hello dynamic first"), "{text}");
    assert_eq!(text.matches("Hello user shell").count(), 1, "{text}");
    assert!(!waits(&text), "{text}");

    transcript.presentation.shutdown_frontend_commands();
    transcript
        .app
        .set_plugin_presentation(Arc::clone(&transcript.presentation));
    transcript.region.width = 70;
    let text = transcript.text();
    assert!(!text.contains("hello dynamic"), "{text}");
    assert!(!waits(&text), "{text}");
    drop(transcript);
}
