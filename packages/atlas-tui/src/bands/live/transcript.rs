//! The live transcript: every resident [`TranscriptViewItem`] as a keyed virtual-list item.
//!
//! The renderer consumes only the shared semantic projection (`SessionView` snapshots). Item
//! presentation (markers, collapsed tool calls, previews) is Atlas's own; measurement, wrapping
//! and clipping are BMUX's ([`TextBlock`], the Markdown renderer, the virtual list).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;

use bcode_session_models::SessionId;
use bcode_session_view_models::{
    ChatMessageView, ReasoningContentAvailability, TextFormat, ToolInvocationView,
    ToolInvocationViewStatus, ToolResultView, TranscriptViewItem, TranscriptViewItemKind,
};
use bmux_markdown::MarkdownTheme;
use bmux_tui::component::{
    Component, ComponentRevision, Constraints, Element, LayoutCx, LayoutNode,
};
use bmux_tui::composition::{Column, SizeBox, TextBlock};
use bmux_tui::paint::PaintCx;
use bmux_tui::style::Style;
use bmux_tui::text::{Line, Span, Text, TextWrap};
use bmux_tui_components::virtual_list::{ListPosition, VirtualItemSource, VirtualListState};

use super::markdown::{MarkdownBody, MarkdownCache, Selectable};
use super::widgets::{Gutter, Toggle};
use crate::theme::AtlasTheme;

/// Logical lines of a tool's arguments or result shown when it is expanded (a preview limit,
/// not a measurement: each line still wraps through BMUX).
pub const TOOL_PREVIEW_LINES: usize = 40;
/// Bytes of a tool argument summary kept on its header row.
pub const TOOL_SUMMARY_BYTES: usize = 160;
/// Logical lines of finished reasoning shown while it is collapsed.
pub const REASONING_COLLAPSED_LINES: usize = 1;

/// Presentation state of one panel's transcript: caller-owned, ephemeral, renderer-only.
#[derive(Debug)]
pub struct TranscriptUi {
    /// Scroll position and measured rows.
    pub list: RefCell<VirtualListState<String>>,
    /// Rendered Markdown bodies of resident items.
    pub markdown: RefCell<MarkdownCache>,
    /// Items flipped from their default: tools expanded; reasoning collapsed while it streams,
    /// or expanded once finished.
    pub toggled: BTreeSet<String>,
    /// Item toggles pressed during the last event routing, drained by the panel.
    pub pressed: RefCell<Vec<String>>,
    /// The text of each selectable content painted (`{item}#t` or `{item}#{row}`), for copying
    /// a selection; bounded by the resident items ([`Self::retain`]).
    pub selectable: RefCell<BTreeMap<String, String>>,
    /// Rows reserved after an item for the inline child cards it spawned, per child, in screen
    /// rows at the size the transcript is drawn.
    reserved: BTreeMap<String, Vec<(SessionId, u64)>>,
}

impl Default for TranscriptUi {
    fn default() -> Self {
        let mut list = VirtualListState::new(1);
        list.set_position(ListPosition::FollowBottom);
        Self {
            list: RefCell::new(list),
            markdown: RefCell::new(MarkdownCache::default()),
            toggled: BTreeSet::new(),
            pressed: RefCell::new(Vec::new()),
            selectable: RefCell::new(BTreeMap::new()),
            reserved: BTreeMap::new(),
        }
    }
}

impl TranscriptUi {
    /// Flip item `key`'s expansion.
    pub fn toggle(&mut self, key: &str) {
        if !self.toggled.remove(key) {
            self.toggled.insert(key.to_owned());
        }
        self.list.get_mut().invalidate(&key.to_owned());
    }

    /// Apply the toggles pressed during event routing; returns whether any applied.
    pub fn drain_pressed(&mut self) -> bool {
        let pressed = std::mem::take(self.pressed.get_mut());
        let any = !pressed.is_empty();
        for key in pressed {
            self.toggle(&key);
        }
        any
    }

    /// Whether the transcript follows its tail.
    #[must_use]
    pub fn following(&self) -> bool {
        self.list.borrow().position().is_follow_bottom()
    }

    /// Collection rows item `key` occupies in the last measured layout: its source-mapped
    /// slot (its reserved child rows included), the geometry a nested child card placed inline
    /// at its spawn item derives from.
    #[must_use]
    pub fn item_rows(&self, key: &str) -> Option<Range<u64>> {
        let list = self.list.borrow();
        let key = key.to_owned();
        let top = list.item_offset(&key)?;
        let height = list.item_height(&key)?;
        Some(top..top.saturating_add(height))
    }

    /// The child slots reserved after item `key`, in order.
    #[must_use]
    pub fn reserved(&self, key: &str) -> &[(SessionId, u64)] {
        self.reserved.get(key).map_or(&[][..], Vec::as_slice)
    }

    /// Rows reserved after item `key` in total.
    #[must_use]
    pub fn reserved_rows(&self, key: &str) -> u64 {
        self.reserved(key).iter().map(|(_, rows)| *rows).sum()
    }

    /// Replace the child slots reserved after items; items whose reservation changed are
    /// measured again.
    pub fn set_reserved(&mut self, reserved: BTreeMap<String, Vec<(SessionId, u64)>>) {
        if reserved == self.reserved {
            return;
        }
        let changed: BTreeSet<String> = reserved
            .iter()
            .filter(|(key, rows)| self.reserved.get(*key) != Some(*rows))
            .map(|(key, _)| key.clone())
            .chain(
                self.reserved
                    .keys()
                    .filter(|key| !reserved.contains_key(*key))
                    .cloned(),
            )
            .collect();
        self.reserved = reserved;
        let list = self.list.get_mut();
        for key in changed {
            list.invalidate(&key);
        }
    }

    /// Forget presentation state of items that left the resident window.
    pub fn retain(&mut self, resident: &BTreeSet<&str>) {
        self.markdown.get_mut().retain(|key| resident.contains(key));
        self.toggled.retain(|key| resident.contains(key.as_str()));
        self.selectable.get_mut().retain(|content, _| {
            content
                .rsplit_once('#')
                .is_some_and(|(key, _)| resident.contains(key))
        });
    }
}

/// The resident items as a lazy virtual-list source.
pub struct TranscriptSource<'a> {
    pub items: &'a [TranscriptViewItem],
    pub ui: &'a TranscriptUi,
    pub theme: &'a AtlasTheme,
    pub markdown: MarkdownTheme,
    /// The selection scope message text registers in.
    pub scope: &'a str,
}

/// Content order between transcript items: an item's rows order after every row of the items
/// before it.
const ITEM_ORDER: u64 = 1 << 20;

impl<'a> TranscriptSource<'a> {
    fn selectable(&'a self, index: usize) -> Selectable<'a> {
        Selectable {
            scope: self.scope,
            order: u64::try_from(index).unwrap_or(u64::MAX >> 21) * ITEM_ORDER,
            texts: &self.ui.selectable,
        }
    }
}

impl VirtualItemSource<String> for TranscriptSource<'_> {
    fn len(&self) -> usize {
        self.items.len()
    }

    fn key(&self, index: usize) -> String {
        self.items[index].id.get().to_owned()
    }

    fn layout_revision(&self, index: usize) -> u64 {
        let item = &self.items[index];
        let mut hasher = DefaultHasher::new();
        item.revision.hash(&mut hasher);
        item.streaming.hash(&mut hasher);
        self.ui.toggled.contains(item.id.get()).hash(&mut hasher);
        self.ui.reserved_rows(item.id.get()).hash(&mut hasher);
        hasher.finish()
    }

    fn build(&self, index: usize) -> Element<'_> {
        let item = &self.items[index];
        let element = build_item(item, self, index);
        let rows = self.ui.reserved_rows(item.id.get());
        if rows == 0 {
            return element;
        }
        // The rows a spawned child's card is drawn over, inline where it was spawned.
        Element::new(
            Column::new()
                .child_element(element)
                .child(SizeBox::new(TextBlock::new("")).height(rows)),
        )
    }

    fn always_reconcile(&self) -> bool {
        // Snapshots replace the bounded resident window wholesale; reconciling its keys each
        // synchronization is bounded by the window.
        true
    }
}

fn marker(symbol: &str, style: Style) -> Line {
    Line::from_spans(vec![Span::styled(format!("{symbol} "), style)])
}

fn wrapped(text: impl Into<Text>, style: Style) -> TextBlock {
    TextBlock::new(text).wrap(TextWrap::Word).style(style)
}

/// One header row: clipped at the width (an explicit choice for a single summary row).
fn header(spans: Vec<Span>) -> TextBlock {
    TextBlock::new(Text::from_lines(vec![Line::from_spans(spans)])).wrap(TextWrap::None)
}

fn build_item<'a>(
    item: &'a TranscriptViewItem,
    source: &'a TranscriptSource<'a>,
    index: usize,
) -> Element<'a> {
    let theme = source.theme;
    let key = item.id.get();
    let toggled = source.ui.toggled.contains(key);
    match &item.kind {
        TranscriptViewItemKind::UserMessage { message } => Element::new(Gutter::new(
            marker("›", theme.user_marker),
            SelectableText {
                block: wrapped(message.text.as_str(), theme.text),
                text: &message.text,
                key,
                select: source.selectable(index),
            },
        )),
        TranscriptViewItemKind::AssistantMessage { message } => Element::new(Gutter::new(
            marker("●", theme.assistant_marker),
            message_body(key, item, message, source, index),
        )),
        TranscriptViewItemKind::SystemMessage { message } => Element::new(Gutter::new(
            marker("·", theme.note),
            wrapped(message.text.as_str(), theme.note),
        )),
        TranscriptViewItemKind::ReasoningMessage { message } => {
            reasoning(key, item, &message.text, None, toggled, source)
        }
        TranscriptViewItemKind::ReasoningActivity { activity } => {
            let text = activity.text();
            let unavailable = match activity.content_availability() {
                ReasoningContentAvailability::Readable => None,
                ReasoningContentAvailability::Filtered => Some("reasoning hidden"),
                ReasoningContentAvailability::Withheld => Some("reasoning withheld by provider"),
                ReasoningContentAvailability::Pending => Some("thinking…"),
            };
            reasoning_owned(key, item, text, unavailable, toggled, source)
        }
        TranscriptViewItemKind::ToolInvocation { tool }
        | TranscriptViewItemKind::ToolRequest { tool } => tool_item(key, tool, toggled, source),
        TranscriptViewItemKind::ToolRequestDraft { draft } => Element::new(Gutter::new(
            marker("⏺", theme.tool_running),
            header(vec![
                Span::styled(draft.tool_name.clone(), theme.tool),
                Span::styled(
                    format!("  preparing… {} bytes", draft.argument_bytes),
                    theme.muted,
                ),
            ]),
        )),
        TranscriptViewItemKind::Permission { permission } => Element::new(Gutter::new(
            marker("⚠", theme.attention),
            wrapped(
                Text::from_lines(vec![Line::from_spans(vec![
                    Span::styled(
                        format!("Permission for {}", permission.tool_name),
                        theme.attention,
                    ),
                    Span::styled(format!(" — {}", permission.state_label()), theme.muted),
                ])]),
                theme.text,
            ),
        )),
        TranscriptViewItemKind::Compaction { compaction } => Element::new(Gutter::new(
            marker("≡", theme.note),
            wrapped(compaction.text.as_str(), theme.note),
        )),
        TranscriptViewItemKind::Interaction { interaction } => {
            let title = interaction
                .title
                .clone()
                .unwrap_or_else(|| interaction.kind.clone());
            let state = if interaction.resolved {
                "answered"
            } else {
                "awaiting answer"
            };
            Element::new(Gutter::new(
                marker("?", theme.attention),
                wrapped(
                    Text::from_lines(vec![Line::from_spans(vec![
                        Span::styled(title, theme.attention),
                        Span::styled(format!(" — {state}"), theme.muted),
                    ])]),
                    theme.text,
                ),
            ))
        }
        TranscriptViewItemKind::Skill { skill } => Element::new(Gutter::new(
            marker("✦", theme.note),
            wrapped(skill.text.as_str(), theme.note),
        )),
        TranscriptViewItemKind::ToolContribution { contribution, .. } => Element::new(Gutter::new(
            marker("◇", theme.note),
            header(vec![Span::styled(
                format!("{} · {}", contribution.producer_id, contribution.schema),
                theme.note,
            )]),
        )),
    }
}

fn message_body<'a>(
    key: &'a str,
    item: &'a TranscriptViewItem,
    message: &'a ChatMessageView,
    source: &'a TranscriptSource<'a>,
    index: usize,
) -> Element<'a> {
    match message.format {
        TextFormat::Markdown => Element::new(MarkdownBody {
            key,
            revision: item.revision,
            source: &message.text,
            streaming: item.streaming,
            theme: source.markdown,
            cache: &source.ui.markdown,
            select: Some(source.selectable(index)),
        }),
        TextFormat::PlainText | TextFormat::Json => Element::new(SelectableText {
            block: wrapped(message.text.as_str(), source.theme.text),
            text: &message.text,
            key,
            select: source.selectable(index),
        }),
    }
}

/// A wrapped text block whose painted graphemes register as selectable text (content
/// `{item}#t`, offsets into `text`), from the block's own measured rows.
struct SelectableText<'a> {
    block: TextBlock,
    text: &'a str,
    key: &'a str,
    select: Selectable<'a>,
}

impl Component for SelectableText<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.block.layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.block.paint(layout, cx);
        let content = format!("{}#t", self.key);
        self.block.register_selection(
            layout,
            cx,
            self.select.scope,
            content.as_str(),
            self.select.order,
            0,
        );
        self.select
            .texts
            .borrow_mut()
            .insert(content, self.text.to_owned());
    }

    fn revision(&self) -> ComponentRevision {
        self.block.revision()
    }
}

fn reasoning<'a>(
    key: &'a str,
    item: &'a TranscriptViewItem,
    text: &'a str,
    unavailable: Option<&'static str>,
    toggled: bool,
    source: &'a TranscriptSource<'a>,
) -> Element<'a> {
    reasoning_owned(key, item, text.to_owned(), unavailable, toggled, source)
}

/// Reasoning: shown whole while it streams; collapsed to its first line once finished, unless
/// the user expanded it (a click on it toggles).
fn reasoning_owned<'a>(
    key: &'a str,
    item: &'a TranscriptViewItem,
    text: String,
    unavailable: Option<&'static str>,
    toggled: bool,
    source: &'a TranscriptSource<'a>,
) -> Element<'a> {
    let theme = source.theme;
    let expanded = item.streaming != toggled;
    let body = if text.is_empty() {
        unavailable.unwrap_or("thinking…").to_owned()
    } else if expanded {
        text
    } else {
        let mut lines = text.lines().filter(|line| !line.trim().is_empty());
        let first: Vec<&str> = lines.by_ref().take(REASONING_COLLAPSED_LINES).collect();
        let more = lines.next().is_some();
        let mut shown = first.join("\n");
        if more {
            shown.push_str(" …");
        }
        shown
    };
    Element::new(Toggle::new(
        key,
        Gutter::new(marker("∴", theme.reasoning), wrapped(body, theme.reasoning)),
        &source.ui.pressed,
    ))
}

const SUMMARY_FIELDS: [&str; 8] = [
    "command",
    "file_path",
    "path",
    "pattern",
    "query",
    "url",
    "description",
    "prompt",
];

/// The first byte boundary at or below `limit`: a preview limit on retained bytes, never a
/// width measurement.
fn clip_bytes(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A short, single-row description of a tool call's arguments.
#[must_use]
pub fn tool_summary(arguments_json: Option<&str>) -> String {
    let Some(arguments) = arguments_json else {
        return String::new();
    };
    let summary = match serde_json::from_str::<serde_json::Value>(arguments) {
        Ok(serde_json::Value::Object(map)) => SUMMARY_FIELDS
            .iter()
            .find_map(|field| map.get(*field).and_then(serde_json::Value::as_str))
            .map_or_else(
                || serde_json::Value::Object(map.clone()).to_string(),
                str::to_owned,
            ),
        Ok(other) => other.to_string(),
        Err(_) => arguments.to_owned(),
    };
    let single = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped = clip_bytes(&single, TOOL_SUMMARY_BYTES);
    if clipped.len() < single.len() {
        format!("{clipped}…")
    } else {
        clipped.to_owned()
    }
}

fn status_mark(
    status: ToolInvocationViewStatus,
    is_error: Option<bool>,
    theme: &AtlasTheme,
) -> (Style, &'static str) {
    match status {
        ToolInvocationViewStatus::Requested => (theme.tool_running, "requested"),
        ToolInvocationViewStatus::Running => (theme.tool_running, "running"),
        ToolInvocationViewStatus::Waiting => (theme.attention, "waiting"),
        ToolInvocationViewStatus::Finished if is_error == Some(true) => {
            (theme.tool_failed, "error")
        }
        ToolInvocationViewStatus::Finished => (theme.tool_ok, "done"),
        ToolInvocationViewStatus::Cancelled => (theme.tool_failed, "cancelled"),
        ToolInvocationViewStatus::Failed => (theme.tool_failed, "failed"),
    }
}

fn preview_lines(text: &str, limit: usize) -> String {
    let mut lines = text.lines();
    let mut shown: Vec<&str> = lines.by_ref().take(limit).collect();
    let rest = lines.count();
    let mut out = std::mem::take(&mut shown).join("\n");
    if rest > 0 {
        let _ = write!(out, "\n… {rest} more lines");
    }
    out
}

fn tool_result_text(tool: &ToolInvocationView) -> Option<String> {
    tool.result_text.clone().or_else(|| match &tool.result {
        Some(ToolResultView::Text { text }) => Some(text.clone()),
        Some(ToolResultView::Json { value }) => Some(value.clone()),
        Some(ToolResultView::Artifact { artifact }) => Some(format!(
            "artifact {} ({})",
            artifact.artifact.artifact_id, artifact.artifact.schema
        )),
        None => None,
    })
}

/// A tool call: a header row (name, argument summary, status), collapsed by default; expanded,
/// its arguments and result previews. A click on it toggles.
fn tool_item<'a>(
    key: &'a str,
    tool: &'a ToolInvocationView,
    expanded: bool,
    source: &'a TranscriptSource<'a>,
) -> Element<'a> {
    let theme = source.theme;
    let (style, status) = status_mark(tool.status, tool.is_error, theme);
    let name = tool.tool_name.clone().unwrap_or_else(|| "tool".to_owned());
    let mut spans = vec![
        Span::styled(name, theme.tool),
        Span::styled(" ", theme.text),
        Span::styled(tool_summary(tool.arguments_json.as_deref()), theme.text),
        Span::styled(format!("  {status}"), style),
    ];
    if let Some(duration) = tool.timing.duration_ms {
        spans.push(Span::styled(
            format!(" {}.{}s", duration / 1000, duration % 1000 / 100),
            theme.muted,
        ));
    }
    let mut column = Column::new().child(header(spans));
    if expanded {
        if let Some(arguments) = tool.arguments_json.as_deref() {
            let pretty = serde_json::from_str::<serde_json::Value>(arguments)
                .ok()
                .and_then(|value| serde_json::to_string_pretty(&value).ok())
                .unwrap_or_else(|| arguments.to_owned());
            column = column.child(
                TextBlock::new(preview_lines(&pretty, TOOL_PREVIEW_LINES))
                    .wrap(TextWrap::Character)
                    .style(theme.muted),
            );
        }
        if let Some(result) = tool_result_text(tool) {
            column = column.child(
                TextBlock::new(preview_lines(&result, TOOL_PREVIEW_LINES))
                    .wrap(TextWrap::Character)
                    .style(theme.text),
            );
        }
    }
    Element::new(Toggle::new(
        key,
        Gutter::new(marker("⏺", style), column),
        &source.ui.pressed,
    ))
}
