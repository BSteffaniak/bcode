//! Bcode status and header chrome composition with bounded width degradation.

use bmux_tui::prelude::{Span, Style};
use bmux_tui::text_width::{display_width, truncate_to_display_width};

/// Cells a shrinkable segment keeps, ellipsis included, before it is dropped instead.
pub const SHRINKABLE_MIN_CELLS: usize = 8;

/// How a segment gives way when the line is too narrow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Overflow {
    /// Never shortened; an optional segment is dropped whole.
    Fixed,
    /// Shortened from its start behind a leading ellipsis, keeping its end.
    KeepEnd,
    /// Shortened from its end with a trailing ellipsis, keeping its start. An optional segment
    /// shortens down to [`SHRINKABLE_MIN_CELLS`] before it is dropped.
    KeepStart,
}

/// One semantic Bcode chrome segment.
#[derive(Debug, Clone)]
pub struct ChromeSegment {
    text: String,
    style: Style,
    priority: u8,
    overflow: Overflow,
    /// Shorter forms of the text, longest first, used in turn before the segment is dropped.
    fallbacks: Vec<String>,
}

const fn truncation(truncatable: bool) -> Overflow {
    if truncatable {
        Overflow::KeepEnd
    } else {
        Overflow::Fixed
    }
}

impl ChromeSegment {
    /// Construct a required segment. If `truncatable`, it can be shortened from its start behind
    /// a leading ellipsis, keeping its end.
    #[must_use]
    pub const fn required(text: String, style: Style, truncatable: bool) -> Self {
        Self {
            text,
            style,
            priority: u8::MAX,
            overflow: truncation(truncatable),
            fallbacks: Vec::new(),
        }
    }

    /// Construct an optional segment. Lower priorities disappear first; a priority of `u8::MAX`
    /// makes the segment required. `truncatable` is as for [`Self::required`].
    #[must_use]
    pub const fn optional(text: String, style: Style, priority: u8, truncatable: bool) -> Self {
        Self {
            text,
            style,
            priority,
            overflow: truncation(truncatable),
            fallbacks: Vec::new(),
        }
    }

    /// Construct an optional segment with shorter forms: when the line is too narrow the next
    /// form replaces the text (lower priorities first), and the segment is dropped only after
    /// its last form. Forms are given longest first; empty forms are ignored.
    #[must_use]
    pub fn optional_forms(forms: Vec<String>, style: Style, priority: u8) -> Option<Self> {
        let mut forms = forms.into_iter().filter(|form| !form.is_empty());
        let text = forms.next()?;
        Some(Self {
            text,
            style,
            priority,
            overflow: Overflow::Fixed,
            fallbacks: forms.collect(),
        })
    }

    /// Construct an optional segment that shortens before it disappears: when the line is too
    /// narrow it keeps its start behind a trailing ellipsis, and it is dropped (lower priorities
    /// first) only when fewer than [`SHRINKABLE_MIN_CELLS`] cells would remain for it. Room is
    /// shared with other shortenable segments, so beside one it can end up narrower than that.
    #[must_use]
    pub const fn shrinkable(text: String, style: Style, priority: u8) -> Self {
        Self {
            text,
            style,
            priority,
            overflow: Overflow::KeepStart,
            fallbacks: Vec::new(),
        }
    }

    fn width(&self) -> usize {
        display_width(&self.text)
    }

    /// The fewest cells this segment can occupy without being dropped.
    fn min_width(&self) -> usize {
        match self.overflow {
            Overflow::Fixed => self.width(),
            Overflow::KeepEnd => 0,
            Overflow::KeepStart => self.width().min(SHRINKABLE_MIN_CELLS),
        }
    }

    fn shorten(&mut self, max_width: usize) {
        self.text = match self.overflow {
            Overflow::Fixed => return,
            Overflow::KeepEnd => truncate_chrome_part(&self.text, max_width),
            Overflow::KeepStart => truncate_to_display_width(&self.text, max_width),
        };
    }
}

/// A Bcode chrome line that drops optional segments and truncates designated content.
pub struct ChromeLine {
    separator: String,
    separator_style: Style,
    segments: Vec<ChromeSegment>,
}

impl ChromeLine {
    /// Construct an empty line.
    #[must_use]
    pub fn new(separator: impl Into<String>, separator_style: Style) -> Self {
        Self {
            separator: separator.into(),
            separator_style,
            segments: Vec::new(),
        }
    }

    /// Add a required segment.
    #[must_use]
    pub fn required(mut self, text: String, style: Style, truncatable: bool) -> Self {
        self.segments
            .push(ChromeSegment::required(text, style, truncatable));
        self
    }

    /// Add a non-empty optional segment.
    #[must_use]
    pub fn optional(mut self, text: String, style: Style, priority: u8, truncatable: bool) -> Self {
        if !text.is_empty() {
            self.segments
                .push(ChromeSegment::optional(text, style, priority, truncatable));
        }
        self
    }

    /// Add a non-empty optional segment that shortens before it disappears; see
    /// [`ChromeSegment::shrinkable`].
    #[must_use]
    pub fn shrinkable(mut self, text: String, style: Style, priority: u8) -> Self {
        if !text.is_empty() {
            self.segments
                .push(ChromeSegment::shrinkable(text, style, priority));
        }
        self
    }

    /// Add an optional segment with shorter forms; see [`ChromeSegment::optional_forms`].
    #[must_use]
    pub fn optional_forms(mut self, forms: Vec<String>, style: Style, priority: u8) -> Self {
        if let Some(segment) = ChromeSegment::optional_forms(forms, style, priority) {
            self.segments.push(segment);
        }
        self
    }

    /// Resolve styled spans within the available width.
    ///
    /// Optional segments are dropped, lowest priority first, until the line can fit. A
    /// shrinkable segment that would fit shortened stops the dropping. The remaining room is
    /// then shared among the shortenable segments: a segment that fits its share keeps its
    /// full text and leaves the rest to the others. Separators and required segments that are
    /// not truncatable are never shortened, so the result can be wider than `width`.
    #[must_use]
    pub fn spans(mut self, width: usize) -> Vec<Span> {
        while self.width() > width {
            let Some(index) = self
                .segments
                .iter()
                .enumerate()
                .filter(|(_, segment)| segment.priority < u8::MAX)
                .min_by_key(|(_, segment)| segment.priority)
                .map(|(index, _)| index)
            else {
                break;
            };
            if self.segments[index].overflow == Overflow::KeepStart && self.min_width() <= width {
                break;
            }
            let segment = &mut self.segments[index];
            if segment.fallbacks.is_empty() {
                self.segments.remove(index);
            } else {
                segment.text = segment.fallbacks.remove(0);
            }
        }
        if self.width() > width {
            self.shorten(width);
        }
        let mut spans = Vec::new();
        for (index, segment) in self.segments.into_iter().enumerate() {
            if index > 0 {
                spans.push(Span::styled(self.separator.clone(), self.separator_style));
            }
            spans.push(Span::styled(segment.text, segment.style));
        }
        spans
    }

    /// Share the room left by fixed segments and separators among the shortenable segments.
    fn shorten(&mut self, width: usize) {
        let shortenable = |segment: &ChromeSegment| segment.overflow != Overflow::Fixed;
        let fixed = self.separators_width().saturating_add(
            self.segments
                .iter()
                .filter(|segment| !shortenable(segment))
                .map(ChromeSegment::width)
                .sum::<usize>(),
        );
        let mut room = width.saturating_sub(fixed);
        let mut pending: Vec<usize> = (0..self.segments.len())
            .filter(|index| shortenable(&self.segments[*index]))
            .collect();
        // Segments narrower than an even share keep their text; their unused share goes to
        // the rest.
        loop {
            let Some(share) = room.checked_div(pending.len()) else {
                return;
            };
            let (fits, overflow): (Vec<usize>, Vec<usize>) = pending
                .iter()
                .partition(|index| self.segments[**index].width() <= share);
            if fits.is_empty() {
                let mut extra = room - share * overflow.len();
                for index in overflow {
                    let grant = share + usize::from(extra > 0);
                    extra = extra.saturating_sub(1);
                    self.segments[index].shorten(grant);
                }
                return;
            }
            room -= fits
                .iter()
                .map(|index| self.segments[*index].width())
                .sum::<usize>();
            pending = overflow;
        }
    }

    fn separators_width(&self) -> usize {
        self.segments
            .len()
            .saturating_sub(1)
            .saturating_mul(display_width(&self.separator))
    }

    fn min_width(&self) -> usize {
        self.segments
            .iter()
            .map(ChromeSegment::min_width)
            .sum::<usize>()
            .saturating_add(self.separators_width())
    }

    fn width(&self) -> usize {
        self.segments
            .iter()
            .map(ChromeSegment::width)
            .sum::<usize>()
            .saturating_add(self.separators_width())
    }
}

fn truncate_chrome_part(part: &str, max_width: usize) -> String {
    if display_width(part) <= max_width {
        return part.to_owned();
    }
    if max_width == 0 {
        return String::new();
    }
    if max_width == 1 {
        return "…".to_owned();
    }
    let available = max_width.saturating_sub(1);
    let suffix = bmux_tui::text::Line::raw(part)
        .viewport(display_width(part).saturating_sub(available), available)
        .plain_text();
    format!("…{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_lines_drop_low_priority_before_truncating_required_content() {
        let spans = ChromeLine::new(" · ", Style::new())
            .required("required-content".to_owned(), Style::new(), true)
            .optional("low".to_owned(), Style::new(), 1, false)
            .optional("high".to_owned(), Style::new(), 10, false)
            .spans(12);
        let text = spans
            .iter()
            .map(|span| span.content.as_str())
            .collect::<String>();
        assert!(!text.contains("low"));
        assert!(display_width(&text) <= 12);
    }

    fn text(spans: &[Span]) -> String {
        spans.iter().map(|span| span.content.as_str()).collect()
    }

    /// A line of a fixed label, a long shrinkable message and a low-priority hint.
    fn message_line(message: &str, width: usize) -> Vec<Span> {
        ChromeLine::new(" · ", Style::new())
            .required("ready".to_owned(), Style::new(), false)
            .shrinkable(
                message.to_owned(),
                Style::new().add_modifier(bmux_tui::style::Modifier::BOLD),
                90,
            )
            .optional("^p pal".to_owned(), Style::new(), 10, false)
            .spans(width)
    }

    #[test]
    fn a_long_message_is_shortened_from_its_end_instead_of_dropped() {
        let message = "loops and goals need the bcode.workflow plugin, which is not enabled; \
                       enable it in [plugins]";
        for width in [16, 24, 40, 80] {
            let spans = message_line(message, width);
            let line = text(&spans);
            assert!(display_width(&line) <= width, "{width}: {line:?}");
            assert!(line.starts_with("ready · loops"), "{width}: {line:?}");
            assert!(line.ends_with('…'), "{width}: {line:?}");
            assert!(!line.contains("pal"), "the hint gives way first: {line:?}");
            let message_span = spans
                .iter()
                .find(|span| span.content.starts_with("loops"))
                .expect("the message");
            assert_eq!(
                message_span.style,
                Style::new().add_modifier(bmux_tui::style::Modifier::BOLD),
                "keeps its style"
            );
        }
        // Room to spare: the message is whole and the hint returns.
        let line = text(&message_line(message, 200));
        assert!(line.contains("[plugins] · ^p pal"), "{line:?}");
    }

    #[test]
    fn a_message_without_room_for_its_minimum_is_dropped_and_tiny_widths_stay_bounded() {
        let message = "a message much longer than any of these widths";
        let fixed = display_width("ready · ");
        let line = text(&message_line(message, fixed + SHRINKABLE_MIN_CELLS));
        assert_eq!(display_width(&line), fixed + SHRINKABLE_MIN_CELLS);
        assert!(line.starts_with("ready · a mess"), "{line:?}");
        let line = text(&message_line(message, fixed + SHRINKABLE_MIN_CELLS - 1));
        assert_eq!(line, "ready", "below its minimum the message is dropped");
        for width in 0..6 {
            let spans = ChromeLine::new(" · ", Style::new())
                .shrinkable(message.to_owned(), Style::new(), 90)
                .spans(width);
            assert!(display_width(&text(&spans)) <= width, "{width}");
        }
        // A short message is never shortened below its own width.
        let spans = ChromeLine::new(" · ", Style::new())
            .shrinkable("ok".to_owned(), Style::new(), 90)
            .spans(2);
        assert_eq!(text(&spans), "ok");
    }

    #[test]
    fn wide_and_combining_text_is_cut_at_grapheme_boundaries_within_the_width() {
        for message in [
            "工作流插件未启用，请在插件设置中启用它然后重试命令",
            "🚀🚀🚀 workflow plugin 👩‍👩‍👧 is disabled 🎉🎉🎉 enable it",
            "e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}",
        ] {
            for width in 8..30 {
                let spans = ChromeLine::new(" · ", Style::new())
                    .shrinkable(message.to_owned(), Style::new(), 90)
                    .spans(width);
                let line = text(&spans);
                assert!(display_width(&line) <= width, "{width}: {line:?}");
                if display_width(message) > width {
                    let kept = line.strip_suffix('…').expect("an ellipsis");
                    assert!(message.starts_with(kept), "{width}: {line:?}");
                    let rest = &message[kept.len()..];
                    assert!(
                        !rest.starts_with(['\u{301}', '\u{200d}']) && !kept.ends_with('\u{200d}'),
                        "whole graphemes only: {line:?}"
                    );
                    assert!(display_width(&line) + 1 >= width, "uses the room: {line:?}");
                }
            }
        }
    }

    #[test]
    fn segments_with_forms_shorten_form_by_form_before_they_are_dropped() {
        let line = |width| {
            text(
                &ChromeLine::new(" · ", Style::new())
                    .required("ready".to_owned(), Style::new(), false)
                    .optional_forms(
                        vec![
                            "⚠ 1 approval, 2 questions · /inbox".to_owned(),
                            "⚠ 3 waiting".to_owned(),
                            "⚠ 3".to_owned(),
                        ],
                        Style::new(),
                        96,
                    )
                    .optional("hint".to_owned(), Style::new(), 10, false)
                    .spans(width),
            )
        };
        assert_eq!(
            line(80),
            "ready · ⚠ 1 approval, 2 questions · /inbox · hint"
        );
        assert_eq!(line(45), "ready · ⚠ 1 approval, 2 questions · /inbox");
        assert_eq!(line(30), "ready · ⚠ 3 waiting");
        assert_eq!(line(13), "ready · ⚠ 3");
        assert_eq!(line(10), "ready");
        for width in 0..60 {
            assert!(display_width(&line(width)) <= width.max(5), "{width}");
        }
        assert!(
            ChromeSegment::optional_forms(vec![String::new()], Style::new(), 1).is_none(),
            "no form, no segment"
        );
    }

    #[test]
    fn room_a_short_segment_does_not_need_goes_to_the_long_one() {
        let spans = ChromeLine::new(" | ", Style::new())
            .required("…/a/very/long/path/name.rs".to_owned(), Style::new(), true)
            .shrinkable("short".to_owned(), Style::new(), 90)
            .spans(20);
        let line = text(&spans);
        assert_eq!(display_width(&line), 20, "{line:?}");
        assert!(line.ends_with(" | short"), "{line:?}");
    }
}
