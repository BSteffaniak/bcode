//! The `Live` band: a session panel's full transcript and composer, interactive, at 1:1 cells.
//!
//! The band is one component tree built from the panel's state on demand (for layout, paint
//! and events alike), so all three always use the same layout.

pub mod markdown;
pub mod transcript;
pub mod widgets;

use bcode_session_models::ModelTurnOutcome;
use bcode_session_view_models::SessionConnectionViewStatus;
use bcode_tui_components::permission::decision::PermissionDialogState;
use bmux_tui::component::{
    Component, Constraints, Element, EventCx, LayoutCx, LayoutId, LayoutNode,
};
use bmux_tui::composition::{Column, Flex, SizeBox, TextBlock};
use bmux_tui::event::{Event, EventOutcome};
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;
use bmux_tui::selection::SelectionScope;
use bmux_tui::style::Style;
use bmux_tui::text::{Line, Span, Text, TextWrap};
use bmux_tui_components::text_input::TextInputComponent;
use bmux_tui_components::virtual_list::{VirtualListChrome, VirtualListComponent};

use crate::bands::parts::find_child;
use crate::interaction::Prompt;
use crate::keymap::{Action, AtlasKeymap, DOCK_SCOPE, PANEL_SCOPE};
use crate::panel::{Focus, Pending, SessionPanel, permission_choices, permission_shortcut};
use crate::theme::AtlasTheme;
use transcript::{TranscriptSource, tool_summary};
use widgets::{Flow, Gutter, Rule, Seen, Toggle};

/// The selection scope of `panel`'s transcript.
#[must_use]
pub fn selection_scope(panel: crate::panel::PanelId) -> String {
    format!("atlas.transcript.{}", panel.0)
}

/// Layout identity of the transcript list.
pub const TRANSCRIPT_ID: &str = "atlas.transcript";
/// Layout identity of the composer.
pub const COMPOSER_ID: &str = "atlas.composer";
/// Rows a notice (why an action failed) takes at most.
const NOTICE_ROWS: u64 = 3;
/// Logical lines of an interaction's request shown by the generic dock (a preview limit).
const GENERIC_DETAIL_LINES: usize = 6;

/// A session panel's transcript and composer.
///
/// At `Live` both are drawn; the floating composer strip draws the status, dock and composer
/// only ([`Self::strip`]).
pub struct LiveBand<'a> {
    /// The panel.
    pub panel: &'a SessionPanel,
    /// Styles.
    pub theme: &'a AtlasTheme,
    /// Keys, for hints.
    pub keymap: &'a AtlasKeymap,
    /// Draw the status line, the dock and the composer below the transcript.
    pub composer: bool,
    /// Draw the transcript.
    pub transcript: bool,
}

impl<'a> LiveBand<'a> {
    /// The floating composer strip of a panel whose band draws no composer.
    #[must_use]
    pub const fn strip(
        panel: &'a SessionPanel,
        theme: &'a AtlasTheme,
        keymap: &'a AtlasKeymap,
    ) -> Self {
        Self {
            panel,
            theme,
            keymap,
            composer: true,
            transcript: false,
        }
    }
}

impl LiveBand<'_> {
    fn with_tree<R>(&self, run: impl FnOnce(&Column<'_>) -> R) -> R {
        let scope = selection_scope(self.panel.id);
        let source = TranscriptSource {
            scope: &scope,
            items: self
                .panel
                .snapshot
                .as_ref()
                .map_or(&[][..], |snapshot| snapshot.transcript.items.as_slice()),
            ui: &self.panel.transcript,
            theme: self.theme,
            markdown: self.theme.markdown(),
        };
        let tree = self.tree(&source);
        run(&tree)
    }

    fn tree<'s>(&'s self, source: &'s TranscriptSource<'s>) -> Column<'s> {
        let theme = self.theme;
        let transcript: Element<'s> = match (&self.panel.snapshot, &self.panel.failed) {
            (_, Some(error)) => Element::new(
                TextBlock::new(format!("Could not open the session: {error}"))
                    .wrap(TextWrap::Word)
                    .style(theme.tool_failed),
            ),
            (None, None) => Element::new(TextBlock::new("Connecting…").style(theme.muted)),
            (Some(snapshot), None) if snapshot.transcript.items.is_empty() => Element::new(
                TextBlock::new("New session. Type a message and press Enter.")
                    .wrap(TextWrap::Word)
                    .style(theme.muted),
            ),
            (Some(_), None) => Element::new(
                VirtualListComponent::new(TRANSCRIPT_ID, source, &self.panel.transcript.list)
                    .chrome(VirtualListChrome::interactive().wheel_rows(3)),
            ),
        };
        let mut column = Column::new();
        if self.transcript {
            column = column.flex(Flex::from_element(1, transcript));
        }
        if !self.composer {
            return column;
        }
        if self.transcript {
            column = column.child(Rule {
                symbol: "─",
                style: theme.muted,
            });
        }
        column = column.child(self.status());
        // Its own rows: at the end of the status line a narrow panel would cut it off.
        if let Some(notice) = &self.panel.notice {
            column = column.child(
                SizeBox::new(
                    TextBlock::new(notice.clone())
                        .wrap(TextWrap::Word)
                        .style(theme.tool_failed),
                )
                .max_height(NOTICE_ROWS),
            );
        }
        if let Some(dock) = self.dock() {
            column = column.child_element(dock);
        }
        let placeholder = if self.panel.typing_answer {
            "Type your answer and press Enter"
        } else {
            "Message (Enter sends, Shift+Enter or Ctrl+J adds a line)"
        };
        column.child(
            Toggle::new(
                COMPOSER_PRESS,
                Gutter::new(
                    Line::from_spans(vec![Span::styled("› ", theme.prompt)]),
                    TextInputComponent::new(
                        COMPOSER_ID,
                        &self.panel.composer,
                        &self.panel.composer_policy,
                    )
                    .focused(self.panel.focus == Focus::Composer)
                    .placeholder(placeholder, theme.placeholder),
                ),
                &self.panel.dock_pressed,
            )
            .scoped(COMPOSER_HIT_PREFIX)
            .forwarding(),
        )
    }

    fn status(&self) -> TextBlock {
        let theme = self.theme;
        let mut spans = Vec::new();
        if let Some(snapshot) = &self.panel.snapshot {
            let runtime = &snapshot.runtime;
            let (mark, state) = if runtime.cancelling {
                (theme.tool_failed, "cancelling")
            } else if runtime.active_turn_id.is_some() {
                (theme.tool_running, "working")
            } else {
                (theme.tool_ok, "idle")
            };
            spans.push(Span::styled("● ", mark));
            spans.push(Span::styled(state, theme.status));
            if runtime.active_turn_id.is_none()
                && let Some(outcome) = runtime.last_turn_outcome
                && outcome != ModelTurnOutcome::Completed
            {
                let message = runtime
                    .last_turn_message
                    .clone()
                    .unwrap_or_else(|| format!("{outcome:?}"));
                spans.push(Span::styled(
                    format!(" · last turn: {message}"),
                    theme.tool_failed,
                ));
            }
            if self.panel.dormant {
                spans.push(Span::styled(" · daemon asleep", theme.muted));
            } else if snapshot.connection_status == SessionConnectionViewStatus::Reconnecting {
                spans.push(Span::styled(" · reconnecting", theme.attention));
            }
            if let Some(model) = runtime
                .display_name
                .as_deref()
                .or(runtime.effective_model_id.as_deref())
                .or(runtime.requested_model_id.as_deref())
            {
                spans.push(Span::styled(format!(" · {model}"), theme.status));
            }
            if runtime.cumulative_metered_tokens > 0 {
                spans.push(Span::styled(
                    format!(" · {} tokens", runtime.cumulative_metered_tokens),
                    theme.status,
                ));
            }
            if let Some(title) = snapshot.title.as_deref() {
                spans.push(Span::styled(format!(" · {title}"), theme.status));
            }
            if self.panel.paging {
                spans.push(Span::styled(" · loading older…", theme.status));
            } else if snapshot.transcript.has_older_history {
                spans.push(Span::styled(" · ↑ older", theme.status));
            }
        }
        TextBlock::new(Text::from_lines(vec![Line::from_spans(spans)])).wrap(TextWrap::None)
    }

    fn hint(&self, entries: &[(&str, &str, &str)]) -> Line {
        let theme = self.theme;
        let mut spans = Vec::new();
        for (scope, id, label) in entries {
            if let Some(key) = self.keymap.key(scope, id) {
                if !spans.is_empty() {
                    spans.push(Span::styled(" · ", theme.muted));
                }
                spans.push(Span::styled(key.to_owned(), theme.prompt));
                spans.push(Span::styled(format!(" {label}"), theme.muted));
            }
        }
        Line::from_spans(spans)
    }

    /// The dock's action buttons: each entry's key and label, pressed as `press`. An action
    /// without a key has no button.
    fn buttons(&self, entries: &[(&str, &str, &'static str, &'static str)]) -> Element<'_> {
        self.button_row(entries.iter().filter_map(|(scope, id, label, press)| {
            let key = self.keymap.key(scope, id)?;
            Some((key.to_owned(), *label, (*press).to_owned()))
        }))
    }

    /// Every decision the permission request offers, with the key that takes it: its own, else
    /// its number.
    fn permission_buttons(
        &self,
        permission: &bcode_session_view_models::PermissionView,
    ) -> Element<'_> {
        let choices = permission_choices(permission);
        let shortcuts = [
            (Action::Approve, "atlas.dock.approve"),
            (Action::ApproveAlways, "atlas.dock.approveAlways"),
            (Action::Deny, "atlas.dock.deny"),
        ]
        .map(|(action, id)| (permission_shortcut(&choices, action), id));
        let decisions = choices.iter().enumerate().map(|(index, (_, label))| {
            let key = shortcuts
                .iter()
                .find(|(choice, _)| *choice == Some(index))
                .and_then(|(_, id)| self.keymap.key(DOCK_SCOPE, id))
                .map_or_else(|| (index + 1).to_string(), str::to_owned);
            let press = format!("{PERMISSION_PRESS}{index}.{}", permission.permission_id);
            (key, *label, press)
        });
        let composer = self
            .keymap
            .key(DOCK_SCOPE, "atlas.dock.focus")
            .map(|key| (key.to_owned(), "composer", COMPOSER_PRESS.to_owned()));
        self.button_row(decisions.chain(composer))
    }

    /// What the dock asks before a denial that is remembered or takes the whole batch.
    fn confirmation_rows<'s>(
        &'s self,
        dialog: &PermissionDialogState,
        rows: &mut Vec<Element<'s>>,
    ) {
        rows.push(self.dock_line(
            Line::from_spans(vec![Span::styled(
                dialog.confirmation_prompt().unwrap_or_default(),
                self.theme.attention,
            )]),
            DOCK_PRESS,
        ));
        let id = dialog.permission_id();
        rows.push(
            self.button_row(
                [
                    (
                        "atlas.dock.submit",
                        dialog.confirmation_confirm_label(),
                        CONFIRM,
                    ),
                    (
                        "atlas.dock.focus",
                        dialog.confirmation_cancel_label(),
                        CANCEL,
                    ),
                ]
                .into_iter()
                .filter_map(|(action, label, press)| {
                    let key = self.keymap.key(DOCK_SCOPE, action).unwrap_or_default();
                    Some((
                        key.to_owned(),
                        label?,
                        format!("{PERMISSION_PRESS}{press}.{id}"),
                    ))
                }),
            ),
        );
    }

    /// Buttons of a key and a label, each pressed as its third part.
    fn button_row(
        &self,
        entries: impl Iterator<Item = (String, &'static str, String)>,
    ) -> Element<'_> {
        let theme = self.theme;
        let mut flow = Flow::new("atlas.dock.buttons", 3);
        for (key, label, press) in entries {
            let line = Line::from_spans(vec![
                Span::styled(key, theme.prompt),
                Span::styled(format!(" {label}"), theme.muted),
            ]);
            flow = flow.child(
                Toggle::new(
                    press,
                    TextBlock::new(Text::from_lines(vec![line])).wrap(TextWrap::None),
                    &self.panel.dock_pressed,
                )
                .scoped(DOCK_HIT_PREFIX),
            );
        }
        Element::new(flow)
    }

    /// One dock line: wrapped, and pressed as `press` (a click focuses the dock).
    fn dock_line(
        &self,
        line: Line,
        press: impl Into<std::borrow::Cow<'static, str>>,
    ) -> Element<'_> {
        let press: std::borrow::Cow<'static, str> = press.into();
        Element::new(
            Toggle::new(
                press,
                TextBlock::new(Text::from_lines(vec![line]))
                    .wrap(TextWrap::Word)
                    .style(Style::new()),
                &self.panel.dock_pressed,
            )
            .scoped(DOCK_HIT_PREFIX),
        )
    }

    /// The dock rows of a question-plugin prompt.
    fn question_rows<'s>(
        &'s self,
        interaction: &bcode_session_view_models::InteractionViewSummary,
        questions: &[crate::interaction::Question],
        focused: bool,
        rows: &mut Vec<Element<'s>>,
    ) {
        let theme = self.theme;
        let answer = self
            .panel
            .answer
            .as_ref()
            .filter(|(id, _)| *id == interaction.interaction_id)
            .map(|(_, answer)| answer);
        let current = answer.map_or(0, |answer| answer.question);
        if let Some(question) = questions.get(current) {
            let mut head = Vec::new();
            if questions.len() > 1 {
                head.push(Span::styled(
                    format!("({}/{}) ", current + 1, questions.len()),
                    theme.muted,
                ));
            }
            if let Some(header) = &question.header {
                head.push(Span::styled(format!("{header}: "), theme.attention));
            }
            head.push(Span::styled(question.text.clone(), theme.attention));
            if !question.required {
                head.push(Span::styled(" (optional)", theme.muted));
            }
            rows.push(self.dock_line(Line::from_spans(head), DOCK_PRESS));
            for (index, choice) in question.choices.iter().enumerate() {
                let selected =
                    answer.is_some_and(|answer| answer.selected[current].contains(&index));
                // Shown before the first key too: Enter takes it.
                let cursor = focused && answer.map_or(0, |answer| answer.cursor) == index;
                let style = if cursor {
                    theme.choice_selected
                } else {
                    theme.text
                };
                let mark = match (question.multiple, selected) {
                    (true, true) => "[x]",
                    (true, false) => "[ ]",
                    (false, true) => "(•)",
                    (false, false) => "( )",
                };
                let mut spans = vec![Span::styled(
                    format!("{mark} {}. {}", index + 1, choice.label),
                    style,
                )];
                if let Some(description) = &choice.description {
                    spans.push(Span::styled(format!(" — {description}"), theme.muted));
                }
                rows.push(
                    self.dock_line(Line::from_spans(spans), format!("{CHOICE_PRESS}{index}")),
                );
            }
            if let Some(custom) = answer.and_then(|answer| answer.custom[current].as_ref()) {
                rows.push(self.dock_line(
                    Line::from_spans(vec![Span::styled(format!("answer: {custom}"), theme.text)]),
                    DOCK_PRESS,
                ));
            }
        }
        rows.push(if self.panel.sending() {
            self.sending_line()
        } else if focused {
            let mut buttons = vec![
                (DOCK_SCOPE, "atlas.dock.toggle", "select", DOCK_PRESS),
                (DOCK_SCOPE, "atlas.dock.submit", "send", SUBMIT_PRESS),
            ];
            if questions
                .get(current)
                .is_some_and(|question| question.custom)
            {
                buttons.push((DOCK_SCOPE, "atlas.dock.type", "type an answer", TYPE_PRESS));
            }
            if questions
                .get(current)
                .is_some_and(|question| !question.required)
            {
                buttons.push((DOCK_SCOPE, "atlas.dock.skip", "skip", SKIP_PRESS));
            }
            buttons.push((DOCK_SCOPE, "atlas.dock.dismiss", "dismiss", DISMISS_PRESS));
            self.buttons(&buttons)
        } else if self.panel.typing_answer {
            self.dock_line(
                self.hint(&[(PANEL_SCOPE, "atlas.dock.focus", "choices")]),
                DOCK_PRESS,
            )
        } else {
            self.dock_line(
                self.hint(&[(PANEL_SCOPE, "atlas.dock.focus", "answer")]),
                DOCK_PRESS,
            )
        });
    }

    /// Shown in place of the decisions while one is on its way.
    fn sending_line(&self) -> Element<'_> {
        self.dock_line(
            Line::from_spans(vec![Span::styled("sending…", self.theme.muted)]),
            DOCK_PRESS,
        )
    }

    fn dock(&self) -> Option<Element<'_>> {
        let theme = self.theme;
        let pending = self.panel.pending()?;
        let id = pending.id().to_owned();
        let focused = self.panel.focus == Focus::Dock;
        let mut rows = Vec::new();
        match pending {
            Pending::Permission(permission) => {
                rows.push(self.dock_line(
                    Line::from_spans(vec![
                        Span::styled(format!("Allow {}? ", permission.tool_name), theme.attention),
                        Span::styled(tool_summary(Some(&permission.arguments_json)), theme.text),
                    ]),
                    DOCK_PRESS,
                ));
                if let Some(detail) = permission.detail.as_deref() {
                    rows.push(self.dock_line(
                        Line::from_spans(vec![Span::styled(detail.to_owned(), theme.muted)]),
                        DOCK_PRESS,
                    ));
                }
                if self.panel.sending() {
                    rows.push(self.sending_line());
                } else if let Some(dialog) = &self.panel.confirming {
                    self.confirmation_rows(dialog, &mut rows);
                } else if focused {
                    rows.push(self.permission_buttons(permission));
                } else {
                    rows.push(self.dock_line(
                        self.hint(&[(PANEL_SCOPE, "atlas.dock.focus", "answer")]),
                        DOCK_PRESS,
                    ));
                }
            }
            Pending::Interaction(interaction) => match Prompt::of(interaction) {
                Prompt::Questions(questions) => {
                    self.question_rows(interaction, &questions, focused, &mut rows);
                }
                Prompt::Generic { title, detail } => {
                    rows.push(self.dock_line(
                        Line::from_spans(vec![Span::styled(title, theme.attention)]),
                        DOCK_PRESS,
                    ));
                    for line in detail.lines().take(GENERIC_DETAIL_LINES) {
                        rows.push(self.dock_line(
                            Line::from_spans(vec![Span::styled(line.to_owned(), theme.muted)]),
                            DOCK_PRESS,
                        ));
                    }
                    rows.push(self.buttons(&[
                        (
                            DOCK_SCOPE,
                            "atlas.dock.submit",
                            "type a response",
                            SUBMIT_PRESS,
                        ),
                        (DOCK_SCOPE, "atlas.dock.dismiss", "cancel", DISMISS_PRESS),
                    ]));
                }
            },
        }
        let marker_style = if focused {
            theme.attention
        } else {
            theme.muted
        };
        let mut column = Column::new();
        let mut rows = rows.into_iter();
        // The first row says what is asked: once it was seen, the request can be decided.
        if let Some(child) = rows.next() {
            column = column.child(Seen {
                child,
                id,
                seen: &self.panel.dock_painted,
            });
        }
        for row in rows {
            column = column.child_element(row);
        }
        Some(Element::new(Gutter::new(
            Line::from_spans(vec![Span::styled("▍ ", marker_style)]),
            column,
        )))
    }
}

/// Hit-region prefix of the dock's press regions.
pub const DOCK_HIT_PREFIX: &str = "atlas.dock";
/// Hit-region prefix of the composer's press region.
pub const COMPOSER_HIT_PREFIX: &str = "atlas.composer.press";
/// What a press in the dock or on the composer asks of the panel
/// ([`SessionPanel::drain_dock`]). This one gives the dock the keyboard.
pub const DOCK_PRESS: &str = "dock";
/// A press on the composer: it takes the keyboard.
pub const COMPOSER_PRESS: &str = "composer";
/// A press on a question's choice: the suffix is its index.
pub const CHOICE_PRESS: &str = "choice.";
/// A press on a permission decision: the suffix is its index, [`CONFIRM`] or [`CANCEL`], then
/// a dot and the request's id.
pub const PERMISSION_PRESS: &str = "permission.";
/// Confirms the denial asked about.
pub const CONFIRM: &str = "confirm";
/// Takes back the denial asked about.
pub const CANCEL: &str = "cancel";
/// A press on the send button.
pub const SUBMIT_PRESS: &str = "submit";
/// A press on the type-an-answer button.
pub const TYPE_PRESS: &str = "type";
/// A press on the skip button.
pub const SKIP_PRESS: &str = "skip";
/// A press on the dismiss button.
pub const DISMISS_PRESS: &str = "dismiss";

impl Component for LiveBand<'_> {
    fn layout(&self, constraints: Constraints, cx: &mut LayoutCx) -> LayoutNode {
        self.with_tree(|tree| tree.layout(constraints, cx))
    }

    fn paint(&self, layout: &LayoutNode, cx: &mut PaintCx<'_, '_>) {
        // The band is opaque: nothing drawn beneath it on the plane shows through its blank
        // cells.
        let width = u16::try_from(layout.size.width).unwrap_or(u16::MAX);
        let height = u16::try_from(layout.size.height).unwrap_or(u16::MAX);
        cx.fill(
            bmux_tui::paint::LocalRect::new(0, 0, width, height),
            " ",
            Style::new(),
        );
        self.with_tree(|tree| tree.paint(layout, cx));
        // The transcript is one selection scope: a drag inside it selects its text.
        if self.transcript
            && let Some((x, y, width, height)) = find_child(layout, &LayoutId::new(TRANSCRIPT_ID))
        {
            let clamp = |value: u64| u16::try_from(value).unwrap_or(u16::MAX);
            cx.push_selection_scope(SelectionScope::new(
                selection_scope(self.panel.id),
                Rect::new(clamp(x), clamp(y), clamp(width), clamp(height)),
            ));
        }
    }

    fn event(&self, event: &Event, layout: &LayoutNode, cx: &mut EventCx<'_>) -> EventOutcome {
        self.with_tree(|tree| tree.event(event, layout, cx))
    }
}
