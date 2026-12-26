//! A free-text question asked inline on the main screen, for command-line flows.
//!
//! BMUX's text input box sits under a heading and the question, with a key hint bar, and no
//! alternate screen is entered. BMUX owns the editing, wrapping, measurement and terminal
//! ownership; this module owns the presentation and what each key means.

use std::cell::RefCell;
use std::io::{self, IsTerminal as _};

use bmux_keyboard::KeyCode;
use bmux_text_edit::TextEditBuffer;
use bmux_tui::{
    buffer::Buffer,
    component::{Component, Constraints, LayoutCx},
    composition::{Column, TextBlock},
    event::Event,
    frame::{Cursor, Frame},
    geometry::{Rect, Size},
    inline::InlineTerminal,
    paint::PaintCx,
    text::{Line, Span, Text},
};
use bmux_tui_components::{
    key_hint_bar::{KeyHint, KeyHintBarComponent},
    text_input::{TextInputControl, TextInputOutcome, TextInputPolicy, TextInputState},
    text_input_box::{TextInputBoxComponent, TextInputBoxPolicy},
    theme::ComponentTheme,
};

/// Most rows the answer box grows to before it scrolls.
const MAX_INPUT_ROWS: u16 = 8;
/// Most rows the whole prompt takes.
const MAX_PROMPT_ROWS: u16 = 24;

/// A question to ask.
#[derive(Debug, Clone, Copy)]
pub struct InlineTextPrompt<'a> {
    /// What the question is about, such as an item's id and title.
    pub heading: &'a str,
    /// The question.
    pub question: &'a str,
    /// Shown in the empty answer box.
    pub placeholder: &'a str,
    /// What Esc does, for its key hint, such as "Skip".
    pub escape_label: &'a str,
}

/// How a prompt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineTextOutcome {
    /// The person submitted this non-empty text (trimmed).
    Submitted(String),
    /// The person pressed Esc, or submitted nothing.
    Escaped,
    /// The person pressed Ctrl-C or Ctrl-D, or input ended.
    Cancelled,
}

/// A theme in the terminal's own colors, for prompts outside the full TUI.
///
/// Such prompts resolve no configured theme. This is BMUX's terminal default, with the
/// always-focused answer box drawn with a plain border instead of the reversed, underlined focus
/// mark meant for lists.
#[must_use]
pub fn terminal_theme() -> ComponentTheme {
    let mut theme = ComponentTheme::terminal_default();
    theme.border_focused = bmux_tui::style::Style::default();
    theme
}

/// Whether the current terminal can show an inline prompt.
#[must_use]
pub fn supported() -> bool {
    io::stdin().is_terminal()
        && io::stderr().is_terminal()
        && std::env::var("TERM").is_ok_and(|term| term != "dumb")
}

/// The prompt's editing state and key handling, apart from the terminal.
pub struct InlineText {
    state: RefCell<TextInputState>,
    policy: TextInputPolicy,
}

impl Default for InlineText {
    fn default() -> Self {
        Self::new()
    }
}

impl InlineText {
    /// An empty answer. Enter submits; Alt-Enter (or Shift-Enter, where the terminal tells it
    /// apart) starts a new line.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: RefCell::new(TextInputState::new(TextEditBuffer::new())),
            policy: TextInputPolicy::chat_composer(),
        }
    }

    /// The answer typed so far.
    #[must_use]
    pub fn text(&self) -> String {
        self.state.borrow().buffer().text().to_owned()
    }

    /// Apply one input event; returns how the prompt ended, if it did.
    pub fn update(&self, event: &Event) -> Option<InlineTextOutcome> {
        if let Event::Key(key) = event {
            if key.modifiers.ctrl && matches!(key.key, KeyCode::Char('c' | 'd')) {
                return Some(InlineTextOutcome::Cancelled);
            }
            if key.key == KeyCode::Escape {
                return Some(InlineTextOutcome::Escaped);
            }
            // Most terminals send Shift-Enter as a plain Enter; Alt-Enter (ESC, CR) reaches
            // every terminal distinctly, so it starts a new line too.
            if key.key == KeyCode::Enter && key.modifiers.alt {
                let mut state = self.state.borrow_mut();
                state.buffer_mut().insert_newline();
                state.sync_scroll_to_cursor(&self.policy);
                return None;
            }
        }
        let outcome =
            TextInputControl::new(&self.policy).handle_event(&mut self.state.borrow_mut(), event);
        (outcome == TextInputOutcome::Submitted).then(|| {
            let answer = self.text().trim().to_owned();
            if answer.is_empty() {
                InlineTextOutcome::Escaped
            } else {
                InlineTextOutcome::Submitted(answer)
            }
        })
    }

    /// Paint the prompt `width` cells wide and at most `max_rows` tall (never over 24 rows or
    /// under one): the buffer, sized to its content, and where the answer's caret is.
    #[must_use]
    pub fn render(
        &self,
        prompt: &InlineTextPrompt<'_>,
        width: u16,
        max_rows: u16,
        theme: &ComponentTheme,
    ) -> (Buffer, Option<Cursor>) {
        let hints = [
            KeyHint::new("Enter", "Submit"),
            KeyHint::new("Alt-Enter", "New line"),
            KeyHint::new("Esc", prompt.escape_label),
            KeyHint::new("Ctrl-C", "Cancel"),
        ];
        let root = Column::new()
            .child(TextBlock::new(Text::from_lines(vec![Line::from_spans(
                vec![Span::styled(prompt.heading, theme.title)],
            )])))
            .child(TextBlock::new(Text::from_lines(vec![Line::from_spans(
                vec![Span::styled(prompt.question, theme.text)],
            )])))
            .child(
                TextInputBoxComponent::new("inline_text.answer", self.policy, &self.state)
                    .placeholder(prompt.placeholder)
                    .policy(
                        TextInputBoxPolicy::field()
                            .focused(true)
                            .rows(1, Some(MAX_INPUT_ROWS)),
                    )
                    .styles(theme.text_input_box_styles()),
            )
            .child(KeyHintBarComponent::new("inline_text.keys", &hints));
        let max_rows = max_rows.min(MAX_PROMPT_ROWS);
        // Measure at this width, then paint exactly that many rows.
        let measured = root.layout(
            Constraints::loose(Size::new(width, max_rows)),
            &mut LayoutCx::new(),
        );
        let rows = u16::try_from(measured.size.height)
            .unwrap_or(max_rows)
            .clamp(1, max_rows.max(1));
        let size = Size::new(width, rows);
        let layout = root.layout(Constraints::tight(size), &mut LayoutCx::new());
        let mut buffer = Buffer::empty(Rect::new(0, 0, size.width, size.height));
        let cursor = {
            let mut frame = Frame::new(&mut buffer);
            root.paint(&layout, &mut PaintCx::new(&mut frame));
            frame.cursor()
        };
        (buffer, cursor)
    }
}

/// Ask `prompt` inline on standard error and wait for the answer.
///
/// # Errors
/// Returns terminal, input or output errors. BMUX's guard restores the terminal.
pub fn ask(prompt: &InlineTextPrompt<'_>, theme: &ComponentTheme) -> io::Result<InlineTextOutcome> {
    let input = InlineText::new();
    let mut terminal = InlineTerminal::enter(io::stderr())?;
    let mut previous_size = None;
    loop {
        let size = bmux_tui::terminal_io::terminal_size()?;
        if previous_size != Some(size) {
            terminal.clear()?;
            previous_size = Some(size);
        }
        if size.width > 1 && size.height > 1 {
            // An inline frame leaves a spare column and row.
            let (buffer, cursor) = input.render(prompt, size.width - 1, size.height - 1, theme);
            terminal.draw_with_cursor(&buffer, cursor)?;
        }
        let Some(event) = bmux_tui::terminal_io::read_event()? else {
            terminal.finish()?;
            return Ok(InlineTextOutcome::Cancelled);
        };
        if let Some(outcome) = input.update(&event) {
            terminal.finish()?;
            return Ok(outcome);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_keyboard::{KeyStroke, Modifiers};

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyStroke::simple(code))
    }

    fn typed(input: &InlineText, text: &str) {
        for character in text.chars() {
            assert_eq!(input.update(&key(KeyCode::Char(character))), None);
        }
    }

    fn screen(buffer: &Buffer) -> String {
        let area = buffer.area();
        (area.y..area.y + area.height)
            .map(|y| {
                (area.x..area.x + area.width)
                    .filter_map(|x| buffer.get(bmux_tui::geometry::Point::new(x, y)))
                    .map(|cell| cell.symbol.as_str().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    const PROMPT: InlineTextPrompt<'static> = InlineTextPrompt {
        heading: "fb-12  Panes render cut in half",
        question: "1. Is the pane cut off horizontally or vertically?",
        placeholder: "Your answer",
        escape_label: "Skip",
    };

    #[test]
    fn enter_submits_the_trimmed_answer_and_shift_enter_starts_a_line() {
        let input = InlineText::new();
        typed(&input, " cut");
        let shift_enter = Event::Key(KeyStroke {
            key: KeyCode::Enter,
            modifiers: Modifiers {
                shift: true,
                ..Modifiers::NONE
            },
        });
        assert_eq!(input.update(&shift_enter), None);
        typed(&input, "in half ");
        assert_eq!(
            input.update(&key(KeyCode::Enter)),
            Some(InlineTextOutcome::Submitted("cut\nin half".to_owned()))
        );
    }

    #[test]
    fn alt_enter_starts_a_line_in_any_terminal() {
        let input = InlineText::new();
        typed(&input, "one");
        let alt_enter = Event::Key(KeyStroke {
            key: KeyCode::Enter,
            modifiers: Modifiers {
                alt: true,
                ..Modifiers::NONE
            },
        });
        assert_eq!(input.update(&alt_enter), None);
        typed(&input, "two");
        assert_eq!(
            input.update(&key(KeyCode::Enter)),
            Some(InlineTextOutcome::Submitted("one\ntwo".to_owned()))
        );
    }

    #[test]
    fn escape_an_empty_submit_and_ctrl_c_end_without_an_answer() {
        let input = InlineText::new();
        assert_eq!(
            input.update(&key(KeyCode::Enter)),
            Some(InlineTextOutcome::Escaped)
        );
        typed(&input, "half");
        assert_eq!(
            input.update(&key(KeyCode::Escape)),
            Some(InlineTextOutcome::Escaped)
        );
        let ctrl_c = Event::Key(KeyStroke {
            key: KeyCode::Char('c'),
            modifiers: Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        });
        assert_eq!(input.update(&ctrl_c), Some(InlineTextOutcome::Cancelled));
    }

    #[test]
    fn the_prompt_shows_the_question_and_keys_and_places_the_caret_after_the_answer() {
        let input = InlineText::new();
        let theme = ComponentTheme::terminal_default();
        let (buffer, cursor) = input.render(&PROMPT, 80, 20, &theme);
        let shown = screen(&buffer);
        assert!(shown.contains("fb-12  Panes render cut in half"), "{shown}");
        assert!(shown.contains("horizontally or vertically?"), "{shown}");
        assert!(shown.contains("Your answer"), "{shown}");
        assert!(
            shown.contains("Skip") && shown.contains("Cancel"),
            "{shown}"
        );
        assert!(buffer.area().height < 20, "sized to its content: {shown}");
        let empty = cursor.expect("caret");
        assert!(empty.visible);

        typed(&input, "both");
        let (buffer, cursor) = input.render(&PROMPT, 80, 20, &theme);
        let caret = cursor.expect("caret");
        assert_eq!(caret.position.y, empty.position.y);
        assert_eq!(caret.position.x, empty.position.x + 4);
        assert!(screen(&buffer).contains("both"));
    }

    #[test]
    fn a_narrow_terminal_wraps_the_question_inside_the_width() {
        let input = InlineText::new();
        let theme = ComponentTheme::terminal_default();
        let (buffer, _) = input.render(&PROMPT, 20, 20, &theme);
        assert_eq!(buffer.area().width, 20);
        let shown = screen(&buffer);
        assert!(shown.contains("horizontally"), "{shown}");
        let (short, _) = input.render(&PROMPT, 20, 3, &theme);
        assert_eq!(short.area().height, 3, "never taller than allowed");
    }
}
