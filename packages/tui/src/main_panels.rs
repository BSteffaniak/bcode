//! The main screen's panels: the chat column and the session sidebar, arranged by one BMUX
//! [`PanelLayout`] and drawn by its [`PanelLayoutComponent`].
//!
//! The chat column (header, transcript, status and composer) is the primary panel. It is
//! drawn bare: Bcode paints it itself, with damage tracking, and frames its own chrome. The
//! sidebar is a bordered pane whose title row carries the layout's window controls and is
//! the handle for dragging it to dock beside or below the chat. Its body is painted by the
//! monitor presentation into the rectangle the component lays out.
//!
//! Narrow and short terminals are the layout's rules: the sidebar gives way below
//! [`SIDEBAR_HIDE_BELOW`] columns (the quick switcher stands in for it) and when the chat's
//! minimum size leaves no room, and a short terminal shows the chat alone.

use std::cell::{Cell, RefCell};

use bmux_tui::component::{
    Component, Constraints, EventCx, LayoutCx, LayoutId, LayoutNode, LogicalSize,
};
use bmux_tui::event::{Event, EventOutcome, MouseEvent, MouseEventKind};
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::Line;
use bmux_tui_components::panel_group::PanelDividerMode;
use bmux_tui_components::panel_layout::{
    Member, Node, PanelChrome, PanelContent, PanelFeatures, PanelKeymap, PanelLayout,
    PanelLayoutComponent, PanelLayoutOptions, PanelSave, PanelSpec, Size, panel, row,
};
use serde::{Deserialize, Serialize};

/// Layout identity; the component's hit regions start with it.
pub const LAYOUT_ID: &str = "main-panels";
/// Identity of the sidebar body slot the monitor paints into.
const SIDEBAR_BODY_ID: &str = "main-panels.sidebar-body";
/// Identity of the chat slot.
const CHAT_BODY_ID: &str = "main-panels.chat-body";

/// Below this many columns the sidebar gives way; the quick switcher stands in for it.
pub const SIDEBAR_HIDE_BELOW: u16 = 90;
/// Fewest columns the chat column keeps beside the sidebar.
const CHAT_MIN_WIDTH: u16 = 64;
/// Fewest rows the chat column keeps beside a sidebar docked above or below it.
const CHAT_MIN_HEIGHT: u16 = 8;
/// Fewest columns of the sidebar pane, borders included.
const SIDEBAR_MIN_WIDTH: u16 = 20;
/// Fewest rows of the sidebar pane, borders included.
const SIDEBAR_MIN_HEIGHT: u16 = 5;
/// Below this many rows the chat shows alone.
const CHAT_ALONE_BELOW_HEIGHT: u16 = 10;
/// The sidebar's columns until the user sizes it (fewer when the chat needs them).
const SIDEBAR_DEFAULT_WIDTH: u16 = 36;
const SIDEBAR_DEFAULT_SIZE: Size = Size::cells(SIDEBAR_DEFAULT_WIDTH);

/// A panel of the main screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MainPanel {
    /// Header, transcript, status and composer.
    Chat,
    /// The pinned session monitor.
    Sidebar,
}

/// Where the main screen's panels are in one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MainSplit {
    /// The chat column; empty while another panel is shown alone.
    pub chat: Rect,
    /// The sidebar pane, chrome included; empty while it is not shown.
    pub sidebar: Rect,
    /// Whether the sidebar pane shows its body (it is not minimized).
    pub sidebar_open: bool,
}

/// The main screen's panel layout.
#[derive(Debug, Clone)]
pub struct MainPanels {
    layout: RefCell<PanelLayout<MainPanel>>,
    /// A press the component took, so its drag and release go to it too.
    gesture: Cell<bool>,
}

impl Default for MainPanels {
    fn default() -> Self {
        Self::new()
    }
}

fn default_layout() -> PanelLayout<MainPanel> {
    PanelLayout::new(row([
        panel(MainPanel::Chat).fill(),
        panel(MainPanel::Sidebar).size(SIDEBAR_DEFAULT_SIZE),
    ]))
    .with_spec(
        &MainPanel::Chat,
        PanelSpec::new()
            .primary(true)
            .closable(false)
            .minimizable(false)
            .movable(false)
            .min(CHAT_MIN_WIDTH, CHAT_MIN_HEIGHT),
    )
    .with_spec(
        &MainPanel::Sidebar,
        PanelSpec::new()
            .min(SIDEBAR_MIN_WIDTH, SIDEBAR_MIN_HEIGHT)
            .hide_below(SIDEBAR_HIDE_BELOW)
            .priority(1),
    )
    .with_closed(&MainPanel::Sidebar)
    .with_options(PanelLayoutOptions {
        // Handles overlay borders, so no cell is spent on a divider line (see
        // `fit_divider`, which keeps them there when the sidebar moves).
        divider_mode: PanelDividerMode::Overlay {
            before: 1,
            after: 0,
        },
        side_by_side_overlay: Some((0, 1)),
        focus_only_below_height: Some(CHAT_ALONE_BELOW_HEIGHT),
        bare_when_alone: true,
        ..PanelLayoutOptions::default()
    })
}

/// Where divider handles sit. Side by side, the handle is the sidebar's own border on
/// whichever side of the chat it is docked, so the chat's edge column stays the chat's (text
/// selection, the composer). Stacked, it is the upper panel's bottom row: the sidebar's
/// title row is its drag handle and window controls, so the handle never covers it.
fn fit_divider(layout: &mut PanelLayout<MainPanel>) {
    let sidebar_first = layout.keys().first() == Some(&MainPanel::Sidebar);
    let mut options = *layout.options();
    options.divider_mode = PanelDividerMode::Overlay {
        before: 1,
        after: 0,
    };
    options.side_by_side_overlay = Some(if sidebar_first { (1, 0) } else { (0, 1) });
    layout.set_options(options);
}

/// The member holding `key` in `node`, if any.
fn member_of(node: &Node<MainPanel>, key: MainPanel) -> Option<&Member<MainPanel>> {
    let Node::Group(group) = node else {
        return None;
    };
    group
        .members()
        .iter()
        .find_map(|member| match member.node() {
            Node::Panel(found) if *found == key => Some(member),
            Node::Stack(stack) if stack.tabs().contains(&key) => Some(member),
            nested => member_of(nested, key),
        })
}

/// A slot of the layout that Bcode paints itself: it measures its whole area and paints
/// nothing, so the component never covers what Bcode painted there.
struct Slot(&'static str);

impl Component for Slot {
    fn layout(&self, constraints: Constraints, _cx: &mut LayoutCx) -> LayoutNode {
        let size = LogicalSize::new(
            constraints.max_width(),
            constraints.max_height().unwrap_or(0),
        );
        LayoutNode::leaf(LayoutId::new(self.0), constraints.constrain(size))
    }

    fn paint(&self, _layout: &LayoutNode, _cx: &mut PaintCx<'_, '_>) {}
}

/// What the sidebar pane shows on its title row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarChrome {
    /// Title line.
    pub title: Line,
    /// Pane and control styles.
    pub chrome: PanelChrome,
}

impl MainPanels {
    /// The default layout: the chat with a closed sidebar to its right.
    #[must_use]
    pub fn new() -> Self {
        Self {
            layout: RefCell::new(default_layout()),
            gesture: Cell::new(false),
        }
    }

    /// Whether the sidebar is wanted, independent of available space and focus.
    #[must_use]
    pub fn pinned(&self) -> bool {
        !self.layout.borrow().is_closed(&MainPanel::Sidebar)
    }

    /// Show or close the sidebar.
    pub fn set_pinned(&self, pinned: bool) {
        let mut layout = self.layout.borrow_mut();
        if pinned {
            let _ = layout.reopen(&MainPanel::Sidebar);
            let _ = layout.set_minimized(&MainPanel::Sidebar, false);
        } else {
            if layout.maximized() == Some(&MainPanel::Sidebar) {
                layout.restore_maximized();
            }
            let _ = layout.close(&MainPanel::Sidebar);
        }
    }

    /// Requested sidebar columns (the default until the user sizes it); zero while its
    /// size is not a column count (docked above or below the chat, say).
    #[must_use]
    pub fn requested_width(&self) -> u16 {
        match member_of(self.layout.borrow().root(), MainPanel::Sidebar).map(Member::requested) {
            Some(Size::Cells(cells)) => cells,
            _ => 0,
        }
    }

    /// Request `width` sidebar columns; zero returns to the default size.
    pub fn set_requested_width(&self, width: u16) {
        let mut layout = self.layout.borrow_mut();
        let _ = if width == 0 {
            layout.reset_size(&MainPanel::Sidebar)
        } else {
            layout.set_size(&MainPanel::Sidebar, Size::cells(width))
        };
    }

    /// Where the panels are in `area`.
    #[must_use]
    pub fn split(&self, area: Rect) -> MainSplit {
        let arrangement = self.layout.borrow().arrange(area);
        // A panel not shown is an empty column at the edge it would take.
        let rect = |key, x| {
            arrangement.panel(&key).map_or_else(
                || Rect::new(x, area.y, 0, area.height),
                |placed| placed.rect,
            )
        };
        MainSplit {
            chat: rect(MainPanel::Chat, area.x),
            sidebar: rect(MainPanel::Sidebar, area.right()),
            sidebar_open: arrangement
                .panel(&MainPanel::Sidebar)
                .is_some_and(|placed| !placed.shape.minimized()),
        }
    }

    /// Whether the sidebar would show in `area` if it were pinned.
    #[must_use]
    pub fn sidebar_fits(&self, area: Rect) -> bool {
        let layout = self.layout.borrow();
        if layout.is_closed(&MainPanel::Sidebar) {
            let mut open = layout.clone();
            let _ = open.reopen(&MainPanel::Sidebar);
            open.arrange(area).shows(&MainPanel::Sidebar)
        } else {
            layout.arrange(area).shows(&MainPanel::Sidebar)
        }
    }

    /// Give the layout's focus (focused border and window controls) to the sidebar while
    /// it owns input, else to the chat.
    pub fn sync_focus(&self, sidebar_focused: bool) {
        let key = if sidebar_focused && self.pinned() {
            MainPanel::Sidebar
        } else {
            MainPanel::Chat
        };
        let mut layout = self.layout.borrow_mut();
        if key == MainPanel::Chat && layout.maximized() == Some(&MainPanel::Sidebar) {
            // Input back in the chat brings the chat back.
            layout.restore_maximized();
        }
        if layout.focused() != Some(&key) {
            let _ = layout.focus(&key);
        }
    }

    /// Layout generation; changes whenever the layout does.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.layout.borrow().generation()
    }

    /// The layout to save, without transient focus.
    #[must_use]
    pub fn save(&self) -> PanelSave<MainPanel> {
        let mut save = self.layout.borrow().save();
        save.snapshot.focus = None;
        save
    }

    /// The saved layout as text for user state.
    #[must_use]
    pub fn save_text(&self) -> String {
        serde_json::to_string(&self.save()).unwrap_or_default()
    }

    /// Load saved user state: the saved layout when present and readable, else the
    /// visibility and width saved before panel layouts.
    pub fn load(&self, sidebar: &bcode_config::SavedTuiSidebar) {
        let saved = sidebar
            .layout
            .as_deref()
            .and_then(|text| serde_json::from_str::<PanelSave<MainPanel>>(text).ok());
        if let Some(saved) = saved {
            let mut layout = self.layout.borrow_mut();
            layout.load(saved);
            // The chat column never closes or minimizes, whatever a damaged file says.
            let _ = layout.reopen(&MainPanel::Chat);
            let _ = layout.set_minimized(&MainPanel::Chat, false);
            fit_divider(&mut layout);
            return;
        }
        self.set_requested_width(sidebar.width);
        self.set_pinned(sidebar.visible);
    }

    /// The component drawing the layout in this frame.
    fn component<'a>(&'a self, sidebar: &SidebarChrome) -> PanelLayoutComponent<'a, MainPanel> {
        PanelLayoutComponent::new(LAYOUT_ID, &self.layout)
            // Keyboard commands are Bcode's own bindings (`ctrl+w` deletes a word in the
            // composer). There is nothing to stack the sidebar with: the chat has no title
            // row or tabs, Bcode painting it itself.
            .features(PanelFeatures::all().keyboard(false).stack(false))
            .keymap(PanelKeymap::empty())
            .chrome(sidebar.chrome)
            .panel(MainPanel::Chat, PanelContent::bare(Slot(CHAT_BODY_ID)))
            .panel(
                MainPanel::Sidebar,
                PanelContent::new(sidebar.title.clone(), Slot(SIDEBAR_BODY_ID)),
            )
    }

    /// Paint the panel chrome (the sidebar's border, title and controls, divider highlights
    /// and the drop preview) over `area`; returns the sidebar body for the monitor, if the
    /// sidebar is shown with room for one.
    pub fn paint(
        &self,
        area: Rect,
        sidebar: &SidebarChrome,
        cx: &mut PaintCx<'_, '_>,
    ) -> Option<Rect> {
        let component = self.component(sidebar);
        let node = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        cx.with_child(
            i32::from(area.x),
            i64::from(area.y),
            LocalRect::new(0, 0, area.width, area.height),
            |cx| component.paint(&node, cx),
        );
        Self::sidebar_body(&node, area)
    }

    /// The drop preview of a panel drag in progress, in terminal cells.
    #[must_use]
    pub fn drop_preview(&self, area: Rect) -> Option<Rect> {
        self.layout.borrow().drop_preview().map(|preview| {
            Rect::new(
                area.x.saturating_add(preview.x),
                area.y.saturating_add(preview.y),
                preview.width,
                preview.height,
            )
        })
    }

    fn sidebar_body(node: &LayoutNode, area: Rect) -> Option<Rect> {
        let body = EventCx::new(node).find_visible_rect(&LayoutId::new(SIDEBAR_BODY_ID))?;
        let body = Rect::new(
            area.x.saturating_add(body.x),
            area.y.saturating_add(body.y),
            body.width,
            body.height,
        );
        (!body.is_empty()).then_some(body)
    }

    /// Whether a panel gesture (title press, panel drag or divider drag) is in progress.
    #[must_use]
    pub fn gesture_active(&self) -> bool {
        let layout = self.layout.borrow();
        self.gesture.get() || layout.dragging().is_some() || layout.divider_dragging().is_some()
    }

    /// Route `mouse` to the panel chrome when it is on the chrome (`on_chrome`: the top hit
    /// is one of the layout's regions, or the press is on the sidebar's border) or continues
    /// a gesture the chrome took. Returns `None` when the event is not the chrome's, else
    /// whether anything drawn changed.
    ///
    /// Pointer moves update the chrome's hover feedback but are never the chrome's: the
    /// screen's own hover sees them too. They return `None` with `hover_changed` set.
    pub fn mouse(
        &self,
        mouse: MouseEvent,
        area: Rect,
        sidebar: &SidebarChrome,
        on_chrome: bool,
        hover_changed: &mut bool,
    ) -> Option<bool> {
        let moved = matches!(mouse.kind, MouseEventKind::Move);
        if !moved && !on_chrome && !self.gesture_active() {
            return None;
        }
        let component = self.component(sidebar);
        let node = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        let before = component.revision();
        let local = MouseEvent::new(
            mouse.kind,
            bmux_tui::geometry::Point::new(
                mouse.position.x.saturating_sub(area.x),
                mouse.position.y.saturating_sub(area.y),
            ),
        );
        let outcome = component.event(&Event::Mouse(local), &node, &mut EventCx::new(&node));
        let changed = component.revision() != before || outcome == EventOutcome::Redraw;
        match mouse.kind {
            MouseEventKind::Down(_) => self.gesture.set(outcome != EventOutcome::Ignored),
            MouseEventKind::Up(_) => {
                self.gesture.set(false);
                // A drop may have moved the sidebar to the other side of the chat.
                fit_divider(&mut self.layout.borrow_mut());
            }
            _ => {}
        }
        if moved {
            *hover_changed |= changed;
            return None;
        }
        Some(changed)
    }

    /// Stop a gesture in progress (a modal took over, focus left).
    pub fn cancel_gesture(&self) {
        self.gesture.set(false);
        self.layout.borrow_mut().cancel_gesture();
    }

    /// Whether the sidebar is minimized to its title strip.
    #[must_use]
    pub fn sidebar_minimized(&self) -> bool {
        self.layout.borrow().is_minimized(&MainPanel::Sidebar)
    }

    /// Whether the layout's focus is on the sidebar.
    #[must_use]
    pub fn focused_sidebar(&self) -> bool {
        self.layout.borrow().focused() == Some(&MainPanel::Sidebar)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(visible: bool, width: u16) -> bcode_config::SavedTuiSidebar {
        bcode_config::SavedTuiSidebar {
            visible,
            width,
            layout: None,
        }
    }

    #[test]
    fn old_sidebar_state_converts_into_the_layout() {
        for (visible, width) in [(true, 48), (false, 42), (true, 0), (false, 0)] {
            let panels = MainPanels::new();
            panels.load(&saved(visible, width));
            assert_eq!(panels.pinned(), visible);
            let requested = if width == 0 {
                SIDEBAR_DEFAULT_WIDTH
            } else {
                width
            };
            assert_eq!(panels.requested_width(), requested);
            let split = panels.split(Rect::new(0, 0, 160, 40));
            if visible {
                assert_eq!(split.sidebar.width, requested);
                assert_eq!(split.sidebar.x, 160 - requested);
                assert_eq!(split.chat, Rect::new(0, 0, 160 - requested, 40));
            } else {
                assert!(split.sidebar.is_empty());
                assert_eq!(split.chat, Rect::new(0, 0, 160, 40));
            }
        }
    }

    #[test]
    fn saved_layout_round_trips_and_wins_over_old_fields() {
        let panels = MainPanels::new();
        panels.set_pinned(true);
        panels.set_requested_width(33);
        let text = panels.save_text();
        let restored = MainPanels::new();
        restored.load(&bcode_config::SavedTuiSidebar {
            visible: false,
            width: 50,
            layout: Some(text),
        });
        assert!(restored.pinned());
        assert_eq!(restored.requested_width(), 33);
        assert_eq!(restored.save(), panels.save());
    }

    #[test]
    fn unreadable_layout_falls_back_to_visibility_and_width() {
        let panels = MainPanels::new();
        panels.load(&bcode_config::SavedTuiSidebar {
            visible: true,
            width: 36,
            layout: Some("{not json".to_owned()),
        });
        assert!(panels.pinned());
        assert_eq!(panels.requested_width(), 36);
    }

    #[test]
    fn sidebar_gives_way_when_narrow_or_short() {
        let panels = MainPanels::new();
        panels.set_pinned(true);
        for (width, height, shown) in [
            (160, 40, true),
            (90, 40, true),
            (89, 40, false),
            (40, 20, false),
            (160, 9, false),
            (0, 0, false),
        ] {
            let area = Rect::new(0, 0, width, height);
            let split = panels.split(area);
            assert_eq!(!split.sidebar.is_empty(), shown, "{width}x{height}");
            assert_eq!(panels.sidebar_fits(area), shown, "{width}x{height}");
            if !shown {
                assert_eq!(split.chat.width, width, "{width}x{height}");
            }
            // The chat keeps its minimum beside the sidebar.
            if shown {
                assert!(split.chat.width >= CHAT_MIN_WIDTH);
            }
        }
        panels.set_pinned(false);
        assert!(panels.sidebar_fits(Rect::new(0, 0, 120, 40)));
        assert!(!panels.sidebar_fits(Rect::new(0, 0, 80, 40)));
    }

    #[test]
    fn divider_handle_stays_on_the_sidebar_border_on_either_side() {
        use bmux_tui_components::panel_layout::{Direction, Target};
        let panels = MainPanels::new();
        panels.set_pinned(true);
        let area = Rect::new(0, 0, 160, 40);
        let handle = |panels: &MainPanels| panels.layout.borrow().arrange(area).dividers[0].rect;
        let sidebar = panels.split(area).sidebar;
        assert_eq!(handle(&panels), Rect::new(sidebar.x, 0, 1, 40));
        for side in [Direction::Left, Direction::Right] {
            {
                let mut layout = panels.layout.borrow_mut();
                let target = Target::Edge {
                    of: MainPanel::Chat,
                    side,
                };
                let _ = layout.move_panel(&MainPanel::Sidebar, &target);
                fit_divider(&mut layout);
            }
            let sidebar = panels.split(area).sidebar;
            let border = if side == Direction::Left {
                sidebar.right() - 1
            } else {
                sidebar.x
            };
            assert_eq!(handle(&panels), Rect::new(border, 0, 1, 40), "{side:?}");
        }
        // Stacked, the handle is the upper panel's bottom row, never the sidebar's title.
        for side in [Direction::Up, Direction::Down] {
            {
                let mut layout = panels.layout.borrow_mut();
                let target = Target::Edge {
                    of: MainPanel::Chat,
                    side,
                };
                let _ = layout.move_panel(&MainPanel::Sidebar, &target);
                fit_divider(&mut layout);
            }
            let split = panels.split(area);
            let upper = if side == Direction::Up {
                split.sidebar
            } else {
                split.chat
            };
            assert_eq!(upper.y, 0, "{side:?}");
            let handle = handle(&panels);
            assert_eq!(handle, Rect::new(0, upper.bottom() - 1, 160, 1), "{side:?}");
            assert_ne!(handle.y, split.sidebar.y, "{side:?}");
        }
    }

    #[test]
    fn chat_input_restores_a_maximized_sidebar() {
        let panels = MainPanels::new();
        panels.set_pinned(true);
        panels.sync_focus(true);
        let _ = panels
            .layout
            .borrow_mut()
            .set_maximized(Some(&MainPanel::Sidebar));
        let area = Rect::new(0, 0, 160, 40);
        assert!(panels.split(area).chat.is_empty());
        assert_eq!(panels.split(area).sidebar, area);
        panels.sync_focus(true);
        assert!(panels.split(area).chat.is_empty());
        panels.sync_focus(false);
        assert_eq!(panels.split(area).chat.width, 160 - SIDEBAR_DEFAULT_WIDTH);
    }

    #[test]
    fn saving_ignores_focus() {
        let panels = MainPanels::new();
        panels.set_pinned(true);
        let before = panels.save();
        panels.sync_focus(true);
        assert_eq!(panels.save(), before);
    }
}
