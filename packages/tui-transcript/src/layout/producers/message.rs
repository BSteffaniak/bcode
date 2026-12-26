//! Message producers: user, assistant, reasoning, system and note (compaction, skill) units.
//!
//! Every non-tool transcript item kind renders here:
//!
//! | Item kind | Producer | Heading | Body |
//! |---|---|---|---|
//! | `UserMessage` | [`UserMessageProducer`] | `You`, `Bcode · <label>` when a producer submitted it (speaker chrome) | Markdown or text |
//! | `AssistantMessage` | [`AssistantMessageProducer`] | author, `…` while streaming (speaker chrome) | streaming Markdown |
//! | `ReasoningMessage`, `ReasoningActivity` | [`ReasoningProducer`] | `Reasoning`, status title | Markdown, availability note |
//! | `SystemMessage` | [`SystemMessageProducer`] | `System`, `Plugin · <label>` | Markdown or muted text |
//! | `Compaction` | [`NoteProducer`] | none | one metadata line `· <text>` |
//! | `Skill` | [`NoteProducer`] | `Skill`, `Skill context`, `Skill error` | detail text |
//!
//! Permissions and interactions belong to the tool producers.
//!
//! # Anatomy
//!
//! A message unit is, from the outside in: policy spacing and indent ([`common::spaced`]), the
//! optional theme container ([`common::framed`]), the speaker treatment ([`SpeakerLayout`]),
//! and a column of heading, summary and body. Disclosure selects the column (V1 parity):
//!
//! * `expanded`: heading and body;
//! * `summary`: heading and one summary row;
//! * `collapsed`: heading only;
//! * `hidden`: a one-row count marker (`▸ 1 message hidden`), so a hidden unit leaves a
//!   visible, clickable trace (visibility floor). Reasoning hidden by the `tui.thinking`
//!   setting is suppressed during structure resolution and never reaches a producer.
//!
//! The heading (or hidden marker) row is the unit's disclosure focus target and toggle hit
//! region.
//!
//! # One layout definition
//!
//! [`MessageLayout`] resolves every column the unit reserves (indent, frame insets, speaker
//! prefix, body indent) once from the context width, with the same narrow-width degradation
//! rules the wrappers apply. The wrappers are built from those values, and the Markdown body
//! wraps to the resolved body width. Painting, hit regions, selection and source maps then come
//! from the single retained BMUX layout of that composition (B3, B4, L6). No text is measured
//! here except BMUX cell widths: of the badge heading (which decides whether the badge fits),
//! of the speaker marker glyph and of a note's leading glyph.

use std::borrow::Cow;

use bcode_presentation_policy::models::{
    Disclosure, ResolvedPresentation, Spacing, SummarySource, UnitFacts, UnitStatus,
};
use bcode_session_view_models::{
    ChatMessageView, CompactionView, ReasoningActivityView, ReasoningContentAvailability,
    SkillViewStatus, StreamingKind, StreamingLiveMode, TextFormat, TranscriptViewItem,
    TranscriptViewItemKind,
};
use bcode_tui_components::transcript::TranscriptContainerStyle;
use bcode_tui_theme::chrome::{IconSet, SpeakerStyle};
use bcode_tui_theme::definition::ResolvedThemeDefinition;
use bmux_tui::chrome::{Border, BorderSet, BorderSides};
use bmux_tui::component::{
    Component, ComponentRevision, Constraints, EventCx, LayoutCx, LayoutNode, LogicalInsets,
    SyncElement,
};
use bmux_tui::composition::{Column, Row, SizeBox, Surface, TextBlock};
use bmux_tui::event::{Event, EventOutcome};
use bmux_tui::paint::PaintCx;
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text::{Line, Span, Text, TextWrap};
use bmux_tui::text_width::display_width;

use super::common::{self, SharedContent, SourceText, TextSource};
use super::group::DisclosureRow;
use super::markdown::{self, MarkdownRequest};
use super::{
    ItemContent, ItemRenderContext, ProducedItem, ProducerWork, RetainedObject, UnitProducer,
    UnitView,
};
use crate::layout::geometry::{ItemFocusTarget, ItemGeometry, SourceRows};
use crate::units::UnitKey;
use crate::units::local::LocalKey;
use crate::units::structure::{DisclosureTarget, ResolvedUnitPresentation};

/// Cells reserved for the heading in the `gutter` speaker treatment. Wider headings clip; the
/// body starts at the same column on every row.
pub const GUTTER_LABEL_CELLS: u64 = 8;

/// Narrowest content width (gutter included) that keeps a gutter; narrower messages use the
/// `prefix` treatment.
pub const MIN_GUTTER_WIDTH: u64 = GUTTER_LABEL_CELLS + 12;

/// Blank cells between the speaker bar and the body.
pub const BAR_GAP: u64 = 1;

/// Narrowest body width beside a bar; narrower messages use the `prefix` treatment.
pub const MIN_BAR_BODY_CELLS: u64 = 4;

/// Indent of message bodies under their heading.
pub const BODY_INDENT: u64 = 2;

/// Narrowest body width beside a speaker marker; narrower messages use the `prefix` treatment.
pub const MIN_MARKER_BODY_CELLS: u64 = 4;

/// Marker glyphs when the theme sets none.
pub const DEFAULT_USER_MARKER: &str = "›";

/// Speaker of the user's own messages.
const USER_SPEAKER: &str = "You";

/// Speaker of user-role messages a host or plugin producer submitted.
const PRODUCER_SPEAKER: &str = "Bcode";
/// See [`DEFAULT_USER_MARKER`].
pub const DEFAULT_ASSISTANT_MARKER: &str = "•";

/// Spacing the host default presentation resolves to; it keeps each kind's natural trailing
/// rows (metadata notes have none).
const DEFAULT_SPACING: Spacing = Spacing {
    before: 0,
    after: 1,
};

// ---- layout definition --------------------------------------------------------------------

/// Speaker treatment of one message at one content width (theme `chrome.speaker`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpeakerLayout {
    /// Effective treatment after narrow-width degradation.
    pub style: SpeakerStyle,
    /// Columns left of the body on every row (`bar`, `gutter` and `marker`).
    pub prefix: u64,
}

impl SpeakerLayout {
    /// The plain `prefix` treatment (no reserved columns).
    pub const PREFIX: Self = Self {
        style: SpeakerStyle::Prefix,
        prefix: 0,
    };

    /// Columns the bar occupies: the BMUX left border plus the gap.
    #[must_use]
    pub const fn bar_prefix() -> u64 {
        BorderSides::LEFT.insets().left as u64 + BAR_GAP
    }

    /// Treatment of a message at content `width`. Only speaker messages (user and assistant)
    /// carry one; others use `prefix`. `marker_cells` is the measured marker column (glyph
    /// and gap) of the `marker` treatment.
    ///
    /// Degradation is explicit: `bar` needs the bar, its gap and [`MIN_BAR_BODY_CELLS`];
    /// `gutter` needs [`MIN_GUTTER_WIDTH`]; `marker` needs its column and
    /// [`MIN_MARKER_BODY_CELLS`]; otherwise the message uses `prefix`. `badge` reserves no
    /// columns (it falls back per heading when the badge does not fit).
    #[must_use]
    pub const fn resolve(
        style: SpeakerStyle,
        speaker: bool,
        width: u64,
        marker_cells: u64,
    ) -> Self {
        if !speaker {
            return Self::PREFIX;
        }
        match style {
            SpeakerStyle::Prefix => Self::PREFIX,
            SpeakerStyle::Badge => Self {
                style: SpeakerStyle::Badge,
                prefix: 0,
            },
            SpeakerStyle::Bar => {
                let prefix = Self::bar_prefix();
                if width >= prefix + MIN_BAR_BODY_CELLS {
                    Self {
                        style: SpeakerStyle::Bar,
                        prefix,
                    }
                } else {
                    Self::PREFIX
                }
            }
            SpeakerStyle::Gutter => {
                if width >= MIN_GUTTER_WIDTH {
                    Self {
                        style: SpeakerStyle::Gutter,
                        prefix: GUTTER_LABEL_CELLS,
                    }
                } else {
                    Self::PREFIX
                }
            }
            SpeakerStyle::Marker => {
                if marker_cells > 0 && width >= marker_cells + MIN_MARKER_BODY_CELLS {
                    Self {
                        style: SpeakerStyle::Marker,
                        prefix: marker_cells,
                    }
                } else {
                    Self::PREFIX
                }
            }
        }
    }
}

/// Width left after reserving `reserved` columns, or `None` when the reservation must be
/// dropped because it would leave no column (the rule of [`common::inset`] and
/// [`common::framed`]).
const fn reserve(width: u64, reserved: u64) -> Option<u64> {
    if reserved == 0 {
        Some(width)
    } else if reserved >= width {
        None
    } else {
        Some(width - reserved)
    }
}

/// Every column a message unit reserves at one width, resolved once (B3, B4).
#[derive(Debug, Clone)]
pub struct MessageLayout {
    /// Unit width.
    pub width: u64,
    /// Effective policy indent (dropped when it would leave no column).
    pub indent: u64,
    /// Effective container frame (dropped when plain or when it would leave no column).
    pub frame: Option<TranscriptContainerStyle>,
    /// Width inside indent and frame.
    pub content_width: u64,
    /// Effective speaker treatment at `content_width`.
    pub speaker: SpeakerLayout,
    /// Width of the heading and body column beside the speaker prefix.
    pub column_width: u64,
    /// Effective body indent (dropped when it would leave no column).
    pub body_indent: u64,
    /// Width the body wraps to.
    pub body_width: u64,
}

impl MessageLayout {
    /// Resolve the layout of a unit at `width`.
    #[must_use]
    pub fn resolve(
        width: u64,
        indent: u8,
        frame: Option<TranscriptContainerStyle>,
        speaker_style: SpeakerStyle,
        speaker: bool,
        marker_cells: u64,
    ) -> Self {
        let (indent, after_indent) =
            reserve(width, u64::from(indent)).map_or((0, width), |rest| (u64::from(indent), rest));
        let (frame, content_width) = frame
            .filter(|style| !is_plain(style))
            .and_then(|style| {
                reserve(after_indent, common::frame_insets(&style).horizontal())
                    .map(|rest| (Some(style), rest))
            })
            .unwrap_or((None, after_indent));
        let speaker = SpeakerLayout::resolve(speaker_style, speaker, content_width, marker_cells);
        let column_width = content_width - speaker.prefix;
        // A marker already sets the body off; it hangs beside the marker unindented.
        let wanted_indent = if speaker.style == SpeakerStyle::Marker {
            0
        } else {
            BODY_INDENT
        };
        let (body_indent, body_width) = reserve(column_width, wanted_indent)
            .map_or((0, column_width), |rest| (wanted_indent, rest));
        Self {
            width,
            indent,
            frame,
            content_width,
            speaker,
            column_width,
            body_indent,
            body_width,
        }
    }
}

const fn is_plain(style: &TranscriptContainerStyle) -> bool {
    matches!(
        style.recipe.layout,
        bcode_tui_components::transcript::TranscriptContainerLayout::Plain
    )
}

// ---- composition ---------------------------------------------------------------------------

/// A retained, thread-safe column of parts.
type RetainedColumn = Column<'static, RetainedObject>;

/// A BMUX composition (`Column`, `Row`, `Surface`, `SizeBox`) whose `i`-th layout child is
/// `parts[i]`; geometry is the parts' geometry translated by their child placement.
struct Composite {
    element: Box<RetainedObject>,
    parts: Vec<SharedContent>,
}

impl Composite {
    fn column(parts: Vec<Box<dyn ItemContent>>) -> Box<dyn ItemContent> {
        let parts: Vec<SharedContent> = parts.into_iter().map(SharedContent::new).collect();
        let column = parts.iter().fold(
            RetainedColumn::empty().id("message-column"),
            |column, part| column.child(part.clone()),
        );
        Box::new(Self {
            element: Box::new(column),
            parts,
        })
    }

    fn single(
        part: Box<dyn ItemContent>,
        build: impl FnOnce(SyncElement<'static>) -> Box<RetainedObject>,
    ) -> Box<dyn ItemContent> {
        let part = SharedContent::new(part);
        Box::new(Self {
            element: build(SyncElement::erase(part.clone())),
            parts: vec![part],
        })
    }

    fn row(fixed: Box<dyn ItemContent>, flex: Box<dyn ItemContent>) -> Box<dyn ItemContent> {
        let fixed = SharedContent::new(fixed);
        let flex = SharedContent::new(flex);
        let row = Row::<'static, RetainedObject>::empty()
            .id("message-gutter")
            .child(fixed.clone())
            .flex_child(1, flex.clone());
        Box::new(Self {
            element: Box::new(row),
            parts: vec![fixed, flex],
        })
    }
}

impl Component for Composite {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.element.layout(constraints, cx)
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        self.element.paint(layout, cx);
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        self.element.event(event, layout, cx)
    }

    fn revision(&self) -> ComponentRevision {
        self.element.revision()
    }
}

impl ItemContent for Composite {
    fn geometry(&self, layout: &LayoutNode) -> ItemGeometry {
        let mut merged = ItemGeometry::default();
        let mut source_rows = Vec::new();
        for (part, child) in self.parts.iter().zip(&layout.children) {
            let geometry = part.geometry(&child.node).translated(child.x, child.y);
            source_rows.extend_from_slice(geometry.source_map.rows());
            let offset = u32::try_from(merged.focus_targets.len()).unwrap_or(u32::MAX);
            merged
                .focus_targets
                .extend(
                    geometry
                        .focus_targets
                        .into_iter()
                        .map(|target| ItemFocusTarget {
                            local: target.local.saturating_add(offset),
                            parent: target.parent.map(|parent| parent.saturating_add(offset)),
                            ..target
                        }),
                );
            merged.hit_regions.extend(geometry.hit_regions);
            merged
                .selection_fragments
                .extend(geometry.selection_fragments);
            merged.content_keys.extend(geometry.content_keys);
            merged.paint_slots.extend(geometry.paint_slots);
            merged.visual_slots.extend(geometry.visual_slots);
            merged.markdown.extend(geometry.markdown);
            merged.content_targets.extend(geometry.content_targets);
            merged.selectable.extend(geometry.selectable);
        }
        merged.source_map = SourceRows::new(source_rows);
        merged
    }
}

// ---- theme roles ---------------------------------------------------------------------------

/// Theme styles a message reads.
#[derive(Debug, Clone, Copy)]
struct Styles {
    text: Style,
    muted: Style,
    metadata: Style,
}

impl Styles {
    fn of(theme: &ResolvedThemeDefinition) -> Self {
        let muted = markdown::muted_style(theme);
        Self {
            text: markdown::text_style(theme),
            muted,
            metadata: theme.style("tool.metadata").unwrap_or(muted),
        }
    }
}

fn state(theme: &ResolvedThemeDefinition, name: &str, fallback: Style) -> Style {
    theme.style(name).unwrap_or(fallback)
}

// ---- message description -------------------------------------------------------------------

/// What a message's body shows.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Body<'a> {
    /// Markdown source (streaming while the item streams).
    Markdown(Cow<'a, str>),
    /// Plain text rows.
    Plain(Cow<'a, str>),
}

impl Body<'_> {
    fn text(&self) -> &str {
        match self {
            Self::Markdown(text) | Self::Plain(text) => text,
        }
    }
}

/// Everything a message producer resolves from its item before composing.
#[derive(Debug, Clone)]
struct Message<'a> {
    /// Heading text (speaker label or title).
    title: String,
    /// Heading style.
    title_style: Style,
    /// Body source.
    body: Body<'a>,
    /// Body text style for plain bodies.
    body_style: Style,
    /// Whether the message carries a speaker (user and assistant).
    speaker: bool,
    /// Default theme container role (`transcript.user`, `transcript.assistant`).
    container: Option<&'static str>,
    /// Metadata note: no heading, one `· text` row, no trailing row.
    meta: bool,
    /// Noun of the hidden marker.
    noun: &'static str,
    /// Whether complete top-level `page` fences render as pages (assistant messages).
    pages: bool,
    /// Streaming kind whose live mode the body follows while the item streams.
    live: Option<StreamingKind>,
}

/// Body of a chat message by format: Markdown, plain text, or pretty-printed JSON.
fn chat_body<'a>(message: &'a ChatMessageView, text: Cow<'a, str>) -> Body<'a> {
    match message.format {
        TextFormat::Markdown => Body::Markdown(text),
        TextFormat::PlainText => Body::Plain(text),
        TextFormat::Json => Body::Plain(
            serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|value| serde_json::to_string_pretty(&value).ok())
                .map_or(text, Cow::Owned),
        ),
    }
}

fn labeled(role: &str, label: Option<&str>) -> String {
    label.map_or_else(|| role.to_owned(), |label| format!("{role} · {label}"))
}

/// Whether a user-role message is input the model has not received yet.
const fn undelivered(message: &ChatMessageView) -> bool {
    matches!(
        message.submission_status,
        Some(bcode_session_models::SubmissionStatus::Pending)
    )
}

/// The speaker heading of a user-role message: `You` for the user's own messages, `Bcode` for
/// messages a host or plugin producer submitted on the user's role (a label that already names
/// Bcode, such as `Bcode CLI`, stands alone).
fn user_message_title(message: &ChatMessageView) -> String {
    let label = message.display_label.as_deref();
    if message.attributed_producer.is_none() {
        return labeled(USER_SPEAKER, label);
    }
    match label {
        Some(label) if label.starts_with(PRODUCER_SPEAKER) => label.to_owned(),
        label => labeled(PRODUCER_SPEAKER, label),
    }
}

const fn reasoning_title(
    status: bcode_session_models::ReasoningActivityStatus,
    streaming: bool,
) -> &'static str {
    match status {
        _ if streaming => "Reasoning …",
        bcode_session_models::ReasoningActivityStatus::Completed => "Reasoning",
        bcode_session_models::ReasoningActivityStatus::Interrupted => "Reasoning interrupted",
        bcode_session_models::ReasoningActivityStatus::Failed => "Reasoning failed",
    }
}

/// Body of a reasoning activity: readable text, or an explanation of why there is none.
fn reasoning_activity_body(activity: &ReasoningActivityView) -> String {
    match activity.content_availability() {
        ReasoningContentAvailability::Readable => activity.text(),
        ReasoningContentAvailability::Filtered => {
            "_Reasoning content hidden by the current `/thinking` display setting._".to_owned()
        }
        ReasoningContentAvailability::Withheld => {
            "_The model reasoned about this step but did not return readable reasoning content._"
                .to_owned()
        }
        ReasoningContentAvailability::Pending => String::new(),
    }
}

fn compaction(theme: &ResolvedThemeDefinition, compaction: &CompactionView) -> Message<'static> {
    let muted = markdown::muted_style(theme);
    let style = state(theme, "transcript.meta", muted);
    Message {
        title: String::new(),
        title_style: style,
        body: Body::Plain(Cow::Owned(compaction.text.clone())),
        body_style: style,
        speaker: false,
        container: None,
        meta: true,
        noun: "note",
        pages: false,
        live: None,
    }
}

/// Resolve the message description of `item`; `None` for kinds this module does not render.
#[allow(clippy::too_many_lines)] // One arm per non-tool item kind, in V1 order.
fn describe<'a>(
    item: &'a TranscriptViewItem,
    theme: &ResolvedThemeDefinition,
) -> Option<Message<'a>> {
    let styles = Styles::of(theme);
    let info = state(theme, "state.info", styles.text);
    let focused = state(theme, "border.focused", info);
    let success = state(theme, "state.success", styles.text);
    let error = state(theme, "state.error", styles.text);
    let detail_body = state(theme, "transcript.detail.body", styles.muted);
    let message = match &item.kind {
        TranscriptViewItemKind::UserMessage { message } => Message {
            title: user_message_title(message),
            title_style: if undelivered(message) {
                state(theme, "transcript.user.pending.label", styles.muted)
            } else if message.attributed_producer.is_some() {
                state(theme, "transcript.system.label", styles.muted)
            } else {
                state(theme, "transcript.user.label", focused)
            }
            .add_modifier(Modifier::BOLD),
            body: chat_body(message, Cow::Borrowed(message.text.as_str())),
            // Input the model has not received yet reads as provisional until delivered.
            body_style: if undelivered(message) {
                state(theme, "transcript.user.pending.body", styles.muted)
            } else {
                Style::new()
            },
            speaker: true,
            container: Some("transcript.user"),
            meta: false,
            noun: "message",
            pages: false,
            live: None,
        },
        TranscriptViewItemKind::AssistantMessage { message } => {
            let author = message.display_label.as_deref().unwrap_or("Bcode");
            let (title, style) = if item.streaming {
                (
                    format!("{author} …"),
                    state(theme, "tool.running.title", info),
                )
            } else {
                (
                    author.to_owned(),
                    state(theme, "transcript.assistant.label", success),
                )
            };
            Message {
                title,
                title_style: style.add_modifier(Modifier::BOLD),
                body: chat_body(
                    message,
                    bcode_session_view_models::presentation::model_output_text(&message.text),
                ),
                body_style: Style::new(),
                speaker: true,
                container: Some("transcript.assistant"),
                meta: false,
                noun: "message",
                pages: true,
                live: Some(StreamingKind::Markdown),
            }
        }
        TranscriptViewItemKind::ReasoningMessage { message } => Message {
            title: if item.streaming {
                "Reasoning …"
            } else {
                "Reasoning"
            }
            .to_owned(),
            title_style: state(theme, "transcript.reasoning.label", styles.muted),
            body: chat_body(message, Cow::Borrowed(message.text.as_str())),
            body_style: styles.muted,
            speaker: false,
            container: None,
            meta: false,
            noun: "reasoning block",
            pages: false,
            live: Some(StreamingKind::Reasoning),
        },
        TranscriptViewItemKind::ReasoningActivity { activity } => Message {
            title: reasoning_title(activity.status, item.streaming).to_owned(),
            title_style: state(theme, "transcript.reasoning.label", styles.muted),
            body: Body::Markdown(Cow::Owned(reasoning_activity_body(activity))),
            body_style: styles.muted,
            speaker: false,
            container: None,
            meta: false,
            noun: "reasoning block",
            pages: false,
            live: Some(StreamingKind::Reasoning),
        },
        TranscriptViewItemKind::SystemMessage { message } => Message {
            title: message.display_label.as_deref().map_or_else(
                || "System".to_owned(),
                |label| labeled("Plugin", Some(label)),
            ),
            title_style: state(theme, "transcript.system.label", styles.muted),
            body: chat_body(message, Cow::Borrowed(message.text.as_str())),
            body_style: styles.muted,
            speaker: false,
            container: None,
            meta: false,
            noun: "note",
            pages: false,
            live: None,
        },
        TranscriptViewItemKind::Compaction { compaction: note } => compaction(theme, note),
        TranscriptViewItemKind::Skill { skill } => {
            let (title, style) = match skill.status {
                SkillViewStatus::Invoked | SkillViewStatus::Suggested => {
                    ("Skill", state(theme, "transcript.skill.label", focused))
                }
                SkillViewStatus::ContextLoaded => (
                    "Skill context",
                    state(theme, "transcript.detail.label", styles.muted),
                ),
                SkillViewStatus::Failed => (
                    "Skill error",
                    state(theme, "transcript.skill_error.label", error),
                ),
            };
            Message {
                title: title.to_owned(),
                title_style: style,
                body: Body::Plain(Cow::Borrowed(skill.text.as_str())),
                body_style: detail_body,
                speaker: false,
                container: None,
                meta: false,
                noun: "note",
                pages: false,
                live: None,
            }
        }
        _ => return None,
    };
    Some(message)
}

// ---- heading, summary and marker rows ------------------------------------------------------

/// Status text shown for non-success lifecycles.
const fn status_text(status: UnitStatus) -> Option<&'static str> {
    match status {
        UnitStatus::Succeeded => None,
        UnitStatus::Requested => Some("requested"),
        UnitStatus::Running => Some("running"),
        UnitStatus::Waiting => Some("waiting"),
        UnitStatus::Failed => Some("failed"),
        UnitStatus::TimedOut => Some("timed out"),
        UnitStatus::Cancelled => Some("cancelled"),
    }
}

/// First non-blank line of `text`, trimmed.
fn first_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

/// Value of a header or template field for a message unit.
fn field_value(message: &Message<'_>, facts: &UnitFacts, field: &str) -> Option<String> {
    match field {
        "label" | "title" => Some(message.title.clone()),
        "tool" => facts.tool.clone(),
        "target" => facts.target.clone(),
        "status" => status_text(facts.status?).map(str::to_owned),
        "first_line" => first_line(message.body.text()).map(str::to_owned),
        _ => None,
    }
}

/// Leading disclosure marker and joined header text of a message unit.
///
/// Without header fields, expanded units show the title and other disclosures add a leading
/// marker. Registered fields render as: `marker` the disclosure glyph, `label`/`title` the
/// title, `tool` and `target` the facts, `status` a non-success lifecycle; other fields are
/// empty for messages and skipped.
fn header_text(
    message: &Message<'_>,
    presentation: &ResolvedPresentation,
    facts: &UnitFacts,
    disclosure: Disclosure,
    icons: IconSet,
) -> (Option<&'static str>, String) {
    let glyph = common::disclosure_marker(disclosure, icons);
    let Some(header) = presentation.header.as_ref() else {
        let marker = (disclosure != Disclosure::Expanded).then_some(glyph);
        return (marker, message.title.clone());
    };
    if let Some(template) = header.template.as_deref() {
        let line = common::template_line(template, Style::new(), |name| {
            if name == "marker" {
                Some((glyph.to_owned(), Style::new()))
            } else {
                field_value(message, facts, name).map(|value| (value, Style::new()))
            }
        });
        let text = line
            .spans
            .iter()
            .map(|span| span.content.as_str())
            .collect::<String>();
        return (None, text);
    }
    let mut marker = None;
    let mut text = String::new();
    let mut previous_marker = false;
    for (index, field) in header.fields.iter().enumerate() {
        let (piece, is_marker) = if field == "marker" {
            if index == 0 {
                marker = Some(glyph);
                continue;
            }
            (glyph.to_owned(), true)
        } else {
            match field_value(message, facts, field) {
                Some(value) if !value.is_empty() => (value, false),
                _ => continue,
            }
        };
        if !text.is_empty() {
            text.push_str(if is_marker || previous_marker {
                " "
            } else {
                " · "
            });
        }
        text.push_str(&piece);
        previous_marker = is_marker;
    }
    (marker, text)
}

/// One-line summary from the presentation's ordered sources (messages have no producer
/// summary), whitespace collapsed.
fn summary_text(
    message: &Message<'_>,
    presentation: &ResolvedPresentation,
    facts: &UnitFacts,
) -> Option<String> {
    let summary = &presentation.summary;
    summary.source.iter().find_map(|source| {
        let text = match source {
            SummarySource::Plugin => return None,
            SummarySource::FirstLine => first_line(message.body.text())?.to_owned(),
            SummarySource::Template => bcode_presentation_policy::render_summary_template(
                summary.template.as_deref()?,
                &|field| field_value(message, facts, field),
            ),
        };
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        (!text.is_empty()).then_some(text)
    })
}

/// Heading spans: the muted marker, then the styled text.
fn heading_spans(
    (marker, text): &(Option<&'static str>, String),
    title_style: Style,
    metadata: Style,
) -> Vec<Span> {
    let mut spans = Vec::new();
    if let Some(marker) = marker {
        let marker = if text.is_empty() {
            (*marker).to_owned()
        } else {
            format!("{marker} ")
        };
        spans.push(Span::styled(marker, metadata));
    }
    if !text.is_empty() {
        spans.push(Span::styled(text.clone(), title_style));
    }
    spans
}

/// A heading block toggling `target`: wrapped at word boundaries, or one clipped row.
fn heading_block(
    spans: Vec<Span>,
    wrap: TextWrap,
    target: Option<DisclosureTarget>,
) -> Box<dyn ItemContent> {
    let block = TextBlock::new(Text::from_lines(vec![Line::from_spans(spans)])).wrap(wrap);
    Box::new(DisclosureRow::new(block, target))
}

/// The filled badge heading (` You ` after the marker), or `None` when it does not fit
/// `width` cells (BMUX cell width).
fn badge_spans(
    (marker, text): &(Option<&'static str>, String),
    title_style: Style,
    metadata: Style,
    width: u64,
) -> Option<Vec<Span>> {
    let mut spans = Vec::new();
    if let Some(marker) = marker {
        spans.push(Span::styled(format!("{marker} "), metadata));
    }
    if !text.is_empty() {
        spans.push(Span::styled(
            format!(" {text} "),
            title_style.add_modifier(Modifier::REVERSED),
        ));
    }
    let cells: usize = spans.iter().map(|span| display_width(&span.content)).sum();
    (cells as u64 <= width).then_some(spans)
}

/// The one-row count marker of a hidden unit.
fn hidden_marker(
    noun: &str,
    icons: IconSet,
    style: Style,
    target: Option<DisclosureTarget>,
) -> Box<dyn ItemContent> {
    let text = format!(
        "{} 1 {noun} hidden",
        common::disclosure_marker(Disclosure::Hidden, icons)
    );
    heading_block(vec![Span::styled(text, style)], TextWrap::None, target)
}

// ---- bodies --------------------------------------------------------------------------------

/// The body of an expanded message at the resolved body width, with the body indent applied.
fn body_content(
    message: &Message<'_>,
    layout: &MessageLayout,
    document_id: String,
    streaming: bool,
    cx: &ItemRenderContext<'_>,
) -> (Box<dyn ItemContent>, ProducerWork) {
    let text = message.body.text();
    let live = message
        .live
        .filter(|_| streaming)
        .map_or(StreamingLiveMode::Render, |kind| {
            cx.markdown.streaming.mode(kind)
        });
    let (content, work): (Box<dyn ItemContent>, ProducerWork) = if text.is_empty() {
        // An empty body keeps a visible trace (V1: `  ·`).
        (Box::new(common::single_row("·")), ProducerWork::default())
    } else if live == StreamingLiveMode::Hidden {
        let note = match message.live {
            Some(StreamingKind::Reasoning) => format!("reasoning… {}", byte_size(text.len())),
            _ => format!("writing… {}", word_count(text)),
        };
        (
            Box::new(plain_text(&note, Styles::of(cx.theme).muted)),
            ProducerWork::default(),
        )
    } else {
        match &message.body {
            Body::Markdown(source) if message.pages => markdown_with_pages(
                source,
                layout.body_width,
                &document_id,
                (streaming, live),
                cx,
            ),
            Body::Markdown(source) if live == StreamingLiveMode::Source => (
                Box::new(plain_text(source, message.body_style)),
                ProducerWork::default(),
            ),
            Body::Markdown(source) => {
                let request = MarkdownRequest::new(source, layout.body_width)
                    .document(document_id)
                    .streaming(streaming);
                let (body, work) = markdown::markdown_projection(&request, cx);
                (Box::new(body), work)
            }
            Body::Plain(source) => (
                Box::new(plain_text(source, message.body_style)),
                ProducerWork::default(),
            ),
        }
    };
    let content = common::inset(
        content,
        LogicalInsets::new(0, 0, 0, layout.body_indent),
        layout.column_width,
    );
    (content, work)
}

/// A Markdown body split around its complete top-level `page` fences (session-view message
/// segments): Markdown parts render as Markdown (anchored at their source bytes, scoped to
/// their own sub-document so contribution ids stay unique) and pages as page blocks.
///
/// While the message streams, `live` is the Markdown kind's mode: `source` shows the Markdown
/// parts as plain text. A trailing `page` fence still being written follows the pages kind's
/// mode: `render` lays it out as it is written (a streaming page block), `source` keeps it in
/// the Markdown as a code block, `hidden` replaces it with a one-line progress note. Without
/// page rendering, `render` shows the source. A message that completed with its last fence
/// still open shows the static partial page and a cut-off note.
fn markdown_with_pages(
    source: &str,
    width: u64,
    document_id: &str,
    (streaming, live): (bool, StreamingLiveMode),
    cx: &ItemRenderContext<'_>,
) -> (Box<dyn ItemContent>, ProducerWork) {
    use bcode_session_view_models::pages::MessageSegment;

    let styles = Styles::of(cx.theme);
    let (shown, open, segments) = page_segments(source, streaming, cx);
    let markdown_part = |text: &str, document: String| -> (Box<dyn ItemContent>, ProducerWork) {
        if live == StreamingLiveMode::Source {
            return (
                Box::new(plain_text(text, Style::new())),
                ProducerWork::default(),
            );
        }
        let request = MarkdownRequest::new(text, width)
            .document(document)
            .streaming(streaming);
        let (body, work) = markdown::markdown_projection(&request, cx);
        (Box::new(body), work)
    };
    if open.is_none()
        && segments
            .iter()
            .all(|segment| matches!(segment, MessageSegment::Markdown { .. }))
    {
        return markdown_part(shown, document_id.to_owned());
    }
    let mut parts: Vec<Box<dyn ItemContent>> = Vec::with_capacity(segments.len() + 1);
    let mut work = ProducerWork::default();
    let mut pages = 0;
    for (index, segment) in segments.into_iter().enumerate() {
        match segment {
            MessageSegment::Markdown { range } => {
                let text = &shown[range.clone()];
                let document = if index == 0 {
                    document_id.to_owned()
                } else {
                    format!("{document_id}:s{index}")
                };
                if live == StreamingLiveMode::Source {
                    parts.push(Box::new(plain_text_at(
                        text,
                        Style::new(),
                        range.start as u64,
                    )));
                    continue;
                }
                let request = MarkdownRequest::new(text, width)
                    .document(document)
                    .streaming(streaming);
                let (body, part_work) = markdown::markdown_projection(&request, cx);
                work.markdown_parses += part_work.markdown_parses;
                work.highlights += part_work.highlights;
                work.projections += part_work.projections;
                parts.push(Box::new(body.with_source_base(range.start as u64)));
            }
            MessageSegment::Page {
                page, resources, ..
            } => {
                if let Some(note) = resources
                    .as_deref()
                    .and_then(|state| super::page::ResourcesNote::pending(state, styles.muted))
                {
                    parts.push(Box::new(note));
                }
                let page = std::sync::Arc::new(*page);
                let id = super::page::contribution_id(document_id, &page);
                let predecessor = super::page::stream_contribution_id(document_id, pages);
                pages += 1;
                parts.push(Box::new(super::page::PageBlock::new(
                    id,
                    page,
                    width,
                    cx.markdown,
                    (styles.text, styles.muted),
                    Some(&predecessor),
                )));
            }
            MessageSegment::StreamingPage {
                range,
                ordinal,
                page,
                cut_off,
            } => parts.extend(streaming_page_parts(
                (document_id, ordinal, &range),
                *page,
                cut_off,
                width,
                cx,
            )),
        }
    }
    if let Some(open) = open {
        parts.push(Box::new(plain_text_at(
            &writing_page_note(&open),
            styles.muted,
            open.range.start as u64,
        )));
    }
    (Composite::column(parts), work)
}

/// A page fence still being written (or cut off): its streaming page block and the note
/// under it.
fn streaming_page_parts(
    (document_id, ordinal, range): (&str, usize, &std::ops::Range<usize>),
    page: bcode_session_view_models::pages::PageRef,
    cut_off: bool,
    width: u64,
    cx: &ItemRenderContext<'_>,
) -> [Box<dyn ItemContent>; 2] {
    let styles = Styles::of(cx.theme);
    let note = if cut_off {
        "▤ The reply ended before this page was finished."
    } else {
        "✎ writing page…"
    };
    [
        Box::new(super::page::PageBlock::streaming(
            super::page::stream_contribution_id(document_id, ordinal),
            std::sync::Arc::new(page),
            width,
            cx.markdown,
            (styles.text, styles.muted),
        )),
        Box::new(plain_text_at(note, styles.muted, range.start as u64)),
    ]
}

/// The segments of a message with pages, while streaming or complete: the source they cover
/// (without a hidden trailing fence, or a fence info line still being written), the hidden
/// trailing fence (pages streaming `hidden`) and the segments.
fn page_segments<'s>(
    source: &'s str,
    streaming: bool,
    cx: &ItemRenderContext<'_>,
) -> (
    &'s str,
    Option<bcode_session_view::pages::OpenPageFence>,
    Vec<bcode_session_view_models::pages::MessageSegment>,
) {
    let open = streaming
        .then(|| bcode_session_view::pages::open_page_fence(source))
        .flatten()
        .filter(|_| cx.markdown.streaming.pages == StreamingLiveMode::Hidden);
    let shown = open
        .as_ref()
        .map_or(source, |open| &source[..open.range.start]);
    let live_page = !streaming
        || (cx.markdown.pages && cx.markdown.streaming.pages == StreamingLiveMode::Render);
    // A page fence whose info line is still being written shows nothing yet (not an empty
    // code block) when pages stream as pages.
    let shown = if streaming && live_page {
        unfinished_page_fence_start(shown).map_or(shown, |start| &shown[..start])
    } else {
        shown
    };
    let mut segments = if live_page {
        bcode_session_view::pages::markdown_segments_streaming(
            shown,
            &cx.markdown.page_policy,
            &cx.markdown.page_resources,
            !streaming,
        )
    } else {
        bcode_session_view::pages::markdown_segments_with(
            shown,
            &cx.markdown.page_policy,
            &cx.markdown.page_resources,
        )
    };
    if shown.is_empty() {
        segments.clear();
    }
    (shown, open, segments)
}

/// Where a trailing top-level `page` fence opening line without its newline starts.
fn unfinished_page_fence_start(source: &str) -> Option<usize> {
    let start = source.rfind('\n').map_or(0, |newline| newline + 1);
    let line = &source[start..];
    let fence = line.trim_end();
    let marker = fence.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let ticks = fence.chars().take_while(|c| *c == marker).count();
    (ticks >= 3 && fence[ticks..].starts_with(bcode_page_models::PAGE_FENCE_INFO)).then_some(start)
}

/// The one-line note a page still being written shows when pages stream `hidden`:
/// `Writing page Title… 3 KB`.
fn writing_page_note(open: &bcode_session_view::pages::OpenPageFence) -> String {
    let name = open
        .title
        .as_deref()
        .or_else(|| open.page_id.as_ref().map(bcode_page_models::PageId::as_str));
    let size = byte_size(open.html.len());
    name.map_or_else(
        || format!("Writing page… {size}"),
        |name| format!("Writing page {name}… {size}"),
    )
}

/// A byte count for progress notes: `812 B`, `3.4 KB`, `1.2 MB`.
fn byte_size(bytes: usize) -> String {
    #[allow(clippy::cast_precision_loss)] // Display only; sizes far below 2^52.
    let value = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", value / 1024.0)
    } else {
        format!("{:.1} MB", value / (1024.0 * 1024.0))
    }
}

/// Word count for progress notes: `1 word`, `42 words`.
fn word_count(text: &str) -> String {
    let words = text.split_whitespace().count();
    format!("{words} word{}", if words == 1 { "" } else { "s" })
}

/// Plain text rows wrapped at word boundaries by BMUX, mapped to source bytes.
fn plain_text(source: &str, style: Style) -> SourceText {
    plain_text_at(source, style, 0)
}

/// [`plain_text`] for a part of a larger source that starts at `base` bytes.
fn plain_text_at(source: &str, style: Style, base: u64) -> SourceText {
    let lines = source
        .split('\n')
        .map(|line| Line::from_spans(vec![Span::styled(line.to_owned(), style)]))
        .collect::<Vec<_>>();
    SourceText::new(
        TextBlock::new(Text::from_lines(lines)).wrap(TextWrap::Word),
        TextSource::Markdown { base },
    )
}

/// The one-row-per-source metadata note `· text` (compaction).
fn meta_note(text: &str, style: Style) -> Box<dyn ItemContent> {
    led_note(text, "·", style)
}

/// A metadata note led by `glyph`: the glyph and a space before the first row, continuation
/// rows indented by the glyph's measured width plus one.
fn led_note(text: &str, glyph: &str, style: Style) -> Box<dyn ItemContent> {
    let indent = " ".repeat(display_width(glyph) + 1);
    let lines = text
        .split('\n')
        .enumerate()
        .map(|(index, line)| {
            let lead = if index == 0 {
                format!("{glyph} ")
            } else {
                indent.clone()
            };
            Line::from_spans(vec![
                Span::styled(lead, style),
                Span::styled(line.to_owned(), style),
            ])
        })
        .collect::<Vec<_>>();
    Box::new(TextBlock::new(Text::from_lines(lines)).wrap(TextWrap::Word))
}

// ---- composition ---------------------------------------------------------------------------

/// Presentation, facts and target of a unit, defaulting when the structure is not an item.
fn unit_structure<'a>(
    cx: &ItemRenderContext<'a>,
) -> (Cow<'a, ResolvedPresentation>, Cow<'a, UnitFacts>) {
    match cx.structure {
        ResolvedUnitPresentation::Item(item) => (
            Cow::Borrowed(&item.presentation),
            Cow::Borrowed(&item.facts),
        ),
        _ => (
            Cow::Owned(bcode_presentation_policy::host_defaults()),
            Cow::Owned(UnitFacts::default()),
        ),
    }
}

/// Theme container of a message: the policy's container id, else the kind's default role.
fn container(
    message: &Message<'_>,
    presentation: &ResolvedPresentation,
    theme: &ResolvedThemeDefinition,
) -> Option<TranscriptContainerStyle> {
    let role = presentation.container.as_deref().or(message.container)?;
    theme.containers.get(role)?;
    Some(common::container_style(
        theme,
        role,
        &format!("{role}.container"),
    ))
}

/// The speaker bar: a BMUX left border in the title style plus the gap.
fn bar(content: Box<dyn ItemContent>, style: Style, icons: IconSet) -> Box<dyn ItemContent> {
    let vertical = if matches!(icons, IconSet::None) {
        '|'
    } else {
        '\u{258e}'
    };
    let set = BorderSet {
        vertical,
        ..BorderSet::SINGLE
    };
    Composite::single(content, |part| {
        Box::new(
            Surface::from_element(part)
                .id("speaker-bar")
                .border(Border::new(set, style).sides(BorderSides::LEFT))
                .padding(LogicalInsets::new(0, 0, 0, BAR_GAP)),
        )
    })
}

/// The resolved inputs of one message unit's heading, summary and body column.
struct ColumnInputs<'a, 'm> {
    message: &'a Message<'m>,
    layout: &'a MessageLayout,
    presentation: &'a ResolvedPresentation,
    facts: &'a UnitFacts,
    styles: Styles,
    document_id: String,
    streaming: bool,
}

/// The heading of a message under its speaker treatment: a row of the column, or the gutter
/// label beside it.
enum Heading {
    Row(Box<dyn ItemContent>),
    Gutter(Box<dyn ItemContent>),
}

fn heading(inputs: &ColumnInputs<'_, '_>, cx: &ItemRenderContext<'_>) -> Heading {
    let message = inputs.message;
    let icons = cx.theme.chrome.icons;
    let target = cx.disclosure.target.clone();
    let header = header_text(
        message,
        inputs.presentation,
        inputs.facts,
        cx.disclosure.disclosure,
        icons,
    );
    let plain = || heading_spans(&header, message.title_style, inputs.styles.metadata);
    match inputs.layout.speaker.style {
        SpeakerStyle::Prefix | SpeakerStyle::Bar => {
            Heading::Row(heading_block(plain(), TextWrap::Word, target))
        }
        SpeakerStyle::Badge => Heading::Row(
            badge_spans(
                &header,
                message.title_style,
                inputs.styles.metadata,
                inputs.layout.column_width,
            )
            .map_or_else(
                || heading_block(plain(), TextWrap::Word, target.clone()),
                |spans| heading_block(spans, TextWrap::None, target.clone()),
            ),
        ),
        SpeakerStyle::Gutter => Heading::Gutter(heading_block(plain(), TextWrap::None, target)),
        SpeakerStyle::Marker => Heading::Gutter(heading_block(
            vec![Span::styled(
                marker_glyph(message, &cx.theme.chrome.markers).to_owned(),
                message.title_style,
            )],
            TextWrap::None,
            target,
        )),
    }
}

/// The `marker` treatment's glyph for a speaker message.
fn marker_glyph<'a>(
    message: &Message<'_>,
    markers: &'a bcode_tui_theme::chrome::MarkerGlyphs,
) -> &'a str {
    if message.container == Some("transcript.user") {
        markers
            .user
            .as_ref()
            .map_or(DEFAULT_USER_MARKER, |marker| marker.as_str())
    } else {
        markers
            .assistant
            .as_ref()
            .map_or(DEFAULT_ASSISTANT_MARKER, |marker| marker.as_str())
    }
}

/// The heading, summary and body column of a visible message, wrapped in its speaker chrome.
fn message_column(
    inputs: ColumnInputs<'_, '_>,
    cx: &ItemRenderContext<'_>,
) -> (Box<dyn ItemContent>, ProducerWork) {
    let message = inputs.message;
    let layout = inputs.layout;
    let mut rows: Vec<Box<dyn ItemContent>> = Vec::new();
    let heading = heading(&inputs, cx);
    let gutter_label = match heading {
        Heading::Row(row) => {
            rows.push(row);
            None
        }
        Heading::Gutter(label) => Some(label),
    };
    let mut work = ProducerWork::default();
    match cx.disclosure.disclosure {
        Disclosure::Expanded | Disclosure::Hidden => {
            let (body, body_work) =
                body_content(message, layout, inputs.document_id, inputs.streaming, cx);
            work = body_work;
            rows.push(body);
        }
        Disclosure::Summary => {
            if let Some(summary) = summary_text(message, inputs.presentation, inputs.facts) {
                let row = TextBlock::new(Text::from_lines(vec![Line::from_spans(vec![
                    Span::styled(summary, inputs.styles.muted),
                ])]))
                .wrap(TextWrap::None);
                rows.push(common::inset(
                    Box::new(row),
                    LogicalInsets::new(0, 0, 0, layout.body_indent),
                    layout.column_width,
                ));
            }
        }
        Disclosure::Collapsed => {}
    }
    let column = Composite::column(rows);
    let column = match gutter_label {
        Some(label) => {
            let label = Composite::single(label, |part| {
                Box::new(
                    SizeBox::from_element(part)
                        .id("speaker-gutter")
                        .width(layout.speaker.prefix)
                        .min_height(1),
                )
            });
            Composite::row(label, column)
        }
        None if layout.speaker.style == SpeakerStyle::Bar => {
            bar(column, message.title_style, cx.theme.chrome.icons)
        }
        None => column,
    };
    (column, work)
}

/// Compose and produce one message unit.
fn produce_message(
    unit: UnitView<'_>,
    cx: &ItemRenderContext<'_>,
    message: &Message<'_>,
) -> ProducedItem {
    let styles = Styles::of(cx.theme);
    let (presentation, facts) = unit_structure(cx);
    let disclosure = cx.disclosure.disclosure;
    let spacing = presentation.spacing.clamped();
    let spacing = if spacing == DEFAULT_SPACING {
        Spacing {
            before: 0,
            after: u8::from(!message.meta),
        }
    } else {
        spacing
    };
    let hidden = disclosure == Disclosure::Hidden;
    let frame = if hidden || message.meta {
        None
    } else {
        container(message, &presentation, cx.theme)
    };
    // The marker treatment replaces the heading row of expanded messages only: a collapsed or
    // summarized message keeps its heading row as the disclosure target.
    let speaker_style = match cx.theme.chrome.speaker {
        SpeakerStyle::Marker if disclosure != Disclosure::Expanded => SpeakerStyle::Prefix,
        style => style,
    };
    let marker_cells = u64::try_from(display_width(marker_glyph(
        message,
        &cx.theme.chrome.markers,
    )))
    .unwrap_or(u64::MAX)
    .saturating_add(1);
    let layout = MessageLayout::resolve(
        cx.width,
        presentation
            .indent
            .min(bcode_presentation_policy::models::MAX_INDENT),
        frame,
        speaker_style,
        message.speaker && !message.meta && !hidden,
        marker_cells,
    );
    let (column, work) = if hidden {
        (
            hidden_marker(
                message.noun,
                cx.theme.chrome.icons,
                styles.metadata,
                cx.disclosure.target.clone(),
            ),
            ProducerWork::default(),
        )
    } else if message.meta {
        (
            meta_note(message.body.text(), message.body_style),
            ProducerWork::default(),
        )
    } else {
        message_column(
            ColumnInputs {
                message,
                layout: &layout,
                presentation: &presentation,
                facts: &facts,
                styles,
                document_id: crate::layout::context::markdown_document_id(&unit.unit.key),
                streaming: unit.item.is_some_and(|item| item.streaming),
            },
            cx,
        )
    };
    let framed = match layout.frame {
        Some(style) => common::framed(column, style, cx.width - layout.indent),
        None => column,
    };
    ProducedItem::boxed(common::spaced(
        framed,
        spacing,
        u8::try_from(layout.indent).unwrap_or(u8::MAX),
        cx.width,
    ))
    .with_work(work)
}

/// Produce `unit` as a message, or as the renderer-neutral fallback when its item is not a
/// message kind.
fn produce(unit: UnitView<'_>, cx: &ItemRenderContext<'_>) -> ProducedItem {
    unit.item
        .and_then(|item| describe(item, cx.theme))
        .map_or_else(
            || ProducedItem::new(common::plain_unit(unit)),
            |message| produce_message(unit, cx, &message),
        )
}

/// User message units: `You` heading (`Bcode` for producer-submitted messages) with speaker
/// chrome, Markdown or text body, the `transcript.user` container.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UserMessageProducer;

impl UnitProducer for UserMessageProducer {
    fn produce(&self, unit: UnitView<'_>, cx: &ItemRenderContext<'_>) -> ProducedItem {
        produce(unit, cx)
    }
}

/// Assistant message units: author heading (`…` while streaming) with speaker chrome,
/// streaming Markdown body, the `transcript.assistant` container.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AssistantMessageProducer;

impl UnitProducer for AssistantMessageProducer {
    fn produce(&self, unit: UnitView<'_>, cx: &ItemRenderContext<'_>) -> ProducedItem {
        produce(unit, cx)
    }
}

/// Reasoning units: legacy messages and structured activities.
///
/// They show a muted heading and a Markdown body; activities without readable text explain
/// why. Reasoning switched off by `tui.thinking` is suppressed by structure resolution and
/// never produced.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReasoningProducer;

impl UnitProducer for ReasoningProducer {
    fn produce(&self, unit: UnitView<'_>, cx: &ItemRenderContext<'_>) -> ProducedItem {
        produce(unit, cx)
    }
}

/// System and plugin status message units.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SystemMessageProducer;

impl UnitProducer for SystemMessageProducer {
    fn produce(&self, unit: UnitView<'_>, cx: &ItemRenderContext<'_>) -> ProducedItem {
        produce(unit, cx)
    }
}

/// Process-local rows (LR5), composed like the message kind their item has.
///
/// * A pending submission is a user message titled `You · <state>` in the
///   `transcript.pending.label` style.
/// * A notice is a system message titled by its display label, `System` without one (the
///   host's notices keep their own label, such as `Activity`).
/// * A turn summary is one metadata row led by the theme's turn-summary glyph.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LocalRowProducer;

impl UnitProducer for LocalRowProducer {
    fn produce(&self, unit: UnitView<'_>, cx: &ItemRenderContext<'_>) -> ProducedItem {
        let Some((item, mut message)) = unit
            .item
            .and_then(|item| Some((item, describe(item, cx.theme)?)))
        else {
            return ProducedItem::new(common::plain_unit(unit));
        };
        match (&unit.unit.key, &item.kind) {
            (UnitKey::Local(LocalKey::Summary(_)), _) => {
                // A turn summary: one metadata row led by the theme's glyph.
                let glyph = cx
                    .theme
                    .chrome
                    .turn_summary
                    .glyph
                    .as_ref()
                    .map_or("·", |glyph| glyph.as_str());
                let style = state(cx.theme, "transcript.meta", Styles::of(cx.theme).muted);
                let spacing = Spacing {
                    before: 0,
                    after: 1,
                };
                return ProducedItem::boxed(common::spaced(
                    led_note(message.body.text(), glyph, style),
                    spacing,
                    0,
                    cx.width,
                ));
            }
            (UnitKey::Local(LocalKey::Submission(_)), _) => {
                let focused = state(
                    cx.theme,
                    "border.focused",
                    state(cx.theme, "state.info", Styles::of(cx.theme).text),
                );
                message.title_style = state(cx.theme, "transcript.pending.label", focused)
                    .add_modifier(Modifier::BOLD);
            }
            (_, TranscriptViewItemKind::SystemMessage { message: system }) => {
                message.title = system
                    .display_label
                    .clone()
                    .unwrap_or_else(|| "System".to_owned());
            }
            _ => {}
        }
        produce_message(unit, cx, &message)
    }
}

/// Compaction notes (one metadata row) and skill notes (heading and detail text).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoteProducer;

impl UnitProducer for NoteProducer {
    fn produce(&self, unit: UnitView<'_>, cx: &ItemRenderContext<'_>) -> ProducedItem {
        produce(unit, cx)
    }
}

#[cfg(test)]
mod tests;
