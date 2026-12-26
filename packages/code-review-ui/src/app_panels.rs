//! The app's panels outside a review: the screen (home, the wizard, a review opening) and
//! the assistant beside it, as one BMUX [`PanelLayout`].
//!
//! * **Places.** The assistant sits at the right while the app is at least
//!   [`RIGHT_DOCK_WIDTH`] columns wide; narrower, under the screen (a relocation rule). The
//!   screen keeps [`SCREEN_MIN_WIDTH`] columns and [`SCREEN_MIN_HEIGHT`] rows. Narrower than
//!   [`RIGHT_DOCK_WIDTH`] and shorter than [`BOTTOM_DOCK_HEIGHT`], only one panel shows: the
//!   assistant while it has the keyboard, else the screen.
//! * **Behaviour.** Everything BMUX's `PanelLayoutComponent` offers: dragging the divider,
//!   the title-row controls (closing asks the app, which closes the assistant), double-click
//!   to maximize, and the assistant's own title actions (reported for the app to run). The
//!   screen has no chrome and the assistant cannot be moved elsewhere (there is nothing else
//!   to dock beside).
//! * **Size.** The assistant's width at the right and height under the screen are the app's
//!   ([`crate::assistant::panel::Assistant`] keeps and saves them): handed in before each
//!   frame, handed back after a resize.

use crate::assistant::panel::{
    AssistantChrome, BOTTOM_DOCK_HEIGHT, Dock, MIN_HEIGHT, MIN_WIDTH, Placement, RIGHT_DOCK_WIDTH,
    SCREEN_MIN_HEIGHT, SCREEN_MIN_WIDTH,
};
use crate::assistant::profile::DockLength;
use crate::panel_controls::Command;
use crate::panels::{AssistantSize, share_of};
use crate::theme::ReviewTheme;
use bmux_tui::component::{Component, Constraints, EventCx, LayoutCx, LayoutId, LayoutNode};
use bmux_tui::composition::{Column, Fill};
use bmux_tui::event::Event;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui_components::panel_group::{PanelDividerMode, PanelGroupAxis};
use bmux_tui_components::panel_layout::{
    CloseBehavior, Direction, PanelContent, PanelEvent, PanelFeatures, PanelKeymap, PanelLayout,
    PanelLayoutComponent, PanelLayoutOptions, PanelRefusal, PanelSpec, Relocation, Size, Target,
    panel, row,
};
use std::cell::RefCell;

/// Layout id of the app's panel layout.
pub const LAYOUT_ID: &str = "app.panels";
/// Layout id of the screen's place.
pub const SCREEN_ID: &str = "app.panels.screen";
/// Layout id of the assistant's content place, inside its chrome.
pub const ASSISTANT_ID: &str = "app.panels.assistant";

/// A panel of the app outside a review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AppPanel {
    /// The route on screen.
    Screen,
    /// The assistant.
    Assistant,
}

/// What the layout did with input, for the app to follow.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppPanelChanges {
    /// The panel a press focused.
    pub focused: Option<AppPanel>,
    /// The assistant's own title actions clicked.
    pub actions: Vec<String>,
    /// Closing the assistant was asked for.
    pub close: bool,
    /// The size the assistant took by resizing.
    pub size: Option<AssistantSize>,
    /// Why a control did nothing.
    pub refusal: Option<PanelRefusal>,
    /// Whether anything changed.
    pub changed: bool,
}

/// The assistant's sizes, from the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssistantSizing {
    /// Its width at the right, as a share of the app, once dragged.
    pub right_share: Option<u16>,
    /// Its height under the screen, as a share of the app, once dragged.
    pub bottom_share: Option<u16>,
    /// Its configured width until dragged.
    pub width: DockLength,
    /// Its configured height until dragged.
    pub height: DockLength,
}

/// The layout of the screen and the assistant, and the last frame's geometry.
#[derive(Debug)]
pub struct AppPanels {
    /// The layout.
    pub layout: RefCell<PanelLayout<AppPanel>>,
    /// The area and component layout of the last frame.
    frame: Option<(Rect, LayoutNode)>,
    sizing: Option<AssistantSizing>,
    synced_focus: Option<AppPanel>,
}

impl Default for AppPanels {
    fn default() -> Self {
        let mut layout = PanelLayout::new(row([
            panel(AppPanel::Screen).fill(),
            panel(AppPanel::Assistant).size(Size::percent(40)),
        ]))
        .with_spec(
            &AppPanel::Screen,
            PanelSpec::new()
                .closable(false)
                .minimizable(false)
                .maximizable(false)
                .movable(false)
                .min(SCREEN_MIN_WIDTH, SCREEN_MIN_HEIGHT)
                .primary(true),
        )
        .with_spec(
            &AppPanel::Assistant,
            PanelSpec::new()
                .min(MIN_WIDTH, MIN_HEIGHT)
                .movable(false)
                .on_close(CloseBehavior::Request),
        );
        layout.set_relocation(
            &AppPanel::Assistant,
            Some(Relocation::new(RIGHT_DOCK_WIDTH, under_screen()).size(Size::percent(40))),
        );
        layout.set_options(options(Rect::new(0, 0, u16::MAX, u16::MAX)));
        layout.set_present(&AppPanel::Assistant, false);
        let _ = layout.drain_events();
        Self {
            layout: RefCell::new(layout),
            frame: None,
            sizing: None,
            synced_focus: None,
        }
    }
}

/// Under the screen.
const fn under_screen() -> Target<AppPanel> {
    Target::Edge {
        of: AppPanel::Screen,
        side: Direction::Down,
    }
}

/// The options for an app of `area`: a divider covers the assistant's border; narrower
/// than the right dock and shorter than the bottom dock, one panel shows alone.
fn options(area: Rect) -> PanelLayoutOptions {
    PanelLayoutOptions {
        // The divider covers the assistant's border (the screen has none), beside or under it.
        divider_mode: PanelDividerMode::Overlay {
            before: 0,
            after: 1,
        },
        focus_only_below_height: (area.width < RIGHT_DOCK_WIDTH).then_some(BOTTOM_DOCK_HEIGHT),
        ..PanelLayoutOptions::default()
    }
}

/// A configured assistant length as a layout size.
const fn dock_size(length: DockLength) -> Size {
    match length {
        DockLength::Cells(cells) => Size::cells(cells),
        DockLength::Percent(percent) => Size::percent(percent),
    }
}

impl AppPanels {
    /// Lay the app out in `area`: the assistant present while there is a `sizing` (its sizes),
    /// shown alone where only one panel fits while `focused`.
    pub fn sync(&mut self, area: Rect, sizing: Option<AssistantSizing>, focused: bool) {
        let layout = self.layout.get_mut();
        if sizing.is_none() {
            // Closed mid-drag: the drag ends with it.
            layout.cancel_gesture();
        }
        layout.set_present(&AppPanel::Assistant, sizing.is_some());
        layout.set_options(options(area));
        // Shown alone, the assistant while it has the keyboard, else the screen.
        let screen = layout.spec(&AppPanel::Screen).clone().primary(!focused);
        layout.set_spec(&AppPanel::Screen, screen);
        let focus = if focused && sizing.is_some() {
            AppPanel::Assistant
        } else {
            AppPanel::Screen
        };
        self.synced_focus = Some(focus);
        if layout.focused() != Some(&focus) {
            let _ = layout.focus(&focus);
        }
        let area = Rect::new(0, 0, area.width, area.height);
        layout.arrange_in(area);
        let dragging = layout.dragging().is_some() || layout.divider_dragging().is_some();
        if let Some(sizing) = sizing
            && !dragging
        {
            let relocated = layout
                .arrangement()
                .is_some_and(|arrangement| arrangement.relocated.contains(&AppPanel::Assistant));
            let size = if relocated {
                sizing
                    .bottom_share
                    .map_or_else(|| dock_size(sizing.height), Size::share)
            } else {
                sizing
                    .right_share
                    .map_or_else(|| dock_size(sizing.width), Size::share)
            };
            let _ = layout.set_size(&AppPanel::Assistant, size);
            layout.arrange_in(area);
        }
        // What laying out changed is the app's own doing.
        let _ = layout.drain_events();
        self.sizing = sizing;
    }

    /// The component drawing the layout, the assistant with `chrome` around its place.
    fn component<'a>(
        &'a self,
        chrome: Option<&AssistantChrome>,
        theme: &ReviewTheme,
    ) -> PanelLayoutComponent<'a, AppPanel> {
        let mut component = PanelLayoutComponent::new(LAYOUT_ID, &self.layout)
            .features(PanelFeatures::all())
            .chrome(crate::panel_controls::chrome(theme))
            // The assistant's own keymap runs its panel commands.
            .keymap(PanelKeymap::empty())
            .panel(
                AppPanel::Screen,
                PanelContent::bare(Fill::new(theme.canvas, Column::new()).id(SCREEN_ID)),
            );
        if let Some(chrome) = chrome {
            component = component.panel(
                AppPanel::Assistant,
                chrome.content(Fill::new(theme.canvas, Column::new()).id(ASSISTANT_ID)),
            );
        }
        component
    }

    /// Paint the layout in `area`; returns where the screen and the assistant's content go
    /// (the assistant's while it shows at its size).
    pub fn paint(
        &mut self,
        area: Rect,
        chrome: Option<&AssistantChrome>,
        theme: &ReviewTheme,
        cx: &mut PaintCx<'_, '_>,
    ) -> (Option<Rect>, Option<Rect>) {
        let component = self.component(chrome, theme);
        let layout = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        cx.with_child(
            i32::from(area.x),
            i64::from(area.y),
            LocalRect::new(0, 0, area.width, area.height),
            |cx| component.paint(&layout, cx),
        );
        let absolute = |id: &'static str| {
            layout
                .find_rect(&LayoutId::new(id))
                .filter(|rect| !rect.is_empty())
                .map(|rect| Rect::new(area.x + rect.x, area.y + rect.y, rect.width, rect.height))
        };
        let places = (absolute(SCREEN_ID), absolute(ASSISTANT_ID));
        drop(component);
        self.frame = Some((area, layout));
        places
    }

    /// Hand a pointer event to the layout (dividers, title rows, controls) as the last frame
    /// laid it out. Returns whether the layout used it.
    pub fn event(
        &self,
        event: &Event,
        chrome: Option<&AssistantChrome>,
        theme: &ReviewTheme,
    ) -> bool {
        let Some((area, layout)) = &self.frame else {
            return false;
        };
        let component = self.component(chrome, theme);
        let mut cx = EventCx::new(layout);
        let outcome = cx.with_transform(0, 0, i32::from(area.x), i64::from(area.y), *area, |cx| {
            component.event(event, layout, cx)
        });
        outcome.is_handled()
    }

    /// Whether the divider or a title is being dragged.
    #[must_use]
    pub fn dragging(&self) -> bool {
        let layout = self.layout.borrow();
        layout.dragging().is_some() || layout.divider_dragging().is_some()
    }

    /// Follow what the layout did with input.
    pub fn take_changes(&mut self) -> AppPanelChanges {
        let (events, refusal) = {
            let layout = self.layout.get_mut();
            (layout.drain_events(), layout.take_refusal())
        };
        let mut changes = AppPanelChanges {
            refusal,
            changed: refusal.is_some() || !events.is_empty(),
            ..AppPanelChanges::default()
        };
        let mut resized = false;
        let mut focused = false;
        for event in events {
            match event {
                PanelEvent::Action(AppPanel::Assistant, id) => changes.actions.push(id),
                PanelEvent::CloseRequested(AppPanel::Assistant) => changes.close = true,
                PanelEvent::Resized => resized = true,
                PanelEvent::Focused(_) => focused = true,
                _ => {}
            }
        }
        let now = self.layout.get_mut().focused().copied();
        if focused && now != self.synced_focus {
            changes.focused = now;
            self.synced_focus = now;
        }
        if resized {
            changes.size = self.assistant_size();
        }
        changes
    }

    /// The size the assistant has now, as a share of the app, if it differs from the app's.
    fn assistant_size(&self) -> Option<AssistantSize> {
        let sizing = self.sizing?;
        let (area, _) = self.frame.as_ref()?;
        let arrangement = self.layout.borrow().arrangement()?;
        let placed = arrangement.panel(&AppPanel::Assistant)?;
        if placed.shape.minimized() || arrangement.maximized.is_some() {
            return None;
        }
        if arrangement.relocated.contains(&AppPanel::Assistant) {
            let share = share_of(placed.rect.height, area.height);
            (sizing.bottom_share != Some(share)).then_some(AssistantSize::Bottom(share))
        } else {
            let share = share_of(placed.rect.width, area.width);
            (sizing.right_share != Some(share)).then_some(AssistantSize::Right(share))
        }
    }

    /// Run window command `command` on the assistant (`count` times for a grow or shrink).
    /// Returns why it did nothing, if it did nothing, and the size it took.
    pub fn command(
        &mut self,
        command: Command,
        count: Option<u32>,
    ) -> (Option<PanelRefusal>, Option<AssistantSize>) {
        let layout = self.layout.get_mut();
        let key = AppPanel::Assistant;
        let result = match command {
            Command::Maximize => layout.toggle_maximize(&key).map(drop),
            Command::Minimize => layout.toggle_minimize(&key).map(drop),
            Command::Close => layout.close(&key),
            Command::Grow | Command::Shrink => {
                let relocated = layout
                    .arrangement()
                    .is_some_and(|arrangement| arrangement.relocated.contains(&key));
                let axis = if relocated {
                    PanelGroupAxis::Vertical
                } else {
                    PanelGroupAxis::Horizontal
                };
                layout.resize(
                    &key,
                    Some(axis),
                    command.delta(count, crate::panel_controls::RESIZE_STEP),
                )
            }
            Command::ResetSize => return (None, Some(AssistantSize::Reset)),
        };
        let _ = layout.drain_events();
        match result {
            Ok(()) => (None, self.assistant_size()),
            Err(refusal) => (Some(refusal), None),
        }
    }

    /// Where the last frame placed the assistant, while it shows.
    #[must_use]
    pub fn assistant_placement(&self) -> Option<Placement> {
        let (area, _) = self.frame.as_ref()?;
        let arrangement = self.layout.borrow().arrangement()?;
        if !arrangement.shows(&AppPanel::Assistant) {
            return None;
        }
        let placed = arrangement.panel(&AppPanel::Assistant)?;
        let dock = if arrangement.maximized.is_some() || arrangement.focus_only {
            Dock::Zoomed
        } else if arrangement.relocated.contains(&AppPanel::Assistant) {
            Dock::Bottom
        } else {
            Dock::Right
        };
        Some(Placement {
            rect: Rect::new(
                area.x + placed.rect.x,
                area.y + placed.rect.y,
                placed.rect.width,
                placed.rect.height,
            ),
            dock,
            shape: placed.shape,
            maximized: self.layout.borrow().maximized() == Some(&AppPanel::Assistant),
        })
    }

    /// Forget the last frame (nothing of it takes input).
    pub fn not_painted(&mut self) {
        self.frame = None;
    }
}
