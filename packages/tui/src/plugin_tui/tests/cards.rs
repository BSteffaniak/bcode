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
use bcode_plugin_models::tui_card::contract::{CardAnswer, CardRequest};
use bcode_session_models::{
    SessionEvent, SessionEventKind, SessionId, SessionLiveEvent, SessionLiveEventKind,
    ToolArtifact, ToolInvocationResult, ToolInvocationResultRecord,
};
use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::{Point, Rect};
use std::time::Duration;

/// A plugin whose own frontend is part of this program, or the dynamic library that the variable
/// `artifact` names.
struct PluginWithFrontend {
    id: &'static str,
    artifact: &'static str,
    bundled: StaticBundledPlugin,
}

const GIT: PluginWithFrontend = PluginWithFrontend {
    id: "bcode.git",
    artifact: "BCODE_GIT_FRONTEND_ARTIFACT",
    bundled: StaticBundledPlugin::from_definition(
        include_str!("../../../../../plugins/git-plugin/bcode-plugin.toml"),
        bcode_git_plugin::plugin_definition,
    ),
};

const SHELL: PluginWithFrontend = PluginWithFrontend {
    id: "bcode.shell",
    artifact: "BCODE_SHELL_FRONTEND_ARTIFACT",
    bundled: StaticBundledPlugin::from_definition(
        include_str!("../../../../../plugins/shell-plugin/bcode-plugin.toml"),
        bcode_shell_plugin::plugin_definition,
    ),
};

const FILESYSTEM: PluginWithFrontend = PluginWithFrontend {
    id: "bcode.filesystem",
    artifact: "BCODE_FILESYSTEM_FRONTEND_ARTIFACT",
    bundled: StaticBundledPlugin::from_definition(
        include_str!("../../../../../plugins/filesystem-plugin/bcode-plugin.toml"),
        bcode_filesystem_plugin::plugin_definition,
    ),
};

const QUESTION: PluginWithFrontend = PluginWithFrontend {
    id: "bcode.question",
    artifact: "BCODE_QUESTION_FRONTEND_ARTIFACT",
    bundled: StaticBundledPlugin::from_definition(
        include_str!("../../../../../plugins/question-plugin/bcode-plugin.toml"),
        bcode_question_plugin::plugin_definition,
    ),
};

const HELLO_EXAMPLE: PluginWithFrontend = PluginWithFrontend {
    id: HELLO,
    artifact: "BCODE_HELLO_FRONTEND_ARTIFACT",
    bundled: StaticBundledPlugin::from_definition(
        include_str!("../../../../../examples/hello-plugin/bcode-plugin.toml"),
        bcode_hello_plugin::plugin_definition,
    ),
};

/// The presentation of `plugins`, their frontends from dynamic libraries if `installed`, and of
/// the bundled plugin `other`.
fn presentation(
    plugins: &[PluginWithFrontend],
    installed: bool,
    other: Option<StaticBundledPlugin>,
) -> PluginTuiPresentation {
    let bundled: Vec<_> = plugins.iter().map(|plugin| plugin.bundled).collect();
    let bundled = [bundled, other.into_iter().collect()].concat();
    if !installed {
        return super::fixture::presentation(&bundled);
    }
    let selection = bcode_plugin::PluginSelection::all_enabled();
    let runtime = super::fixture::runtime(&selection, &bundled).expect("backend");
    let deployment = |plugin: &PluginWithFrontend| {
        let artifact = plugin.artifact;
        let artifact = std::env::var_os(artifact)
            .unwrap_or_else(|| panic!("package the plugin fixtures, which sets {artifact}"));
        let manifests = runtime.registry().manifests();
        let manifest = manifests.values().find(|manifest| manifest.id == plugin.id);
        SelectedFrontendDeployment {
            manifest: manifest.expect("a manifest").clone(),
            deployment: bcode_plugin::FrontendDeployment::Native(artifact.into()),
            config: super::fixture::config(plugin.id),
        }
    };
    let deployments = plugins.iter().map(deployment).collect();
    // Loading waits for the frontend.
    tokio::task::block_in_place(|| {
        PluginTuiPresentation::with_selected_frontend_deployments(
            runtime,
            bcode_config::TuiVisualAdapterConfig::default(),
            deployments,
            None,
        )
    })
    .expect("the packaged frontends")
}

/// A terminal tells the daemon that the user can answer questions there, or the tool fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn questions_can_be_answered_bundled_and_installed() {
    for installed in [false, true] {
        let presentation = presentation(&[QUESTION], installed, None);
        let stated = presentation.interaction_adapters();
        assert_eq!(stated.len(), 1, "installed: {installed}");
        let adapter = |schema_version| {
            presentation.interaction_adapter(
                "bcode.question",
                "bcode.question.request",
                schema_version,
            )
        };
        assert_eq!(adapter(1).as_ref(), stated.first());
        assert_eq!(adapter(2), None);
        let surface = stated[0].tui_surface_kind.as_deref().expect("a surface");
        let owner = presentation.surface_owner("bcode.question", surface);
        assert_eq!(owner.expect("declared"), "bcode.question");
        drop(presentation);
    }
    assert_eq!(git(false).interaction_adapters(), []);
}

/// The git plugin's own frontend, from its dynamic library if `installed`.
pub fn git(installed: bool) -> PluginTuiPresentation {
    presentation(&[GIT], installed, None)
}

/// The shell plugin's own frontend, from its dynamic library if `installed`.
pub fn shell(installed: bool) -> PluginTuiPresentation {
    presentation(&[SHELL], installed, None)
}

fn filesystem(installed: bool) -> PluginTuiPresentation {
    presentation(&[FILESYSTEM], installed, None)
}

/// [`shell`] and [`git`] in one presentation.
pub fn shell_and_git(installed: bool) -> PluginTuiPresentation {
    presentation(&[SHELL, GIT], installed, None)
}

/// [`shell`], beside a bundled plugin whose frontend is `other`.
pub fn shell_beside(installed: bool, other: PluginTuiRegistry) -> PluginTuiPresentation {
    let presentation = presentation(&[SHELL], installed, Some(fixture_plugin()));
    presentation
        .registries
        .lock()
        .unwrap()
        .insert(FIXTURE_ID.to_owned(), Arc::new(other));
    presentation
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

/// Hand `chunk` to its adapter, and what it did with it.
async fn deliver(
    presentation: &PluginTuiPresentation,
    chunk: &PluginTuiArtifactChunk,
) -> Result<bool, String> {
    let delivery = presentation.deliver_artifact_chunk(chunk)?;
    if delivery != ArtifactDelivery::Pending {
        return Ok(delivery == ArtifactDelivery::Taken);
    }
    loop {
        if let Some((answered, taken)) = presentation.take_artifact_answers().pop() {
            assert_eq!(*answered, *chunk);
            return taken;
        }
        answered(presentation).await;
    }
}

/// The input that tells the shell command `call` of a viewport.
async fn viewport_input(
    presentation: &PluginTuiPresentation,
    call: &str,
    width: u16,
) -> Option<serde_json::Value> {
    let schema = "bcode.tool.request.shell.run";
    let viewport = bmux_tui::geometry::Size { width, height: 9 };
    loop {
        let input = presentation.viewport_input(call, "bcode.shell", schema, 1, viewport);
        if input.is_some() || presentation.cards_are_settled() {
            return input.map(|input| input.payload);
        }
        answered(presentation).await;
        let _ = presentation.take_viewport_answers();
    }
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
            if self.presentation.cards_are_settled() {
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

/// The recording of a command that shows `output` and ends, in two parts.
pub fn recording(call: &str, output: &str) -> [PluginTuiArtifactChunk; 2] {
    let [started, ended] = <[_; 2]>::try_from(recording_of(call, &[output])).unwrap();
    [started, ended]
}

/// The recording of a command that shows `outputs` one after the other and ends: a part for each,
/// and one for the end.
pub fn recording_of(call: &str, outputs: &[&str]) -> Vec<PluginTuiArtifactChunk> {
    let root = tempfile::tempdir().unwrap();
    let recorded = |outputs: &[&str]| {
        let path = root.path().join("command.bcsr");
        let mut writer =
            bcode_shell_plugin::recording::ShellRecordingWriter::create(&path, 80, 24).unwrap();
        let start = std::fs::metadata(path.with_extension("shell-recording.partial"));
        for output in outputs.iter().filter(|output| !output.is_empty()) {
            writer.write_replay_output(1, output.as_bytes()).unwrap();
        }
        writer.finish(2, Some(0), None, false, false).unwrap();
        (
            std::fs::read(path).unwrap(),
            usize::try_from(start.unwrap().len()).unwrap(),
        )
    };
    let (empty, start) = recorded(&[]);
    let (bytes, _) = recorded(outputs);
    let ends = (1..=outputs.len())
        .map(|shown| recorded(&outputs[..shown]).0.len() - (empty.len() - start))
        .chain([bytes.len()]);
    let mut from = 0;
    ends.map(|end| {
        let offset = std::mem::replace(&mut from, end);
        let total_bytes = u64::try_from(end).unwrap();
        PluginTuiArtifactChunk {
            tool_call_id: call.to_owned(),
            artifact_id: "recording".to_owned(),
            reference_key: "shell_recording".to_owned(),
            producer_plugin_id: "bcode.shell".to_owned(),
            schema: "bcode.tool.request.shell.run".to_owned(),
            schema_version: 1,
            content_type: Some("application/x-bcode-shell-recording; version=3".to_owned()),
            offset: u64::try_from(offset).unwrap(),
            total_bytes,
            revision: total_bytes,
            finalized: end == bytes.len(),
            bytes: bytes[offset..end].to_vec(),
        }
    })
    .collect()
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

/// A command's card follows its recording, and its viewport is told to the command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_cards_look_the_same_bundled_and_installed() {
    let session = SessionId::new();
    let output = "\x1b[32mgreen\x1b[0m \u{754c}\r\nname? ";
    let mut looks = Vec::new();
    for installed in [false, true] {
        let mut transcript = Transcript::new(shell(installed), running(session));
        let mut live = command("first");
        live["_bcode_runtime"] = serde_json::json!({
            "live_state_key": "call", "columns": 80, "rows": 24, "streaming": true,
        });
        transcript.live(1, live);
        transcript.settle().await;
        let mut seen = vec![transcript.text()];
        for part in recording("call", output) {
            assert_eq!(deliver(&transcript.presentation, &part).await, Ok(true));
            transcript.settle().await;
            let text = transcript.text();
            assert!(text.contains("name?"), "installed {installed}: {text}");
            seen.push(text);
            for width in [100, 40, 80] {
                seen.push(format!(
                    "{:?}",
                    viewport_input(&transcript.presentation, "call", width).await
                ));
            }
        }
        for width in [34, 80] {
            transcript.region.width = width;
            transcript.settle().await;
            for rows in [1, 5] {
                seen.push(format!("{:?}", transcript.look(rows)));
            }
        }
        // Bytes that do not follow the last ones are refused, bundled or not.
        let [_, gap] = recording("call", &"more\r\n".repeat(60));
        seen.push(format!(
            "{:?}",
            deliver(&transcript.presentation, &gap).await.unwrap_err()
        ));
        looks.push(seen);
        drop(transcript);
    }
    let (installed, bundled) = (looks.pop().unwrap(), looks.pop().unwrap());
    assert!(bundled.iter().any(|seen| seen.contains("resize")));
    for (installed, bundled) in installed.iter().zip(&bundled) {
        assert_eq!(installed, bundled);
    }
}

/// A changed file whose contents are artifacts shows them once they are there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn filesystem_cards_look_the_same_bundled_and_installed() {
    let session = SessionId::new();
    let schema = "bcode.filesystem.batch";
    let contents = [
        ("file-0-old-0", "one\nbefore\nthree\n"),
        ("file-0-new-0", "one\nafter\nthree\n"),
    ];
    let mut looks = Vec::new();
    for installed in [false, true] {
        let mut events = conversation(session, 1);
        let mut batch = result(
            session,
            4,
            ("call", "bcode.filesystem", schema),
            serde_json::json!({ "version": 1, "files": [{
                "path": "a.rs", "status": "committed", "change": { "omitted": true },
            }] }),
        );
        if let SessionEventKind::ToolInvocationResultRecorded { record } = &mut batch.kind
            && let Some(ToolInvocationResult::Artifact { artifact }) = &mut record.result
        {
            artifact.refs = contents
                .map(|(key, content)| bcode_session_models::ToolArtifactRef {
                    key: key.to_owned(),
                    content_type: Some("application/octet-stream".to_owned()),
                    byte_len: Some(u64::try_from(content.len()).unwrap()),
                    storage_uri: None,
                    metadata: None,
                })
                .into();
        }
        events.push(batch);
        let mut transcript = Transcript::new(filesystem(installed), events);
        transcript.settle().await;
        let mut seen = vec![transcript.text()];
        assert!(!seen[0].contains("after"), "{}", seen[0]);
        for (key, content) in contents {
            let chunk = PluginTuiArtifactChunk {
                tool_call_id: "call".to_owned(),
                artifact_id: "call".to_owned(),
                reference_key: key.to_owned(),
                producer_plugin_id: "bcode.filesystem".to_owned(),
                schema: schema.to_owned(),
                schema_version: 1,
                content_type: Some("application/octet-stream".to_owned()),
                offset: 0,
                total_bytes: u64::try_from(content.len()).unwrap(),
                revision: 1,
                finalized: true,
                bytes: content.as_bytes().to_vec(),
            };
            assert_eq!(deliver(&transcript.presentation, &chunk).await, Ok(true));
        }
        transcript.settle().await;
        let text = transcript.text();
        assert!(text.contains("after"), "installed {installed}: {text}");
        for width in [80, 40] {
            transcript.region.width = width;
            transcript.settle().await;
            seen.push(format!("{:?}", transcript.look(2)));
        }
        looks.push(seen);
        drop(transcript);
    }
    let (installed, bundled) = (looks.pop().unwrap(), looks.pop().unwrap());
    for (installed, bundled) in installed.iter().zip(&bundled) {
        assert_eq!(installed, bundled);
    }
}

/// Cards of `presentation` for a browser.
fn browser(presentation: PluginTuiPresentation) -> super::super::browser_cards::BrowserCards {
    let config = bcode_config::TuiConfig::default();
    let project = std::path::Path::new("/");
    let (theme, _) = crate::theme::resolve_configured_theme_with_definition(&config, project);
    super::super::browser_cards::BrowserCards::new(presentation, &config, &theme)
}

fn clone_request(width: u16, path: &str) -> CardRequest {
    CardRequest {
        card: "item".to_owned(),
        invocation_id: "call".to_owned(),
        schema: "bcode.git.clone_result".to_owned(),
        schema_version: 1,
        producer_plugin_id: Some("bcode.git".to_owned()),
        payload: serde_json::json!({
            "owner": "owner", "repo": "repository", "git_ref": "main", "path": path,
            "commit": "0123456789abcdef", "already_exists": false,
        }),
        width,
        presentation: None,
        streaming_live: None,
    }
}

fn shown_text(answer: &CardAnswer) -> String {
    let card = answer.card.as_ref().expect("a card");
    let row = |row: &Vec<_>| row.iter().map(span_text).collect::<String>();
    card.visual
        .rows
        .iter()
        .map(row)
        .collect::<Vec<_>>()
        .join("\n")
}

fn span_text(span: &bcode_plugin_models::tui_card::contract::VisualSpan) -> &str {
    &span.text
}

/// A browser gets what the terminal would show, also of a plugin that is a dynamic library, and
/// always of the payload that it sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn browser_cards_are_the_same_bundled_and_installed() {
    let mut looks = Vec::new();
    for installed in [false, true] {
        let cards = browser(git(installed));
        let mut seen = Vec::new();
        for (width, path) in [(80, "/first"), (80, "/second"), (30, "/second")] {
            let request = clone_request(width, path);
            let answer = cards.show("session", request).await.unwrap();
            assert!(answer.supported);
            assert_eq!(answer.card.as_ref().unwrap().plugin_id, "bcode.git");
            assert!(shown_text(&answer).contains(path), "{answer:?}");
            seen.push(answer);
        }
        // Everybody who asks at once gets an answer to what they asked.
        let mut asked = tokio::task::JoinSet::new();
        for reader in 0..12 {
            let (cards, path) = (cards.clone(), format!("/for/{reader}"));
            asked.spawn(async move {
                let request = clone_request(60, &path);
                let answer = cards.show(&reader.to_string(), request).await.unwrap();
                assert!(shown_text(&answer).contains(&path), "{answer:?}");
            });
        }
        asked.join_all().await;
        let mut unknown = clone_request(80, "/path");
        "nobody.knows".clone_into(&mut unknown.schema);
        let answer = cards.show("session", unknown).await.unwrap();
        assert!(!answer.supported && answer.card.is_none());
        for width in [0, u16::MAX] {
            let request = clone_request(width, "/path");
            assert!(cards.show("session", request).await.is_err());
        }
        drop(cards);
        looks.push(seen);
    }
    assert_eq!(looks[0], looks[1]);
}

/// A plugin that nobody here knows shows its card in a browser, and one that is gone or whose
/// card does not fit is not waited for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_shows_cards_of_any_plugin_and_waits_for_none_that_is_gone() {
    let root = tempfile::tempdir().unwrap();
    let cards = browser(hello(true, root.path()).await);
    let request = |command: &str| CardRequest {
        schema: "bcode.shell.run".to_owned(),
        producer_plugin_id: Some("bcode.shell".to_owned()),
        payload: serde_json::json!({ "command": command }),
        ..clone_request(70, "")
    };
    let answer = cards.show("session", request("first")).await.unwrap();
    assert!(shown_text(&answer).contains("hello dynamic first"));
    assert_eq!(answer.card.unwrap().plugin_id, HELLO);
    let long = "x".repeat(bcode_plugin_sdk::MAX_SERVICE_REQUEST_BYTES);
    let answer = cards.show("session", request(&long)).await.unwrap();
    assert!(answer.supported && answer.card.is_none());
    cards.presentation().shutdown_frontend_commands();
    let answer = cards.show("session", request("second")).await.unwrap();
    assert!(answer.card.is_none());
    drop(cards);
}

/// A plugin that panics while it draws a card costs no card of others, and is not waited for. A
/// loaded frontend ends with it, and shows no cards any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_that_panics_costs_a_browser_only_its_own_cards_bundled_and_installed() {
    for installed in [false, true] {
        let cards = browser(presentation(&[HELLO_EXAMPLE, GIT], installed, None));
        let run = |command: &str| CardRequest {
            schema: "bcode.shell.run".to_owned(),
            producer_plugin_id: Some("bcode.shell".to_owned()),
            payload: serde_json::json!({ "command": command }),
            ..clone_request(70, "")
        };
        let answer = cards.show("session", run("first")).await.unwrap();
        assert!(shown_text(&answer).contains("hello dynamic first"));
        let answer = cards.show("session", run("fail")).await.unwrap();
        assert!(answer.card.is_none(), "{answer:?}");
        let clone = clone_request(70, "/clone");
        let answer = cards.show("session", clone).await.unwrap();
        assert!(shown_text(&answer).contains("/clone"));
        let answer = cards.show("session", run("second")).await.unwrap();
        assert_eq!(answer.card.is_none(), installed);
        drop(cards);
    }
}
