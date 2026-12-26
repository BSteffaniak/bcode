//! Diagrams drawn natively by `bmux_mermaid`: no script, no JS engine and no bundled library.
//!
//! A page's diagram blocks (`<pre class="mermaid">`, see [`bcode_page::diagrams`]) are drawn
//! before the page loads, so the page itself needs no script: the drawing is laid out like
//! any other markup. A browser view or an export shows the source unless the host draws the
//! page first ([`DiagramRenderer::expand_schemes`]).
//!
//! * **Forms.** With graphics a diagram is self-contained SVG ([`DiagramForm::Svg`]), laid out
//!   and rasterized like any inline SVG. Without graphics it is `bmux_mermaid`'s box-drawing
//!   cell grid ([`DiagramForm::Cells`]), a preformatted block colored in the page's palette,
//!   so terminals that show no images still show the diagram rather than its source.
//! * **Off the draw path.** Drawing runs on the calling thread, also through
//!   [`crate::PageLayoutWorker::layout`]: call it from a blocking task.
//! * **Cached by content.** Drawings are kept by the digest of their source, theme and form
//!   (bounded), and expanded pages by their rendering key, so a section laid out again at
//!   another width or redrawn reuses them.
//! * **Theme.** The page's diagram theme ([`bcode_page::style::apply`]), Mermaid configuration
//!   as JSON, colors the drawing; without one, a neutral light or dark palette does. A
//!   diagram's own front matter and `%%{init}%%` directives override it, as in Mermaid.
//! * **Fallback.** A diagram that cannot be drawn keeps its source, captioned with the reason.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bcode_page::diagrams::Drawn;
use bcode_page_models::PageRef;
use bmux_mermaid::render::cells::{CellGrid, CellStyle, WIDE_CONTINUATION};
use bmux_mermaid::style::Rgb;
use bmux_mermaid::{CellOptions, Metrics, ParsedDiagram, SvgOptions, Theme};

/// Drawings kept at most.
pub const MAX_CACHED_DRAWINGS: usize = 128;
/// Expanded pages kept at most.
pub const MAX_CACHED_PAGES: usize = 32;
/// Longest diagram source drawn, in bytes; longer ones keep their source.
pub const MAX_SOURCE_BYTES: usize = 64 * 1024;
/// Most diagram elements (nodes, edges, messages, tasks, ...) drawn; larger diagrams keep
/// their source.
pub const MAX_ELEMENTS: usize = 2000;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How a diagram is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagramForm {
    /// Self-contained SVG markup, for hosts that show graphics.
    Svg,
    /// A box-drawing cell grid as preformatted, colored markup, for hosts that show text only.
    Cells,
}

impl DiagramForm {
    /// The form a host draws with: SVG with graphics, cells without.
    #[must_use]
    pub const fn for_graphics(graphics: bool) -> Self {
        if graphics { Self::Svg } else { Self::Cells }
    }
}

/// `source` drawn in `form` with Mermaid configuration `config` (JSON; an invalid value is
/// ignored), or why it was not. Pure and deterministic; [`DiagramRenderer`] caches it.
#[must_use]
pub fn draw(source: &str, config: &str, form: DiagramForm) -> Drawn {
    if source.len() > MAX_SOURCE_BYTES {
        return Drawn::Failed(format!(
            "the diagram is longer than {MAX_SOURCE_BYTES} bytes"
        ));
    }
    let parsed = match bmux_mermaid::parse(source) {
        Ok(parsed) => parsed,
        Err(error) => {
            let reason = error.to_string();
            return Drawn::Failed(bcode_page::bounded(
                reason.lines().next().unwrap_or_default().trim(),
                300,
            ));
        }
    };
    if parsed.diagram.element_count() > MAX_ELEMENTS {
        return Drawn::Failed(format!("the diagram has more than {MAX_ELEMENTS} elements"));
    }
    let theme = theme(&parsed, config);
    match form {
        DiagramForm::Svg => {
            let options = SvgOptions {
                background: false,
                id_prefix: format!("bcd{}-", &bcode_page::sha256_hex(source.as_bytes())[..12]),
                ..SvgOptions::default()
            };
            let scene = parsed.layout(&Metrics::pixels());
            Drawn::Svg(bmux_mermaid::render::svg::render_svg(
                &scene, &theme, &options,
            ))
        }
        DiagramForm::Cells => {
            let scene = parsed.layout(&Metrics::cells());
            let grid =
                bmux_mermaid::render::cells::render_cells(&scene, &theme, &CellOptions::default());
            Drawn::Cells(cells_markup(&grid, &theme))
        }
    }
}

/// The theme `parsed` is drawn in: the host's `config` under the diagram's own configuration.
fn theme(parsed: &ParsedDiagram, config: &str) -> Theme {
    let mut merged = bmux_mermaid::Config::default();
    if let Ok(value) = bmux_mermaid::config::parse_json(config) {
        merged.apply(value);
    }
    merged.apply(parsed.config.raw.clone());
    Theme::from_config(&merged)
}

/// Whether `ch` draws a line or shape (box drawing, blocks, geometric shapes) rather than
/// text: such cells take their role's stroke color, text takes its text color.
const fn is_line_glyph(ch: char) -> bool {
    matches!(ch, '\u{2500}'..='\u{25ff}')
}

/// The CSS of one cell: its own colors where the diagram set them, its role's otherwise.
fn cell_css(theme: &Theme, style: &CellStyle, ch: char) -> String {
    let role = theme.role(style.role);
    let default = if is_line_glyph(ch) {
        role.stroke
    } else {
        role.text
    };
    let fg = style.fg.unwrap_or(default);
    let mut css = format!("color:{}", css_color(fg));
    if let Some(bg) = style.bg {
        let _ = write!(css, ";background:{}", css_color(bg));
    }
    if style.bold {
        css.push_str(";font-weight:bold");
    }
    if style.italic {
        css.push_str(";font-style:italic");
    }
    css
}

fn css_color(color: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b)
}

fn escape_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Append `run` to `out`, in a `<span>` styled `css` when it has one, and empty it.
fn flush_run(run: &mut String, css: Option<&str>, out: &mut String) {
    if run.is_empty() {
        return;
    }
    match css {
        Some(css) => {
            let _ = write!(out, "<span style=\"{css}\">{}</span>", escape_text(run));
        }
        None => out.push_str(&escape_text(run)),
    }
    run.clear();
}

/// `grid` as the content of a `<pre>`: one line per row, trailing blanks trimmed, runs of
/// cells with the same look in one `<span>`. Cell text is free of control characters
/// (`bmux_mermaid` strips them) and is HTML-escaped here.
fn cells_markup(grid: &CellGrid, theme: &Theme) -> String {
    let default = CellStyle::default();
    let mut out = String::new();
    for y in 0..grid.height {
        let row: Vec<(char, &CellStyle)> = (0..grid.width)
            .filter_map(|x| grid.get(x, y))
            .filter(|cell| cell.ch != WIDE_CONTINUATION)
            .map(|cell| {
                let style = grid.styles.get(usize::from(cell.style)).unwrap_or(&default);
                (cell.ch, style)
            })
            .collect();
        let end = row
            .iter()
            .rposition(|(ch, style)| *ch != ' ' || style.bg.is_some())
            .map_or(0, |last| last + 1);
        let mut run = String::new();
        let mut run_css: Option<String> = None;
        for (ch, style) in &row[..end] {
            // Unstyled blanks join whatever run they follow.
            if *ch != ' ' || style.bg.is_some() {
                let css = cell_css(theme, style, *ch);
                if run_css.as_ref() != Some(&css) {
                    flush_run(&mut run, run_css.as_deref(), &mut out);
                    run_css = Some(css);
                }
            }
            run.push(*ch);
        }
        flush_run(&mut run, run_css.as_deref(), &mut out);
        if y + 1 < grid.height {
            out.push('\n');
        }
    }
    out
}

/// Draws diagram sources natively, caching drawings and expanded pages.
#[derive(Debug, Default)]
pub struct DiagramRenderer {
    drawings: Mutex<Vec<(String, Drawn)>>,
    pages: Mutex<Vec<(String, Arc<PageRef>)>>,
}

impl DiagramRenderer {
    /// A renderer with empty caches.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `source` drawn in `form` with Mermaid configuration `config` (JSON), or why it was
    /// not; cached by content ([`MAX_CACHED_DRAWINGS`]).
    pub fn draw(&self, source: &str, config: &str, form: DiagramForm) -> Drawn {
        let key = bcode_page::sha256_hex(format!("{form:?}\n{config}\n{source}").as_bytes());
        if let Some(drawn) = self.cached(&key) {
            return drawn;
        }
        let drawn = draw(source, config, form);
        let mut drawings = lock(&self.drawings);
        drawings.retain(|(cached, _)| *cached != key);
        drawings.push((key, drawn.clone()));
        while drawings.len() > MAX_CACHED_DRAWINGS {
            drawings.remove(0);
        }
        drop(drawings);
        drawn
    }

    fn cached(&self, key: &str) -> Option<Drawn> {
        let mut drawings = lock(&self.drawings);
        let position = drawings.iter().position(|(cached, _)| cached == key)?;
        let entry = drawings.remove(position);
        let drawn = entry.1.clone();
        drawings.push(entry);
        drop(drawings);
        Some(drawn)
    }

    /// `page` with its diagram blocks drawn in the form for `graphics` ([`DiagramForm`]),
    /// cached by its rendering key, or `page` itself when it has none.
    #[must_use]
    pub fn expand(&self, page: &Arc<PageRef>, dark: bool, graphics: bool) -> Arc<PageRef> {
        let Some(html) = page.html.as_deref() else {
            return Arc::clone(page);
        };
        let blocks = bcode_page::diagrams::find(html);
        if blocks.is_empty() {
            return Arc::clone(page);
        }
        let form = DiagramForm::for_graphics(graphics);
        let key = format!("{}#{dark}#{form:?}", page.render_key());
        {
            let pages = lock(&self.pages);
            if let Some((_, expanded)) = pages.iter().find(|(cached, _)| *cached == key) {
                return Arc::clone(expanded);
            }
        }
        let config = bcode_page::diagrams::theme(html).unwrap_or_else(|| {
            if dark {
                bcode_page::style::PagePalette::dark()
            } else {
                bcode_page::style::PagePalette::light()
            }
            .mermaid_config()
        });
        let drawn: Vec<Drawn> = blocks
            .iter()
            .map(|block| self.draw(&block.source, &config, form))
            .collect();
        let replaced = bcode_page::diagrams::replace(html, &drawn);
        let mut expanded = (**page).clone();
        expanded.html_digest = bcode_page::sha256_hex(replaced.as_bytes());
        expanded.html = Some(replaced);
        let expanded = Arc::new(expanded);
        let mut pages = lock(&self.pages);
        pages.push((key, Arc::clone(&expanded)));
        while pages.len() > MAX_CACHED_PAGES {
            pages.remove(0);
        }
        drop(pages);
        expanded
    }

    /// `page` with its diagram blocks drawn as SVG in both `light` and `dark` palettes, for a
    /// reader whose color scheme is not known (a browser view or an export): each block
    /// becomes both drawings ([`bcode_page::style::schemed_diagram`]), and both show unless the
    /// page carries [`bcode_page::style::browser_stylesheet`]. The page's own diagram theme is
    /// not used. `page` itself when it has no diagram blocks.
    #[must_use]
    pub fn expand_schemes(
        &self,
        page: &PageRef,
        light: &bcode_page::style::PagePalette,
        dark: &bcode_page::style::PagePalette,
    ) -> PageRef {
        let Some(html) = page.html.as_deref() else {
            return page.clone();
        };
        let blocks = bcode_page::diagrams::find(html);
        if blocks.is_empty() {
            return page.clone();
        }
        let (light, dark) = (light.mermaid_config(), dark.mermaid_config());
        let drawn: Vec<Drawn> = blocks
            .iter()
            .map(|block| {
                match (
                    self.draw(&block.source, &light, DiagramForm::Svg),
                    self.draw(&block.source, &dark, DiagramForm::Svg),
                ) {
                    (Drawn::Svg(light), Drawn::Svg(dark)) => {
                        Drawn::Svg(bcode_page::style::schemed_diagram(&light, &dark))
                    }
                    (Drawn::Failed(reason), _) | (_, Drawn::Failed(reason)) => {
                        Drawn::Failed(reason)
                    }
                    (light, _) => light,
                }
            })
            .collect();
        let replaced = bcode_page::diagrams::replace(html, &drawn);
        let mut expanded = page.clone();
        expanded.html_digest = bcode_page::sha256_hex(replaced.as_bytes());
        expanded.html = Some(replaced);
        expanded
    }
}

#[cfg(test)]
mod tests;
