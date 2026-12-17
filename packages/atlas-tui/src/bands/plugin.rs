//! Plugin-contributed nodes at every band: the generic presentation of
//! [`NodePresentation::at_band`], or the rich adapter's rows at `Condensed` and `Live`.
//!
//! Plugins contribute display data only. Their semantic roles and colour tokens resolve through
//! Atlas's theme here; nothing a plugin sends chooses a terminal colour directly unless it
//! names one of the serialized colour tokens.
//!
//! [`NodePresentation::at_band`]: bcode_atlas_models::plugin::NodePresentation::at_band

use std::hash::{DefaultHasher, Hash, Hasher};

use bcode_atlas_models::DetailBand;

use bcode_atlas_models::plugin::{AtlasBadge, BandPresentation, NodeVisualDeclaration};
use bcode_plugin_models::tui_visual::{
    PLUGIN_TUI_VISUAL_CONTEXT_VERSION, RenderTuiVisualRequest, SerializedTuiColor,
    SerializedTuiModifier, SerializedTuiRow, SerializedTuiSpan, SerializedTuiStyleRole,
    SerializedTuiVisualContext, TUI_VISUAL_ADAPTER_CONTRACT_VERSION,
};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};

use super::data::{AdapterVisual, BandData, PluginData};
use super::live::widgets::Rule;
use super::parts::{LineRow, Rows};
use crate::theme::AtlasTheme;

/// The style of semantic `role` in `theme` (`None` is plain text).
#[must_use]
pub const fn role_style(role: Option<SerializedTuiStyleRole>, theme: &AtlasTheme) -> Style {
    match role {
        None | Some(SerializedTuiStyleRole::Text) => theme.text,
        Some(SerializedTuiStyleRole::Muted) => theme.muted,
        Some(SerializedTuiStyleRole::Accent) => theme.prompt,
        Some(SerializedTuiStyleRole::Info | SerializedTuiStyleRole::DiffHunk) => theme.tool,
        Some(SerializedTuiStyleRole::Success | SerializedTuiStyleRole::DiffAdded) => theme.tool_ok,
        Some(SerializedTuiStyleRole::Warning) => theme.attention,
        Some(SerializedTuiStyleRole::Error | SerializedTuiStyleRole::DiffRemoved) => {
            theme.tool_failed
        }
    }
}

const fn token_color(color: SerializedTuiColor) -> Option<Color> {
    Some(match color {
        SerializedTuiColor::Reset => return None,
        SerializedTuiColor::Black => Color::Black,
        SerializedTuiColor::Red => Color::Red,
        SerializedTuiColor::Green => Color::Green,
        SerializedTuiColor::Yellow => Color::Yellow,
        SerializedTuiColor::Blue => Color::Blue,
        SerializedTuiColor::Magenta => Color::Magenta,
        SerializedTuiColor::Cyan => Color::Cyan,
        SerializedTuiColor::Gray => Color::White,
        SerializedTuiColor::DarkGray => Color::BrightBlack,
        SerializedTuiColor::LightRed => Color::BrightRed,
        SerializedTuiColor::LightGreen => Color::BrightGreen,
        SerializedTuiColor::LightYellow => Color::BrightYellow,
        SerializedTuiColor::LightBlue => Color::BrightBlue,
        SerializedTuiColor::LightMagenta => Color::BrightMagenta,
        SerializedTuiColor::LightCyan => Color::BrightCyan,
        SerializedTuiColor::White => Color::BrightWhite,
    })
}

/// A serialized span's style: its role when it has one, else its colour token, plus its
/// modifiers.
#[must_use]
pub fn span_style(span: &SerializedTuiSpan, theme: &AtlasTheme) -> Style {
    let mut style = span.role.map_or_else(
        || token_color(span.foreground).map_or(theme.text, |color| theme.text.fg(color)),
        |role| role_style(Some(role), theme),
    );
    for modifier in &span.modifiers {
        style = style.add_modifier(match modifier {
            SerializedTuiModifier::Bold => Modifier::BOLD,
            SerializedTuiModifier::Dim => Modifier::DIM,
            SerializedTuiModifier::Italic => Modifier::ITALIC,
            SerializedTuiModifier::Underlined => Modifier::UNDERLINE,
        });
    }
    style
}

/// A serialized row as a styled line.
#[must_use]
pub fn row_line(row: &SerializedTuiRow, theme: &AtlasTheme) -> Line {
    Line::from_spans(
        row.spans
            .iter()
            .map(|span| Span::styled(span.text.clone(), span_style(span, theme)))
            .collect::<Vec<_>>(),
    )
}

/// The colour of a plugin node's point and frame dot: its status role's.
#[must_use]
pub fn plugin_tone(plugin: &PluginData<'_>, theme: &AtlasTheme) -> Color {
    role_style(
        plugin
            .node
            .presentation
            .status
            .as_ref()
            .and_then(|status| status.role),
        theme,
    )
    .fg
    .or(theme.text.fg)
    .unwrap_or(Color::Default)
}

fn badge_span(badge: &AtlasBadge, theme: &AtlasTheme) -> Span {
    Span::styled(format!("[{}]", badge.label), role_style(badge.role, theme))
}

/// One row: the status dot, the title (when `with_title`) and the status label.
#[must_use]
pub fn plugin_label_row(
    view: &BandPresentation<'_>,
    theme: &AtlasTheme,
    with_title: bool,
) -> LineRow {
    let role = view.status.and_then(|status| status.role);
    let mut spans = vec![Span::styled("● ", role_style(role, theme))];
    let status = view
        .status
        .map(|status| Span::styled(status.label.clone(), role_style(status.role, theme)));
    if let Some(title) = view.title.filter(|_| with_title) {
        spans.push(Span::styled(title.to_owned(), theme.text));
        LineRow::with_trailing(
            Line::from_spans(spans),
            Line::from_spans(status.into_iter().collect::<Vec<_>>()),
        )
    } else {
        spans.extend(status);
        LineRow::new(Line::from_spans(spans))
    }
}

/// A plugin node at `band` (the plane draws `Point` itself from [`plugin_tone`]).
#[must_use]
pub fn plugin_band<'a>(band: DetailBand, plugin: &PluginData<'a>, data: &BandData<'a>) -> Rows<'a> {
    let theme = data.theme;
    let view = plugin.node.presentation.at_band(band);
    let mut rows = Rows::new("atlas.band.plugin");
    rows.push(plugin_label_row(
        &view,
        theme,
        !data.framed || band == DetailBand::Label,
    ));
    if band <= DetailBand::Label {
        return rows;
    }
    if !view.badges.is_empty() {
        let mut spans = Vec::new();
        for badge in view.badges {
            if !spans.is_empty() {
                spans.push(Span::raw(" "));
            }
            spans.push(badge_span(badge, theme));
        }
        rows.push(LineRow::new(Line::from_spans(spans)));
    }
    if let Some(summary) = view.summary {
        rows.push(LineRow::new(Line::from_spans(vec![Span::styled(
            summary.to_owned(),
            theme.text,
        )])));
    }
    if let Some(target) = view.target {
        rows.push(LineRow::new(Line::from_spans(vec![Span::styled(
            target.to_owned(),
            theme.muted,
        )])));
    }
    if band >= DetailBand::Condensed
        && let AdapterVisual::Ready { rows: visual, .. } = plugin.adapter
    {
        rows.push(Rule {
            symbol: "─",
            style: theme.muted,
        });
        for row in visual {
            rows.push(LineRow::new(row_line(row, theme)));
        }
        return rows;
    }
    for section in &view.sections {
        rows.push(Rule {
            symbol: "─",
            style: theme.muted,
        });
        if let Some(label) = section.section.label.as_deref() {
            rows.push(LineRow::new(Line::from_spans(vec![Span::styled(
                label.to_owned(),
                theme.note,
            )])));
        }
        for row in section.rows {
            rows.push(LineRow::new(row_line(row, theme)));
        }
        if section.hidden_rows > 0 {
            rows.push(LineRow::new(Line::from_spans(vec![Span::styled(
                format!("… {} more", section.hidden_rows),
                theme.muted,
            )])));
        }
    }
    rows
}

/// The `bcode.tui-visual-adapter/v1` `render` request for `node`'s rich visual.
///
/// It is drawn `width` cells wide by the adapter `adapter_id`: the contributing plugin's
/// matching `[[visual_adapters]]` entry for `declaration.schema`.
///
/// `None` when the node carries no visual payload. The caller invokes the adapter off the
/// render path, validates the answer and passes its rows as [`AdapterVisual::Ready`]; a
/// missing adapter or a failed call is [`AdapterVisual::Failed`], and the band falls back to
/// the generic presentation.
#[must_use]
pub fn adapter_request(
    node: &PluginData<'_>,
    declaration: &NodeVisualDeclaration,
    adapter_id: &str,
    width: u16,
    theme: &AtlasTheme,
) -> Option<RenderTuiVisualRequest> {
    let payload = node.node.visual.clone()?;
    let mut hasher = DefaultHasher::new();
    theme.hash(&mut hasher);
    Some(RenderTuiVisualRequest {
        version: TUI_VISUAL_ADAPTER_CONTRACT_VERSION,
        adapter_id: adapter_id.to_owned(),
        invocation_id: format!("atlas:{}/{}", node.key.plugin, node.key.key),
        schema: declaration.schema.clone(),
        schema_version: declaration.schema_version,
        payload,
        context: SerializedTuiVisualContext {
            width,
            diff_layout: "unified".to_owned(),
            working_directory: None,
            theme_fingerprint: hasher.finish(),
            context_version: PLUGIN_TUI_VISUAL_CONTEXT_VERSION,
            presentation: None,
            streaming_live: None,
        },
    })
}
