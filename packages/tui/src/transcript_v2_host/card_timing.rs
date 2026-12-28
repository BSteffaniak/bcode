//! Timing probe of a long transcript of bundled tool cards: opening, scrolling, a new width and
//! streaming. Run alone in release mode with `--ignored --nocapture --test-threads=1`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use bcode_ipc::Event as BcodeEvent;
use bcode_session_models::{
    SessionEvent, SessionEventKind, SessionId, SessionLiveEvent, SessionLiveEventKind,
    ToolArtifact, ToolInvocationResult, ToolInvocationResultRecord,
};
use bmux_tui::event::{MouseEvent, MouseEventKind};
use bmux_tui::geometry::Point;

use super::TranscriptV2Host;
use super::test_fixtures::{REGION, attached_with_events, conversation, event, paint};
use crate::app::BmuxApp;
use crate::history_flow::SessionStreamUpdate;

const TURNS: u64 = 150;
const SCHEMA: &str = "bcode.tool.request.shell.run";

fn payload(call: &str, lines: usize, streaming: bool) -> serde_json::Value {
    let output = (0..lines)
        .map(|line| format!("\u{1b}[3{}mline {line} of {call}\u{1b}[0m", line % 8))
        .collect::<Vec<_>>()
        .join("\r\n");
    serde_json::json!({ "arguments": { "command": "seq 40" }, "_bcode_runtime": {
        "live_state_key": call, "columns": 80, "rows": 24, "streaming": streaming, "output": output,
    }})
}

fn requested(session: SessionId, sequence: u64, call: &str) -> SessionEvent {
    event(
        session,
        sequence,
        SessionEventKind::ToolCallRequested {
            tool_call_id: call.to_owned(),
            producer_plugin_id: Some("bcode.shell".to_owned()),
            tool_name: "shell.run".to_owned(),
            arguments_json: r#"{"command":"seq 40"}"#.to_owned(),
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

fn events(session: SessionId) -> Vec<SessionEvent> {
    let mut events = Vec::new();
    for (turn, message) in conversation(session, TURNS).chunks(3).enumerate() {
        let next = u64::try_from(events.len()).unwrap() + 1;
        let shell = format!("shell-{turn}");
        let git = format!("git-{turn}");
        let clone = serde_json::json!({ "owner": "o", "repo": "r", "path": "/tmp/r",
            "git_ref": "main", "commit": "0123456789abcdef", "already_exists": false });
        let mut question = message[0].clone();
        question.sequence = next;
        let mut answer = message[2].clone();
        answer.sequence = next + 5;
        events.extend([
            question,
            requested(session, next + 1, &shell),
            result(
                session,
                next + 2,
                (&shell, "bcode.shell", SCHEMA),
                payload(&shell, 40, false),
            ),
            requested(session, next + 3, &git),
            result(
                session,
                next + 4,
                (&git, "bcode.git", "bcode.git.clone_result"),
                clone,
            ),
            answer,
        ]);
    }
    events
}

/// Bring every card up to date.
fn settle(host: &mut TranscriptV2Host, app: &mut BmuxApp, at: Instant) {
    while host.sync_render_inputs(app, at) {}
}

fn report(phase: &str, mut samples: Vec<Duration>) {
    samples.sort_unstable();
    let total: Duration = samples.iter().sum();
    let at = |part: usize| samples[(samples.len() - 1) * part / 100].as_micros();
    println!(
        "CARDS {phase}: n={} mean={}us p50={}us p95={}us p99={}us",
        samples.len(),
        total.as_micros() / samples.len() as u128,
        at(50),
        at(95),
        at(99)
    );
}

#[test]
#[ignore = "offline timing probe; compare distributions, not wall-clock assertions"]
fn long_transcript_of_bundled_cards() {
    let presentation = Arc::new(crate::plugin_tui::fixture::presentation(&[
        bcode_plugin::StaticBundledPlugin::from_definition(
            include_str!("../../../../plugins/shell-plugin/bcode-plugin.toml"),
            bcode_shell_plugin::plugin_definition,
        ),
        bcode_plugin::StaticBundledPlugin::from_definition(
            include_str!("../../../../plugins/git-plugin/bcode-plugin.toml"),
            bcode_git_plugin::plugin_definition,
        ),
    ]));
    let (mut opening, mut widths) = (Vec::new(), Vec::new());
    let (mut scrolling, mut streaming) = (Vec::new(), Vec::new());
    for _ in 0..5 {
        let session = SessionId::new();
        let at = Instant::now();
        let mut events = events(session);
        let last = u64::try_from(events.len()).unwrap();
        events.push(requested(session, last + 1, "live"));
        let mut host = attached_with_events(session, events, at);
        let mut app = BmuxApp::new_with_history(Some(session), &[], &[]);
        app.set_plugin_presentation(Arc::clone(&presentation));
        let started = Instant::now();
        settle(&mut host, &mut app, at);
        opening.push(started.elapsed());
        assert_ne!(paint(&mut host, at, Duration::ZERO).row(REGION.y), "");

        let wheel = MouseEvent::new(MouseEventKind::ScrollUp, Point::new(5, 5));
        for step in 0..1000_u64 {
            let at = at + Duration::from_millis(step * 16);
            let started = Instant::now();
            let _ = host.handle_mouse(wheel, 3, None, at);
            settle(&mut host, &mut app, at);
            let _ = paint(&mut host, at, Duration::ZERO);
            scrolling.push(started.elapsed());
        }

        let at = at + Duration::from_secs(60);
        for revision in 1..=300_u64 {
            let at = at + Duration::from_millis(revision * 16);
            let update = SessionStreamUpdate::Event(Box::new(BcodeEvent::SessionLive(live(
                session, revision,
            ))));
            let started = Instant::now();
            let _ = host.ingest_stream_update(&update, false, at);
            settle(&mut host, &mut app, at);
            let _ = paint(&mut host, at, Duration::ZERO);
            streaming.push(started.elapsed());
        }

        for width in [44, 48] {
            let region = bmux_tui::geometry::Rect { width, ..REGION };
            let started = Instant::now();
            host.sync_geometry(region, at);
            settle(&mut host, &mut app, at);
            widths.push(started.elapsed());
        }
        drop(app);
    }
    report("open", opening);
    report("scroll", scrolling);
    report("stream", streaming);
    report("width", widths);
}

fn live(session: SessionId, revision: u64) -> SessionLiveEvent {
    let lines = usize::try_from(revision).unwrap().min(200);
    SessionLiveEvent {
        session_id: session,
        kind: SessionLiveEventKind::ToolPresentationUpdated {
            update: bcode_tool::ToolPresentationUpdate {
                invocation_id: "live".to_owned(),
                producer_id: "bcode.shell".to_owned(),
                generation: 1,
                revision,
                identity: bcode_tool::ToolPresentationIdentity::Primary,
                retention: bcode_tool::ToolPresentationRetention::ActiveOnly,
                schema: SCHEMA.to_owned(),
                schema_version: 1,
                artifact: None,
                payload: payload("live", lines, true),
            },
        },
    }
}
