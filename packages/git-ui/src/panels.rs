//! Resizable, movable, collapsible and closable panels, remembered per launch directory.
//!
//! The screen is a BMUX [`PanelLayout`]: by default the side column (the side windows, top to
//! bottom) beside the main column (the main content over the command log), where the main
//! content may split into staged and unstaged sections. The layout is the source of truth:
//! it owns the tree (which the user rearranges by dragging titles: swapping, docking and
//! stacking panels into tabs), sizes, collapsed and closed windows, and focus. [`crate::view`]
//! draws it with BMUX's `PanelLayoutComponent`. The configuration only feeds the layout's
//! rules:
//!
//! * **Screen modes.** Half mode is the layout's accordion mode (collapsing, or hiding, the
//!   focused side window's neighbours), full mode its zoom mode. Modes are never saved as the
//!   user's collapses.
//! * **Arrangement rules.** The side column stacks above the main column below
//!   `portrait_below_width` columns, and the sections stack when the main view is narrow
//!   (`stack_below` on their groups); until the user sizes the side windows, the focused one
//!   takes `expanded_weight` shares of its column (`grow_focused`). The rules are applied to
//!   the groups they belong to every time a layout is loaded, so configuration edits apply to
//!   remembered layouts too.
//! * **Saving.** The layout and the session are saved for the directory the client was started
//!   in, with side windows named by their tabs, so remembered layouts keep matching when the
//!   configured windows change: windows no longer configured are dropped, and new ones go
//!   where the configured layout puts them. Version 1 (sizes per group) and version 2 (a
//!   layout keyed by window index) files still load.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use bmux_tui::style::{Modifier, Style};
use bmux_tui_components::pane::PaneStyles;
use bmux_tui_components::panel_chrome::WindowGlyphs;
use bmux_tui_components::panel_group::PanelGroupAxis;
use bmux_tui_components::panel_layout::{
    CloseBehavior, Member, Node, PanelChrome, PanelLayout, PanelLayoutOptions, PanelMode,
    PanelSave, PanelSnapshot, PanelSpec, Size, column, panel, row,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::app::View;
use crate::config::{CollapsedWindows, LayoutConfig, MainSplit, Portrait, ScreenMode};
use crate::theme::GitTheme;

/// Layout id of the panel layout; panes are `panels.<key>` (for example `panels.pane-2`).
pub const ID: &str = "panels";

/// Smallest bordered panel: two border rows around one content row.
const MIN_PANEL: u16 = 3;
/// Smallest column width either side of the root divider.
const MIN_COLUMN: u16 = 12;
/// Version of the saved layout files written now.
const VERSION: u32 = 3;

/// A panel of the screen.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PanelKey {
    /// A side window, by its index in the configured windows. Saved layouts name it by its
    /// tabs instead ([`window_key`]).
    Side(usize),
    /// A main view section (the first also while nothing is loaded).
    Main(usize),
    /// The command log.
    Log,
}

/// The pane name in layout and hit ids: `pane-<number>`, `pane-main-<section>`, `pane-log`.
impl fmt::Debug for PanelKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Side(index) => write!(f, "pane-{}", index + 1),
            Self::Main(section) => write!(f, "pane-main-{section}"),
            Self::Log => f.write_str("pane-log"),
        }
    }
}

impl PanelKey {
    /// The layout id of this panel's pane.
    #[must_use]
    pub fn pane_id(self) -> String {
        format!("{ID}.{self:?}")
    }
}

/// A panel as saved: side windows by name, so saved layouts survive configuration edits.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum SavedPanel {
    /// A side window, by [`window_key`].
    Window(String),
    /// A main view section.
    Main(usize),
    /// The command log.
    Log,
}

/// A layout change requested from a menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutCommand {
    /// Show a closed side window again.
    Reopen(usize),
    /// Restore the configured layout and forget the saved one.
    Reset,
}

/// Runtime panel layout.
#[derive(Debug)]
pub struct Panels {
    /// The layout the screen draws.
    pub layout: RefCell<PanelLayout<PanelKey>>,
    /// The configuration the rules come from.
    config: LayoutConfig,
    /// Side windows and their tabs.
    windows: Vec<Vec<View>>,
    /// Where the layout is saved, when remembering is on.
    store: Option<PathBuf>,
    /// Session state read with the layout, for the application to apply.
    pub restored: Option<crate::session::Session>,
    /// What was last written (or found) on disk, so unchanged state is not rewritten.
    last_written: Option<String>,
}

/// Sizes of tree members, each named by the panels under it (version 1 files).
type Sizes = BTreeMap<Vec<PanelKey>, Size>;

impl Panels {
    /// Build the configured layout, then apply what was saved for this directory.
    #[must_use]
    pub fn new(config: &LayoutConfig, windows: &[Vec<View>], store: Option<PathBuf>) -> Self {
        // Side by side, dividers cover the right pane's left border: the left pane's right
        // border holds its scrollbar. Stacked, they cover the upper pane's bottom border: the
        // lower pane's top border holds its title and controls.
        let mut layout = PanelLayout::new(default_tree(config, windows));
        layout.set_options(PanelLayoutOptions {
            side_by_side_overlay: Some((0, 1)),
            ..PanelLayoutOptions::default()
        });
        for key in keys(windows) {
            layout = layout.with_spec(&key, spec(key, windows));
        }
        for name in &config.collapsed {
            if let Some(index) = window_named(windows, name) {
                layout = layout.with_minimized(&PanelKey::Side(index));
            }
        }
        let mut panels = Self {
            layout: RefCell::new(layout),
            config: config.clone(),
            windows: windows.to_vec(),
            store,
            restored: None,
            last_written: None,
        };
        if let Some(saved) = panels.store.as_deref().and_then(load) {
            panels.restore(&saved);
        }
        let _ = panels.layout.borrow_mut().drain_events();
        panels
    }

    /// Bring the layout in line with focus, screen mode, sections and command log.
    pub fn sync(&mut self, view: &PanelView) {
        let mut layout = self.layout.borrow_mut();
        // The last open side window stays open.
        let open: Vec<usize> = (0..self.windows.len())
            .filter(|index| !layout.is_closed(&PanelKey::Side(*index)))
            .collect();
        for index in 0..self.windows.len() {
            let key = PanelKey::Side(index);
            let closable = open != [index];
            if layout.spec(&key).closable != closable {
                let spec = spec(key, &self.windows).closable(closable);
                layout.set_spec(&key, spec);
            }
        }
        layout.set_present(&PanelKey::Main(1), view.sections > 1);
        layout.set_present(&PanelKey::Log, view.command_log);
        layout.set_mode(self.mode(view));
        let _ = layout.focus(&view.focus);
        // The application's own changes are not reported back to it.
        let _ = layout.drain_events();
    }

    /// The layout mode showing `view`'s screen mode. Half mode collapses the focused side
    /// window's neighbours; while the main view has focus, the side windows show as they are
    /// (an accordion follows the focused panel, which is then a main panel).
    fn mode(&self, view: &PanelView) -> PanelMode {
        match view.screen_mode {
            ScreenMode::Half if matches!(view.focus, PanelKey::Side(_)) => PanelMode::Accordion {
                hide: self.config.collapsed_windows == CollapsedWindows::Hidden,
            },
            ScreenMode::Full => PanelMode::Zoom,
            ScreenMode::Normal | ScreenMode::Half => PanelMode::Normal,
        }
    }

    /// Whether a side window is shown collapsed (by the user or by half screen mode).
    #[must_use]
    pub fn is_collapsed(&self, index: usize) -> bool {
        let key = PanelKey::Side(index);
        let layout = self.layout.borrow();
        layout.is_minimized(&key)
            || layout.arrangement().is_some_and(|arrangement| {
                arrangement
                    .panels
                    .iter()
                    .any(|placed| placed.key == key && placed.shape.minimized())
            })
    }

    /// Whether the user collapsed a side window (rather than half screen mode).
    #[must_use]
    pub fn is_minimized(&self, index: usize) -> bool {
        self.layout.borrow().is_minimized(&PanelKey::Side(index))
    }

    /// Whether a side window is closed.
    #[must_use]
    pub fn is_closed(&self, index: usize) -> bool {
        self.layout.borrow().is_closed(&PanelKey::Side(index))
    }

    /// Closed side windows, in configured order.
    #[must_use]
    pub fn closed(&self) -> Vec<usize> {
        let layout = self.layout.borrow();
        (0..self.windows.len())
            .filter(|index| layout.is_closed(&PanelKey::Side(*index)))
            .collect()
    }

    /// Forget the arrangement, saved and changed sizes, collapsed and closed windows.
    pub fn reset(&mut self) {
        let store = self.store.take();
        if let Some(path) = &store {
            let _ = std::fs::remove_file(path);
        }
        *self = Self::new(&self.config.clone(), &self.windows.clone(), None);
        self.store = store;
    }

    /// Save the layout and session for this directory, if remembering is on and anything
    /// changed since the last save.
    pub fn save(&mut self, session: &crate::session::Session) {
        let Some(text) = self.serialize(session) else {
            return;
        };
        if self.last_written.as_deref() == Some(text.as_str()) {
            return;
        }
        let Some(path) = &self.store else {
            return;
        };
        if let Some(parent) = path.parent()
            && std::fs::create_dir_all(parent).is_ok()
        {
            let partial = path.with_extension("toml.partial");
            if std::fs::write(&partial, &text).is_ok() && std::fs::rename(&partial, path).is_ok() {
                self.last_written = Some(text);
            }
        }
    }

    /// Treat the current state as saved, without writing (after restoring it).
    pub fn mark_saved(&mut self, session: &crate::session::Session) {
        self.last_written = self.serialize(session);
    }

    fn serialize(&self, session: &crate::session::Session) -> Option<String> {
        self.store.as_ref()?;
        let mut save = self.layout.borrow().save();
        // Full screen mode is the session's.
        save.snapshot.maximized = None;
        let names: Vec<String> = self.windows.iter().map(|tabs| window_key(tabs)).collect();
        let panels = rekey(&save, |value| {
            let index = side_index(value)?;
            Some(serde_json::json!({ "Window": names.get(index)? }))
        })?;
        let saved = Saved {
            version: VERSION,
            panels: Some(panels),
            session: session.clone(),
            ..Saved::default()
        };
        toml::to_string(&saved).ok()
    }

    fn restore(&mut self, saved: &Saved) {
        self.restored = Some(saved.session.clone());
        let Some(mut save) = self.saved_layout(saved) else {
            return;
        };
        // Never restore a layout with every side window closed.
        let closed = (0..self.windows.len())
            .filter(|index| save.snapshot.closed.contains(&PanelKey::Side(*index)))
            .count();
        if closed >= self.windows.len() {
            save.snapshot
                .closed
                .retain(|key| !matches!(key, PanelKey::Side(_)));
        }
        save.snapshot.maximized = None;
        self.layout.borrow_mut().load(save);
    }

    /// The layout `saved` holds, keyed by the configured windows, with the rules applied.
    fn saved_layout(&self, saved: &Saved) -> Option<PanelSave<PanelKey>> {
        let windows = &self.windows;
        let names: Vec<String> = windows.iter().map(|tabs| window_key(tabs)).collect();
        let lookup = |name: &String| names.iter().position(|candidate| candidate == name);
        let rules = Rules::new(&self.config, windows);
        match saved.version {
            1 => {
                let side = |names: &[String]| -> Vec<PanelKey> {
                    names
                        .iter()
                        .filter_map(lookup)
                        .map(PanelKey::Side)
                        .collect()
                };
                let sizes = saved.v1_sizes(windows, self.config.screen_mode);
                let root = rules.apply_to_member(
                    tree(&self.config, windows, &sizes),
                    Some(saved.side_resized),
                )?;
                Some(unadapted(PanelSnapshot {
                    root: root.node().clone(),
                    minimized: side(&saved.collapsed),
                    closed: side(&saved.closed),
                    maximized: None,
                    focus: None,
                }))
            }
            2 => {
                // Indexes of the windows the layout was saved with, by name.
                let layout = saved.layout.as_ref()?;
                let from_saved = |value: &Value| {
                    let name = saved.windows.get(side_index(value)?)?;
                    let index = lookup(name).unwrap_or(usize::MAX - names.len());
                    Some(serde_json::json!({ "Side": index }))
                };
                let mut value = serde_json::to_value(unadapted(layout.clone())).ok()?;
                map_values(&mut value, &from_saved);
                if let Some(root) = value.get_mut("root") {
                    rules.apply(root, Some(saved.side_resized));
                }
                serde_json::from_value(value).ok()
            }
            VERSION => {
                // Windows no longer configured get keys the layout does not know, so loading
                // drops them.
                let unknown = RefCell::new(BTreeMap::<String, usize>::new());
                let mut save: PanelSave<PanelKey> = rekey(saved.panels.as_ref()?, |value| {
                    let name = value.as_object()?.get("Window")?.as_str()?.to_owned();
                    let index = lookup(&name).unwrap_or_else(|| {
                        let mut unknown = unknown.borrow_mut();
                        let next = windows.len() + unknown.len();
                        *unknown.entry(name).or_insert(next)
                    });
                    Some(serde_json::json!({ "Side": index }))
                })?;
                let mut root = serde_json::to_value(&save.snapshot.root).ok()?;
                rules.apply(&mut root, None);
                save.snapshot.root = serde_json::from_value(root).ok()?;
                Some(save)
            }
            _ => None,
        }
    }
}

/// What the panel layout depends on, captured from the application each update.
#[derive(Debug, Clone, Copy)]
pub struct PanelView {
    /// The panel with keyboard focus.
    pub focus: PanelKey,
    /// Screen mode.
    pub screen_mode: ScreenMode,
    /// Whether the command log is shown.
    pub command_log: bool,
    /// Main view sections shown (0 to 2).
    pub sections: usize,
}

/// Every panel of a layout with `windows`.
fn keys(windows: &[Vec<View>]) -> Vec<PanelKey> {
    (0..windows.len())
        .map(PanelKey::Side)
        .chain([PanelKey::Main(0), PanelKey::Main(1), PanelKey::Log])
        .collect()
}

/// What each panel allows: side windows minimize, maximize and close; the main view only
/// maximizes; the command log only closes, which the application does by hiding it. Every
/// panel moves. The status window is a summary row that never grows.
fn spec(key: PanelKey, windows: &[Vec<View>]) -> PanelSpec {
    let spec = PanelSpec::new().min(MIN_COLUMN, MIN_PANEL);
    match key {
        PanelKey::Side(index) if windows.get(index).is_some_and(|tabs| is_status(tabs)) => {
            spec.max_height(MIN_PANEL)
        }
        PanelKey::Side(_) => spec,
        PanelKey::Main(_) => spec.closable(false).minimizable(false),
        PanelKey::Log => spec
            .on_close(CloseBehavior::Request)
            .minimizable(false)
            .maximizable(false),
    }
}

fn is_status(tabs: &[View]) -> bool {
    tabs == [View::Status]
}

/// The configured layout, with its rules.
fn default_tree(config: &LayoutConfig, windows: &[Vec<View>]) -> Member<PanelKey> {
    let tree = tree(config, windows, &Sizes::new());
    Rules::new(config, windows)
        .apply_to_member(tree.clone(), None)
        .unwrap_or(tree)
}

/// The tree for `windows`: the side column beside the main column (the staged and unstaged
/// sections over the command log), with each member at its size in `sizes` (by the panels
/// under it) or its configured size. The rules ([`Rules`]) are applied separately.
fn tree(config: &LayoutConfig, windows: &[Vec<View>], sizes: &Sizes) -> Member<PanelKey> {
    let with_size = |member: Member<PanelKey>, keys: Vec<PanelKey>, default: Size| {
        member.size(sizes.get(&keys).copied().unwrap_or(default))
    };
    let side_keys: Vec<PanelKey> = (0..windows.len()).map(PanelKey::Side).collect();
    let side = column(windows.iter().enumerate().map(|(index, tabs)| {
        with_size(
            panel(PanelKey::Side(index)),
            vec![PanelKey::Side(index)],
            default_side_size(tabs),
        )
    }));
    let sections = row([PanelKey::Main(0), PanelKey::Main(1)]
        .map(|key| with_size(panel(key), vec![key], Size::weight(1))));
    let main_keys = vec![PanelKey::Main(0), PanelKey::Main(1)];
    let mut all_main = main_keys.clone();
    all_main.push(PanelKey::Log);
    let main = column([
        with_size(sections, main_keys, Size::weight(1)).fill(),
        with_size(
            panel(PanelKey::Log),
            vec![PanelKey::Log],
            Size::cells(config.command_log.height.max(MIN_PANEL)),
        ),
    ]);
    let side_width = side_width(config);
    let side_size = sizes
        .get(&side_keys)
        .copied()
        .unwrap_or_else(|| Size::weight(u32::from(side_width)));
    let main_size = sizes
        .get(&all_main)
        .copied()
        .unwrap_or_else(|| Size::weight(u32::from(100 - side_width)));
    row([
        side.size(side_size).stacked_size(side_size),
        main.size(main_size).stacked_size(main_size),
    ])
}

/// The side column's starting share of the width (percent). One width serves every screen
/// mode; it starts at the width configured for the starting mode.
fn side_width(config: &LayoutConfig) -> u16 {
    match config.screen_mode {
        ScreenMode::Half => config.half_side_panel_width,
        ScreenMode::Normal | ScreenMode::Full => config.side_panel_width,
    }
    .clamp(10, 90)
}

/// The configured rules of the layout's groups, applied to whichever groups hold them now:
///
/// * a side-by-side group splitting side windows from the main view stacks below
///   `portrait_below_width` columns (always or never, as `portrait` says);
/// * a side-by-side group of the two sections stacks when narrower than the main view's share
///   of `main_split_min_width` (always or never, as `main_split` says);
/// * a group of two or more side windows grows the focused one (`expand_focused`).
///
/// Every other group gets no rule.
struct Rules {
    portrait: Option<u16>,
    sections: Option<u16>,
    grow: Option<u32>,
    /// Each side window's default size.
    side_sizes: Vec<Size>,
}

impl Rules {
    fn new(config: &LayoutConfig, windows: &[Vec<View>]) -> Self {
        let main_share = u32::from(100 - side_width(config));
        Self {
            portrait: match config.portrait {
                Portrait::Auto => Some(config.portrait_below_width),
                Portrait::Always => Some(u16::MAX),
                Portrait::Never => None,
            },
            sections: match config.main_split {
                // The configured width is the terminal's; the sections share the main view's.
                MainSplit::Flexible => Some(
                    u16::try_from(u32::from(config.main_split_min_width) * main_share / 100)
                        .unwrap_or(u16::MAX),
                ),
                MainSplit::Stacked => Some(u16::MAX),
                MainSplit::SideBySide => None,
            },
            grow: config
                .expand_focused
                .then(|| u32::from(config.expanded_weight.max(1))),
            side_sizes: windows.iter().map(|tabs| default_side_size(tabs)).collect(),
        }
    }

    fn apply_to_member(
        &self,
        member: Member<PanelKey>,
        migrate: Option<bool>,
    ) -> Option<Member<PanelKey>> {
        let mut value = serde_json::to_value(member).ok()?;
        if let Some(node) = value.get_mut("node") {
            self.apply(node, migrate);
        }
        serde_json::from_value(value).ok()
    }

    /// Apply the rules to every group under `node` (a serialized [`Node`]).
    ///
    /// `migrate` is set for version 2 layouts, with whether the user had sized the side
    /// windows: their sections group may have been saved stacked, and their side sizes were
    /// focus expansion's unless the user sized them.
    fn apply(&self, node: &mut Value, migrate: Option<bool>) {
        let Some(group) = node.get_mut("Group").and_then(Value::as_object_mut) else {
            return;
        };
        let horizontal = serde_json::to_value(PanelGroupAxis::Horizontal).ok();
        let member_nodes: Vec<Node<PanelKey>> = group
            .get("members")
            .and_then(Value::as_array)
            .map(|members| {
                members
                    .iter()
                    .filter_map(|member| serde_json::from_value(member.get("node")?.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();
        let under: Vec<Vec<PanelKey>> = member_nodes.iter().map(panels_under).collect();
        let main_at = under
            .iter()
            .position(|keys| keys.contains(&PanelKey::Main(0)));
        let portrait = main_at.is_some_and(|main| {
            under.iter().enumerate().any(|(at, keys)| {
                at != main && keys.iter().any(|key| matches!(key, PanelKey::Side(_)))
            })
        });
        let is_panel = |key: PanelKey| {
            member_nodes
                .iter()
                .any(|node| matches!(node, Node::Panel(panel) if *panel == key))
        };
        let sections = is_panel(PanelKey::Main(0)) && is_panel(PanelKey::Main(1));
        let side_member = |node: &Node<PanelKey>| match node {
            Node::Panel(key) => matches!(key, PanelKey::Side(_)),
            Node::Stack(stack) => stack
                .tabs()
                .iter()
                .all(|key| matches!(key, PanelKey::Side(_))),
            Node::Group(_) => false,
        };
        let sides = member_nodes.iter().filter(|node| side_member(node)).count();
        if migrate.is_some()
            && sections
            && let Some(axis) = horizontal.clone()
        {
            group.insert("axis".into(), axis);
        }
        let is_horizontal = group.get("axis") == horizontal.as_ref();
        let stack_below = match (portrait, sections) {
            (true, _) if is_horizontal => self.portrait,
            (false, true) if is_horizontal => self.sections,
            _ => None,
        };
        let grow = (sides >= 2 && !portrait).then_some(self.grow).flatten();
        group.insert("stack_below".into(), serde_json::json!(stack_below));
        group.insert("grow_focused".into(), serde_json::json!(grow));
        if let Some(user_sized) = migrate
            && sides >= 2
        {
            if user_sized {
                group.insert("user_sized".into(), Value::Bool(true));
            } else if let Some(members) = group.get_mut("members").and_then(Value::as_array_mut) {
                // Focus expansion's sizes: back to the defaults.
                for (member, node) in members.iter_mut().zip(&member_nodes) {
                    if let Node::Panel(PanelKey::Side(index)) = node
                        && let Some(size) = self.side_sizes.get(*index)
                        && let Ok(size) = serde_json::to_value(size)
                    {
                        member["size"] = size;
                    }
                }
            }
        }
        if let Some(members) = group.get_mut("members").and_then(Value::as_array_mut) {
            for member in members {
                if let Some(node) = member.get_mut("node") {
                    self.apply(node, migrate);
                }
            }
        }
    }
}

/// A save of `snapshot` without adaptive rules' state.
const fn unadapted(snapshot: PanelSnapshot<PanelKey>) -> PanelSave<PanelKey> {
    PanelSave {
        snapshot,
        spot_sizes: Vec::new(),
        kept_shown: Vec::new(),
        relocation_suspended: Vec::new(),
    }
}

/// The index of a serialized `PanelKey::Side`.
fn side_index(value: &Value) -> Option<usize> {
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    usize::try_from(object.get("Side")?.as_u64()?).ok()
}

/// Replace every value `map` maps, outermost first.
fn map_values(value: &mut Value, map: &impl Fn(&Value) -> Option<Value>) {
    if let Some(mapped) = map(value) {
        *value = mapped;
        return;
    }
    match value {
        Value::Array(items) => items.iter_mut().for_each(|item| map_values(item, map)),
        Value::Object(fields) => fields.values_mut().for_each(|item| map_values(item, map)),
        _ => {}
    }
}

/// `from` with its panel keys mapped by `map` (on their serialized form).
fn rekey<A: Serialize, B: DeserializeOwned>(
    from: &A,
    map: impl Fn(&Value) -> Option<Value>,
) -> Option<B> {
    let mut value = serde_json::to_value(from).ok()?;
    map_values(&mut value, &map);
    serde_json::from_value(value).ok()
}

fn panels_under(node: &Node<PanelKey>) -> Vec<PanelKey> {
    match node {
        Node::Panel(key) => vec![*key],
        Node::Stack(stack) => stack.tabs().to_vec(),
        Node::Group(group) => group
            .members()
            .iter()
            .flat_map(|member| panels_under(member.node()))
            .collect(),
    }
}

/// The status window is a fixed summary row; the others share the height.
fn default_side_size(tabs: &[View]) -> Size {
    if is_status(tabs) {
        Size::cells(MIN_PANEL)
    } else {
        Size::weight(1)
    }
}

/// How the layout is drawn in `theme`: borders and titles like the other panes, the window
/// controls as plain title-row glyphs, and the dividers lit while hovered or dragged.
#[must_use]
pub fn chrome(theme: &GitTheme) -> PanelChrome {
    PanelChrome {
        pane: PaneStyles {
            background: None,
            border: theme.border,
            focused_border: theme.border_focused,
            title: theme.title,
            focused_title: theme.title_focused,
        },
        glyphs: WindowGlyphs {
            minimize: "▾",
            restore_minimized: "▸",
            maximize: "□",
            restore_maximized: "□",
            close: "✕",
            // Plain glyphs on the border, as the other panes' title actions.
            cap_start: "",
            cap_end: "",
        },
        control: theme.muted,
        control_hover: theme.text,
        close_hover: theme.error,
        divider: Style::new(),
        divider_hover: theme.border_focused,
        divider_active: theme.border_focused.add_modifier(Modifier::BOLD),
        minimized_name: theme.muted,
        ..PanelChrome::default()
    }
}

/// Stable name of a side window in saved layouts: its tabs, in order.
#[must_use]
pub fn window_key(tabs: &[View]) -> String {
    tabs.iter()
        .map(|view| crate::layout::view_name(*view))
        .collect::<Vec<_>>()
        .join("+")
}

fn window_named(windows: &[Vec<View>], name: &str) -> Option<usize> {
    windows.iter().position(|tabs| {
        tabs.iter()
            .any(|view| crate::layout::view_name(*view).eq_ignore_ascii_case(name.trim()))
    })
}

/// Where layouts are saved: `$XDG_STATE_HOME/bcode-git/layouts`, else
/// `~/.local/state/bcode-git/layouts`.
#[must_use]
pub fn default_store_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("state"))
        })?;
    Some(base.join("bcode-git").join("layouts"))
}

/// The saved-layout file for a launch directory inside `dir`.
#[must_use]
pub fn store_file(dir: &Path, cwd: &Path) -> PathBuf {
    dir.join(format!(
        "{:016x}.toml",
        fnv1a(cwd.to_string_lossy().as_bytes())
    ))
}

/// Stable 64-bit FNV-1a, so file names survive toolchain changes.
pub(crate) fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn load(path: &Path) -> Option<Saved> {
    let text = std::fs::read_to_string(path).ok()?;
    toml::from_str::<Saved>(&text)
        .ok()
        .filter(|saved| matches!(saved.version, 1 | 2 | VERSION))
}

/// The saved layout of one launch directory.
///
/// Version 3 keeps the layout ([`PanelSave`]) with side windows named by their tabs.
/// Version 2 kept a layout snapshot keyed by window index, with the windows it was saved for
/// and the windows the user collapsed and closed, by name. Version 1 kept each group's sizes;
/// it is read into the configured tree.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    version: u32,
    /// Version 2: the side windows the snapshot's indexes refer to, by name.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    windows: Vec<String>,
    /// Versions 1 and 2: whether the user sized the side windows.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    side_resized: bool,
    /// Versions 1 and 2: the windows the user collapsed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    collapsed: Vec<String>,
    /// Versions 1 and 2: the closed windows.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    closed: Vec<String>,
    /// Version 1: the side column and main column sizes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    root: Vec<SavedSize>,
    /// Version 1: half screen mode's former separate width.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    root_half: Vec<SavedSize>,
    /// Version 1: each side window's size, by name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    side: BTreeMap<String, SavedSize>,
    /// Version 1: the staged and unstaged sections' sizes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sections: Vec<SavedSize>,
    /// Version 1: the command log's size.
    #[serde(skip_serializing_if = "Option::is_none")]
    command_log: Option<SavedSize>,
    session: crate::session::Session,
    /// Version 2: the layout.
    #[serde(skip_serializing_if = "Option::is_none")]
    layout: Option<PanelSnapshot<PanelKey>>,
    /// Version 3: the layout.
    #[serde(skip_serializing_if = "Option::is_none")]
    panels: Option<PanelSave<SavedPanel>>,
}

impl Saved {
    /// The sizes a version 1 file kept, by member.
    fn v1_sizes(&self, windows: &[Vec<View>], configured_mode: ScreenMode) -> Sizes {
        let mut sizes = Sizes::new();
        // Layouts saved while half screen mode had its own width keep the width of the mode
        // the session was in (or, for saves without a session, the configured starting mode).
        let half = self.session.screen_mode.unwrap_or(configured_mode) == ScreenMode::Half;
        let root = if self.root_half.len() == 2 && half {
            &self.root_half
        } else {
            &self.root
        };
        let side_keys: Vec<PanelKey> = (0..windows.len()).map(PanelKey::Side).collect();
        let main_keys = vec![PanelKey::Main(0), PanelKey::Main(1), PanelKey::Log];
        if let [side, main] = root.as_slice() {
            sizes.insert(side_keys, Size::from(*side));
            sizes.insert(main_keys, Size::from(*main));
        }
        for (name, size) in &self.side {
            if let Some(index) = windows.iter().position(|tabs| window_key(tabs) == *name) {
                sizes.insert(vec![PanelKey::Side(index)], Size::from(*size));
            }
        }
        if let [first, second] = self.sections.as_slice() {
            sizes.insert(vec![PanelKey::Main(0)], Size::from(*first));
            sizes.insert(vec![PanelKey::Main(1)], Size::from(*second));
        }
        if let Some(size) = self.command_log {
            sizes.insert(vec![PanelKey::Log], Size::from(size));
        }
        sizes
    }
}

/// A version 1 size.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum SavedSize {
    Fixed(u16),
    Flex(u16),
}

impl From<SavedSize> for Size {
    fn from(size: SavedSize) -> Self {
        match size {
            SavedSize::Fixed(cells) => Self::cells(cells),
            SavedSize::Flex(weight) => Self::weight(u32::from(weight.max(1))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_tui::geometry::Rect;
    use bmux_tui_components::panel_layout::Target;

    fn windows() -> Vec<Vec<View>> {
        vec![
            vec![View::Status],
            vec![View::Files, View::Worktrees],
            vec![View::Commits],
        ]
    }

    fn view(screen_mode: ScreenMode, focus: PanelKey) -> PanelView {
        PanelView {
            focus,
            screen_mode,
            command_log: true,
            sections: 2,
        }
    }

    /// The size of every member under `node`, named by the panels under it.
    fn sizes_of(node: &Node<PanelKey>) -> Sizes {
        let mut sizes = Sizes::new();
        if let Node::Group(group) = node {
            for member in group.members() {
                sizes.insert(panels_under(member.node()), member.requested());
                sizes.extend(sizes_of(member.node()));
            }
        }
        sizes
    }

    fn sizes(panels: &Panels) -> Sizes {
        sizes_of(panels.layout.borrow().root())
    }

    /// Whether the outermost group is stacked at `width` columns.
    fn stacked_at(panels: &Panels, width: u16) -> bool {
        let arrangement = panels.layout.borrow().arrange(Rect::new(0, 0, width, 40));
        arrangement
            .groups
            .first()
            .is_some_and(|group| group.stacked)
    }

    #[test]
    fn version_1_files_load_into_the_layout_with_their_sizes_and_windows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.toml");
        std::fs::write(
            &path,
            r#"
version = 1
root = [{ flex = 40 }, { flex = 60 }]
side_resized = true
collapsed = ["commits"]
closed = ["files+worktrees"]
sections = [{ fixed = 7 }, { flex = 1 }]
command_log = { fixed = 5 }

[side]
"files+worktrees" = { flex = 2 }
"#,
        )
        .unwrap();
        let panels = Panels::new(&LayoutConfig::default(), &windows(), Some(path));
        assert!(panels.is_minimized(2));
        assert!(panels.is_closed(1));
        let sizes = sizes(&panels);
        assert_eq!(
            sizes.get(&vec![
                PanelKey::Side(0),
                PanelKey::Side(1),
                PanelKey::Side(2)
            ]),
            Some(&Size::weight(40))
        );
        assert_eq!(sizes.get(&vec![PanelKey::Side(1)]), Some(&Size::weight(2)));
        assert_eq!(sizes.get(&vec![PanelKey::Main(0)]), Some(&Size::cells(7)));
        assert_eq!(sizes.get(&vec![PanelKey::Log]), Some(&Size::cells(5)));
    }

    /// A version 2 file as that version wrote it: the snapshot keyed by window index, with
    /// focus expansion's weight on the focused window and every inner group kept apart.
    fn version_2(side_resized: bool) -> String {
        let side = column([
            panel(PanelKey::Side(0)).size(Size::cells(3)),
            panel(PanelKey::Side(1)).size(Size::weight(3)),
            panel(PanelKey::Side(2)).size(Size::weight(1)),
        ])
        .stack_below(0);
        // Saved while narrow: the sections stacked.
        let sections = column([panel(PanelKey::Main(0)), panel(PanelKey::Main(1))]).stack_below(0);
        let main =
            column([sections.fill(), panel(PanelKey::Log).size(Size::cells(6))]).stack_below(0);
        let root = row([side.size(Size::weight(40)), main.size(Size::weight(60))]).stack_below(84);
        let snapshot = PanelSnapshot {
            root: root.node().clone(),
            minimized: vec![PanelKey::Side(2)],
            closed: vec![],
            maximized: None,
            focus: Some(PanelKey::Side(1)),
        };
        let saved = Saved {
            version: 2,
            windows: windows().iter().map(|tabs| window_key(tabs)).collect(),
            side_resized,
            collapsed: vec!["commits".into()],
            layout: Some(snapshot),
            ..Saved::default()
        };
        toml::to_string(&saved).unwrap()
    }

    #[test]
    fn version_2_files_load_by_window_name_even_when_windows_moved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.toml");
        std::fs::write(&path, version_2(true)).unwrap();
        // Commits now comes first, and files is gone.
        let windows = vec![
            vec![View::Commits],
            vec![View::Status],
            vec![View::Branches],
        ];
        let panels = Panels::new(&LayoutConfig::default(), &windows, Some(path));
        assert!(panels.is_minimized(0), "commits stays collapsed");
        assert!(!panels.is_minimized(1));
        let sizes = sizes(&panels);
        assert_eq!(sizes.get(&vec![PanelKey::Log]), Some(&Size::cells(6)));
        // The sections are side by side again, stacking only by the rule.
        assert!(sizes.contains_key(&vec![PanelKey::Main(0), PanelKey::Main(1)]));
        assert!(panels.layout.borrow().contains(&PanelKey::Side(2)));
        assert!(stacked_at(&panels, 80));
        assert!(!stacked_at(&panels, 120));
    }

    #[test]
    fn version_2_expansion_sizes_are_dropped_unless_the_user_sized_the_windows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.toml");
        std::fs::write(&path, version_2(false)).unwrap();
        let panels = Panels::new(&LayoutConfig::default(), &windows(), Some(path.clone()));
        assert_eq!(
            sizes(&panels).get(&vec![PanelKey::Side(1)]),
            Some(&Size::weight(1))
        );
        std::fs::write(&path, version_2(true)).unwrap();
        let panels = Panels::new(&LayoutConfig::default(), &windows(), Some(path));
        assert_eq!(
            sizes(&panels).get(&vec![PanelKey::Side(1)]),
            Some(&Size::weight(3))
        );
    }

    #[test]
    fn saved_layouts_round_trip_arrangement_without_the_screen_modes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.toml");
        let mut panels = Panels::new(&LayoutConfig::default(), &windows(), Some(path.clone()));
        {
            let mut layout = panels.layout.borrow_mut();
            layout.set_minimized(&PanelKey::Side(0), true).unwrap();
            layout.set_size(&PanelKey::Log, Size::cells(9)).unwrap();
            // Commits stacked behind files, and the log docked beside the sections.
            layout
                .move_panel(&PanelKey::Side(2), &Target::Stack(PanelKey::Side(1)))
                .unwrap();
        }
        panels.sync(&view(ScreenMode::Half, PanelKey::Side(1)));
        panels.save(&crate::session::Session::default());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("version = 3"), "{text}");
        assert!(text.contains("files+worktrees"), "{text}");

        let restored = Panels::new(&LayoutConfig::default(), &windows(), Some(path.clone()));
        assert!(restored.is_minimized(0));
        assert_eq!(restored.layout.borrow().mode(), PanelMode::Normal);
        assert_eq!(
            restored.layout.borrow().stack_of(&PanelKey::Side(2)),
            vec![PanelKey::Side(1), PanelKey::Side(2)]
        );
        assert_eq!(
            sizes(&restored).get(&vec![PanelKey::Log]),
            Some(&Size::cells(9))
        );

        // Configured differently since: windows match by name, a removed one is dropped and a
        // new one placed like the configured layout places it.
        let reordered = vec![
            vec![View::Commits],
            vec![View::Branches],
            vec![View::Files, View::Worktrees],
        ];
        let restored = Panels::new(&LayoutConfig::default(), &reordered, Some(path));
        let layout = restored.layout.borrow();
        assert_eq!(
            layout.stack_of(&PanelKey::Side(0)),
            vec![PanelKey::Side(2), PanelKey::Side(0)]
        );
        assert!(layout.contains(&PanelKey::Side(1)));
        assert_eq!(layout.keys().len(), 6);
    }

    #[test]
    fn half_mode_collapses_the_focused_windows_neighbours_without_minimizing_them() {
        let mut panels = Panels::new(&LayoutConfig::default(), &windows(), None);
        panels.sync(&view(ScreenMode::Half, PanelKey::Side(1)));
        panels
            .layout
            .borrow_mut()
            .arrange_in(Rect::new(0, 0, 120, 40));
        assert!(panels.is_collapsed(2));
        assert!(!panels.is_minimized(2));
        assert!(!panels.is_collapsed(1));
        panels.sync(&view(ScreenMode::Full, PanelKey::Side(1)));
        assert_eq!(panels.layout.borrow().mode(), PanelMode::Zoom);
        assert_eq!(panels.layout.borrow().maximized(), None);
    }

    #[test]
    fn configuration_rules_apply_to_remembered_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.toml");
        let mut panels = Panels::new(&LayoutConfig::default(), &windows(), Some(path.clone()));
        panels
            .layout
            .borrow_mut()
            .move_panel(&PanelKey::Side(2), &Target::Swap(PanelKey::Side(1)))
            .unwrap();
        panels.save(&crate::session::Session::default());
        assert!(stacked_at(&panels, 80));
        let config = LayoutConfig {
            portrait: Portrait::Never,
            ..LayoutConfig::default()
        };
        let restored = Panels::new(&config, &windows(), Some(path));
        assert!(!stacked_at(&restored, 80));
    }
}
