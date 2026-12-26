//! What a comment's card says about its place: where it was made when that is not where it is
//! shown, and the commented lines as they were once they changed.

use super::{Line, Span, line_reference, outdated_label};
use crate::theme::ReviewTheme;
use bcode_code_review::document::{AnchorPlacement, OriginalPlace};
use bcode_code_review_models::{ReviewLineKind, ReviewLineSide};
use bmux_tui_components::diff_viewer::{
    DiffGutterShape, DiffLineKind, DiffRowGutter, DiffRowItem, DiffRowOptions, DiffRowOverflow,
    DiffRowText, layout_diff_row,
};

/// What a comment says whose place is not known, since content could not be read.
pub const UNKNOWN_PLACE: &str = "place unknown";

/// The header chip saying how a comment sits on the version shown: outdated and why, being
/// looked for, not to be found out now, or where it moved from. `None` at its original place.
pub fn chip(
    placement: AnchorPlacement,
    original: Option<&OriginalPlace>,
    theme: &ReviewTheme,
) -> Option<Vec<Span>> {
    let (text, style) = match placement {
        AnchorPlacement::Outdated(reason) => {
            (outdated_label(reason).to_owned(), theme.badge_outdated)
        }
        AnchorPlacement::Following => ("finding its place…".to_owned(), theme.muted),
        AnchorPlacement::Unknown => (UNKNOWN_PLACE.to_owned(), theme.pill_warning),
        _ => {
            let original = original?;
            let renamed = original.renamed.then_some(original.path.as_str());
            let line = place(original);
            let from = match (renamed, line.is_empty()) {
                (Some(path), false) => format!("{path} {line}"),
                (Some(path), true) => path.to_owned(),
                (None, false) => line,
                (None, true) => return None,
            };
            (format!("moved from {from}"), theme.muted)
        }
    };
    Some(vec![Span::styled(text, style)])
}

/// `L12` or `L12-18` of the original place; removed lines say so, since they number the old
/// side.
fn place(original: &OriginalPlace) -> String {
    original
        .lines
        .map_or_else(String::new, |(side, start, end)| {
            let old = if side == ReviewLineSide::Old {
                "old "
            } else {
                ""
            };
            if start == end {
                format!("{old}L{end}")
            } else {
                format!("{old}L{start}-{end}")
            }
        })
}

/// The old text of an outdated comment, `width` cells wide: where it was, then its lines as a
/// diff shows them. Empty when the comment has a place or its text is not known.
pub fn old_text(
    placement: AnchorPlacement,
    original: Option<&OriginalPlace>,
    theme: &ReviewTheme,
    width: usize,
) -> Vec<Line> {
    let Some(original) =
        original.filter(|original| placement.is_outdated() && !original.text.is_empty())
    else {
        return Vec::new();
    };
    let mut heading = vec![
        Span::styled("was ", theme.muted),
        Span::styled(original.path.clone(), theme.path),
        Span::raw(" "),
    ];
    heading.extend(line_reference(original.lines, theme));
    let mut lines = vec![Line::from_spans(heading).truncate(width)];
    let last = original.text.iter().map(|line| line.line).max();
    let options = DiffRowOptions::new(DiffRowGutter::for_max_line_number(
        last.unwrap_or(1),
        DiffGutterShape::MarkerThenLineNumber,
    ))
    .with_overflow(DiffRowOverflow::Truncate);
    let cells = u16::try_from(width).unwrap_or(u16::MAX);
    for line in &original.text {
        let (kind, old_line, new_line) = match line.kind {
            ReviewLineKind::Removed => (DiffLineKind::Removed, Some(line.line), None),
            ReviewLineKind::Added => (DiffLineKind::Added, None, Some(line.line)),
            ReviewLineKind::Context => (DiffLineKind::Context, None, Some(line.line)),
        };
        let item = DiffRowItem::Unified {
            kind,
            old_line,
            new_line,
            text: DiffRowText::plain(&line.text),
        };
        let layout = layout_diff_row(item, cells, options, &theme.diff);
        lines.extend(layout.rows().iter().cloned());
    }
    if original.omitted > 0 {
        let more = original.omitted;
        lines.push(
            Line::from_spans(vec![Span::styled(
                format!("… {more} more line{}", if more == 1 { "" } else { "s" }),
                theme.muted,
            )])
            .truncate(width),
        );
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_code_review::document::OutdatedReason;
    use bcode_code_review_models::ReviewOriginalLine;

    fn original(texts: &[&str]) -> OriginalPlace {
        OriginalPlace {
            path: "src/日本.rs".to_owned(),
            renamed: false,
            lines: Some((ReviewLineSide::New, 9, 11)),
            text: texts
                .iter()
                .zip(9..)
                .map(|(text, line)| ReviewOriginalLine {
                    kind: ReviewLineKind::Added,
                    line,
                    text: (*text).to_owned(),
                })
                .collect(),
            omitted: 3,
        }
    }

    #[test]
    fn the_old_text_stays_within_any_width() {
        let theme = ReviewTheme::derive(None, crate::theme::IconStyle::Unicode);
        let original = original(&["let 名前 = \"値\";", "👩‍👩‍👧 e\u{301}toile", ""]);
        let outdated = AnchorPlacement::Outdated(OutdatedReason::LineChanged);
        for width in 0..40 {
            for line in old_text(outdated, Some(&original), &theme, width) {
                assert!(line.width() <= width, "{width}: {line:?}");
            }
        }
        // A heading, the three lines, and how many are left out.
        assert_eq!(
            old_text(outdated, Some(&original), &theme, 40).len(),
            1 + 3 + 1
        );
        assert_eq!(
            old_text(AnchorPlacement::Line, Some(&original), &theme, 40),
            [],
            "a comment that has a place shows no old text"
        );
    }

    #[test]
    fn the_chip_says_where_a_comment_came_from() {
        let theme = ReviewTheme::derive(None, crate::theme::IconStyle::Unicode);
        let text = |placement, original: Option<&OriginalPlace>| {
            chip(placement, original, &theme).map(|spans| {
                spans
                    .iter()
                    .map(|span| span.content.as_str())
                    .collect::<String>()
            })
        };
        let mut original = original(&["a"]);
        assert_eq!(text(AnchorPlacement::Line, None), None);
        assert_eq!(
            text(AnchorPlacement::Line, Some(&original)).as_deref(),
            Some("moved from L9-11")
        );
        original.renamed = true;
        original.lines = Some((ReviewLineSide::Old, 9, 9));
        assert_eq!(
            text(AnchorPlacement::Line, Some(&original)).as_deref(),
            Some("moved from src/日本.rs old L9")
        );
        assert_eq!(
            text(
                AnchorPlacement::Outdated(OutdatedReason::PlaceUnclear),
                Some(&original)
            )
            .as_deref(),
            Some("outdated: place not clear")
        );
    }
}
