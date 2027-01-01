//! Loading documents into the HTML engine, laying them out and printing them.

use std::collections::BTreeMap;
use std::sync::Arc;

use bcode_page::resources::{FetchLimits, Fetcher, SourceRules};
use bmux_html::models::{
    CellPixels, ColorScheme, IslandId, LayoutSnapshot, RasterImage, ScriptPolicy, Viewport,
};
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::prelude::{Line, Span, Style};

use crate::load::Loaded;

/// Most rows a printed page has.
pub const MAX_PRINTED_ROWS: u32 = 20_000;
/// Rows the engine is told the viewport has when printing.
const PRINT_VIEWPORT_ROWS: u16 = 48;
/// Layout passes while printing, so scripts that change the page on load are reflected.
const PRINT_LAYOUT_PASSES: usize = 3;

/// How pages run: `[page] js`, `[page.limits]` and `[page] open_origin_fetch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineSettings {
    /// Whether page scripts run.
    pub scripts: bool,
    /// Resource bounds.
    pub limits: bmux_html::models::ResourceLimits,
    /// Whether a page opened from a URL may request its own origin at runtime.
    pub origin_fetch: bool,
    /// Bounds of fetching a page's subresources (`[page.limits] library_mb`).
    pub fetch: FetchLimits,
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            scripts: true,
            limits: bmux_html::models::ResourceLimits::default(),
            origin_fetch: true,
            fetch: FetchLimits::default(),
        }
    }
}

impl EngineSettings {
    /// The settings of `[page]`.
    #[must_use]
    pub fn of(config: &bcode_config::PageConfig) -> Self {
        Self {
            scripts: config.js == bcode_config::page::PageScriptMode::On,
            limits: bmux_html::models::ResourceLimits {
                island_max_px: config.limits.island_max_px,
                script_memory_bytes: u64::from(config.limits.memory_mb) * 1024 * 1024,
                script_turn_ms: u64::from(config.limits.cpu_ms_per_tick),
                ..bmux_html::models::ResourceLimits::default()
            },
            origin_fetch: config.open_origin_fetch,
            fetch: FetchLimits::with_library_mb(config.limits.library_mb),
        }
    }
}

/// The built-in engine, when this build includes it (the `html-pages` feature).
#[must_use]
#[cfg_attr(
    not(any(feature = "html-pages", feature = "html-pages-quickjs")),
    expect(
        clippy::missing_const_for_fn,
        reason = "builds with the html-pages feature construct an engine"
    )
)]
pub fn builtin_engine() -> Option<bmux_html::HtmlEngine> {
    #[cfg(any(feature = "html-pages", feature = "html-pages-quickjs"))]
    {
        Some(bmux_html::HtmlEngine::native())
    }
    #[cfg(not(any(feature = "html-pages", feature = "html-pages-quickjs")))]
    {
        None
    }
}

/// Load `loaded` into `engine` under `settings`. Runtime requests keep to `rules`.
///
/// # Errors
///
/// Returns the engine's error when the document cannot be loaded.
pub fn load_document(
    engine: &bmux_html::HtmlEngine,
    loaded: &Loaded,
    settings: &EngineSettings,
    rules: &SourceRules,
    fetcher: Arc<dyn Fetcher + Send + Sync>,
) -> Result<bmux_html::Document, String> {
    let engine = engine.clone().with_resolver(crate::load::resolver(
        &loaded.origin,
        settings.origin_fetch,
        rules,
        fetcher,
    ));
    engine
        .load(
            &loaded.html,
            Some(&loaded.base),
            bmux_html::models::PagePolicy {
                script: if settings.scripts {
                    ScriptPolicy::On
                } else {
                    ScriptPolicy::Off
                },
                network: crate::load::network_policy(&loaded.origin, settings.origin_fetch),
                limits: settings.limits,
            },
        )
        .map_err(|error| error.to_string())
}

/// The viewport of a layout `width` cells wide, `rows` rows tall.
#[must_use]
pub fn viewport(width: u16, rows: u16, dark: bool) -> Viewport {
    Viewport::new(width.max(1), rows.max(1))
        .with_color_scheme(if dark {
            ColorScheme::Dark
        } else {
            ColorScheme::Light
        })
        .with_cell_px(CellPixels::DEFAULT)
}

/// Paint `snapshot` from row `state.scroll_row` into `area` of `cx`.
pub fn paint_snapshot(
    cx: &mut bmux_tui::paint::PaintCx<'_, '_>,
    area: Rect,
    snapshot: &LayoutSnapshot,
    state: &bmux_html_view::HtmlViewState,
    options: &bmux_html_view::HtmlViewOptions,
    rasters: &BTreeMap<IslandId, RasterImage>,
) {
    let view = bmux_html_view::HtmlView::new(snapshot, state, options).with_rasters(rasters);
    cx.with_child(
        i32::from(area.x),
        i64::from(area.y),
        bmux_tui::paint::LocalRect::new(0, 0, area.width, area.height),
        |child| {
            let node = bmux_tui::component::LayoutNode::leaf(
                bmux_tui::component::LayoutId::new("open-page"),
                bmux_tui::component::LogicalSize::new(
                    u64::from(area.width),
                    u64::from(area.height),
                ),
            );
            bmux_tui::component::Component::paint(&view, &node, child);
        },
    );
}

/// The rows of a painted buffer as styled lines, without trailing blank cells or rows.
fn buffer_lines(buffer: &bmux_tui::buffer::Buffer, area: Rect) -> Vec<Line> {
    let mut lines = Vec::with_capacity(usize::from(area.height));
    for y in area.y..area.y + area.height {
        let mut cells: Vec<(String, Style)> = Vec::new();
        for x in area.x..area.x + area.width {
            let Some(cell) = buffer.get(Point::new(x, y)) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            cells.push((cell.symbol.as_str().to_owned(), cell.style));
        }
        while cells
            .last()
            .is_some_and(|(symbol, style)| symbol.trim().is_empty() && style.bg.is_none())
        {
            cells.pop();
        }
        let mut spans: Vec<Span> = Vec::new();
        for (symbol, style) in cells {
            match spans.last_mut() {
                Some(span) if span.style == style => span.content.push_str(&symbol),
                _ => spans.push(Span::styled(symbol, style)),
            }
        }
        lines.push(Line::from_spans(spans));
    }
    while lines.last().is_some_and(|line| line.spans.is_empty()) {
        lines.pop();
    }
    lines
}

/// Lay `document` out `width` cells wide and paint it, up to [`MAX_PRINTED_ROWS`] rows, into
/// styled lines. Images show their alt text, caption or a labelled box; `styled` keeps page
/// colors.
#[must_use]
pub fn print_lines(document: &bmux_html::Document, width: u16, styled: bool) -> Vec<Line> {
    let width = width.max(1);
    let mut snapshot = document.layout(viewport(width, PRINT_VIEWPORT_ROWS, true));
    for _ in 1..PRINT_LAYOUT_PASSES {
        // Scripts ran on the first layout; their timers that are already due run now.
        let dirty = document
            .tick(std::time::Duration::ZERO)
            .unwrap_or(bmux_html::models::Dirty::CLEAN);
        if dirty.is_clean() {
            break;
        }
        snapshot = document.layout(viewport(width, PRINT_VIEWPORT_ROWS, true));
    }
    let rows = u16::try_from(snapshot.rows.min(MAX_PRINTED_ROWS)).unwrap_or(u16::MAX);
    if rows == 0 {
        return Vec::new();
    }
    let area = Rect::new(0, 0, width, rows);
    let mut terminal = bmux_tui::terminal::Terminal::new(Vec::new(), area);
    let state = bmux_html_view::HtmlViewState::default();
    let mut options = bmux_html_view::HtmlViewOptions::new("open-print");
    options.focus = Style::new();
    if !styled {
        options.colors = bmux_html_view::PageColors::Theme;
    }
    let rasters = BTreeMap::new();
    if terminal
        .draw(|cx| paint_snapshot(cx, area, &snapshot, &state, &options, &rasters))
        .is_err()
    {
        return Vec::new();
    }
    terminal
        .retained_buffer()
        .map_or_default(|buffer| buffer_lines(buffer, area))
}

/// The text of a page for builds without the page engine: its title and visible text, cut off
/// at [`bcode_page::MAX_FALLBACK_BYTES`].
#[must_use]
pub fn fallback_lines(html: &str) -> Vec<Line> {
    bcode_page::fallback_text(None, html)
        .lines()
        .map(|line| Line::from_spans(vec![Span::raw(line.to_owned())]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load::{Loaded, Origin, Target};

    fn loaded(html: &str) -> Loaded {
        Loaded {
            target: Target::Stdin,
            html: html.to_owned(),
            origin: Origin::Detached,
            base: crate::load::STDIN_BASE.to_owned(),
            issues: Vec::new(),
            fetched: 0,
        }
    }

    fn print(html: &str, width: u16, styled: bool) -> Vec<Line> {
        let document = load_document(
            &bmux_html::HtmlEngine::simulator(),
            &loaded(html),
            &EngineSettings::default(),
            &SourceRules::default(),
            Arc::new(bcode_page::fetch::HttpFetcher::new()),
        )
        .unwrap();
        print_lines(&document, width, styled)
    }

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::plain_text).collect()
    }

    #[test]
    fn prints_the_page_at_the_given_width() {
        let lines = print(
            "<h1>Title</h1><p>The quick brown fox jumps over the lazy dog.</p>",
            20,
            false,
        );
        let text = text(&lines);
        assert!(text.iter().any(|line| line.contains("Title")), "{text:?}");
        assert!(
            text.iter()
                .all(|line| bmux_tui::text_width::display_width(line) <= 20),
            "{text:?}"
        );
        let joined = text.join(" ");
        for word in ["quick", "brown", "lazy", "dog."] {
            assert!(joined.contains(word), "{joined}");
        }
        assert!(text.len() > 2, "the paragraph wraps at 20 cells: {text:?}");
    }

    #[test]
    fn narrow_widths_stay_inside_the_width() {
        for width in [1, 3, 8] {
            let lines = print("<p>wide 漢字 text and emoji 🙂 here</p>", width, false);
            for line in text(&lines) {
                assert!(
                    bmux_tui::text_width::display_width(&line) <= usize::from(width),
                    "{width}: {line:?}"
                );
            }
        }
    }

    #[test]
    fn scripts_run_before_printing() {
        let lines = print(
            "<p id=x>before</p><script>document.getElementById('x').textContent = 'after script';</script>",
            40,
            false,
        );
        assert!(
            text(&lines)
                .iter()
                .any(|line| line.contains("after script")),
            "{:?}",
            text(&lines)
        );
    }

    #[test]
    fn unstyled_output_carries_no_page_colors() {
        let html = "<p style=\"color:#ff0000;background:#0000ff\">colored</p>";
        let plain = print(html, 30, false);
        assert!(
            plain
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| span.style.fg.is_none() && span.style.bg.is_none()),
            "{plain:?}"
        );
        let styled = print(html, 30, true);
        assert!(
            styled
                .iter()
                .flat_map(|line| &line.spans)
                .any(|span| span.style.fg.is_some()),
            "{styled:?}"
        );
    }

    #[test]
    fn images_print_their_alt_text() {
        let lines = print(
            "<p>before</p><img alt=\"a diagram\" src=\"data:image/png;base64,AA\" width=400 height=40><p>after</p>",
            40,
            false,
        );
        let joined = text(&lines).join("\n");
        assert!(joined.contains("a diagram"), "{joined}");
    }
}
