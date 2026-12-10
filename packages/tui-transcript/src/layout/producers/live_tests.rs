//! Streaming live modes: what each kind shows while it streams under `render`, `source` and
//! `hidden`, and that completed content renders the same in every mode.

use bcode_session_view_models::{
    ChatMessageView, StreamingLiveMode, ToolRequestDraftView, TranscriptViewItem,
    TranscriptViewItemId, TranscriptViewItemKind,
};
use bmux_tui::buffer::Buffer;
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;

use crate::layout::context::{RenderConfig, StreamingLive};
use crate::sample::SampleLayout;
use crate::units::structure::StructureConfig;

const REPLY: &str = "# Plan\n\n| Step | Owner |\n|---|---|\n| Parse | **engine** |\n\n\
                     ```page id=report title=\"Report\"\n<h1>Report</h1>\n<p>Gro";
const REASONING: &str = "Check the *table* first, then the page.";
const ARGUMENTS: &str = r#"{"path":"notes.md","content":"draft"#;

fn item(id: &str, streaming: bool, kind: TranscriptViewItemKind) -> TranscriptViewItem {
    TranscriptViewItem {
        id: TranscriptViewItemId::new(id),
        revision: 1,
        sequence: None,
        timestamp_ms: None,
        output_location: None,
        streaming,
        kind,
    }
}

fn items(streaming: bool) -> Vec<TranscriptViewItem> {
    vec![
        item(
            "reasoning",
            streaming,
            TranscriptViewItemKind::ReasoningMessage {
                message: ChatMessageView::markdown(REASONING),
            },
        ),
        item(
            "reply",
            streaming,
            TranscriptViewItemKind::AssistantMessage {
                message: ChatMessageView::markdown(REPLY),
            },
        ),
        item(
            "draft",
            streaming,
            TranscriptViewItemKind::ToolRequestDraft {
                draft: ToolRequestDraftView {
                    output_location: None,
                    turn_id: "turn".to_owned(),
                    tool_call_id: "call".to_owned(),
                    tool_name: "write".to_owned(),
                    producer_plugin_id: None,
                    schema: "example.request-draft".to_owned(),
                    schema_version: 1,
                    placement: bcode_session_models::ToolContributionPlacement::Request,
                    generation: 1,
                    revision: 1,
                    argument_bytes: ARGUMENTS.len(),
                    preview_start_offset: 0,
                    preview: ARGUMENTS.to_owned(),
                    truncated: false,
                },
            },
        ),
    ]
}

fn rendered(items: &[TranscriptViewItem], live: StreamingLive) -> String {
    let mut render = RenderConfig::default();
    render.markdown.streaming = live;
    let layout = SampleLayout::new(items, StructureConfig::default(), &render, 72);
    let height = u16::try_from(layout.height()).unwrap_or(u16::MAX).max(1);
    let mut buffer = Buffer::empty(Rect::new(0, 0, 72, height));
    let mut frame = Frame::new(&mut buffer);
    layout.paint(&mut PaintCx::new(&mut frame));
    (0..height)
        .map(|row| {
            frame
                .buffer()
                .row_symbols(row)
                .unwrap_or_default()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

const fn all(mode: StreamingLiveMode) -> StreamingLive {
    StreamingLive {
        markdown: mode,
        reasoning: mode,
        pages: mode,
        tool_previews: mode,
    }
}

#[test]
fn render_formats_streaming_text_and_keeps_an_open_page_fence_as_code() {
    let text = rendered(&items(true), all(StreamingLiveMode::Render));
    // Formatted: the heading and table lose their Markdown markers.
    assert!(!text.contains("# Plan"), "{text}");
    assert!(!text.contains("|---|"), "{text}");
    assert!(text.contains("engine"), "{text}");
    assert!(!text.contains("**engine**"), "{text}");
    // Until pages render live, an open fence shows its source.
    assert!(text.contains("<h1>Report</h1>"), "{text}");
    assert!(text.contains("notes.md"), "{text}");
}

#[test]
fn source_shows_the_unformatted_text_as_it_arrives() {
    let text = rendered(&items(true), all(StreamingLiveMode::Source));
    assert!(text.contains("# Plan"), "{text}");
    assert!(text.contains("| Parse | **engine** |"), "{text}");
    assert!(text.contains("```page id=report"), "{text}");
    assert!(text.contains("Check the *table* first"), "{text}");
    assert!(text.contains(r#"{"path":"notes.md""#), "{text}");
}

#[test]
fn hidden_shows_one_progress_line_per_kind() {
    let text = rendered(&items(true), all(StreamingLiveMode::Hidden));
    assert!(text.contains("writing… "), "{text}");
    assert!(text.contains("reasoning… "), "{text}");
    for hidden in [
        "Plan",
        "Parse",
        "Report</h1>",
        "table",
        "notes.md\",\"content",
    ] {
        assert!(!text.contains(hidden), "{hidden}: {text}");
    }
}

#[test]
fn a_hidden_page_fence_inside_rendered_markdown_shows_a_progress_note() {
    let live = StreamingLive {
        pages: StreamingLiveMode::Hidden,
        ..all(StreamingLiveMode::Render)
    };
    let text = rendered(&items(true), live);
    assert!(text.contains("engine"), "{text}");
    assert!(text.contains("Writing page Report… "), "{text}");
    assert!(!text.contains("<h1>"), "{text}");

    // Markdown streaming as source keeps its text plain while the page stays hidden.
    let live = StreamingLive {
        markdown: StreamingLiveMode::Source,
        pages: StreamingLiveMode::Hidden,
        ..all(StreamingLiveMode::Render)
    };
    let text = rendered(&items(true), live);
    assert!(text.contains("| Parse | **engine** |"), "{text}");
    assert!(text.contains("Writing page Report… "), "{text}");
}

#[test]
fn completed_content_renders_the_same_in_every_mode() {
    let complete = items(false);
    let expected = rendered(&complete, all(StreamingLiveMode::Render));
    for mode in [StreamingLiveMode::Source, StreamingLiveMode::Hidden] {
        assert_eq!(rendered(&complete, all(mode)), expected, "{mode:?}");
    }
}

#[test]
fn render_lays_a_streaming_fence_out_as_a_streaming_page_block() {
    let mut render = RenderConfig::default();
    render.markdown.pages = true;
    let items = items(true);
    let layout = SampleLayout::new(&items, StructureConfig::default(), &render, 72);
    let height = u16::try_from(layout.height()).unwrap_or(u16::MAX).max(1);
    let mut buffer = Buffer::empty(Rect::new(0, 0, 72, height));
    let mut frame = Frame::new(&mut buffer);
    layout.paint(&mut PaintCx::new(&mut frame));
    let text = (0..height)
        .map(|row| frame.buffer().row_symbols(row).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("writing page"), "{text}");
    assert!(!text.contains("<h1>Report</h1>"), "{text}");
}

#[test]
fn an_unfinished_page_fence_info_line_shows_nothing_yet() {
    let mut render = RenderConfig::default();
    render.markdown.pages = true;
    let items = vec![item(
        "reply",
        true,
        TranscriptViewItemKind::AssistantMessage {
            message: ChatMessageView::markdown("Intro text\n\n```page id=rep"),
        },
    )];
    let layout = SampleLayout::new(&items, StructureConfig::default(), &render, 72);
    let height = u16::try_from(layout.height()).unwrap_or(u16::MAX).max(1);
    let mut buffer = Buffer::empty(Rect::new(0, 0, 72, height));
    let mut frame = Frame::new(&mut buffer);
    layout.paint(&mut PaintCx::new(&mut frame));
    let text = (0..height)
        .map(|row| frame.buffer().row_symbols(row).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Intro text"), "{text}");
    assert!(!text.contains("page"), "{text}");
}
