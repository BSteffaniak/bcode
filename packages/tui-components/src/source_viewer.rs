//! Bcode syntax adapter for the generic BMUX source viewer.

#[cfg(feature = "syntax")]
use bcode_syntax_render::{SyntaxHighlighter, SyntaxPalette, SyntaxStyle};
use bmux_tui::prelude::{Line, Span};
#[cfg(feature = "syntax")]
use bmux_tui::prelude::{Modifier, Style};

pub use bmux_tui_components::source_viewer::SourceViewerStyle;

/// Derive generic source-viewer styles from a component theme.
#[must_use]
pub fn source_viewer_style(theme: bmux_tui_components::theme::ComponentTheme) -> SourceViewerStyle {
    theme.into()
}

/// Input used to render a Bcode source viewer card.
#[derive(Debug, Clone, Copy)]
pub struct SourceViewerInput<'a> {
    /// Path or language hint used for syntax highlighting.
    pub label: &'a str,
    /// Semantic syntax palette; `None` highlights with the default one.
    #[cfg(feature = "syntax")]
    pub syntax_palette: Option<SyntaxPalette>,
    /// Source text to display.
    pub contents: &'a str,
    /// Absolute, one-based number of the first source line.
    pub start_line: usize,
    /// Maximum number of logical source lines to display.
    pub max_lines: usize,
    /// Message displayed when logical lines are omitted.
    pub truncated_message: &'a str,
    /// Whether to display line numbers.
    pub line_numbers: bool,
}

/// Render source text using the generic BMUX source viewer.
#[must_use]
pub fn source_viewer_rows(input: SourceViewerInput<'_>, width: u16) -> Vec<Line> {
    source_viewer_rows_with_style(input, width, SourceViewerStyle::default())
}

/// Render source text with caller-supplied semantic card styles.
#[must_use]
pub fn source_viewer_rows_with_style(
    input: SourceViewerInput<'_>,
    width: u16,
    style: SourceViewerStyle,
) -> Vec<Line> {
    source_viewer_projection(input, width).render_rows(
        input.start_line,
        input.truncated_message,
        style,
    )
}

/// Retain canonical source geometry alongside paint rows for selection and anchors.
#[must_use]
pub fn source_viewer_projection(
    input: SourceViewerInput<'_>,
    width: u16,
) -> bmux_tui_components::source_viewer::SourceProjection {
    let ansi_lines = super::source_text::ansi_source(input.contents);
    let plain = ansi_lines.as_ref().map(|lines| {
        lines
            .iter()
            .map(Line::plain_text)
            .collect::<Vec<_>>()
            .join("\n")
    });
    let styled_lines = ansi_lines.unwrap_or_else(|| highlighted_lines(input));
    bmux_tui_components::source_viewer::source_projection(
        bmux_tui_components::source_viewer::SourceViewerInput {
            label: input.label,
            styled_lines: Some(&styled_lines),
            contents: plain.as_deref().unwrap_or(input.contents),
            start_line: input.start_line,
            max_lines: input.max_lines,
            truncated_message: input.truncated_message,
            line_numbers: input.line_numbers,
        },
        width,
    )
}

fn highlighted_lines(input: SourceViewerInput<'_>) -> Vec<Line> {
    #[cfg(feature = "syntax")]
    {
        let highlighter = input
            .syntax_palette
            .map_or_else(SyntaxHighlighter::new, SyntaxHighlighter::with_palette);
        if highlighter.can_highlight(input.label) {
            let lines = input
                .contents
                .lines()
                .take(input.max_lines)
                .collect::<Vec<_>>();
            return highlighter
                .highlight_lines_tokens(input.label, &lines)
                .into_iter()
                .map(|line| {
                    Line::from_spans(
                        line.into_iter()
                            .map(|span| Span::styled(span.content, syntax_style(span.style)))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect();
        }
        input
            .contents
            .lines()
            .take(input.max_lines)
            .map(|line| Line::from_spans(vec![Span::raw(line.to_owned())]))
            .collect()
    }
    #[cfg(not(feature = "syntax"))]
    input
        .contents
        .lines()
        .take(input.max_lines)
        .map(|line| Line::from_spans(vec![Span::raw(line.to_owned())]))
        .collect()
}

#[cfg(feature = "syntax")]
const fn syntax_style(style: SyntaxStyle) -> Style {
    let mut output = Style::new().fg(style.foreground.to_tui());
    if style.bold {
        output = output.add_modifier(Modifier::BOLD);
    }
    if style.italic {
        output = output.add_modifier(Modifier::ITALIC);
    }
    if style.underline {
        output = output.add_modifier(Modifier::UNDERLINE);
    }
    output
}

#[cfg(test)]
mod tests {
    #[test]
    fn ansi_card_geometry_matches_plain_text_and_redraw_is_safe() {
        use super::{SourceViewerInput, source_viewer_rows};
        use bmux_tui::{buffer::Buffer, geometry::Rect, prelude::Color};
        for width in [16, 24, 80] {
            let input = SourceViewerInput {
                label: "sample.txt",
                #[cfg(feature = "syntax")]
                syntax_palette: None,
                contents: "\x1b[31mRed text with a long wrapped line\x1b[0m\nplain",
                start_line: 1,
                max_lines: 30,
                truncated_message: "truncated",
                line_numbers: true,
            };
            let rows = source_viewer_rows(input, width);
            let plain = source_viewer_rows(
                SourceViewerInput {
                    contents: "Red text with a long wrapped line\nplain",
                    ..input
                },
                width,
            );
            assert_eq!(
                rows.iter()
                    .map(bmux_tui::prelude::Line::plain_text)
                    .collect::<Vec<_>>(),
                plain
                    .iter()
                    .map(bmux_tui::prelude::Line::plain_text)
                    .collect::<Vec<_>>()
            );
            let area = Rect::new(0, 0, width, u16::try_from(rows.len()).unwrap());
            let mut frame = Buffer::empty(area);
            for (y, row) in rows.iter().enumerate() {
                frame.write_line(Rect::new(0, u16::try_from(y).unwrap(), width, 1), row);
                for span in &row.spans {
                    if span.content.contains('│') || span.content.contains('┐') {
                        assert_ne!(span.style.fg, Some(Color::Red));
                    }
                }
            }
            let blank = Buffer::empty(area);
            let mut full = Vec::new();
            bmux_tui::ansi::write_ansi_frame(&mut full, &frame, None).unwrap();
            let mut redraw = Vec::new();
            bmux_tui::ansi::write_ansi_frame_diff(&mut redraw, &frame, &blank, None).unwrap();
            assert_ne!(redraw, [] as [u8; 0]);
            let mut restored = Vec::new();
            bmux_tui::ansi::write_ansi_frame(&mut restored, &frame, None).unwrap();
            assert_eq!(full, restored);
        }
    }

    #[test]
    fn ansi_source_is_styled_before_wrapping() {
        use super::{SourceViewerInput, source_viewer_rows};
        for width in [20, 40, 80] {
            let rows = source_viewer_rows(
                SourceViewerInput {
                    label: "sample.txt",
                    #[cfg(feature = "syntax")]
                    syntax_palette: None,
                    contents: "\x1b[31mRed text\x1b[0m\nplain",
                    start_line: 1,
                    max_lines: 30,
                    truncated_message: "truncated",
                    line_numbers: true,
                },
                width,
            );
            let text = rows
                .iter()
                .map(bmux_tui::prelude::Line::plain_text)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(!text.chars().any(|ch| ch.is_control() && ch != '\n'));
            if width == 80 {
                assert!(text.contains("Red text"));
                assert!(!text.contains("[31m"));
                assert!(
                    rows.iter()
                        .flat_map(|row| &row.spans)
                        .any(|span| span.style.fg == Some(bmux_tui::prelude::Color::Red))
                );
            }
            for row in rows {
                assert!(
                    bmux_tui::text_width::display_width(&row.plain_text()) <= usize::from(width)
                );
            }
        }
    }

    use super::*;

    #[cfg(feature = "syntax")]
    #[test]
    fn semantic_palette_reaches_generic_source_rows() {
        use bcode_syntax_render::SyntaxColor;
        use bmux_tui::prelude::Color;

        let color = SyntaxColor::rgb(7, 8, 9);
        let palette = SyntaxPalette {
            text: color,
            comment: color,
            keyword: color,
            function: color,
            variable: color,
            string: color,
            number: color,
            type_name: color,
            operator: color,
            punctuation: color,
            heading: color,
            link: color,
            raw: color,
            ..SyntaxPalette::default()
        };
        let rows = source_viewer_rows(
            SourceViewerInput {
                label: "file.rs",
                syntax_palette: Some(palette),
                contents: "fn main() {}",
                start_line: 1,
                max_lines: 30,
                truncated_message: "truncated",
                line_numbers: true,
            },
            80,
        );

        assert!(
            rows.iter()
                .flat_map(|row| &row.spans)
                .any(|span| { span.style.fg == Some(Color::Rgb(7, 8, 9)) })
        );
    }

    #[cfg(feature = "syntax")]
    #[test]
    fn markdown_emphasis_reaches_generic_source_rows() {
        use bmux_tui::prelude::Modifier;

        let rows = source_viewer_rows(
            SourceViewerInput {
                label: "README.md",
                syntax_palette: None,
                contents: "# Heading\n\ntext with [link](https://example.com)\n",
                start_line: 1,
                max_lines: 30,
                truncated_message: "truncated",
                line_numbers: true,
            },
            80,
        );
        let spans = rows.iter().flat_map(|row| &row.spans).collect::<Vec<_>>();

        assert!(
            spans
                .iter()
                .any(|span| span.content.contains('H')
                    && span.style.modifiers.contains(Modifier::BOLD)),
            "expected bold markdown heading spans: {spans:?}"
        );
        assert!(
            spans.iter().any(|span| span.content.contains('h')
                && span.style.modifiers.contains(Modifier::UNDERLINE)),
            "expected underlined markdown link spans: {spans:?}"
        );
    }

    #[test]
    fn theme_less_unknown_source_remains_visible() {
        let rows = source_viewer_rows(
            SourceViewerInput {
                label: "file.unknown",
                #[cfg(feature = "syntax")]
                syntax_palette: None,
                contents: "plain text",
                start_line: 1,
                max_lines: 30,
                truncated_message: "truncated",
                line_numbers: false,
            },
            40,
        );
        let rendered = rows
            .iter()
            .flat_map(|row| &row.spans)
            .map(|span| span.content.as_str())
            .collect::<String>();
        assert!(rendered.contains("plain text"), "{rendered}");
    }
}
