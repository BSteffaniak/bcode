//! Resizable, collapsible and closable panels, remembered per launch directory.
//!
//! The screen is a BMUX [`PanelLayout`]: the side column (the side windows, top to bottom)
//! beside the main column (the main content over the command log), where the main content may
//! split into staged and unstaged sections. The layout owns sizes, closed windows, focus and the
//! maximized panel; [`crate::view`] draws it with BMUX's `PanelLayoutComponent`, which also
//! drags dividers and runs the title-row controls. What stays the application's:
//!
//! * **Screen modes.** Half mode collapses (or hides) every side window but the focused one,
//!   and full mode maximizes the focused panel. The windows the user collapsed are kept apart
//!   ([`Panels::collapsed`]) so a mode's collapses are never saved as the user's.
//! * **Arrangement.** The side column stacks above the main column below
//!   `portrait_below_width` columns (a stacked row), and the sections sit side by side or
//!   stacked by the terminal's width ([`PanelView::beside`]); a change rebuilds the tree with
//!   the sizes it had.
//! * **Focus expansion.** Until the user sizes the side windows, the focused one takes
//!   `expanded_weight` shares of the column.
//! * **Saving.** The layout snapshot, the collapsed windows and the session are saved for the
//!   directory the client was started in. Version 1 files (sizes per group) still load.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use bmux_tui::style::{Modifier, Style};
use bmux_tui_components::pane::PaneStyles;
use bmux_tui_components::panel_chrome::WindowGlyphs;
use bmux_tui_components::panel_layout::{
    CloseBehavior, Member, Node, PanelChrome, PanelLayout, PanelLayoutOptions, PanelSnapshot,
    PanelSpec, Size, column, panel, row,
};
use serde::{Deserialize, Serialize};

use crate::app::View;
use crate::config::{CollapsedWindows, LayoutConfig, Portrait, ScreenMode};
use crate::theme::GitTheme;

/// Layout id of the panel layout; panes are `panels.<key>` (for example `panels.pane-2`).
pub const ID: &str = "panels";

/// Smallest bordered panel: two border rows around one content row.
const MIN_PANEL: u16 = 3;
/// Smallest column width either side of the root divider.
const MIN_COLUMN: u16 = 12;
/// Version of the saved layout files written now.
const VERSION: u32 = 2;

/// A panel of the screen.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PanelKey {
    /// A side window, by its index in the layout.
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
    /// Side windows (by layout index) the user collapsed.
    pub collapsed: BTreeSet<usize>,
    /// Whether the user resized the side windows (turning off focus expansion).
    pub side_resized: bool,
    /// Side window sizes focus expansion gave, to tell the user's resizes from them.
    expanded: BTreeMap<usize, Size>,
    /// Whether the sections are side by side in the tree.
    beside: bool,
    /// The configuration the tree is built from.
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

/// Sizes of tree members, each named by the panels under it.
type Sizes = BTreeMap<Vec<PanelKey>, Size>;

impl Panels {
    /// Build the configured layout, then apply what was saved for this directory.
    #[must_use]
    pub fn new(config: &LayoutConfig, windows: &[Vec<View>], store: Option<PathBuf>) -> Self {
        let beside = true;
        // Side by side, dividers cover the right pane's left border: the left pane's right
        // border holds its scrollbar. Stacked, they cover the upper pane's bottom border: the
        // lower pane's top border holds its title and controls.
        let mut layout = PanelLayout::new(tree(config, windows, beside, &Sizes::new()));
        layout.set_options(PanelLayoutOptions {
            side_by_side_overlay: Some((0, 1)),
            ..PanelLayoutOptions::default()
        });
        for key in keys(windows) {
            layout = layout.with_spec(&key, spec(key));
        }
        let mut panels = Self {
            layout: RefCell::new(layout),
            collapsed: BTreeSet::new(),
            side_resized: false,
            expanded: BTreeMap::new(),
            beside,
            config: config.clone(),
            windows: windows.to_vec(),
            store,
            restored: None,
            last_written: None,
        };
        for name in &config.collapsed {
            if let Some(index) = window_named(windows, name) {
                panels.collapsed.insert(index);
            }
        }
        if let Some(saved) = panels.store.as_deref().and_then(load) {
            panels.restore(saved);
        }
        let _ = panels.layout.borrow_mut().drain_events();
        panels
    }

    /// Bring the layout in line with the windows, focus, screen mode and command log.
    pub fn sync(&mut self, view: &PanelView) {
        if view.beside != self.beside {
            self.rebuild(view.beside);
        }
        let half = view.screen_mode == ScreenMode::Half;
        let hidden_in_half = half && self.config.collapsed_windows == CollapsedWindows::Hidden;
        let mut layout = self.layout.borrow_mut();
        for index in 0..self.windows.len() {
            let key = PanelKey::Side(index);
            let focused = view.focused == Some(index);
            layout.set_present(&key, !hidden_in_half || focused);
            let minimized = self.collapsed.contains(&index) || (half && !focused);
            if layout.is_minimized(&key) != minimized {
                let _ = layout.set_minimized(&key, minimized);
            }
        }
        // The last open side window stays open.
        let open: Vec<usize> = (0..self.windows.len())
            .filter(|index| !layout.is_closed(&PanelKey::Side(*index)))
            .collect();
        for index in 0..self.windows.len() {
            let key = PanelKey::Side(index);
            let closable = open != [index];
            if layout.spec(&key).closable != closable {
                layout.set_spec(&key, spec(key).closable(closable));
            }
        }
        layout.set_present(&PanelKey::Main(1), view.sections > 1);
        layout.set_present(&PanelKey::Log, view.command_log);
        // Focus expansion until the user sizes the windows themselves.
        if self.config.expand_focused && !self.side_resized {
            self.expanded.clear();
            for (index, tabs) in self.windows.iter().enumerate() {
                if tabs.as_slice() == [View::Status] {
                    continue;
                }
                let weight = if view.focused == Some(index) {
                    self.config.expanded_weight.max(1)
                } else {
                    1
                };
                let size = Size::weight(u32::from(weight));
                let _ = layout.set_size(&PanelKey::Side(index), size);
                self.expanded.insert(index, size);
            }
        }
        let maximized = (view.screen_mode == ScreenMode::Full).then_some(view.focus);
        if layout.maximized().copied() != maximized {
            let _ = layout.set_maximized(maximized.as_ref());
        }
        let _ = layout.focus(&view.focus);
        // The application's own changes are not reported back to it.
        let _ = layout.drain_events();
    }

    /// Note that the user resized panels: once the side windows differ from what focus
    /// expansion gave them, it stops.
    pub fn resized(&mut self) {
        if self.side_resized || self.expanded.is_empty() {
            return;
        }
        let sizes = sizes_of(&self.layout.borrow().snapshot().root);
        self.side_resized = self
            .expanded
            .iter()
            .any(|(index, size)| sizes.get(&vec![PanelKey::Side(*index)]) != Some(size));
    }

    /// Whether a side window is shown collapsed (by the user or by half screen mode).
    #[must_use]
    pub fn is_collapsed(&self, index: usize) -> bool {
        self.layout.borrow().is_minimized(&PanelKey::Side(index))
    }

    /// Whether a side window is closed.
    #[must_use]
    pub fn is_closed(&self, index: usize) -> bool {
        self.layout.borrow().is_closed(&PanelKey::Side(index))
    }

    /// Closed side windows, in layout order.
    #[must_use]
    pub fn closed(&self) -> Vec<usize> {
        let layout = self.layout.borrow();
        (0..self.windows.len())
            .filter(|index| layout.is_closed(&PanelKey::Side(*index)))
            .collect()
    }

    /// Forget saved and changed sizes, collapsed and closed windows.
    pub fn reset(&mut self) {
        let store = self.store.take();
        if let Some(path) = &store {
            let _ = std::fs::remove_file(path);
        }
        *self = Self::new(&self.config.clone(), &self.windows.clone(), None);
        self.store = store;
    }

    /// Rebuild the tree with the sections side by side or not, keeping every size and the
    /// window state.
    fn rebuild(&mut self, beside: bool) {
        self.beside = beside;
        let mut layout = self.layout.borrow_mut();
        let snapshot = layout.snapshot();
        let sizes = sizes_of(&snapshot.root);
        layout.set_default(tree(&self.config, &self.windows, beside, &Sizes::new()));
        let root = tree(&self.config, &self.windows, beside, &sizes);
        layout.restore(PanelSnapshot {
            root: root.node().clone(),
            ..snapshot
        });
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
        let name = |index: &usize| window_key(&self.windows[*index]);
        let mut layout = self.layout.borrow().snapshot();
        // Screen modes are the session's: their collapses and maximized panel are not saved.
        layout.minimized = self
            .collapsed
            .iter()
            .map(|index| PanelKey::Side(*index))
            .collect();
        layout.maximized = None;
        let saved = Saved {
            version: VERSION,
            windows: self.windows.iter().map(|tabs| window_key(tabs)).collect(),
            closed: self.closed().iter().map(name).collect(),
            collapsed: self.collapsed.iter().map(name).collect(),
            layout: Some(layout),
            side_resized: self.side_resized,
            session: session.clone(),
            ..Saved::default()
        };
        toml::to_string(&saved).ok()
    }

    fn restore(&mut self, saved: Saved) {
        self.restored = Some(saved.session.clone());
        let windows = &self.windows;
        let lookup =
            |name: &String| (0..windows.len()).find(|index| window_key(&windows[*index]) == *name);
        self.side_resized = saved.side_resized;
        self.collapsed = saved.collapsed.iter().filter_map(lookup).collect();
        let mut closed: Vec<PanelKey> = saved
            .closed
            .iter()
            .filter_map(lookup)
            .map(PanelKey::Side)
            .collect();
        // Never restore a layout with every side window closed.
        if closed.len() >= windows.len() {
            closed.clear();
        }
        let names: Vec<String> = windows.iter().map(|tabs| window_key(tabs)).collect();
        let sizes = if saved.version == 1 {
            saved.v1_sizes(windows, self.config.screen_mode)
        } else {
            Sizes::new()
        };
        let root = match saved.layout {
            Some(layout) if saved.version == VERSION && saved.windows == names => layout.root,
            // Version 1, or windows configured differently since: the configured tree.
            _ => tree(&self.config, windows, self.beside, &sizes)
                .node()
                .clone(),
        };
        self.layout.borrow_mut().restore(PanelSnapshot {
            root,
            minimized: self
                .collapsed
                .iter()
                .map(|index| PanelKey::Side(*index))
                .collect(),
            closed,
            maximized: None,
            focus: None,
        });
    }
}

/// What the panel layout depends on, captured from the application each update.
#[derive(Debug, Clone, Copy)]
pub struct PanelView {
    /// Focused (or last focused) side window.
    pub focused: Option<usize>,
    /// The panel with keyboard focus.
    pub focus: PanelKey,
    /// Screen mode.
    pub screen_mode: ScreenMode,
    /// Whether the command log is shown.
    pub command_log: bool,
    /// Main view sections shown (0 to 2).
    pub sections: usize,
    /// Whether the sections sit side by side.
    pub beside: bool,
}

/// Every panel of a layout with `windows`.
fn keys(windows: &[Vec<View>]) -> Vec<PanelKey> {
    (0..windows.len())
        .map(PanelKey::Side)
        .chain([PanelKey::Main(0), PanelKey::Main(1), PanelKey::Log])
        .collect()
}

/// What each panel allows: side windows minimize, maximize and close; the main view only
/// maximizes; the command log only closes, which the application does by hiding it.
fn spec(key: PanelKey) -> PanelSpec {
    let spec = PanelSpec::new().min(MIN_COLUMN, MIN_PANEL).movable(false);
    match key {
        PanelKey::Side(_) => spec,
        PanelKey::Main(_) => spec.closable(false).minimizable(false),
        PanelKey::Log => spec
            .on_close(CloseBehavior::Request)
            .minimizable(false)
            .maximizable(false),
    }
}

/// The tree for `windows`: the side column beside (or, narrow, above) the main column, with
/// each member at its size in `sizes` (by the panels under it) or its configured size.
///
/// Inner groups are kept apart from a parent running the same way (`stack_below(0)` never
/// stacks, and a group with it is never merged into its parent), so the tree keeps this shape
/// and its sizes can be read back by member.
fn tree(
    config: &LayoutConfig,
    windows: &[Vec<View>],
    beside: bool,
    sizes: &Sizes,
) -> Member<PanelKey> {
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
    }))
    .stack_below(0);
    let sections = [PanelKey::Main(0), PanelKey::Main(1)]
        .map(|key| with_size(panel(key), vec![key], Size::weight(1)));
    let sections = if beside {
        row(sections)
    } else {
        column(sections).stack_below(0)
    };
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
    ])
    .stack_below(0);
    // One width serves every screen mode; it starts at the width configured for the
    // starting mode.
    let side_width = match config.screen_mode {
        ScreenMode::Half => config.half_side_panel_width,
        ScreenMode::Normal | ScreenMode::Full => config.side_panel_width,
    }
    .clamp(10, 90);
    let side_size = sizes
        .get(&side_keys)
        .copied()
        .unwrap_or_else(|| Size::weight(u32::from(side_width)));
    let main_size = sizes
        .get(&all_main)
        .copied()
        .unwrap_or_else(|| Size::weight(u32::from(100 - side_width)));
    let members = [
        side.size(side_size).stacked_size(side_size),
        main.size(main_size).stacked_size(main_size),
    ];
    match config.portrait {
        Portrait::Auto => row(members).stack_below(config.portrait_below_width),
        Portrait::Always => column(members),
        Portrait::Never => row(members),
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
    if tabs == [View::Status] {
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
        .filter(|saved| matches!(saved.version, 1 | VERSION))
}

/// The saved layout of one launch directory.
///
/// Version 2 keeps the layout snapshot (with the side windows it was saved for) and the
/// windows the user collapsed and closed, by name. Version 1 kept each group's sizes; it is
/// read into the same tree.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    version: u32,
    /// The side windows the snapshot's indexes refer to, by name (version 2).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    windows: Vec<String>,
    side_resized: bool,
    collapsed: Vec<String>,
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
    /// The layout (version 2).
    #[serde(skip_serializing_if = "Option::is_none")]
    layout: Option<PanelSnapshot<PanelKey>>,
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

    fn windows() -> Vec<Vec<View>> {
        vec![
            vec![View::Status],
            vec![View::Files, View::Worktrees],
            vec![View::Commits],
        ]
    }

    fn view(screen_mode: ScreenMode, beside: bool) -> PanelView {
        PanelView {
            focused: Some(1),
            focus: PanelKey::Side(1),
            screen_mode,
            command_log: true,
            sections: 2,
            beside,
        }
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
        assert!(panels.side_resized);
        assert_eq!(panels.collapsed, BTreeSet::from([2]));
        assert!(panels.is_closed(1));
        let sizes = sizes_of(&panels.layout.borrow().snapshot().root);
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

    #[test]
    fn saved_layouts_round_trip_without_the_screen_modes_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.toml");
        let mut panels = Panels::new(&LayoutConfig::default(), &windows(), Some(path.clone()));
        panels.collapsed.insert(2);
        panels.sync(&view(ScreenMode::Half, false));
        // Half mode collapses the status window too; only the user's collapse is saved.
        assert!(panels.is_collapsed(0));
        panels
            .layout
            .borrow_mut()
            .set_size(&PanelKey::Log, Size::cells(9))
            .unwrap();
        panels.save(&crate::session::Session::default());
        let restored = Panels::new(&LayoutConfig::default(), &windows(), Some(path));
        assert_eq!(restored.collapsed, BTreeSet::from([2]));
        assert!(!restored.is_collapsed(0));
        assert!(restored.is_collapsed(2));
        let sizes = sizes_of(&restored.layout.borrow().snapshot().root);
        assert_eq!(sizes.get(&vec![PanelKey::Log]), Some(&Size::cells(9)));
    }

    #[test]
    fn the_sections_rebuild_beside_or_stacked_keeping_sizes() {
        let mut panels = Panels::new(&LayoutConfig::default(), &windows(), None);
        panels.sync(&view(ScreenMode::Normal, true));
        panels
            .layout
            .borrow_mut()
            .set_size(&PanelKey::Main(0), Size::weight(3))
            .unwrap();
        panels.sync(&view(ScreenMode::Normal, false));
        let snapshot = panels.layout.borrow().snapshot();
        assert_eq!(
            sizes_of(&snapshot.root).get(&vec![PanelKey::Main(0)]),
            Some(&Size::weight(3))
        );
    }
}
