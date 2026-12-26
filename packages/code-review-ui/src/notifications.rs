//! Notifications: every toast this launch showed, and the panel that shows them in full.
//!
//! * **Log.** [`NotificationLog`] keeps the newest [`KEPT`] notifications of the launch, shared by
//!   the home screen and every review (it lives in the services). Each one is also written to
//!   the Bcode log under the `bcode_code_review_ui::notifications` target (warnings and errors
//!   are logged by default), so failures can be read after their toast is gone.
//! * **Panel.** [`NotificationPanel`] lists them newest first, with the selected one's whole
//!   text below. Clicking a toast opens it on that notification; it stays until it is closed.

use super::history::{ago, now_ms};
use super::modal::{self, MenuPanel};
use super::theme::ReviewTheme;
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::component::{LayoutId, LayoutNode};
use bmux_tui::composition::{Column, Flex, TextBlock};
use bmux_tui::event::{Event, EventOutcome, MouseEventKind};
use bmux_tui::geometry::Rect;
use bmux_tui::paint::PaintCx;
use bmux_tui::style::Style;
use bmux_tui::text::{Line, Span, Text, TextWrap};
use bmux_tui_components::menu::MenuItem;
use bmux_tui_components::picker_frame::PickerFrameComponent;
use bmux_tui_components::toast_stack::ToastSeverity;
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

/// Notifications kept per launch (older ones are dropped).
pub const KEPT: usize = 500;
/// Layout id of the panel's frame.
const FRAME_ID: &str = "review.notifications";
/// Layout id of the list.
const LIST_ID: &str = "review.notifications.list";
/// Layout id of the selected notification's text.
const DETAIL_ID: &str = "review.notifications.detail";
/// Rows the wheel scrolls the text by.
const WHEEL_ROWS: usize = 3;

/// One notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    /// Launch-unique id, increasing.
    pub id: u64,
    /// When it was shown (milliseconds since the Unix epoch).
    pub at_ms: u64,
    /// How serious it is.
    pub severity: ToastSeverity,
    /// Title.
    pub title: String,
    /// Whole text, when it has more than a title.
    pub body: Option<String>,
}

impl Notification {
    /// The whole notification as plain text: title, then body.
    #[must_use]
    pub fn text(&self) -> String {
        self.body.as_ref().map_or_else(
            || self.title.clone(),
            |body| format!("{}\n\n{body}", self.title),
        )
    }
}

#[derive(Debug, Default)]
struct Kept {
    next: u64,
    /// Oldest first.
    notifications: VecDeque<Notification>,
}

/// The notifications of this launch, shared by every screen (clones share one log).
#[derive(Debug, Clone, Default)]
pub struct NotificationLog {
    kept: Arc<Mutex<Kept>>,
}

impl NotificationLog {
    /// Keep a notification and write it to the Bcode log. Returns its id.
    pub fn record(&self, severity: ToastSeverity, title: &str, body: Option<&str>) -> u64 {
        let body_text = body.unwrap_or_default();
        match severity {
            ToastSeverity::Error => tracing::error!(title, body = body_text, "notification"),
            ToastSeverity::Warning => tracing::warn!(title, body = body_text, "notification"),
            ToastSeverity::Default | ToastSeverity::Info | ToastSeverity::Success => {
                tracing::info!(title, body = body_text, "notification");
            }
        }
        let notification = Notification {
            id: 0,
            at_ms: now_ms(),
            severity,
            title: title.to_owned(),
            body: body.map(str::to_owned),
        };
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.next += 1;
        let id = kept.next;
        kept.notifications
            .push_back(Notification { id, ..notification });
        while kept.notifications.len() > KEPT {
            kept.notifications.pop_front();
        }
        drop(kept);
        id
    }

    /// Every kept notification, newest first.
    #[must_use]
    pub fn newest_first(&self) -> Vec<Notification> {
        let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.notifications.iter().rev().cloned().collect()
    }

    /// Id of the newest notification.
    #[must_use]
    pub fn latest(&self) -> Option<u64> {
        self.kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .notifications
            .back()
            .map(|notification| notification.id)
    }

    /// How many notifications are kept.
    #[must_use]
    pub fn len(&self) -> usize {
        self.kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .notifications
            .len()
    }

    /// Whether none is kept.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// What the panel asks of its screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelOutcome {
    /// Nothing changed.
    Ignored,
    /// Repaint.
    Redraw,
    /// Close the panel.
    Close,
    /// Copy this text to the clipboard.
    Copy(String),
}

/// The notifications panel: the launch's notifications newest first, the selected one's whole
/// text below them.
#[derive(Debug)]
pub struct NotificationPanel {
    log: NotificationLog,
    notifications: Vec<Notification>,
    /// The frame's title (it counts the notifications).
    title: String,
    list: MenuPanel,
    /// Rows of the selected notification's text scrolled past.
    scroll: usize,
    /// Most rows the text can scroll, as last painted.
    max_scroll: Cell<usize>,
    /// Rows the text showed, as last painted (for paging).
    page: Cell<usize>,
    painted: Option<(Rect, LayoutNode)>,
}

impl NotificationPanel {
    /// The panel over `log`, on notification `selected` (else the newest).
    #[must_use]
    pub fn new(log: NotificationLog, selected: Option<u64>, theme: &ReviewTheme) -> Self {
        let mut panel = Self {
            log,
            notifications: Vec::new(),
            title: String::new(),
            list: MenuPanel::new(LIST_ID),
            scroll: 0,
            max_scroll: Cell::new(0),
            page: Cell::new(1),
            painted: None,
        };
        panel.refresh(theme);
        if let Some(id) = selected {
            panel.list.activate_id(&id.to_string());
        }
        panel
    }

    /// Take in notifications shown since the panel opened, keeping the selection.
    fn refresh(&mut self, theme: &ReviewTheme) {
        if !self.notifications.is_empty()
            && self.notifications.len() == self.log.len()
            && self.notifications.first().map(|n| n.id) == self.log.latest()
        {
            return;
        }
        self.notifications = self.log.newest_first();
        self.title = format!(
            " Notifications · {} this session ",
            self.notifications.len()
        );
        let now = crate::display_clock::wall_ms();
        let items = self
            .notifications
            .iter()
            .map(|notification| {
                MenuItem::rich(
                    notification.id.to_string(),
                    Line::from_spans(vec![
                        Span::raw(format!("{:>8}  ", ago(notification.at_ms, now))),
                        Span::styled(
                            severity_label(notification.severity),
                            severity_style(theme, notification.severity),
                        ),
                        Span::raw("  "),
                        Span::raw(notification.title.clone()),
                    ]),
                )
            })
            .collect();
        self.list.set_items(items);
    }

    /// The selected notification.
    #[must_use]
    pub fn selected(&self) -> Option<&Notification> {
        let id = self.list.active_id()?;
        self.notifications
            .iter()
            .find(|notification| notification.id.to_string() == id)
    }

    fn select_changed(&mut self, before: Option<u64>) -> PanelOutcome {
        if self.selected().map(|n| n.id) != before {
            self.scroll = 0;
        }
        PanelOutcome::Redraw
    }

    fn scroll_by(&mut self, rows: isize) -> PanelOutcome {
        let next = self
            .scroll
            .saturating_add_signed(rows)
            .min(self.max_scroll.get());
        if next == self.scroll {
            PanelOutcome::Ignored
        } else {
            self.scroll = next;
            PanelOutcome::Redraw
        }
    }

    /// A key: arrows (and `j`/`k`) choose, shift+arrows, space and page keys scroll the text,
    /// `y` copies it, escape or `q` closes.
    pub fn key(&mut self, stroke: KeyStroke) -> PanelOutcome {
        let page = isize::try_from(self.page.get().max(1)).unwrap_or(1);
        let shift = stroke.modifiers.shift;
        match stroke.key {
            KeyCode::Escape | KeyCode::Char('q') => PanelOutcome::Close,
            KeyCode::Char('y' | 'c') => self
                .selected()
                .map_or(PanelOutcome::Ignored, |n| PanelOutcome::Copy(n.text())),
            KeyCode::Up if shift => self.scroll_by(-1),
            KeyCode::Down if shift => self.scroll_by(1),
            KeyCode::Char('K') => self.scroll_by(-1),
            KeyCode::Char('J') => self.scroll_by(1),
            KeyCode::PageUp => self.scroll_by(-page),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll_by(page),
            key => {
                let before = self.selected().map(|n| n.id);
                if self.list.navigate(key) {
                    self.select_changed(before)
                } else {
                    PanelOutcome::Ignored
                }
            }
        }
    }

    /// A pointer event: clicks choose a notification, the wheel over the text scrolls it, and a
    /// click outside the panel closes it.
    pub fn mouse(&mut self, event: &Event, theme: &ReviewTheme) -> PanelOutcome {
        let Some((area, layout)) = self.painted.clone() else {
            return PanelOutcome::Ignored;
        };
        let Event::Mouse(mouse) = event else {
            return PanelOutcome::Ignored;
        };
        let frame = layout.find_rect(&LayoutId::new(FRAME_ID));
        if matches!(mouse.kind, MouseEventKind::Down(_))
            && frame.is_some_and(|frame| !frame.contains(mouse.position))
        {
            return PanelOutcome::Close;
        }
        if let Some(detail) = layout.find_rect(&LayoutId::new(DETAIL_ID))
            && detail.contains(mouse.position)
        {
            let rows = isize::try_from(WHEEL_ROWS).unwrap_or(1);
            match mouse.kind {
                MouseEventKind::ScrollUp => return self.scroll_by(-rows),
                MouseEventKind::ScrollDown => return self.scroll_by(rows),
                _ => {}
            }
        }
        let before = self.selected().map(|n| n.id);
        let outcome = {
            let component = self.component(theme, area);
            self.list.route(&component, area, &layout, event)
        };
        if let Some(id) = self.list.take_activated() {
            self.list.activate_id(&id);
        }
        if self.selected().map(|n| n.id) != before {
            return self.select_changed(before);
        }
        if outcome == EventOutcome::Ignored {
            PanelOutcome::Ignored
        } else {
            PanelOutcome::Redraw
        }
    }

    fn detail(&self, theme: &ReviewTheme) -> TextBlock {
        let lines = self.selected().map_or_else(
            || {
                vec![Line::from_spans(vec![Span::styled(
                    "No notifications yet",
                    theme.muted,
                )])]
            },
            |notification| {
                let mut lines = vec![Line::from_spans(vec![
                    Span::styled(
                        notification.title.clone(),
                        severity_style(theme, notification.severity),
                    ),
                    Span::styled(
                        format!(
                            "  · {}",
                            ago(notification.at_ms, crate::display_clock::wall_ms())
                        ),
                        theme.muted,
                    ),
                ])];
                if let Some(body) = &notification.body {
                    lines.push(Line::from(""));
                    lines.extend(
                        body.lines()
                            .map(|line| Line::from_spans(vec![Span::styled(line, theme.text)])),
                    );
                }
                lines
            },
        );
        TextBlock::new(Text::from_lines(lines))
            .id(DETAIL_ID)
            .wrap(TextWrap::Word)
            .vertical_scroll(self.scroll)
    }

    fn component<'a>(&'a self, theme: &ReviewTheme, area: Rect) -> PickerFrameComponent<'a> {
        let frame = modal::frame(
            theme,
            &self.title,
            "↑↓ choose · shift+↑↓/space/pgup/pgdn scroll · y copy · esc close",
            area.size(),
        );
        let body = Column::new()
            .id(format!("{FRAME_ID}.body"))
            .gap(1)
            .flex(Flex::new(1, self.list.component(theme)))
            .flex(Flex::new(2, self.detail(theme)));
        PickerFrameComponent::new(FRAME_ID, frame, body)
    }

    /// Paint over `area`, keeping the layout for pointer routing.
    pub fn paint(&mut self, theme: &ReviewTheme, area: Rect, cx: &mut PaintCx<'_, '_>) {
        self.refresh(theme);
        if area.width == 0 || area.height == 0 {
            self.painted = None;
            return;
        }
        let layout = {
            let component = self.component(theme, area);
            modal::paint(&component, theme, area, cx)
        };
        self.list.note_layout(&layout);
        if let Some(node) = layout.find(&LayoutId::new(DETAIL_ID)) {
            let shown = usize::try_from(node.size.height).unwrap_or(usize::MAX);
            let total = self.detail(theme).vertical_scroll(0).projection(node).len();
            self.page.set(shown.max(1));
            self.max_scroll.set(total.saturating_sub(shown));
            self.scroll = self.scroll.min(self.max_scroll.get());
        }
        self.painted = Some((area, layout));
    }
}

/// A short severity word.
const fn severity_label(severity: ToastSeverity) -> &'static str {
    match severity {
        ToastSeverity::Error => "error  ",
        ToastSeverity::Warning => "warning",
        ToastSeverity::Success => "done   ",
        ToastSeverity::Info | ToastSeverity::Default => "info   ",
    }
}

/// The style a toast of `severity` titles with.
const fn severity_style(theme: &ReviewTheme, severity: ToastSeverity) -> Style {
    match severity {
        ToastSeverity::Error => theme.toasts.error,
        ToastSeverity::Warning => theme.toasts.warning,
        ToastSeverity::Success => theme.toasts.success,
        ToastSeverity::Info => theme.toasts.info,
        ToastSeverity::Default => theme.toasts.default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::IconStyle;
    use std::fmt::Write as _;

    fn key(code: KeyCode) -> KeyStroke {
        KeyStroke::simple(code)
    }

    #[test]
    fn the_log_keeps_the_newest_notifications_of_the_launch_shared_by_clones() {
        let log = NotificationLog::default();
        let other_screen = log.clone();
        let first = log.record(ToastSeverity::Error, "Stack layer #1 failed", Some("why"));
        let second = other_screen.record(ToastSeverity::Success, "Saved", None);
        assert!(second > first);
        let titles: Vec<String> = log.newest_first().into_iter().map(|n| n.title).collect();
        assert_eq!(titles, ["Saved", "Stack layer #1 failed"]);
        assert_eq!(log.latest(), Some(second));
        for index in 0..KEPT {
            log.record(ToastSeverity::Info, &format!("n{index}"), None);
        }
        assert_eq!(log.len(), KEPT);
        let newest = log.newest_first();
        assert_eq!(newest[0].title, format!("n{}", KEPT - 1));
        assert!(newest.iter().all(|n| n.id != first));
    }

    #[test]
    fn the_panel_opens_on_a_notification_chooses_others_copies_and_closes() {
        let theme = ReviewTheme::derive(None, IconStyle::Unicode);
        let log = NotificationLog::default();
        let failed = log.record(
            ToastSeverity::Warning,
            "Stack layer o/r#69212 could not be opened",
            Some("provider error provider_failed: GitHub answered: Something went wrong"),
        );
        log.record(ToastSeverity::Success, "Review refreshed", None);
        let mut panel = NotificationPanel::new(log.clone(), Some(failed), &theme);
        assert_eq!(panel.selected().map(|n| n.id), Some(failed));
        assert_eq!(
            panel.key(key(KeyCode::Char('y'))),
            PanelOutcome::Copy(
                "Stack layer o/r#69212 could not be opened\n\nprovider error provider_failed: \
                 GitHub answered: Something went wrong"
                    .to_owned()
            )
        );
        // Newest first: up reaches the refresh.
        assert_eq!(panel.key(key(KeyCode::Up)), PanelOutcome::Redraw);
        assert_eq!(
            panel.selected().map(|n| n.title.as_str()),
            Some("Review refreshed")
        );
        // Notifications shown while it is open join it.
        log.record(ToastSeverity::Error, "Later", None);
        let mut buffer = bmux_tui::buffer::Buffer::empty(Rect::new(0, 0, 80, 24));
        let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
        panel.paint(
            &theme,
            Rect::new(0, 0, 80, 24),
            &mut PaintCx::new(&mut frame),
        );
        assert_eq!(panel.notifications.len(), 3);
        assert_eq!(
            panel.selected().map(|n| n.title.as_str()),
            Some("Review refreshed")
        );
        assert_eq!(panel.key(key(KeyCode::Escape)), PanelOutcome::Close);
    }

    #[test]
    fn long_text_scrolls_within_the_panel_and_resets_on_another_notification() {
        let theme = ReviewTheme::derive(None, IconStyle::Unicode);
        let log = NotificationLog::default();
        log.record(ToastSeverity::Info, "short", None);
        let mut body = String::new();
        for line in 0..60 {
            let _ = writeln!(body, "line {line} 漢字 🦀");
        }
        let lengthy = log.record(ToastSeverity::Error, "long", Some(&body));
        let mut panel = NotificationPanel::new(log, Some(lengthy), &theme);
        for (width, height) in [(80, 24), (30, 12), (8, 6)] {
            let mut buffer = bmux_tui::buffer::Buffer::empty(Rect::new(0, 0, width, height));
            let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
            panel.paint(
                &theme,
                Rect::new(0, 0, width, height),
                &mut PaintCx::new(&mut frame),
            );
        }
        let mut buffer = bmux_tui::buffer::Buffer::empty(Rect::new(0, 0, 80, 24));
        let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
        panel.paint(
            &theme,
            Rect::new(0, 0, 80, 24),
            &mut PaintCx::new(&mut frame),
        );
        assert!(panel.max_scroll.get() > 0);
        assert_eq!(panel.key(key(KeyCode::PageDown)), PanelOutcome::Redraw);
        assert!(panel.scroll > 0);
        for _ in 0..100 {
            panel.key(key(KeyCode::PageDown));
        }
        assert_eq!(panel.scroll, panel.max_scroll.get());
        assert_eq!(panel.key(key(KeyCode::PageDown)), PanelOutcome::Ignored);
        assert_eq!(panel.key(key(KeyCode::Down)), PanelOutcome::Redraw);
        assert_eq!(panel.selected().map(|n| n.title.as_str()), Some("short"));
        assert_eq!(panel.scroll, 0);
    }
}
