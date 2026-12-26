//! The base look of agent HTML: a stylesheet built from the reader's theme.
//!
//! Agent fragments (guide sections, transcript pages) are often bare HTML. Without a
//! stylesheet a browser's defaults apply: borderless tables with vertically centered cells,
//! `#0000EE` links on a dark background, unstyled code and definition lists. [`PagePalette`]
//! carries the theme's colors and roles; [`stylesheet`] turns them into rules for tables,
//! links and citations, code, lists, quotes, callouts, headings, the
//! [components](crate::components) and diagrams, with spacing in whole cells (`ch` across,
//! `em` down).
//!
//! Every rule of the base look is wrapped in `:where(...)`, so it has no specificity: any rule
//! the author writes, and every inline `style`, wins. The `:root` rule (custom properties,
//! and the palette's text and background when named) is not wrapped, so it outranks an
//! author's `html` rule. Unstyled text keeps the renderer's foreground (the
//! sheet sets no `color` on the root unless the palette names one).
//!
//! [`apply`] adds the sheet (and the palette's diagram theme) to a document; [`has_own_css`]
//! says whether a fragment brings its own styles.

use std::fmt::Write as _;

/// A color as red, green and blue.
pub type Rgb = [u8; 3];

/// Name of the `<meta>` element carrying a document's diagram theme ([`apply`]).
pub const DIAGRAM_THEME_META: &str = "bcode-diagram-theme";
/// Attribute marking the base stylesheet's `<style>` element.
pub const BASE_STYLE_MARK: &str = "data-bcode-base";

/// The colors and roles agent HTML is styled with.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PagePalette {
    /// Whether the theme is dark.
    pub dark: bool,
    /// The canvas behind the page; `None` leaves the page background unset (the renderer's
    /// own shows through).
    pub background: Option<Rgb>,
    /// Primary text; `None` keeps the renderer's foreground.
    pub text: Option<Rgb>,
    /// Secondary text: captions, notes, labels.
    pub muted: Rgb,
    /// Focus and links: headings, citations, diagram node borders.
    pub accent: Rgb,
    /// A second hue: file links, code.
    pub accent_alt: Rgb,
    /// Raised surfaces: table header band, code blocks, cards.
    pub surface: Rgb,
    /// Alternate table rows.
    pub stripe: Rgb,
    /// Rules and borders.
    pub border: Rgb,
    /// Additions and "after".
    pub added: Rgb,
    /// Removals, "before" and risks.
    pub removed: Rgb,
    /// Warnings.
    pub warning: Rgb,
}

impl PagePalette {
    /// A neutral dark palette.
    #[must_use]
    pub const fn dark() -> Self {
        Self {
            dark: true,
            background: None,
            text: None,
            muted: [0x9a, 0xa1, 0xab],
            accent: [0x7a, 0xb7, 0xff],
            accent_alt: [0xd2, 0xa8, 0xff],
            surface: [0x26, 0x2a, 0x31],
            stripe: [0x1f, 0x22, 0x28],
            border: [0x4a, 0x50, 0x5a],
            added: [0x6c, 0xcb, 0x7b],
            removed: [0xf0, 0x7a, 0x78],
            warning: [0xe5, 0xc0, 0x6b],
        }
    }

    /// A neutral light palette.
    #[must_use]
    pub const fn light() -> Self {
        Self {
            dark: false,
            background: None,
            text: None,
            muted: [0x5b, 0x63, 0x6e],
            accent: [0x0b, 0x5c, 0xc4],
            accent_alt: [0x80, 0x3f, 0xc2],
            surface: [0xee, 0xf0, 0xf3],
            stripe: [0xf6, 0xf7, 0xf9],
            border: [0xc4, 0xc9, 0xd0],
            added: [0x1a, 0x7f, 0x37],
            removed: [0xc2, 0x36, 0x2f],
            warning: [0x9a, 0x67, 0x00],
        }
    }

    /// Stable identity of the palette, for cache keys.
    #[must_use]
    pub fn digest(&self) -> String {
        let mut text = String::new();
        let _ = write!(text, "{self:?}");
        crate::sha256_hex(text.as_bytes())
    }

    /// The custom properties the stylesheet's rules use.
    fn variables(&self) -> String {
        let mut out = String::new();
        let mut var = |name: &str, color: Rgb| {
            let _ = write!(out, "--bc-{name}:{};", hex(color));
        };
        var("muted", self.muted);
        var("accent", self.accent);
        var("accent-alt", self.accent_alt);
        var("surface", self.surface);
        var("stripe", self.stripe);
        var("border", self.border);
        var("added", self.added);
        var("removed", self.removed);
        var("warning", self.warning);
        out
    }

    /// The Mermaid configuration that draws diagrams in this palette: the `base` theme with
    /// its `themeVariables`, as JSON (the page engine's native renderer reads it, and a
    /// diagram's own configuration overrides it).
    #[must_use]
    pub fn mermaid_config(&self) -> String {
        let background = self.background.unwrap_or(if self.dark {
            [0x1e, 0x1e, 0x1e]
        } else {
            [0xff; 3]
        });
        let text = self
            .text
            .unwrap_or(if self.dark { [0xdd; 3] } else { [0x22; 3] });
        let variables = serde_json::json!({
            "darkMode": self.dark,
            "background": hex(background),
            "fontFamily": "monospace",
            "fontSize": "14px",
            "primaryColor": hex(self.surface),
            "primaryTextColor": hex(text),
            "primaryBorderColor": hex(self.accent),
            "secondaryColor": hex(self.stripe),
            "secondaryTextColor": hex(text),
            "secondaryBorderColor": hex(self.accent_alt),
            "tertiaryColor": hex(background),
            "tertiaryTextColor": hex(text),
            "tertiaryBorderColor": hex(self.border),
            "lineColor": hex(self.muted),
            "textColor": hex(text),
            "mainBkg": hex(self.surface),
            "nodeBorder": hex(self.accent),
            "clusterBkg": hex(self.stripe),
            "clusterBorder": hex(self.border),
            "titleColor": hex(text),
            "edgeLabelBackground": hex(background),
            "actorBkg": hex(self.surface),
            "actorBorder": hex(self.accent),
            "actorTextColor": hex(text),
            "actorLineColor": hex(self.muted),
            "signalColor": hex(text),
            "signalTextColor": hex(text),
            "labelBoxBkgColor": hex(self.surface),
            "labelBoxBorderColor": hex(self.accent),
            "labelTextColor": hex(text),
            "loopTextColor": hex(text),
            "noteBkgColor": hex(self.stripe),
            "noteBorderColor": hex(self.warning),
            "noteTextColor": hex(text),
            "activationBkgColor": hex(self.stripe),
            "activationBorderColor": hex(self.accent),
            "sequenceNumberColor": hex(background),
        });
        serde_json::json!({
            "theme": "base",
            "themeVariables": variables,
        })
        .to_string()
    }
}

/// A diagram drawn in both palettes: [`browser_stylesheet`] shows the drawing of the
/// reader's color scheme.
#[must_use]
pub fn schemed_diagram(light: &str, dark: &str) -> String {
    format!(
        "<div class=\"bc-diagram-light\">{light}</div><div class=\"bc-diagram-dark\">{dark}</div>"
    )
}

/// `#rrggbb`.
#[must_use]
pub fn hex(color: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", color[0], color[1], color[2])
}

/// Rules of the base look, each selector list wrapped in `:where(...)` when written.
const RULES: &[(&str, &str)] = &[
    // Text and headings.
    (
        "h1, h2, h3, h4, h5, h6",
        "font-weight: bold; color: var(--bc-accent); margin: 1em 0 0 0",
    ),
    (
        "h1:first-child, h2:first-child, h3:first-child, h4:first-child",
        "margin-top: 0",
    ),
    ("h1", "text-decoration: underline"),
    (
        "p, ul, ol, dl, table, pre, blockquote, figure, details",
        "margin: 0 0 1em 0",
    ),
    (
        "li > p, li > ul, li > ol, td > p:last-child, th > p:last-child, dd > p:last-child",
        "margin-bottom: 0",
    ),
    ("strong, b, dt, th, summary", "font-weight: bold"),
    ("em, i, cite", "font-style: italic"),
    ("small, figcaption, caption", "color: var(--bc-muted)"),
    (
        "hr",
        "border: none; border-top: 1px solid var(--bc-border); margin: 0 0 1em 0",
    ),
    (
        "mark",
        "background: var(--bc-surface); color: var(--bc-warning)",
    ),
    ("kbd", "border: 1px solid var(--bc-border); padding: 0 1ch"),
    // Links and citations.
    ("a", "color: var(--bc-accent); text-decoration: underline"),
    ("a.bc-cite", "text-decoration: none"),
    (
        ".bc-cite.bc-unverified, .bc-cite.bc-problem, .bc-cite.bc-unresolved",
        "color: var(--bc-muted)",
    ),
    (
        "a.bc-file, .bc-file",
        "color: var(--bc-accent-alt); text-decoration: none",
    ),
    // Code.
    (
        "code, kbd, samp",
        "color: var(--bc-accent-alt); background: var(--bc-surface)",
    ),
    (
        "pre",
        "background: var(--bc-surface); padding: 0 1ch; white-space: pre-wrap",
    ),
    (
        "pre code, pre samp",
        "background: transparent; color: inherit",
    ),
    // Lists and definitions.
    ("ul, ol", "padding-left: 3ch"),
    ("dt", "color: var(--bc-accent)"),
    ("dd", "margin: 0 0 1em 2ch"),
    ("dd:last-child", "margin-bottom: 0"),
    // Quotes.
    (
        "blockquote",
        "border-left: 1px solid var(--bc-accent); padding: 0 0 0 1ch; margin-left: 0; color: var(--bc-muted)",
    ),
    // Tables: a header band, column rules, striped rows, top-aligned cells.
    ("table", "border-collapse: collapse"),
    (
        "th, td",
        "vertical-align: top; text-align: left; padding: 0 1ch",
    ),
    (
        "th",
        "background: var(--bc-surface); color: var(--bc-accent); border-bottom: 1px solid var(--bc-border)",
    ),
    (
        "th:not(:last-child), td:not(:last-child)",
        "border-right: 1px solid var(--bc-border)",
    ),
    (
        "tbody tr:nth-child(even) > td",
        "background: var(--bc-stripe)",
    ),
    // Figures and diagrams.
    ("figure", "margin-left: 0; margin-right: 0"),
    ("figure.bc-diagram svg, svg, img", "max-width: 100%"),
    ("figure.bc-diagram", "text-align: center"),
    (
        ".bc-diagram-grid",
        "display: inline-block; text-align: left; margin: 0; background: transparent",
    ),
    (".bc-diagram-failed figcaption", "color: var(--bc-warning)"),
    // Callouts.
    (
        ".bc-callout",
        "border-left: 1px solid var(--bc-accent); background: var(--bc-surface); padding: 0 1ch; margin: 0 0 1em 0",
    ),
    (
        ".bc-callout-title",
        "font-weight: bold; color: var(--bc-accent); margin: 0",
    ),
    (".bc-callout > :last-child", "margin-bottom: 0"),
    (".bc-callout-tip", "border-left-color: var(--bc-added)"),
    (
        ".bc-callout-tip > .bc-callout-title",
        "color: var(--bc-added)",
    ),
    (
        ".bc-callout-warning, .bc-callout-important",
        "border-left-color: var(--bc-warning)",
    ),
    (
        ".bc-callout-warning > .bc-callout-title, .bc-callout-important > .bc-callout-title",
        "color: var(--bc-warning)",
    ),
    (".bc-callout-risk", "border-left-color: var(--bc-removed)"),
    (
        ".bc-callout-risk > .bc-callout-title",
        "color: var(--bc-removed)",
    ),
    // Flow: boxes and arrows.
    (
        ".bc-flow",
        "display: flex; flex-wrap: wrap; align-items: center; margin: 0 0 1em 0",
    ),
    (".bc-flow-step", "display: flex; align-items: center"),
    (
        ".bc-flow-arrow",
        "color: var(--bc-muted); padding: 0 1ch; white-space: nowrap",
    ),
    (
        ".bc-node",
        "border: 1px solid var(--bc-accent); padding: 0 1ch; max-width: 40ch",
    ),
    (".bc-node-title", "font-weight: bold"),
    (".bc-node-detail", "color: var(--bc-muted)"),
    (
        ".bc-flow-down",
        "flex-direction: column; align-items: flex-start",
    ),
    (
        ".bc-flow-down > .bc-flow-step",
        "flex-direction: column; align-items: flex-start",
    ),
    (".bc-flow-down .bc-flow-arrow", "padding: 0 0 0 2ch"),
    (".bc-flow-down .bc-node", "max-width: none"),
    // Before and after.
    (
        ".bc-ba",
        "display: flex; flex-wrap: wrap; align-items: stretch; margin: 0 0 1em 0",
    ),
    (
        ".bc-ba-title",
        "flex: 1 1 100%; font-weight: bold; color: var(--bc-accent)",
    ),
    (
        ".bc-ba-side",
        "flex: 1 1 28ch; border: 1px solid var(--bc-border); padding: 0 1ch",
    ),
    (".bc-ba-side > :last-child", "margin-bottom: 0"),
    (".bc-ba-label", "font-weight: bold; margin: 0"),
    (".bc-before", "border-color: var(--bc-removed)"),
    (".bc-before > .bc-ba-label", "color: var(--bc-removed)"),
    (".bc-after", "border-color: var(--bc-added)"),
    (".bc-after > .bc-ba-label", "color: var(--bc-added)"),
    // Timeline.
    (
        ".bc-timeline",
        "list-style: none; padding: 0; margin: 0 0 1em 0",
    ),
    (".bc-event", "margin: 0"),
    (".bc-event-head", "color: var(--bc-accent)"),
    (".bc-event-when", "font-weight: bold"),
    (".bc-event-title", "font-weight: bold; color: inherit"),
    (
        ".bc-event-body",
        "border-left: 1px solid var(--bc-border); margin-left: 0; padding: 0 0 0 2ch",
    ),
    (".bc-event-body > :last-child", "margin-bottom: 0"),
    // Stack map: bottom layer last on screen.
    (
        ".bc-stack",
        "display: flex; flex-direction: column-reverse; margin: 0 0 1em 0",
    ),
    (
        ".bc-layer",
        "border-left: 1px solid var(--bc-accent); padding: 0 0 0 1ch",
    ),
    (".bc-layer:nth-child(even)", "background: var(--bc-stripe)"),
    (".bc-layer-link", "text-decoration: none"),
    (".bc-layer-pr", "font-weight: bold"),
    (".bc-layer-title", "font-weight: bold; color: inherit"),
    (".bc-layer-summary", "color: var(--bc-muted)"),
    (".bc-layer-summary > :last-child", "margin-bottom: 0"),
    // Impact grid.
    (
        ".bc-impact",
        "display: flex; flex-wrap: wrap; margin: 0 0 1em 0",
    ),
    (
        ".bc-area",
        "flex: 1 1 30ch; border: 1px solid var(--bc-border); padding: 0 1ch",
    ),
    (".bc-area-head", "font-weight: bold"),
    (".bc-area-note > :last-child", "margin-bottom: 0"),
    (".bc-change", "font-weight: normal; color: var(--bc-muted)"),
    (".bc-area-added", "border-color: var(--bc-added)"),
    (".bc-area-added .bc-change", "color: var(--bc-added)"),
    (".bc-area-removed", "border-color: var(--bc-removed)"),
    (".bc-area-removed .bc-change", "color: var(--bc-removed)"),
    (".bc-weight-high", "border-color: var(--bc-warning)"),
];

/// The base stylesheet in `palette`: custom properties on the root, then every rule with no
/// specificity.
#[must_use]
pub fn stylesheet(palette: &PagePalette) -> String {
    let mut out = String::with_capacity(8 * 1024);
    let _ = write!(out, ":root{{{}", palette.variables());
    if let Some(text) = palette.text {
        let _ = write!(out, "color:{};", hex(text));
    }
    if let Some(background) = palette.background {
        let _ = write!(out, "background:{};", hex(background));
    }
    out.push('}');
    push_rules(&mut out);
    out
}

/// The stylesheet of a page read in a browser in either color scheme.
///
/// `light` applies by default and `dark` under `prefers-color-scheme: dark`, each with its own
/// text and background (neutral ones where the palette names none); of diagrams drawn in both
/// ([`schemed_diagram`]) the reader's shows.
#[must_use]
pub fn browser_stylesheet(light: &PagePalette, dark: &PagePalette) -> String {
    let mut out = String::with_capacity(8 * 1024);
    let root = |palette: &PagePalette| {
        let mut root = format!(":root{{{}", palette.variables());
        let text = palette
            .text
            .unwrap_or(if palette.dark { [0xdd; 3] } else { [0x1f; 3] });
        let background = palette.background.unwrap_or(if palette.dark {
            [0x16, 0x18, 0x1c]
        } else {
            [0xff; 3]
        });
        let _ = write!(
            root,
            "color:{};background:{};color-scheme:{}}}",
            hex(text),
            hex(background),
            if palette.dark { "dark" } else { "light" }
        );
        root
    };
    out.push_str(&root(light));
    // Diagrams drawn in both palettes show the one of the reader's scheme.
    let _ = write!(
        out,
        ".bc-diagram-dark{{display:none}}@media (prefers-color-scheme: dark){{{}.bc-diagram-light{{display:none}}.bc-diagram-dark{{display:block}}}}",
        root(dark)
    );
    push_rules(&mut out);
    out
}

fn push_rules(out: &mut String) {
    for (selectors, declarations) in RULES {
        let _ = write!(out, ":where({selectors}){{{declarations}}}");
    }
}

/// Whether `html` brings its own styles: a `<style>` element, a stylesheet link or an inline
/// `style` attribute.
#[must_use]
pub fn has_own_css(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    lower.contains("<style")
        || lower.contains("rel=\"stylesheet\"")
        || lower.contains("rel=stylesheet")
        || lower.contains("rel='stylesheet'")
        || lower.contains(" style=")
}

/// `html` with the base stylesheet in `palette` and the palette's diagram theme added before
/// any of its own content, so the author's styles come later and win.
///
/// A whole document gets them at the start of its `<head>` (or right after `<html>` or the
/// doctype); a fragment gets them in front. A document that has them already is returned
/// unchanged.
#[must_use]
pub fn apply(html: &str, palette: &PagePalette) -> String {
    if html.contains(BASE_STYLE_MARK) {
        return html.to_owned();
    }
    let head = format!(
        "<meta name=\"{DIAGRAM_THEME_META}\" content=\"{}\"><style {BASE_STYLE_MARK}>{}</style>",
        escape_attribute(&palette.mermaid_config()),
        stylesheet(palette)
    );
    let lower = html.to_ascii_lowercase();
    let after = |tag: &str| {
        lower
            .match_indices(tag)
            .map(|(start, _)| start)
            // The name ends there: `<header>` is not `<head>`.
            .find(|start| {
                lower[start + tag.len()..]
                    .starts_with(|c: char| c.is_ascii_whitespace() || matches!(c, '>' | '/'))
            })
            .and_then(|start| lower[start..].find('>').map(|end| start + end + 1))
    };
    let at = after("<head").or_else(|| after("<html")).or_else(|| {
        lower
            .trim_start()
            .starts_with("<!doctype")
            .then(|| after("<!doctype"))
            .flatten()
    });
    at.map_or_else(
        || format!("{head}{html}"),
        |at| format!("{}{head}{}", &html[..at], &html[at..]),
    )
}

fn escape_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_rule_has_no_specificity_so_the_author_wins() {
        let sheet = stylesheet(&PagePalette::dark());
        let rules = sheet.split('}').filter(|rule| rule.contains('{')).skip(1);
        for rule in rules {
            assert!(rule.starts_with(":where("), "{rule}");
        }
        assert!(sheet.contains("--bc-accent:#7ab7ff"));
        assert!(
            !sheet.starts_with(":root{color"),
            "unstyled text keeps the renderer's foreground"
        );
    }

    #[test]
    fn the_sheet_goes_first_in_a_document_and_in_front_of_a_fragment() {
        let palette = PagePalette::light();
        let fragment = apply("<p>hi</p>", &palette);
        assert!(fragment.starts_with("<meta name=\"bcode-diagram-theme\""));
        assert!(fragment.ends_with("<p>hi</p>"));
        let document = apply(
            "<!doctype html><html><head><style>p { color: red }</style></head><body></body></html>",
            &palette,
        );
        let base = document.find(BASE_STYLE_MARK).unwrap();
        let author = document.find("p { color: red }").unwrap();
        assert!(base < author, "the author's sheet comes later: {document}");
        assert!(document.starts_with("<!doctype html><html><head><meta"));
        assert_eq!(apply(&document, &palette), document, "applied once");
        let header = apply("<p>a</p><header>b</header>", &palette);
        assert!(
            header.ends_with("</style><p>a</p><header>b</header>"),
            "`<header>` is not `<head>`: {header}"
        );
        let both = apply("<html><body><header>b</header></body></html>", &palette);
        assert!(both.starts_with("<html><meta"), "{both}");
    }

    #[test]
    fn own_css_is_recognized() {
        assert!(has_own_css("<style>p{}</style>"));
        assert!(has_own_css("<p style=\"color:red\">x</p>"));
        assert!(has_own_css("<link rel=\"stylesheet\" href=\"a.css\">"));
        assert!(!has_own_css("<table><tr><td>x</td></tr></table>"));
    }

    #[test]
    fn the_diagram_theme_is_mermaid_configuration() {
        let config: serde_json::Value =
            serde_json::from_str(&PagePalette::dark().mermaid_config()).unwrap();
        assert_eq!(config["theme"], "base");
        assert_eq!(config["themeVariables"]["primaryBorderColor"], "#7ab7ff");
        assert_eq!(config["themeVariables"]["darkMode"], true);
    }
}
