//! Popups over the plane: search-to-fly and the view settings.
//!
//! Both are keyboard-driven lists drawn in a box centred near the top of the viewport. Rows
//! are single BMUX lines written into one-row rectangles, so BMUX clips them by cells.

use bcode_atlas_models::{
    ChildPlacementPolicy, DateBucket, GroupingStrategy, NodeId, ViewFilters, ViewSettings,
};
use bmux_keyboard::KeyCode;
use bmux_tui::event::Event;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::Style;
use bmux_tui::text::{Line, Span};
use bmux_tui_components::plane::PlaneStyles;

use crate::theme::AtlasTheme;
use crate::world::World;

/// One search result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    /// The node to fly to.
    pub node: NodeId,
    /// Its title.
    pub title: String,
    /// Its working directory.
    pub detail: String,
    /// Its ancestors' titles, outermost first (`…` first when some are not known).
    pub ancestry: Vec<String>,
    /// When it last changed (sort key, newest first).
    pub updated: u64,
}

/// The search popup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Search {
    query: String,
    /// The highlighted result.
    pub cursor: usize,
    /// Matching sessions, newest first.
    pub hits: Vec<SearchHit>,
    /// What the daemon's catalog answered for the query (any session, loaded or not).
    pub found: Vec<bcode_session_models::SessionSummary>,
    /// Whether the daemon is still searching for the query.
    pub searching: bool,
    /// Why the daemon's search failed, when it did (loaded sessions are still searched).
    pub error: Option<String>,
}

impl Search {
    /// The typed query.
    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Edit the query with a key or paste (only its first line); returns whether it changed.
    pub fn edit(&mut self, event: &Event) -> bool {
        match event {
            Event::Key(stroke) => match stroke.key {
                KeyCode::Char(character) if !stroke.modifiers.ctrl && !stroke.modifiers.alt => {
                    self.query.push(character);
                    self.cursor = 0;
                    true
                }
                KeyCode::Backspace => {
                    self.cursor = 0;
                    self.query.pop().is_some()
                }
                _ => false,
            },
            Event::Paste(text) => {
                self.query.push_str(text.lines().next().unwrap_or_default());
                self.cursor = 0;
                true
            }
            _ => false,
        }
    }
}

/// One line of the view settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    /// The named view (built-in, saved and plugin presets).
    View,
    /// Zone grouping.
    Grouping,
    /// Child placement policy.
    Placement,
    /// Show sessions without observed work.
    ShowIdle,
    /// Show only failed sessions.
    OnlyFailed,
    /// Magnetic snap near a panel's fill zoom.
    Magnetism,
    /// A single click snaps (else a second click on the selection).
    SingleClick,
    /// The overview minimap.
    Overview,
    /// The zoom slider.
    ZoomSlider,
    /// Forget pins, sizes and the remembered arrangement of this view.
    Reset,
}

/// Built-in named views.
const BUILT_IN: [&str; 4] = ["All sessions", "Worktrees", "By day", "Failures"];

fn built_in(name: &str) -> Option<ViewSettings> {
    let mut settings = ViewSettings::default();
    match name {
        "All sessions" => {}
        "Worktrees" => {
            settings.grouping = vec![GroupingStrategy::Project, GroupingStrategy::Worktree];
        }
        "By day" => settings.grouping = vec![GroupingStrategy::Date(DateBucket::Day)],
        "Failures" => {
            settings.filters = ViewFilters {
                only_failed: true,
                ..ViewFilters::default()
            };
        }
        _ => return None,
    }
    Some(settings)
}

/// Grouping choices, cycled in order.
fn groupings() -> Vec<(&'static str, Vec<GroupingStrategy>)> {
    vec![
        ("project", vec![GroupingStrategy::Project]),
        (
            "project › worktree",
            vec![GroupingStrategy::Project, GroupingStrategy::Worktree],
        ),
        ("directory", vec![GroupingStrategy::WorkingDirectory]),
        ("day", vec![GroupingStrategy::Date(DateBucket::Day)]),
        ("week", vec![GroupingStrategy::Date(DateBucket::Week)]),
        (
            "project › day",
            vec![
                GroupingStrategy::Project,
                GroupingStrategy::Date(DateBucket::Day),
            ],
        ),
        ("none", Vec::new()),
    ]
}

fn cycle<T: PartialEq + Clone>(options: &[T], current: &T, forward: bool) -> Option<T> {
    if options.is_empty() {
        return None;
    }
    let index = options.iter().position(|option| option == current);
    let next = match (index, forward) {
        (None, _) => 0,
        (Some(index), true) => (index + 1) % options.len(),
        (Some(index), false) => (index + options.len() - 1) % options.len(),
    };
    options.get(next).cloned()
}

impl Setting {
    /// Every setting, in display order.
    pub const ALL: [Self; 10] = [
        Self::View,
        Self::Grouping,
        Self::Placement,
        Self::ShowIdle,
        Self::OnlyFailed,
        Self::Magnetism,
        Self::SingleClick,
        Self::Overview,
        Self::ZoomSlider,
        Self::Reset,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::View => "View",
            Self::Grouping => "Group by",
            Self::Placement => "Children",
            Self::ShowIdle => "Idle sessions",
            Self::OnlyFailed => "Only failures",
            Self::Magnetism => "Magnetic snap",
            Self::SingleClick => "Click opens",
            Self::Overview => "Overview",
            Self::ZoomSlider => "Zoom slider",
            Self::Reset => "Reset layout",
        }
    }

    fn value(self, world: &World) -> String {
        let settings = &world.view().settings;
        let on = |value: bool| if value { "on" } else { "off" }.to_owned();
        match self {
            Self::View => world.view_name().to_owned(),
            Self::Grouping => groupings()
                .into_iter()
                .find(|(_, grouping)| *grouping == settings.grouping)
                .map_or_else(
                    || {
                        settings
                            .grouping
                            .iter()
                            .map(|level| match level {
                                GroupingStrategy::Plugin(id) => id.clone(),
                                other => format!("{other:?}").to_lowercase(),
                            })
                            .collect::<Vec<_>>()
                            .join(" › ")
                    },
                    |(name, _)| name.to_owned(),
                ),
            Self::Placement => match settings.child_placement {
                ChildPlacementPolicy::InlineAtSpawn => "inline at spawn",
                ChildPlacementPolicy::SideGallery => "side gallery",
                ChildPlacementPolicy::ExternalGraph => "graph with connectors",
            }
            .to_owned(),
            Self::ShowIdle => on(settings.filters.show_idle),
            Self::OnlyFailed => on(settings.filters.only_failed),
            Self::Magnetism => on(settings.snap.magnetism),
            Self::SingleClick => if settings.snap.single_click_snaps {
                "single click"
            } else {
                "double click"
            }
            .to_owned(),
            Self::Overview => on(settings.chrome.overview),
            Self::ZoomSlider => on(settings.chrome.zoom_slider),
            Self::Reset => "press Enter".to_owned(),
        }
    }

    /// Change this setting of `world`'s active view (cycling forward or back); `presets` are
    /// plugin view presets by label. Returns whether the arrangement must be rebuilt.
    pub fn apply(
        self,
        world: &mut World,
        forward: bool,
        presets: &[(String, ViewSettings)],
    ) -> bool {
        match self {
            Self::View => {
                let mut names: Vec<String> =
                    BUILT_IN.iter().map(|name| (*name).to_owned()).collect();
                for name in world.views.views.keys() {
                    if !names.contains(name) {
                        names.push(name.clone());
                    }
                }
                for (label, _) in presets {
                    if !names.contains(label) {
                        names.push(label.clone());
                    }
                }
                let current = world.view_name().to_owned();
                let Some(next) = cycle(&names, &current, forward) else {
                    return false;
                };
                let settings = built_in(&next).or_else(|| {
                    presets
                        .iter()
                        .find(|(label, _)| *label == next)
                        .map(|(_, settings)| settings.clone())
                });
                world.switch_view(&next, settings);
                true
            }
            Self::Grouping => {
                let mut options: Vec<Vec<GroupingStrategy>> = groupings()
                    .into_iter()
                    .map(|(_, grouping)| grouping)
                    .collect();
                for (id, _) in world.plugins.groupers() {
                    options.push(vec![GroupingStrategy::Plugin(id)]);
                }
                let current = world.view().settings.grouping.clone();
                if let Some(next) = cycle(&options, &current, forward) {
                    world.view_mut().settings.grouping = next;
                }
                true
            }
            Self::Placement => {
                let options = [
                    ChildPlacementPolicy::InlineAtSpawn,
                    ChildPlacementPolicy::SideGallery,
                    ChildPlacementPolicy::ExternalGraph,
                ];
                let current = world.view().settings.child_placement;
                if let Some(next) = cycle(&options, &current, forward) {
                    world.view_mut().settings.child_placement = next;
                }
                true
            }
            Self::ShowIdle => {
                let filters = &mut world.view_mut().settings.filters;
                filters.show_idle = !filters.show_idle;
                true
            }
            Self::OnlyFailed => {
                let filters = &mut world.view_mut().settings.filters;
                filters.only_failed = !filters.only_failed;
                true
            }
            Self::Magnetism => {
                let snap = &mut world.view_mut().settings.snap;
                snap.magnetism = !snap.magnetism;
                false
            }
            Self::SingleClick => {
                let snap = &mut world.view_mut().settings.snap;
                snap.single_click_snaps = !snap.single_click_snaps;
                false
            }
            Self::Overview => {
                let chrome = &mut world.view_mut().settings.chrome;
                chrome.overview = !chrome.overview;
                false
            }
            Self::ZoomSlider => {
                let chrome = &mut world.view_mut().settings.chrome;
                chrome.zoom_slider = !chrome.zoom_slider;
                false
            }
            Self::Reset => {
                let view = world.view_mut();
                view.pins.clear();
                view.sizes.clear();
                true
            }
        }
    }
}

/// The view settings popup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settings {
    /// The highlighted setting.
    pub cursor: usize,
    values: Vec<String>,
}

impl Settings {
    /// Read the current values from `world`; until then the popup lists no settings.
    pub fn describe(&mut self, world: &World) {
        self.values = Setting::ALL
            .iter()
            .map(|setting| setting.value(world))
            .collect();
    }
}

/// A popup over the plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    /// Search sessions and fly to one.
    Search(Search),
    /// Change the view.
    Settings(Settings),
}

impl Overlay {
    /// An empty search.
    #[must_use]
    pub fn search() -> Self {
        Self::Search(Search::default())
    }

    /// The view settings.
    #[must_use]
    pub fn settings() -> Self {
        Self::Settings(Settings::default())
    }

    /// Paint the popup into `viewport`.
    pub fn paint(
        &self,
        cx: &mut PaintCx<'_, '_>,
        viewport: Rect,
        theme: &AtlasTheme,
        styles: &PlaneStyles,
    ) {
        let (title, lines) = match self {
            Self::Search(search) => {
                let mut lines = vec![Line::from_spans(vec![
                    Span::styled("/ ", theme.prompt),
                    Span::styled(search.query.clone(), theme.text),
                    Span::styled("▏", theme.prompt),
                ])];
                let status = if search.searching {
                    Some("searching every session…".to_owned())
                } else if let Some(error) = &search.error {
                    Some(format!("only loaded sessions searched: {error}"))
                } else if search.hits.is_empty() {
                    Some("no matching sessions".to_owned())
                } else {
                    None
                };
                if let Some(status) = status {
                    lines.push(Line::from_spans(vec![Span::styled(status, theme.muted)]));
                }
                for (index, hit) in search.hits.iter().enumerate() {
                    let style = if index == search.cursor {
                        theme.choice_selected
                    } else {
                        theme.text
                    };
                    let mut spans = vec![Span::styled(hit.title.clone(), style)];
                    if !hit.ancestry.is_empty() {
                        spans.push(Span::styled(
                            format!("  in {}", hit.ancestry.join(" › ")),
                            theme.prompt,
                        ));
                    }
                    spans.push(Span::styled(format!("  {}", hit.detail), theme.muted));
                    lines.push(Line::from_spans(spans));
                }
                ("Fly to a session · Enter flies · Esc closes", lines)
            }
            Self::Settings(settings) => {
                let lines = Setting::ALL
                    .iter()
                    .zip(&settings.values)
                    .enumerate()
                    .map(|(index, (setting, value))| {
                        let style = if index == settings.cursor {
                            theme.choice_selected
                        } else {
                            theme.text
                        };
                        Line::from_spans(vec![
                            Span::styled(format!("{:<14}", setting.label()), style),
                            Span::styled(format!(" {value}"), theme.prompt),
                        ])
                    })
                    .collect();
                ("View · ←/→ change · Enter toggles · Esc closes", lines)
            }
        };
        let width = viewport.width.saturating_sub(4).min(72);
        let height = u16::try_from(lines.len() + 2)
            .unwrap_or(u16::MAX)
            .min(viewport.height);
        if width < 4 || height < 3 {
            return;
        }
        let x = viewport.x + (viewport.width - width) / 2;
        let y = viewport.y + 1.min(viewport.height - height);
        let area = Rect::new(x, y, width, height);
        let background = Style::new()
            .bg(styles.palette.surface)
            .fg(styles.palette.text);
        cx.fill(LocalRect::terminal(area), " ", background);
        let row = |cx: &mut PaintCx<'_, '_>, offset: u16, line: &Line| {
            cx.write_line(
                LocalRect::new(
                    i32::from(x) + 1,
                    i64::from(y + offset),
                    width.saturating_sub(2),
                    1,
                ),
                line,
            );
        };
        row(
            cx,
            0,
            &Line::from_spans(vec![Span::styled(title, theme.muted)]),
        );
        for (offset, line) in (1..height.saturating_sub(1)).zip(&lines) {
            row(cx, offset, line);
        }
    }
}
