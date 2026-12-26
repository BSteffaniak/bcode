//! Session panel renderers for the `Label`, `Card`, `Outline` and `Condensed` bands.
//!
//! Each band is a stack of rows, most important first ([`Rows`]): when a panel is smaller
//! than a band's threshold assumes, the least important rows are the ones left out. Some rows
//! whose tier is pending (details, milestones, the transcript) hold their place with a muted
//! placeholder; others, such as the last result, appear only once their data arrives.

use std::cell::RefCell;
use std::fmt::Write as _;

use bcode_atlas::layout::INLINE_SLOT_ASPECT;
use bcode_atlas_models::DetailBand;
use bcode_atlas_models::plugin::AtlasBadge;
use bcode_session_view_models::{
    ReasoningContentAvailability, SessionViewSnapshot, ToolInvocationView,
    ToolInvocationViewStatus, TranscriptViewItem, TranscriptViewItemKind,
};
use bmux_tui::component::{Component, Constraints, Element, LayoutCx, LayoutId, LayoutNode};
use bmux_tui::composition::{SizeBox, TextBlock};
use bmux_tui::paint::PaintCx;
use bmux_tui::style::Style;
use bmux_tui::text::{Line, Span, TextWrap};

use super::data::{BandData, Cached, ChildRef, SessionData};
use super::live::markdown::{MarkdownBody, MarkdownCache};
use super::live::transcript::tool_summary;
use super::live::widgets::{Gutter, Rule};
use super::parts::{LineRow, Rows, TailRows};
use super::plugin::role_style;
use super::status::Status;
use crate::theme::AtlasTheme;

/// Logical lines of a user message kept at `Condensed`, and the most rows they wrap to.
pub const CONDENSED_USER_LINES: usize = 3;
/// Logical lines of an assistant message kept at `Condensed`, and the most rows they take.
pub const CONDENSED_ASSISTANT_LINES: usize = 4;
/// Most transcript items a `Condensed` band considers, newest last (a work bound).
pub const CONDENSED_MAX_ITEMS: usize = 64;
/// Fewest consecutive successful tool calls folded into one row at `Condensed`.
pub const CONDENSED_TOOL_RUN: usize = 3;
/// Fewest rows of a child's slot inside a `Condensed` transcript, when that many are left.
pub const CHILD_SLOT_ROWS: u64 = 3;
/// Message previews at `Outline`.
pub const OUTLINE_PREVIEWS: usize = 3;
/// Layout identity prefix of a child's slot (followed by the child's session ID).
pub const CHILD_SLOT_PREFIX: &str = "atlas.condensed.child.";

fn dot() -> Span {
    Span::raw(" · ")
}

/// The layout identity of `child`'s slot in a `Condensed` transcript.
#[must_use]
pub fn child_slot_id(child: bcode_session_models::SessionId) -> LayoutId {
    LayoutId::new(format!("{CHILD_SLOT_PREFIX}{child}"))
}

/// The one-row label: glyph, title and the first decoration badge. Used by the `Label` band
/// and by the plane's label level of every band.
#[must_use]
pub fn label_row(session: &SessionData<'_>, data: &BandData<'_>, with_title: bool) -> LineRow {
    let theme = data.theme;
    let status = Status::of(session);
    let mut spans = vec![Span::styled(
        format!("{} ", status.glyph(data.motion)),
        status.kind.style(theme),
    )];
    if with_title {
        spans.push(title_span(session, theme));
    } else {
        spans.push(Span::styled(status.kind.words(), status.kind.style(theme)));
    }
    let badge = decoration_badges(session, DetailBand::Label)
        .into_iter()
        .take(1)
        .map(|badge| badge_span(badge, theme))
        .collect::<Vec<_>>();
    LineRow::with_trailing(Line::from_spans(spans), Line::from_spans(badge))
}

fn title_span(session: &SessionData<'_>, theme: &AtlasTheme) -> Span {
    match (session.title(), session.summary) {
        (Some(title), Cached::Stale(_)) => Span::styled(title.to_owned(), theme.muted),
        (Some(title), _) => Span::styled(title.to_owned(), theme.text),
        (None, Cached::Pending) => Span::styled("loading…", theme.muted),
        (None, _) => Span::styled(short_id(session), theme.muted),
    }
}

fn short_id(session: &SessionData<'_>) -> String {
    let id = session.id.to_string();
    let short: String = id.chars().take(8).collect();
    format!("session {short}")
}

fn decoration_badges<'a>(session: &SessionData<'a>, band: DetailBand) -> Vec<&'a AtlasBadge> {
    session
        .decorations
        .iter()
        .flat_map(|(_, decoration)| decoration.at_band(band).0)
        .collect()
}

fn decoration_lines<'a>(session: &SessionData<'a>, band: DetailBand) -> Vec<&'a str> {
    session
        .decorations
        .iter()
        .filter_map(|(_, decoration)| decoration.at_band(band).1)
        .collect()
}

fn badge_span(badge: &AtlasBadge, theme: &AtlasTheme) -> Span {
    Span::styled(format!("[{}]", badge.label), role_style(badge.role, theme))
}

/// Status glyph, state words and the current operation.
fn status_row(session: &SessionData<'_>, data: &BandData<'_>) -> LineRow {
    let theme = data.theme;
    let status = Status::of(session);
    let style = status.kind.style(theme);
    let mut spans = vec![
        Span::styled(format!("{} ", status.glyph(data.motion)), style),
        Span::styled(status.kind.words(), style),
    ];
    if session.summary.is_stale() {
        spans.push(Span::styled(" ↻", theme.muted));
    }
    if let Some(operation) = status.operation {
        spans.push(dot());
        spans.push(Span::styled(plain_inline(operation), theme.text));
    }
    if let Some(issue) = session.issue {
        spans.push(dot());
        spans.push(Span::styled(format!("⚠ {issue}"), theme.tool_failed));
    }
    LineRow::new(Line::from_spans(spans))
}

fn attention_row(session: &SessionData<'_>, theme: &AtlasTheme) -> Option<LineRow> {
    let words = Status::of(session).attention()?;
    Some(LineRow::new(Line::from_spans(vec![Span::styled(
        format!("⚑ {words}"),
        theme.attention,
    )])))
}

/// Compact count: `950`, `12.3k`, `4.1M`.
#[must_use]
pub fn compact_count(value: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let value_f = value as f64;
    if value < 1_000 {
        value.to_string()
    } else if value < 1_000_000 {
        format!("{:.1}k", value_f / 1_000.0)
    } else {
        format!("{:.1}M", value_f / 1_000_000.0)
    }
}

fn meta_row(session: &SessionData<'_>, theme: &AtlasTheme) -> Option<LineRow> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(glance) = session.glance.get() {
        if let Some(model) = glance.model.as_deref() {
            parts.push(model.to_owned());
        }
        if let Some(tokens) = glance.tokens {
            parts.push(format!("{} tokens", compact_count(tokens)));
        }
        if let Some(cost) = glance.cost_usd {
            parts.push(format!("${cost:.2}"));
        }
    }
    if let Some(children) = session.child_count() {
        parts.push(if children == 1 {
            "1 child".to_owned()
        } else {
            format!("{children} children")
        });
    }
    if parts.is_empty() {
        return session.glance.is_pending().then(|| {
            LineRow::new(Line::from_spans(vec![Span::styled(
                "loading details…",
                theme.muted,
            )]))
        });
    }
    Some(LineRow::new(Line::from_spans(vec![Span::styled(
        parts.join(" · "),
        theme.muted,
    )])))
}

/// One-line previews of Markdown text without its inline emphasis and code markers, so a
/// summary row reads as prose rather than source.
fn plain_inline(text: &str) -> String {
    text.replace("**", "").replace("__", "").replace('`', "")
}

fn result_row(session: &SessionData<'_>, theme: &AtlasTheme) -> Option<LineRow> {
    let preview = session.glance.get()?.last_result_preview.as_deref()?;
    let single = plain_inline(&preview.split_whitespace().collect::<Vec<_>>().join(" "));
    (!single.is_empty()).then(|| {
        LineRow::new(Line::from_spans(vec![
            Span::styled("↳ ", theme.muted),
            Span::styled(single, theme.text),
        ]))
    })
}

fn badges_row(session: &SessionData<'_>, band: DetailBand, theme: &AtlasTheme) -> Option<LineRow> {
    let badges = decoration_badges(session, band);
    if badges.is_empty() {
        return None;
    }
    let mut spans = Vec::new();
    for badge in badges {
        if !spans.is_empty() {
            spans.push(Span::raw(" "));
        }
        spans.push(badge_span(badge, theme));
    }
    Some(LineRow::new(Line::from_spans(spans)))
}

fn decoration_status_rows(
    session: &SessionData<'_>,
    band: DetailBand,
    theme: &AtlasTheme,
    rows: &mut Rows<'_>,
) {
    for line in decoration_lines(session, band) {
        rows.push(LineRow::new(Line::from_spans(vec![Span::styled(
            line.to_owned(),
            theme.note,
        )])));
    }
}

fn push_title(session: &SessionData<'_>, data: &BandData<'_>, rows: &mut Rows<'_>) {
    if !data.framed {
        rows.push(LineRow::new(Line::from_spans(vec![title_span(
            session, data.theme,
        )])));
    }
}

/// The `Label` band's body: one row. A framed panel's title is in its frame, so the body
/// shows the state's words instead of repeating it.
#[must_use]
pub fn label<'a>(session: &SessionData<'a>, data: &BandData<'a>) -> Rows<'a> {
    let mut rows = Rows::new("atlas.band.label");
    rows.push(label_row(session, data, !data.framed));
    rows
}

fn card_rows<'a>(
    session: &SessionData<'a>,
    data: &BandData<'a>,
    band: DetailBand,
    rows: &mut Rows<'a>,
) {
    let theme = data.theme;
    push_title(session, data, rows);
    rows.push(status_row(session, data));
    if let Some(row) = attention_row(session, theme) {
        rows.push(row);
    }
    if let Some(row) = meta_row(session, theme) {
        rows.push(row);
    }
    if let Some(row) = result_row(session, theme) {
        rows.push(row);
    }
    if let Some(row) = badges_row(session, band, theme) {
        rows.push(row);
    }
}

/// The `Card` band: status, attention, runtime summary, last result and badges.
#[must_use]
pub fn card<'a>(session: &SessionData<'a>, data: &BandData<'a>) -> Rows<'a> {
    let mut rows = Rows::new("atlas.band.card");
    card_rows(session, data, DetailBand::Card, &mut rows);
    rows
}

fn milestone_rows<'a>(session: &SessionData<'a>, theme: &AtlasTheme, tail: &mut TailRows<'a>) {
    match session.outline {
        Cached::Ready(outline) | Cached::Stale(outline) => {
            if outline.milestones.is_empty() {
                tail.push(LineRow::new(Line::from_spans(vec![Span::styled(
                    if outline.caught_up {
                        "no milestones yet"
                    } else {
                        "reading milestones…"
                    },
                    theme.muted,
                )])));
            }
            for entry in &outline.milestones {
                let milestone = &entry.milestone;
                let mut spans = vec![
                    Span::styled("◆ ", theme.assistant_marker),
                    Span::styled(milestone.header.clone(), theme.text),
                ];
                let description = milestone
                    .description
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if !description.is_empty() {
                    spans.push(Span::styled(format!(" — {description}"), theme.muted));
                }
                tail.push(LineRow::new(Line::from_spans(spans)));
            }
        }
        Cached::Pending => tail.push(LineRow::new(Line::from_spans(vec![Span::styled(
            "loading milestones…",
            theme.muted,
        )]))),
        Cached::Absent => {}
    }
}

fn message_preview(item: &TranscriptViewItem, theme: &AtlasTheme) -> Option<LineRow> {
    let (marker, style, text) = match &item.kind {
        TranscriptViewItemKind::UserMessage { message } => ("› ", theme.user_marker, &message.text),
        TranscriptViewItemKind::AssistantMessage { message } => {
            ("● ", theme.assistant_marker, &message.text)
        }
        _ => return None,
    };
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!single.is_empty()).then(|| {
        LineRow::new(Line::from_spans(vec![
            Span::styled(marker, style),
            Span::styled(single, theme.text),
        ]))
    })
}

/// The `Outline` band: the card, decoration status lines, milestones and the last message
/// previews (when a window is resident).
#[must_use]
pub fn outline<'a>(session: &SessionData<'a>, data: &BandData<'a>) -> Rows<'a> {
    let theme = data.theme;
    let mut rows = Rows::new("atlas.band.outline");
    card_rows(session, data, DetailBand::Outline, &mut rows);
    decoration_status_rows(session, DetailBand::Outline, theme, &mut rows);
    let mut tail = TailRows::new("atlas.band.outline.tail");
    milestone_rows(session, theme, &mut tail);
    if let Some(view) = session.view.get() {
        let previews: Vec<LineRow> = view
            .transcript
            .items
            .iter()
            .rev()
            .filter_map(|item| message_preview(item, theme))
            .take(OUTLINE_PREVIEWS)
            .collect();
        if !previews.is_empty() && !tail.is_empty() {
            tail.push(Rule {
                symbol: "┄",
                style: theme.muted,
            });
        }
        for preview in previews.into_iter().rev() {
            tail.push(preview);
        }
    }
    if !tail.is_empty() {
        rows.push(Rule {
            symbol: "─",
            style: theme.muted,
        });
        rows.push(tail);
    }
    rows
}

/// The first `limit` logical lines of `text`, ending in an ellipsis when more remain (a
/// preview limit; the kept lines still wrap through BMUX).
fn first_lines(text: &str, limit: usize) -> String {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let mut kept: Vec<&str> = lines.by_ref().take(limit).collect();
    let more = lines.next().is_some();
    let mut out = std::mem::take(&mut kept).join("\n");
    if more {
        out.push_str(" …");
    }
    out
}

/// An assistant message's first lines rendered as Markdown at the width the band grants
/// (measured once per layout width, painted from the measured rows).
struct CondensedMarkdown<'a> {
    key: &'a str,
    source: String,
    theme: bmux_markdown::MarkdownTheme,
    cache: RefCell<MarkdownCache>,
}

impl CondensedMarkdown<'_> {
    fn body(&self) -> MarkdownBody<'_> {
        MarkdownBody {
            key: self.key,
            revision: 0,
            source: &self.source,
            streaming: false,
            theme: self.theme,
            cache: &self.cache,
            select: None,
        }
    }
}

impl Component for CondensedMarkdown<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.body().layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.body().paint(layout, cx);
    }
}

fn wrapped_message<'a>(
    marker: &str,
    marker_style: Style,
    text: &str,
    limit: usize,
    style: Style,
) -> impl Component + 'a {
    let limit_rows = u64::try_from(limit).unwrap_or(u64::MAX);
    Gutter::new(
        Line::from_spans(vec![Span::styled(marker.to_owned(), marker_style)]),
        SizeBox::new(
            TextBlock::new(first_lines(text, limit))
                .wrap(TextWrap::Word)
                .style(style),
        )
        .max_height(limit_rows),
    )
}

fn one_line(marker: &str, marker_style: Style, text: &str, style: Style) -> LineRow {
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    LineRow::new(Line::from_spans(vec![
        Span::styled(format!("{marker} "), marker_style),
        Span::styled(single, style),
    ]))
}

fn tool_style(tool: &ToolInvocationView, theme: &AtlasTheme) -> (Style, &'static str) {
    match tool.status {
        ToolInvocationViewStatus::Requested | ToolInvocationViewStatus::Running => {
            (theme.tool_running, "running")
        }
        ToolInvocationViewStatus::Waiting => (theme.attention, "waiting"),
        ToolInvocationViewStatus::Finished if tool.is_error == Some(true) => {
            (theme.tool_failed, "error")
        }
        ToolInvocationViewStatus::Finished => (theme.tool_ok, "done"),
        ToolInvocationViewStatus::Cancelled => (theme.tool_failed, "cancelled"),
        ToolInvocationViewStatus::Failed => (theme.tool_failed, "failed"),
    }
}

fn tool_of(item: &TranscriptViewItem) -> Option<&ToolInvocationView> {
    match &item.kind {
        TranscriptViewItemKind::ToolInvocation { tool }
        | TranscriptViewItemKind::ToolRequest { tool } => Some(tool),
        _ => None,
    }
}

/// Whether `item` is a finished, successful tool call (foldable into a run).
fn quiet_tool(item: &TranscriptViewItem) -> bool {
    tool_of(item).is_some_and(|tool| {
        tool.status == ToolInvocationViewStatus::Finished && tool.is_error != Some(true)
    })
}

fn tool_row(tool: &ToolInvocationView, theme: &AtlasTheme) -> LineRow {
    let (style, status) = tool_style(tool, theme);
    LineRow::with_trailing(
        Line::from_spans(vec![
            Span::styled("⏺ ", style),
            Span::styled(
                tool.tool_name.clone().unwrap_or_else(|| "tool".to_owned()),
                theme.tool,
            ),
            Span::raw(" "),
            Span::styled(tool_summary(tool.arguments_json.as_deref()), theme.muted),
        ]),
        Line::from_spans(vec![Span::styled(format!(" {status}"), style)]),
    )
}

fn tool_run_row(tools: &[&ToolInvocationView], theme: &AtlasTheme) -> LineRow {
    let mut names: Vec<(String, usize)> = Vec::new();
    for tool in tools {
        let name = tool.tool_name.clone().unwrap_or_else(|| "tool".to_owned());
        match names.iter_mut().find(|(known, _)| *known == name) {
            Some((_, count)) => *count += 1,
            None => names.push((name, 1)),
        }
    }
    let mut detail = String::new();
    for (index, (name, count)) in names.iter().enumerate() {
        if index > 0 {
            detail.push_str(", ");
        }
        detail.push_str(name);
        if *count > 1 {
            let _ = write!(detail, " ×{count}");
        }
    }
    LineRow::new(Line::from_spans(vec![
        Span::styled("⏺ ", theme.tool_ok),
        Span::styled(format!("{} tool calls", tools.len()), theme.tool),
        Span::styled(format!(" ({detail})"), theme.muted),
    ]))
}

fn item_row<'a>(item: &'a TranscriptViewItem, theme: &AtlasTheme) -> Element<'a> {
    match &item.kind {
        TranscriptViewItemKind::UserMessage { message } => Element::new(wrapped_message(
            "› ",
            theme.user_marker,
            &message.text,
            CONDENSED_USER_LINES,
            theme.text,
        )),
        TranscriptViewItemKind::AssistantMessage { message } => {
            let limit = u64::try_from(CONDENSED_ASSISTANT_LINES).unwrap_or(u64::MAX);
            Element::new(Gutter::new(
                Line::from_spans(vec![Span::styled("● ", theme.assistant_marker)]),
                SizeBox::new(CondensedMarkdown {
                    key: item.id.get(),
                    source: first_lines(&message.text, CONDENSED_ASSISTANT_LINES),
                    theme: theme.markdown(),
                    cache: RefCell::new(MarkdownCache::default()),
                })
                .max_height(limit),
            ))
        }
        TranscriptViewItemKind::SystemMessage { message } => {
            Element::new(one_line("·", theme.note, &message.text, theme.note))
        }
        TranscriptViewItemKind::ReasoningMessage { message } => Element::new(one_line(
            "∴",
            theme.reasoning,
            &message.text,
            theme.reasoning,
        )),
        TranscriptViewItemKind::ReasoningActivity { activity } => {
            let text = activity.text();
            let shown = if text.trim().is_empty() {
                match activity.content_availability() {
                    ReasoningContentAvailability::Filtered => "reasoning hidden".to_owned(),
                    ReasoningContentAvailability::Withheld => "reasoning withheld".to_owned(),
                    ReasoningContentAvailability::Readable
                    | ReasoningContentAvailability::Pending => "thinking…".to_owned(),
                }
            } else {
                text
            };
            Element::new(one_line("∴", theme.reasoning, &shown, theme.reasoning))
        }
        TranscriptViewItemKind::ToolInvocation { tool }
        | TranscriptViewItemKind::ToolRequest { tool } => Element::new(tool_row(tool, theme)),
        TranscriptViewItemKind::ToolRequestDraft { draft } => Element::new(one_line(
            "⏺",
            theme.tool_running,
            &format!("{} preparing…", draft.tool_name),
            theme.tool,
        )),
        TranscriptViewItemKind::Permission { permission } => Element::new(one_line(
            "⚠",
            theme.attention,
            &format!(
                "Permission for {} — {}",
                permission.tool_name,
                permission.state_label()
            ),
            theme.attention,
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
            Element::new(one_line(
                "?",
                theme.attention,
                &format!("{title} — {state}"),
                theme.attention,
            ))
        }
        TranscriptViewItemKind::Compaction { compaction } => {
            Element::new(one_line("≡", theme.note, &compaction.text, theme.note))
        }
        TranscriptViewItemKind::Skill { skill } => {
            Element::new(one_line("✦", theme.note, &skill.text, theme.note))
        }
        TranscriptViewItemKind::ToolContribution { contribution, .. } => Element::new(one_line(
            "◇",
            theme.note,
            &format!("{} · {}", contribution.producer_id, contribution.schema),
            theme.note,
        )),
    }
}

/// A child's slot in a `Condensed` transcript: the child drawn as a small card (or a label
/// when narrow) behind a rail, so the slot is never blank before the nested panel covers it.
///
/// Where the rows allow, the slot is at least [`CHILD_SLOT_ROWS`] tall. It is no wider than
/// [`INLINE_SLOT_ASPECT`] columns per row, the shape the layout gives the nested panel drawn
/// over it, so that panel fills the slot exactly.
fn child_slot<'a>(child: &ChildRef<'a>, data: &BandData<'a>) -> impl Component + 'a {
    ChildSlotBox {
        child: *child,
        data: *data,
    }
}

/// Rows of a child slot `width` cells wide.
#[must_use]
pub fn child_slot_rows(width: u64) -> u64 {
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let shaped = (width as f64 / INLINE_SLOT_ASPECT).ceil() as u64;
    shaped.max(CHILD_SLOT_ROWS)
}

struct ChildSlotBox<'a> {
    child: ChildRef<'a>,
    data: BandData<'a>,
}

impl<'a> ChildSlotBox<'a> {
    /// The slot's size in a band `width` columns wide with `rows` rows left: its shaped rows
    /// when they fit, else the rows left at the [`INLINE_SLOT_ASPECT`] width, so the nested
    /// panel still takes exactly the slot's shape.
    fn size(width: u64, rows: Option<u64>) -> (u64, u64) {
        let shaped = child_slot_rows(width);
        match rows {
            Some(rows) if rows < shaped => {
                let rows = rows.max(1);
                #[allow(
                    clippy::cast_precision_loss,
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss
                )]
                let narrow = (rows as f64 * INLINE_SLOT_ASPECT).floor() as u64;
                (width.min(narrow.max(1)), rows)
            }
            _ => (width, shaped),
        }
    }

    fn tree(&self, rows: u64) -> impl Component + 'a {
        let data = &self.data;
        let theme = data.theme;
        let session = &self.child.data;
        let mut lines = Rows::new("atlas.condensed.child");
        lines.push(label_row(session, data, true));
        lines.push(status_row(session, data));
        if let Some(row) = attention_row(session, theme) {
            lines.push(row);
        } else if let Some(row) = meta_row(session, theme) {
            lines.push(row);
        }
        Gutter::new(
            Line::from_spans(vec![Span::styled(
                "┃ ",
                Status::of(session).kind.style(theme),
            )]),
            SizeBox::new(lines).height(rows),
        )
    }
}

impl Component for ChildSlotBox<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        let (width, rows) = Self::size(constraints.max_width(), constraints.max_height());
        self.tree(rows)
            .layout(Constraints::new(width, width, rows, Some(rows)), cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.tree(layout.size.height).paint(layout, cx);
    }
}

/// Where each child goes: after the resident item with the greatest sequence at or before its
/// spawn anchor; before every item when spawned earlier than the window; after the transcript
/// when its anchor is unknown.
fn child_positions(items: &[TranscriptViewItem], children: &[ChildRef<'_>]) -> Vec<(usize, usize)> {
    // (insert before item index, child index)
    let mut positions: Vec<(usize, usize)> = children
        .iter()
        .enumerate()
        .map(|(child_index, child)| {
            let at = child.anchor.map_or(items.len(), |anchor| {
                items
                    .iter()
                    .rposition(|item| item.sequence.is_some_and(|sequence| sequence <= anchor))
                    .map_or(0, |index| index + 1)
            });
            (at, child_index)
        })
        .collect();
    positions.sort_unstable();
    positions
}

fn transcript_tail<'a>(
    view: &'a SessionViewSnapshot,
    session: &SessionData<'a>,
    data: &BandData<'a>,
    tail: &mut TailRows<'a>,
) {
    let theme = data.theme;
    let all = &view.transcript.items;
    let skip = all.len().saturating_sub(CONDENSED_MAX_ITEMS);
    let items = &all[skip..];
    let positions = child_positions(items, session.children);
    let mut next_child = positions.iter().peekable();
    let mut index = 0;
    if view.transcript.has_older_history || skip > 0 {
        tail.push(LineRow::new(Line::from_spans(vec![Span::styled(
            "⋮ earlier history",
            theme.muted,
        )])));
    }
    while index <= items.len() {
        while let Some((_, child_index)) = next_child.next_if(|(at, _)| *at == index) {
            let child = &session.children[*child_index];
            tail.push_keyed(child_slot_id(child.data.id), child_slot(child, data));
        }
        if index == items.len() {
            break;
        }
        // Fold a run of quiet tool calls that no child slot interrupts.
        let next_slot = next_child.peek().map_or(items.len(), |(at, _)| *at);
        let run_end = items[index..next_slot]
            .iter()
            .position(|item| !quiet_tool(item))
            .map_or(next_slot, |offset| index + offset);
        if run_end - index >= CONDENSED_TOOL_RUN {
            let tools: Vec<&ToolInvocationView> =
                items[index..run_end].iter().filter_map(tool_of).collect();
            tail.push(tool_run_row(&tools, theme));
            index = run_end;
            continue;
        }
        tail.push(item_row(&items[index], theme));
        index += 1;
    }
}

/// The `Condensed` band: a compact header, then the transcript's tail.
///
/// Tool calls are collapsed, messages truncated, and children drawn in slots. Without a window it shows the outline's
/// milestones instead, so the band is readable while the window loads.
#[must_use]
pub fn condensed<'a>(session: &SessionData<'a>, data: &BandData<'a>) -> Rows<'a> {
    let theme = data.theme;
    let mut rows = Rows::new("atlas.band.condensed");
    push_title(session, data, &mut rows);
    rows.push(status_row(session, data));
    if let Some(row) = attention_row(session, theme) {
        rows.push(row);
    }
    if let Some(row) = badges_row(session, DetailBand::Condensed, theme) {
        rows.push(row);
    }
    decoration_status_rows(session, DetailBand::Condensed, theme, &mut rows);
    rows.push(Rule {
        symbol: "─",
        style: theme.muted,
    });
    let mut tail = TailRows::new("atlas.band.condensed.transcript");
    match session.view.get() {
        Some(view) if !view.transcript.items.is_empty() || !session.children.is_empty() => {
            transcript_tail(view, session, data, &mut tail);
        }
        Some(_) => tail.push(LineRow::new(Line::from_spans(vec![Span::styled(
            "no messages yet",
            theme.muted,
        )]))),
        None => {
            milestone_rows(session, theme, &mut tail);
            for child in session.children {
                tail.push_keyed(child_slot_id(child.data.id), child_slot(child, data));
            }
            if session.view.is_pending() {
                tail.push(LineRow::new(Line::from_spans(vec![Span::styled(
                    "loading transcript…",
                    theme.muted,
                )])));
            }
        }
    }
    rows.push(tail);
    rows
}
