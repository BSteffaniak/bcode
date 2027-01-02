//! Host-shell chrome rendering: header, status row, composer, child monitor and the frame
//! layout the transcript engine paints its region into.

use std::cell::{Cell, RefCell};

#[cfg(test)]
mod chrome_effects_tests;
#[cfg(test)]
mod screen_chrome_tests;

thread_local! {
    static CHROME_THEME: Cell<Option<super::theme::PresentedTheme>> = const { Cell::new(None) };
    static FOCUS_PHASE: Cell<u16> = const { Cell::new(0) };
    static FOCUS_GRADIENT_PAINTED: Cell<bool> = const { Cell::new(false) };
}

/// Synchronize the presented theme that dialog, component and composer chrome paint with.
pub fn set_chrome_theme(theme: &super::theme::PresentedTheme) {
    CHROME_THEME.with(|state| state.set(Some(*theme)));
}

/// Border glyphs and focus effects from the active theme, for bordered BMUX components.
#[must_use]
pub fn component_chrome() -> bmux_tui_components::theme::ComponentChrome {
    with_focus_phase(semantic_state_theme().component_theme().chrome)
}

/// Border glyphs and focus effects from the active theme, for dialogs and modals.
#[must_use]
pub fn dialog_chrome() -> bmux_tui_components::theme::ComponentChrome {
    with_focus_phase(semantic_state_theme().dialog_chrome)
}

/// Synchronize the focus gradient phase that bordered components paint with.
pub fn set_focus_phase(phase: u16) {
    FOCUS_PHASE.with(|state| state.set(phase));
}

/// Start a frame: synchronize the focus `phase` for every painter (including
/// foregrounds that own the whole canvas) and, on a `full` repaint, forget
/// whether a focus gradient was painted, since everything visible repaints.
/// Partial frames keep the previous answer because their overlays stay on
/// screen unrepainted.
pub fn begin_focus_frame(phase: u16, full: bool) {
    set_focus_phase(phase);
    if full {
        FOCUS_GRADIENT_PAINTED.with(|state| state.set(false));
    }
}

/// Whether chrome carrying a focus gradient was requested since the last
/// full frame, i.e. whether a sweeping focus border can be on screen.
#[must_use]
pub fn focus_gradient_painted() -> bool {
    FOCUS_GRADIENT_PAINTED.with(Cell::get)
}

/// `chrome` with its focus gradient shifted to the synchronized sweep phase.
fn with_focus_phase(
    mut chrome: bmux_tui_components::theme::ComponentChrome,
) -> bmux_tui_components::theme::ComponentChrome {
    if chrome.focus_gradient.is_some() {
        FOCUS_GRADIENT_PAINTED.with(|state| state.set(true));
    }
    let phase = FOCUS_PHASE.with(Cell::get);
    if phase != 0 {
        chrome.focus_gradient = chrome
            .focus_gradient
            .map(|gradient| gradient.with_phase(phase));
    }
    chrome
}

pub fn semantic_state_theme() -> super::theme::PresentedTheme {
    CHROME_THEME.with(|state| {
        state.get().unwrap_or_else(|| {
            let initial = super::theme::resolve_initial_theme();
            initial.presented(initial.accent)
        })
    })
}

/// Build renderer-owned plugin presentation from the active app theme.
#[must_use]
pub fn plugin_theme_for_app(app: &BmuxApp) -> bcode_plugin_sdk::tui::PluginTuiTheme {
    plugin_theme(&app.presented_theme(), app.tui_config())
}

/// What plugins get of `theme` under `config`.
pub fn plugin_theme(
    theme: &super::theme::PresentedTheme,
    config: &bcode_config::TuiConfig,
) -> bcode_plugin_sdk::tui::PluginTuiTheme {
    let mut theme = plugin_tui_theme(theme);
    // `[tui.theme] terminal_palette = "terminal"` keeps the terminal's own ANSI colors.
    if config.theme.terminal_palette == bcode_config::TuiTerminalPalette::Terminal {
        theme.terminal = None;
    }
    theme
}

fn plugin_tui_theme(theme: &super::theme::PresentedTheme) -> bcode_plugin_sdk::tui::PluginTuiTheme {
    let components = theme.component_theme();
    let syntax_color = |color: bcode_syntax_render::SyntaxColor| {
        bcode_plugin_sdk::tui::PluginTuiSyntaxColor::from_tui(color.to_tui())
    };
    let syntax = theme.syntax;
    bcode_plugin_sdk::tui::PluginTuiTheme {
        component_theme_version: bcode_plugin_sdk::tui::PLUGIN_TUI_COMPONENT_THEME_VERSION,
        terminal: theme
            .terminal
            .map(|palette| bcode_plugin_sdk::tui::PluginTuiTerminalPalette {
                ansi: palette.ansi,
                foreground: palette.foreground,
                background: palette.background,
            }),
        canvas: components.canvas,
        text: components.text,
        muted: components.muted,
        border: components.border,
        focused: components.focused,
        selection: components.selected,
        source: bcode_plugin_sdk::tui::PluginTuiSourceTheme {
            source: theme.source.source,
            border: theme.source.border,
            gutter: theme.source.gutter,
            truncated: theme.source.truncated,
        },
        diff: bcode_plugin_sdk::tui::PluginTuiDiffTheme {
            text: theme.diff.text,
            muted: theme.diff.muted,
            title: theme.diff.title,
            label: theme.diff.label,
            added: theme.diff.added,
            removed: theme.diff.removed,
            hunk: theme.diff.hunk,
            added_row: theme.diff.added_row,
            removed_row: theme.diff.removed_row,
            added_emphasis: theme.diff.added_emphasis,
            removed_emphasis: theme.diff.removed_emphasis,
        },
        syntax: bcode_plugin_sdk::tui::PluginTuiSyntaxTheme {
            text: syntax_color(syntax.text),
            comment: syntax_color(syntax.comment),
            keyword: syntax_color(syntax.keyword),
            function: syntax_color(syntax.function),
            variable: syntax_color(syntax.variable),
            string: syntax_color(syntax.string),
            number: syntax_color(syntax.number),
            type_name: syntax_color(syntax.type_name),
            operator: syntax_color(syntax.operator),
            punctuation: syntax_color(syntax.punctuation),
            heading: syntax_color(syntax.heading),
            link: syntax_color(syntax.link),
            raw: syntax_color(syntax.raw),
            constant: syntax.constant.map(syntax_color),
            parameter: syntax.parameter.map(syntax_color),
            property: syntax.property.map(syntax_color),
            builtin: syntax.builtin.map(syntax_color),
            tag: syntax.tag.map(syntax_color),
            attribute: syntax.attribute.map(syntax_color),
        },
        component: components,
    }
}

use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::composition::TextBlock;
#[cfg(test)]
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::hit::{HitRegion, HitRole};
use bmux_tui::layout::centered;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Line, Span, Style};
#[cfg(test)]
use bmux_tui::style::Color;
use bmux_tui::style::Modifier;

use super::activity::ActivityState;
use super::app::{BmuxApp, DaemonConnectionState, composer_policy};

static SPINNER: std::sync::LazyLock<bmux_tui_components::spinner::Spinner> =
    std::sync::LazyLock::new(bmux_tui_components::spinner::Spinner::braille);
const MAX_COMPOSER_ROWS: u16 = 6;
#[derive(Debug, Clone, Copy)]
pub struct TuiTheme {
    pub text: Style,
    pub muted: Style,
    pub border: Style,
    pub focused: Style,
    pub raised: Style,
    pub overlay: Style,
    pub scrim: Option<Style>,
    pub selection: Style,
    pub info: Style,
    pub success: Style,
    pub warning: Style,
    pub error: Style,
    /// The theme's `borders.composer` chrome, which the composer panel frames itself with.
    pub composer_border: Option<bcode_tui_theme::chrome::BorderStyle>,
    /// The theme's composer chrome: prompt, title, placeholder, and controls.
    pub composer: bcode_tui_theme::chrome::ComposerChrome,
    /// The theme's header row visibility.
    pub header: bcode_tui_theme::chrome::Visibility,
    /// The theme's status line placement.
    pub status: bcode_tui_theme::chrome::StatusChrome,
    /// The composer's border style.
    pub composer_frame: Style,
    /// The composer's fill.
    pub composer_surface: Style,
}

impl TuiTheme {
    /// Fill the composer's border and surface from the theme's `composer.*` roles, falling
    /// back to the focused accent and the raised surface.
    const fn with_composer_roles(mut self, surfaces: super::theme::SurfaceTheme) -> Self {
        self.composer_frame = match surfaces.composer_border {
            Some(style) => style,
            None => self.focused,
        };
        self.composer_surface = match surfaces.composer_surface {
            Some(style) => style,
            None => self.raised,
        };
        self
    }

    /// Styles of the activity row: spinner, text, and shimmer, from the theme's `activity.*`
    /// roles, falling back to the info style and bold activity text.
    fn activity_styles(self, surfaces: super::theme::SurfaceTheme) -> (Style, Style, Style) {
        let spinner = surfaces.activity_spinner.unwrap_or(self.info);
        let text = surfaces.activity_text.unwrap_or(self.info);
        let shimmer = surfaces
            .activity_shimmer
            .unwrap_or_else(|| text.add_modifier(Modifier::BOLD));
        (spinner, text, shimmer)
    }

    pub const fn modal_theme(self) -> bmux_tui_components::modal_frame::ModalTheme {
        let theme = bmux_tui_components::modal_frame::ModalTheme::new(
            self.overlay,
            self.border.patch(self.overlay),
            self.focused.patch(self.overlay),
            self.text.patch(self.overlay),
            self.muted.patch(self.overlay),
            self.focused.patch(self.overlay),
        );
        if let Some(scrim) = self.scrim {
            theme.with_scrim(scrim)
        } else {
            theme
        }
    }

    #[must_use]
    pub const fn for_app(app: &BmuxApp) -> Self {
        Self::from_presented(&app.presented_theme())
    }

    /// Adapt semantic theme roles for pre-session screens.
    #[must_use]
    pub const fn from_presented(theme: &super::theme::PresentedTheme) -> Self {
        Self {
            text: theme.text,
            muted: theme.muted,
            border: theme.border,
            focused: theme.focused.patch(Style::new().fg(theme.accent)),
            raised: theme.surfaces.raised,
            overlay: theme.surfaces.overlay,
            scrim: theme.surfaces.scrim,
            selection: theme.selection,
            info: theme.info,
            success: theme.success,
            warning: theme.warning,
            error: theme.error,
            composer_border: theme.unit_chrome.composer_border,
            composer: theme.unit_chrome.composer,
            header: theme.unit_chrome.header,
            status: theme.unit_chrome.status,
            composer_frame: Style::new(),
            composer_surface: Style::new(),
        }
        .with_composer_roles(theme.surfaces)
    }

    #[cfg(test)]
    #[must_use]
    pub fn for_agent(
        agent_id: &str,
        configured_accent: Option<&str>,
        agent_metadata_hydrated: bool,
    ) -> Self {
        let theme = super::theme::resolve_initial_theme();
        Self {
            text: theme.text,
            muted: theme.muted,
            border: theme.border,
            focused: theme
                .focused
                .patch(Style::new().fg(super::theme::target_agent_accent(
                    agent_id,
                    configured_accent,
                    agent_metadata_hydrated,
                ))),
            raised: theme.surfaces.raised,
            overlay: theme.surfaces.overlay,
            scrim: theme.surfaces.scrim,
            selection: theme.selection,
            info: theme.info,
            success: theme.success,
            warning: theme.warning,
            error: theme.error,
            composer_border: theme.presented(theme.accent).unit_chrome.composer_border,
            composer: theme.presented(theme.accent).unit_chrome.composer,
            header: theme.presented(theme.accent).unit_chrome.header,
            status: theme.presented(theme.accent).unit_chrome.status,
            composer_frame: Style::new(),
            composer_surface: Style::new(),
        }
        .with_composer_roles(theme.surfaces)
    }

    #[cfg(test)]
    #[must_use]
    pub fn for_theme_id(theme_id: &str) -> Self {
        let catalog =
            super::theme::definition::ThemeCatalog::bundled().expect("bundled themes parse");
        let resolved = catalog
            .resolve(&super::theme::definition::ThemeSelection::new(theme_id))
            .unwrap_or_else(|error| panic!("{theme_id} resolves: {error}"));
        let theme = super::theme::resolved_definition_theme(
            Some(&resolved),
            super::theme::PENDING_AGENT_METADATA_ACCENT,
        )
        .presented(super::theme::PENDING_AGENT_METADATA_ACCENT);
        Self {
            text: theme.text,
            muted: theme.muted,
            border: theme.border,
            focused: theme.focused.patch(Style::new().fg(theme.accent)),
            raised: theme.surfaces.raised,
            overlay: theme.surfaces.overlay,
            scrim: theme.surfaces.scrim,
            selection: theme.selection,
            info: theme.info,
            success: theme.success,
            warning: theme.warning,
            error: theme.error,
            composer_border: theme.unit_chrome.composer_border,
            composer: theme.unit_chrome.composer,
            header: theme.unit_chrome.header,
            status: theme.unit_chrome.status,
            composer_frame: Style::new(),
            composer_surface: Style::new(),
        }
        .with_composer_roles(theme.surfaces)
    }
}

/// Prepared geometry for one TUI frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameLayout {
    /// The whole frame the main panels share.
    full: Rect,
    /// The chat column.
    area: Rect,
    header: Rect,
    pub(crate) body: Rect,
    /// Where the monitor paints: the sidebar body's pane, or an overlay over the body.
    monitor: Rect,
    /// The sidebar pane, chrome included; empty while it is not shown.
    sidebar: Rect,
    monitor_focused: bool,
    activity: Rect,
    status: Rect,
    workspace_strip: Rect,
    composer: Rect,
    composer_content: Rect,
}

impl FrameLayout {
    /// Return the transcript body area.
    #[must_use]
    pub const fn body(self) -> Rect {
        self.body
    }

    /// Return the status-line area.
    #[must_use]
    pub const fn status(self) -> Rect {
        self.status
    }

    /// Return the activity row; empty unless the theme gives activity its own row and the
    /// app is busy.
    #[must_use]
    pub const fn activity(self) -> Rect {
        self.activity
    }

    /// Workspace mouse target directly above the composer, empty when not shown.
    #[must_use]
    pub const fn workspace_strip(self) -> Rect {
        self.workspace_strip
    }

    /// Return the composer panel area.
    #[must_use]
    pub const fn composer(self) -> Rect {
        self.composer
    }
}

/// Compute the transcript area for a full terminal frame.
#[must_use]
pub fn transcript_area_for_frame(app: &BmuxApp, area: Rect) -> Rect {
    if area.is_empty() {
        return area;
    }
    screen_rows(app, chat_columns(app, area).chat).body
}

fn chat_columns(app: &BmuxApp, area: Rect) -> crate::main_panels::MainSplit {
    app.main_panels().split(area)
}

/// Whether a pinned sidebar would show in `area`; where it would not, the switcher stands
/// in for it.
#[must_use]
pub fn sidebar_fits(app: &BmuxApp, area: Rect) -> bool {
    app.main_panels().sidebar_fits(area)
}

/// The rows of the chat column, measured after reserving the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScreenRows {
    header: Rect,
    body: Rect,
    activity: Rect,
    status: Rect,
    workspace_strip: Rect,
    composer: Rect,
}

/// Stack the header (when the theme shows it) at the top and the composer with the status
/// line at the bottom, the status line above or below the composer as the theme places it,
/// and, while busy, an activity row above them when the theme gives activity its own row.
/// The body takes the rows in between.
fn screen_rows(app: &BmuxApp, area: Rect) -> ScreenRows {
    chat_rows(app, area, app.workspace_strip(area.width).is_some())
}

fn chat_rows(app: &BmuxApp, area: Rect, show_strip: bool) -> ScreenRows {
    let chrome = TuiTheme::for_app(app);
    let header_height = u16::from(chrome.header.is_shown()).min(area.height);
    let header = Rect::new(area.x, area.y, area.width, header_height);
    let top = header.bottom();
    let composer_height = composer_height(app, area).min(area.height.saturating_sub(header_height));
    let status_height = queue_status_height(app, area.width).min(
        area.bottom()
            .saturating_sub(composer_height)
            .saturating_sub(top),
    );
    let strip_height =
        u16::from(area.height > header_height + composer_height + status_height && show_strip);
    let bottom_height = composer_height + status_height + strip_height;
    let bottom_y = area.bottom().saturating_sub(bottom_height).max(top);
    let activity_height = u16::from(
        app.presented_theme().unit_chrome.activity.placement
            == bcode_tui_theme::chrome::ActivityPlacement::Line
            && app.busy_since().is_some()
            && bottom_y > top,
    );
    let activity = Rect::new(
        area.x,
        bottom_y.saturating_sub(activity_height),
        area.width,
        activity_height,
    );
    let (status_y, strip_y) = match chrome.status.placement {
        bcode_tui_theme::chrome::StatusPlacement::AboveComposer => {
            (bottom_y, bottom_y.saturating_add(status_height))
        }
        bcode_tui_theme::chrome::StatusPlacement::BelowComposer => (
            bottom_y.saturating_add(strip_height + composer_height),
            bottom_y,
        ),
    };
    ScreenRows {
        header,
        body: Rect::new(area.x, top, area.width, activity.y.saturating_sub(top)),
        activity,
        status: Rect::new(area.x, status_y, area.width, status_height),
        workspace_strip: Rect::new(area.x, strip_y, area.width, strip_height),
        composer: Rect::new(
            area.x,
            strip_y.saturating_add(strip_height),
            area.width,
            composer_height,
        ),
    }
}

/// Prepare derived frame layout before rendering.
#[cfg(test)]
pub fn prepare_frame(app: &mut BmuxApp, area: Rect) -> Option<FrameLayout> {
    prepare_chrome_with_bottom_dock(app, area, 0).map(|(layout, _dock)| layout)
}

/// Prepare the shared chat chrome layout (header, body, status, composer and an optional
/// bottom dock). The transcript engine lays out and paints the transcript region itself.
pub fn prepare_chrome_with_bottom_dock(
    app: &mut BmuxApp,
    area: Rect,
    dock_height: u16,
) -> Option<(FrameLayout, Rect)> {
    if area.is_empty() {
        app.queue_recovery.settings_visible = false;
    }
    app.main_panels().sync_focus(app.sidebar_focused());
    let layout = frame_layout(app, area)?;
    app.set_composer_content_area(layout.composer_content);
    let (layout, dock) = layout.with_bottom_dock(dock_height);
    Some((layout.with_monitor(app), dock))
}

/// Prepare the shared chat chrome with a dock of `dock_height` rows that replaces the composer,
/// status line, and activity row (a docked dialog). The composer keeps its content area so
/// editing state is unchanged when the dock closes.
pub fn prepare_chrome_with_takeover_dock(
    app: &mut BmuxApp,
    area: Rect,
    dock_height: u16,
) -> Option<(FrameLayout, Rect)> {
    app.main_panels().sync_focus(app.sidebar_focused());
    let layout = frame_layout(app, area)?;
    app.set_composer_content_area(layout.composer_content);
    Some(layout.with_takeover_dock(dock_height))
}

/// Render one frame of shell chrome (the transcript region is the transcript engine's).
#[cfg(test)]
pub fn render(app: &mut BmuxApp, frame: &mut PaintCx<'_, '_>) {
    if let Some(layout) = prepare_frame(
        app,
        Rect::new(0, 0, frame.area().width, frame.area().height),
    ) {
        render_prepared_damage_with(app, frame, layout, FrameChrome::default(), |_| true);
    }
}

/// The monitor's styles from the theme.
fn monitor_styles(app: &BmuxApp, theme: &TuiTheme) -> super::monitor_presentation::MonitorStyles {
    super::monitor_presentation::MonitorStyles {
        text: theme.text,
        muted: theme.muted,
        border: theme.border,
        focused: theme.focused,
        raised: super::monitor_presentation::raised_surface(
            theme.raised,
            app.presented_theme().canvas,
            theme.text,
        ),
        selection: theme.selection,
        info: theme.info,
        warning: theme.warning,
        error: theme.error,
    }
}

/// The sidebar pane's title row and chrome: the monitor's raised surface framed by the
/// theme's border, focused like the monitor's own overlay frame.
pub fn sidebar_chrome(app: &BmuxApp, width: u16) -> crate::main_panels::SidebarChrome {
    let theme = TuiTheme::for_app(app);
    let styles = monitor_styles(app, &theme);
    let mut chrome = bmux_tui_components::panel_layout::PanelChrome::from(
        app.presented_theme().component_theme(),
    );
    let surface = Style {
        bg: styles.raised.bg,
        ..Style::new()
    };
    chrome.pane.background = Some(styles.raised);
    chrome.pane.border = surface.patch(theme.border);
    chrome.pane.focused_border = surface.patch(theme.focused);
    chrome.pane.title = theme.text.add_modifier(Modifier::BOLD);
    chrome.pane.focused_title = theme.focused.add_modifier(Modifier::BOLD);
    chrome.control = surface.patch(theme.muted);
    chrome.control_hover = surface.patch(theme.text).add_modifier(Modifier::BOLD);
    chrome.close_hover = surface.patch(theme.error).add_modifier(Modifier::BOLD);
    chrome.divider_hover = surface.patch(theme.focused);
    chrome.divider_active = surface.patch(theme.focused).add_modifier(Modifier::BOLD);
    chrome.drop = theme.selection;
    crate::main_panels::SidebarChrome {
        title: super::monitor_presentation::pane_title(&app.monitor_context(), width, styles),
        chrome,
    }
}

/// Paint the main panel layout's highlights (the hovered or dragged divider, a panel drag's
/// drop preview) over the panels' bodies.
fn paint_panel_overlays(app: &BmuxApp, layout: FrameLayout, frame: &mut PaintCx<'_, '_>) {
    if !layout.sidebar.is_empty() {
        app.main_panels().paint_overlays(
            layout.full,
            &sidebar_chrome(app, layout.sidebar.width),
            frame,
        );
    }
}

/// Paint the sidebar pane and the child monitor (in the pane, or as an overlay over the
/// body) using the public terminal acceptance interface.
fn paint_child_monitor(
    app: &BmuxApp,
    frame: &mut PaintCx<'_, '_>,
    layout: FrameLayout,
    intersects: impl Fn(Rect) -> bool,
) {
    use super::monitor_presentation::MonitorAction;
    let overlay = layout.monitor != layout.sidebar;
    let pane_body = if !layout.sidebar.is_empty() && intersects(layout.sidebar) {
        // Clear covered transcript hits, images and selection before painting the pane.
        frame.occlude(LocalRect::terminal(layout.sidebar));
        app.main_panels().paint(
            layout.full,
            &sidebar_chrome(app, layout.sidebar.width),
            frame,
        )
    } else {
        None
    };
    let area = if overlay {
        layout.monitor
    } else {
        match pane_body {
            Some(body) if !layout.monitor.is_empty() => body,
            _ => return,
        }
    };
    if area.is_empty() || !intersects(area) {
        return;
    }
    if overlay {
        // Clear covered transcript hits, images and selection before painting the shell.
        frame.occlude(LocalRect::terminal(area));
    }
    let theme = TuiTheme::for_app(app);
    let styles = monitor_styles(app, &theme);
    // Borders, empty rows and footer belong to the panel too, below its actions.
    frame.push_hit(
        HitRegion::new("child-monitor-panel", area)
            .role(HitRole::Scroll)
            .hoverable(true)
            .layer(1),
    );
    let (presentation, context) = app.monitor_frame();
    let mut area = area;
    if area.height >= 9
        && let Some(text) = app.workspace_preview()
    {
        let height = (area.height / 3).min(10);
        area.height -= height;
        let preview = Rect::new(area.x, area.y + area.height, area.width, height);
        frame.fill(LocalRect::terminal(preview), " ", styles.raised);
        let text_area = preview.inset(bmux_tui::geometry::Insets::new(0, 1, 0, 1));
        let component = TextBlock::new(text).style(styles.raised.patch(theme.text));
        let node = component.layout(Constraints::tight(text_area.size()), &mut LayoutCx::new());
        frame.with_child(
            i32::from(text_area.x),
            i64::from(text_area.y),
            LocalRect::new(0, 0, text_area.width, text_area.height),
            |cx| component.paint(&node, cx),
        );
    }
    let paint = if overlay {
        super::monitor_presentation::paint_with_context
    } else {
        super::monitor_presentation::paint_in_pane
    };
    for hit in paint(
        &presentation,
        &context,
        area,
        layout.monitor_focused,
        styles,
        frame,
    ) {
        let layer = if matches!(hit.action, MonitorAction::ToggleExpansion(_)) {
            3
        } else {
            2
        };
        frame.push_hit(
            HitRegion::new(hit.key(), hit.rect)
                .role(HitRole::Action)
                .layer(layer),
        );
    }
}

/// What the shell chrome reports about the transcript engine that paints the body. The host
/// frame path passes it explicitly, so chrome never reads a transcript engine's state itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameChrome {
    /// Reading position the status row reports (C2).
    pub transcript_position: TranscriptStatusPosition,
}

/// Transcript reading position the status row reports (C2): how far the reader is above the
/// content bottom ("N rows from bottom"), or how many blank tail-space rows are below the latest
/// content ("N rows below latest"). At most one is non-zero; both are zero while following.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct TranscriptStatusPosition {
    /// Rows between the viewport bottom and the content bottom.
    pub rows_from_bottom: u64,
    /// Blank tail-space rows below the latest content row.
    pub rows_below_latest: u64,
}

impl TranscriptStatusPosition {
    /// The optional status-row label for the position, if any.
    #[must_use]
    pub fn label(self) -> Option<String> {
        if self.rows_from_bottom > 0 {
            Some(format!("{} rows from bottom", self.rows_from_bottom))
        } else if self.rows_below_latest > 0 {
            Some(format!("{} rows below latest", self.rows_below_latest))
        } else {
            None
        }
    }
}

/// Render the shell chrome regions selected by terminal-space damage, with the chrome inputs of
/// the transcript engine that paints the body.
pub fn render_prepared_damage_with(
    app: &mut BmuxApp,
    frame: &mut PaintCx<'_, '_>,
    layout: FrameLayout,
    chrome: FrameChrome,
    intersects: impl Fn(Rect) -> bool,
) {
    if layout.full.is_empty() {
        app.queue_recovery.settings_visible = false;
        return;
    }

    set_focus_phase(app.focus_phase());
    let theme = TuiTheme::for_app(app);
    paint_child_monitor(app, frame, layout, &intersects);
    if layout.area.is_empty() {
        // The sidebar is maximized over the chat column.
        app.queue_recovery.settings_visible = false;
        return;
    }
    if intersects(layout.header) {
        render_header_damage(app, layout.header, frame, &theme);
    }
    let canvas = app.presented_theme().canvas;
    let strip = layout.workspace_strip();
    if !strip.is_empty() && intersects(strip) {
        let row = LocalRect::terminal(strip);
        frame.fill(row, " ", canvas);
        if let Some(content) = app.workspace_strip_layout(strip.width) {
            frame.write_line(row, &content.line);
            frame.push_hit(HitRegion::new("workspace-strip", strip).role(HitRole::Action));
            let mut label = |id: String, cells: std::ops::Range<usize>| {
                if !cells.is_empty() {
                    let x = strip
                        .x
                        .saturating_add(u16::try_from(cells.start).unwrap_or_default());
                    let width = u16::try_from(cells.len()).unwrap_or_default();
                    frame.push_hit(
                        HitRegion::new(id, Rect::new(x, strip.y, width, 1))
                            .role(HitRole::Action)
                            .layer(1),
                    );
                }
            };
            label("workspace-attention".into(), content.attention);
            if let Some(id) = app.previous_session_id() {
                label(format!("workspace-previous:{id}"), content.previous);
            }
        }
    }
    if intersects(layout.composer) {
        frame.fill(LocalRect::terminal(layout.composer), " ", canvas);
        render_composer(app, layout.composer, frame, &theme);
    }
    if intersects(layout.status) {
        frame.fill(LocalRect::terminal(layout.status), " ", canvas);
        render_status(
            app,
            layout.status,
            frame,
            &theme,
            chrome.transcript_position,
        );
    }
    if !layout.activity.is_empty() && intersects(layout.activity) {
        frame.fill(LocalRect::terminal(layout.activity), " ", canvas);
        render_activity(app, layout.activity, frame, &theme);
    }
    if let Some(confirmation) = &app.queue_recovery.confirmation {
        let text = format!(
            "{}\n\nType /queue confirm to explicitly confirm these settings.\nType /queue dismiss to return without resuming.",
            bcode_session_view_models::submission_resume_settings(confirmation)
        );
        let component = bcode_tui_components::composer::composer_panel(
            bcode_tui_components::composer::ComposerStyle {
                border: theme.warning,
                surface: theme.raised,
            },
            TextBlock::new(text),
        );
        let area = layout.body;
        let natural = component.layout(
            Constraints::loose(bmux_tui::geometry::Size::new(area.width, u16::MAX)),
            &mut LayoutCx::new(),
        );
        app.queue_recovery.settings_visible = area.width > 0
            && natural.size.width <= u64::from(area.width)
            && natural.size.height <= u64::from(area.height);
        let measured = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        frame.with_child(
            i32::from(area.x),
            i64::from(area.y),
            LocalRect::new(0, 0, area.width, area.height),
            |cx| component.paint(&measured, cx),
        );
    }
    // A panel drag previews where it goes over everything the chat painted.
    paint_panel_overlays(app, layout, frame);
    let enabled = !app.composer().text().trim().is_empty();
    super::composer_submit::paint_menu(
        &mut app.composer_submit,
        layout.area,
        enabled,
        frame,
        &theme,
    );
}

fn render_header_damage(app: &BmuxApp, area: Rect, frame: &mut PaintCx<'_, '_>, theme: &TuiTheme) {
    frame.fill(LocalRect::terminal(area), " ", app.presented_theme().canvas);
    render_header(app, area, frame, theme);
}

impl FrameLayout {
    /// The layout with a dock of up to `requested_height` rows at the bottom of the frame in
    /// place of the composer, status line, and activity row (which become empty); the body
    /// keeps every row above the dock and at least one row.
    fn with_takeover_dock(self, requested_height: u16) -> (Self, Rect) {
        let top = self.body.y;
        let available = self.area.bottom().saturating_sub(top);
        let height = requested_height.min(available.saturating_sub(1));
        let dock = Rect::new(
            self.area.x,
            self.area.bottom().saturating_sub(height),
            self.area.width,
            height,
        );
        let empty = Rect::new(self.area.x, dock.bottom(), self.area.width, 0);
        let body = Rect::new(
            self.body.x,
            top,
            self.body.width,
            dock.y.saturating_sub(top),
        );
        (
            Self {
                body,
                activity: empty,
                status: empty,
                workspace_strip: empty,
                composer: empty,
                ..self
            },
            dock,
        )
    }

    /// A switcher or management view moves the single monitor paint target into
    /// the chat body. Never reclaim the reserved column or cover a chat dock.
    fn with_monitor(mut self, app: &BmuxApp) -> Self {
        self.monitor_focused = app.child_panel_focused();
        if app.monitor_expanded()
            || app.monitor_overlay()
            || (self.monitor.is_empty() && self.monitor_focused)
        {
            self.monitor = monitor_overlay(self.body, app.monitor_expanded());
        }
        self
    }

    /// The sidebar pane, chrome included; empty while it is not shown.
    #[must_use]
    pub const fn sidebar(self) -> Rect {
        self.sidebar
    }

    /// A stationary popover must not scroll with the transcript behind it.
    #[must_use]
    pub(crate) const fn monitor_overlays_body(self) -> bool {
        !self.monitor.intersection(self.body).is_empty()
    }

    fn with_bottom_dock(self, requested_height: u16) -> (Self, Rect) {
        let full_body = self.body;
        let maximum_height = full_body.height.saturating_sub(1);
        let dock_height = requested_height.min(maximum_height);
        if dock_height == 0 {
            return (
                self,
                Rect::new(full_body.x, full_body.bottom(), full_body.width, 0),
            );
        }
        let dock = Rect::new(
            full_body.x,
            full_body.bottom().saturating_sub(dock_height),
            full_body.width,
            dock_height,
        );
        let transcript_height = full_body.height.saturating_sub(dock_height);
        let body = Rect::new(full_body.x, full_body.y, full_body.width, transcript_height);
        (Self { body, ..self }, dock)
    }
}

fn frame_layout(app: &BmuxApp, area: Rect) -> Option<FrameLayout> {
    if area.is_empty() {
        return None;
    }

    let full = area;
    let crate::main_panels::MainSplit {
        chat: area,
        sidebar,
        sidebar_open,
    } = chat_columns(app, full);
    let ScreenRows {
        header,
        body,
        activity,
        status,
        workspace_strip,
        composer,
    } = screen_rows(app, area);
    Some(FrameLayout {
        full,
        area,
        header,
        body,
        monitor: if sidebar_open {
            sidebar
        } else {
            Rect::new(sidebar.x, sidebar.y, 0, sidebar.height)
        },
        sidebar,
        monitor_focused: false,
        activity,
        status,
        workspace_strip,
        composer,
        composer_content: composer_content_area(composer, &TuiTheme::for_app(app)),
    })
}

#[cfg(test)]
#[test]
fn queue_resume_settings_require_complete_presentation_and_survive_resize() {
    use bcode_session_models::*;
    let mut app = BmuxApp::new_with_history(None, &[], &[]);
    app.queue_recovery.confirmation = Some(SubmissionResumeConfirmation {
        version: 1,
        submission_id: SubmissionId("pending".to_owned()),
        expected_accepted_sequence: 1,
        descriptor: SubmissionExecutionDescriptor {
            version: 2,
            provider: "provider-界".to_owned(),
            model: "model-👩‍💻-e\u{301}".to_owned(),
            model_profile: Some("selected profile".to_owned()),
            auth_profile: Some("account".to_owned()),
            reasoning: None,
            config_identity: "digest".to_owned(),
            account_reference: None,
            startup_selection: None,
            recovery_recipe: None,
        },
    });
    for (width, height, visible) in [
        (120, 40, true),
        (8, 6, false),
        (0, 0, false),
        (80, 30, true),
    ] {
        app.queue_recovery.settings_visible = false;
        let area = Rect::new(0, 0, width, height);
        let mut buffer = bmux_tui::buffer::Buffer::empty(area);
        let mut frame = Frame::new(&mut buffer);
        render(&mut app, &mut PaintCx::new(&mut frame));
        assert_eq!(app.queue_recovery.settings_visible, visible);
    }
    drop(app);
}

#[cfg(test)]
#[test]
fn bottom_dock_never_overlaps_transcript_and_preserves_one_row() {
    let mut app = BmuxApp::new_with_history(None, &[], &[]);
    let terminal = Rect::new(0, 0, 80, 20);
    let normal = prepare_frame(&mut app, terminal).expect("normal frame layout");
    let normal_body_height = normal.body.height;
    let (layout, dock) =
        prepare_chrome_with_bottom_dock(&mut app, terminal, 100).expect("frame layout");
    let transcript = layout.body;
    drop(app);

    assert_eq!(dock.height, normal_body_height.saturating_sub(1));
    assert_eq!(transcript.height, 1);
    assert!(transcript.bottom() <= dock.y);
    assert_eq!(transcript.width, dock.width);
}

#[cfg(test)]
#[test]
fn resolved_canvas_fills_the_normal_frame_without_opaque_terminal_native_fallback() {
    let area = Rect::new(0, 0, 48, 14);

    let mut opaque = BmuxApp::new_with_history(None, &[], &[]);
    assert!(opaque.apply_theme("bcode-dark"));
    let mut opaque_buffer = bmux_tui::buffer::Buffer::empty(area);
    let mut opaque_frame = Frame::new(&mut opaque_buffer);
    render(
        &mut opaque,
        &mut bmux_tui::paint::PaintCx::new(&mut opaque_frame),
    );
    drop(opaque);
    assert_eq!(
        opaque_buffer
            .get(bmux_tui::geometry::Point::new(47, 0))
            .map(|cell| cell.style.bg),
        Some(Some(Color::Rgb(11, 16, 32)))
    );

    let mut native = BmuxApp::new_with_history(None, &[], &[]);
    assert!(native.apply_theme("terminal-native"));
    let mut native_buffer = bmux_tui::buffer::Buffer::empty(area);
    let mut native_frame = Frame::new(&mut native_buffer);
    render(
        &mut native,
        &mut bmux_tui::paint::PaintCx::new(&mut native_frame),
    );
    drop(native);
    assert!(
        native_buffer
            .get(bmux_tui::geometry::Point::new(47, 0))
            .is_some_and(|cell| cell.style.bg.is_none_or(|color| color == Color::Default))
    );
}

#[cfg(test)]
#[test]
fn bottom_dock_handles_short_narrow_and_resized_terminals() {
    let mut app = BmuxApp::new_with_history(None, &[], &[]);
    for terminal in [
        Rect::new(0, 0, 8, 6),
        Rect::new(0, 0, 24, 8),
        Rect::new(0, 0, 120, 40),
        Rect::new(0, 0, 18, 7),
    ] {
        let (layout, dock) = prepare_chrome_with_bottom_dock(&mut app, terminal, 100)
            .expect("constrained frame layout");
        let transcript = layout.body;
        assert!(transcript.bottom() <= dock.y);
        assert!(dock.right() <= terminal.right());
        assert!(dock.bottom() <= terminal.bottom());
        assert!(transcript.height >= 1 || layout.body.height == 0);
    }
    drop(app);
}

#[cfg(test)]
#[test]
fn zero_height_bottom_dock_preserves_normal_layout() {
    let mut app = BmuxApp::new_with_history(None, &[], &[]);
    let terminal = Rect::new(0, 0, 80, 20);
    let normal = prepare_frame(&mut app, terminal).expect("normal frame layout");
    let (docked, dock) =
        prepare_chrome_with_bottom_dock(&mut app, terminal, 0).expect("docked frame layout");
    drop(app);

    assert_eq!(normal, docked);
    assert_eq!(dock.height, 0);
}

fn composer_height(app: &BmuxApp, area: Rect) -> u16 {
    if area.height == 0 {
        return 0;
    }
    let content_width = area.width.saturating_sub(4).max(1);
    let rows = app.composer_state().rows_with_trailing_exclusion(
        content_width,
        super::composer_submit::trailing_exclusion(
            area.size(),
            TuiTheme::for_app(app).composer.controls,
        ),
        MAX_COMPOSER_ROWS,
    );
    let content_rows = rows.clamp(1, MAX_COMPOSER_ROWS);
    content_rows
        .saturating_add(2)
        .min(area.height.saturating_sub(2).max(3))
        .min(area.height)
}

fn composer_content_area(area: Rect, theme: &TuiTheme) -> Rect {
    let state = RefCell::new(bmux_tui_components::text_input::TextInputState::default());
    let policy = composer_policy();
    let submit = super::composer_submit::ComposerSubmit::default();
    let component = super::composer_submit::panel(
        &state,
        &policy,
        &submit,
        &super::composer_submit::ComposerPresentation {
            theme: *theme,
            focused: false,
            enabled: false,
            size: area.size(),
        },
        super::composer_submit::DEFAULT_PLACEHOLDER,
    );
    let layout = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
    editor_rect(&layout, area)
}

fn editor_rect(layout: &bmux_tui::component::LayoutNode, area: Rect) -> Rect {
    let child = layout
        .find_logical_rect(&bmux_tui::component::LayoutId::new("composer.editor"))
        .expect("composer owns its editor");
    Rect::new(
        area.x
            .saturating_add(u16::try_from(child.x).unwrap_or(u16::MAX)),
        area.y
            .saturating_add(u16::try_from(child.y).unwrap_or(u16::MAX)),
        u16::try_from(child.width).unwrap_or(u16::MAX),
        u16::try_from(child.height).unwrap_or(u16::MAX),
    )
}

fn render_header(app: &BmuxApp, area: Rect, frame: &mut PaintCx<'_, '_>, theme: &TuiTheme) {
    if area.is_empty() {
        return;
    }

    let line = Line::from_spans(header_spans(app, usize::from(area.width), theme));
    frame.write_line(LocalRect::terminal(area), &line);
}

fn header_spans(app: &BmuxApp, width: usize, theme: &TuiTheme) -> Vec<Span> {
    let muted = theme.muted;
    let accent = theme.focused;
    let session_title = app
        .display_session_title()
        .unwrap_or_else(|| "Untitled session".to_owned());
    let mut line = ChromeLine::new(" · ", muted)
        .required(
            "bcode".to_owned(),
            theme.focused.add_modifier(Modifier::BOLD),
            false,
        )
        .required(
            app.managed_label()
                .unwrap_or_else(|| app.display_agent_id())
                .to_owned(),
            accent,
            false,
        );
    if let Some(model) = app.model_header_label() {
        line = line.required(model, Style::new(), false);
    }
    line = line.required(session_title, Style::new(), true);
    if let Some(sign_in) = app.sign_in_label() {
        line = line.optional(sign_in.to_owned(), accent, 60, false);
    }
    // A managed conversation runs on its native executor; Bcode provider routing is unused.
    if app.managed_label().is_none() {
        line = line.optional(
            format!(
                "provider {}",
                app.selected_provider_plugin_id().unwrap_or("auto")
            ),
            accent,
            50,
            false,
        );
    }

    line = line.optional(
        super::build_info().display_version().to_owned(),
        muted,
        5,
        false,
    );

    if let Some(session_id) = app.session_id() {
        line = line.optional(short_session_id(&session_id.to_string()), muted, 10, false);
    }

    line.spans(width)
}

fn short_session_id(session_id: &str) -> String {
    format!("#{}", session_id.chars().take(8).collect::<String>())
}

/// Keep a sliver of transcript visible even on a constrained terminal.
fn monitor_overlay(body: Rect, expanded: bool) -> Rect {
    if body.width < 3 || body.height < 4 {
        return Rect::default();
    }
    let (width, height) = if expanded {
        (
            body.width.saturating_sub(4).max(3),
            body.height.saturating_sub(2).max(3),
        )
    } else {
        (
            body.width.saturating_sub(4).clamp(3, 64),
            body.height.saturating_sub(2).clamp(3, 14),
        )
    };
    centered(body, bmux_tui::geometry::Size::new(width, height))
}

/// Where `line`, painted into `area`, says in its spans `shown` that the turn waits for background
/// jobs; `None` when the part that fits does not say so.
fn jobs_text_area(
    app: &BmuxApp,
    area: Rect,
    line: &Line,
    shown: std::ops::Range<usize>,
) -> Option<Rect> {
    let waits = matches!(
        app.activity(),
        ActivityState::RuntimeWork { detail }
            if bcode_session_models::waits_for_background_jobs(detail)
    );
    let before = line.spans.get(..shown.start)?.iter().map(Span::width).sum();
    let text = Line::from_spans(line.spans.get(shown)?.to_vec())
        .viewport(0, usize::from(area.width).saturating_sub(before));
    if !waits || !bcode_session_models::names_background_jobs(&text.plain_text()) {
        return None;
    }
    Some(Rect::new(
        area.x.saturating_add(u16::try_from(before).ok()?),
        area.y,
        u16::try_from(text.width()).ok()?,
        1,
    ))
}

/// The text that says that the turn waits for background jobs opens them.
fn push_jobs_hit(area: Option<Rect>, frame: &mut PaintCx<'_, '_>) {
    if let Some(area) = area.filter(|area| !area.is_empty()) {
        frame.push_hit(
            HitRegion::new(crate::jobs_dialog::STATUS_HIT_ID, area).role(HitRole::Action),
        );
    }
}

fn render_activity(app: &BmuxApp, area: Rect, frame: &mut PaintCx<'_, '_>, theme: &TuiTheme) {
    let line = activity_line(app, theme, std::time::Instant::now());
    frame.write_line(LocalRect::terminal(area), &line);
    // The spinner and the space after it are not part of the text.
    let text = 2..line.spans.len();
    push_jobs_hit(jobs_text_area(app, area, &line, text), frame);
}

fn render_status(
    app: &BmuxApp,
    area: Rect,
    frame: &mut PaintCx<'_, '_>,
    theme: &TuiTheme,
    position: TranscriptStatusPosition,
) {
    if area.is_empty() {
        return;
    }

    if let Some(text) = queue_status_text(app) {
        let component = TextBlock::new(text).style(theme.warning);
        let layout = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        frame.with_child(
            i32::from(area.x),
            i64::from(area.y),
            LocalRect::new(0, 0, area.width, area.height),
            |cx| component.paint(&layout, cx),
        );
        return;
    }
    let indent = u16::from(theme.status.indent).min(area.width);
    let area = Rect::new(
        area.x.saturating_add(indent),
        area.y,
        area.width.saturating_sub(indent),
        area.height,
    );
    let spans = statusline_spans(app, usize::from(area.width), theme, position);
    let line = Line::from_spans(spans);
    frame.write_line(LocalRect::terminal(area), &line);
    // A narrow line keeps the end of the activity's text behind an ellipsis.
    let label = foreground_label(app);
    let shown = line.spans.iter().position(|span| {
        let text = span.content.strip_prefix('…').unwrap_or(&span.content);
        bcode_session_models::names_background_jobs(text) && label.ends_with(text)
    });
    if let Some(shown) = shown {
        push_jobs_hit(jobs_text_area(app, area, &line, shown..shown + 1), frame);
    }
}

fn queue_status_height(app: &BmuxApp, width: u16) -> u16 {
    queue_status_text(app).map_or(1, |text| {
        let node = TextBlock::new(text).layout(
            Constraints::loose(bmux_tui::geometry::Size::new(width, u16::MAX)),
            &mut LayoutCx::new(),
        );
        u16::try_from(node.size.height).unwrap_or(u16::MAX)
    })
}

fn queue_status_text(app: &BmuxApp) -> Option<String> {
    if app
        .session_view_snapshot()
        .runtime
        .submission_queue_unavailable
    {
        return Some("Queued message status unavailable. Retrying bounded status reads; reconnect to retry if it remains unavailable.".to_owned());
    }
    let recovery = app.session_view_snapshot().runtime.queue_recovery()?;
    let controls = if recovery.interrupted_turn_id.is_some() {
        "\n/queue end-interrupted: end this turn without replaying tools (prior effects remain)"
    } else if recovery.can_resume {
        "\n/queue resume: review settings · /queue cancel: cancel this item"
    } else if recovery.can_cancel {
        "\n/queue cancel: cancel this item"
    } else {
        ""
    };
    Some(format!(
        "Queued message needs attention: {}{}",
        recovery.reason, controls
    ))
}

use bcode_tui_components::chrome::ChromeLine;

fn statusline_spans(
    app: &BmuxApp,
    width: usize,
    theme: &TuiTheme,
    position: TranscriptStatusPosition,
) -> Vec<Span> {
    let muted = theme.muted;
    let separator = app.presented_theme().effects.status_separator();
    if let Some(recovery) = app.session_view_snapshot().runtime.queue_recovery() {
        let controls = if recovery.interrupted_turn_id.is_some() {
            " /queue end-interrupted"
        } else if recovery.can_resume {
            " /queue resume · /queue cancel"
        } else if recovery.can_cancel {
            " /queue cancel"
        } else {
            ""
        };
        return ChromeLine::new(separator, muted)
            .required(
                format!("{}{}", recovery.reason, controls),
                theme.error,
                true,
            )
            .spans(width);
    }
    let mut line = ChromeLine::new(separator, muted);
    // Whatever segments the theme shows, the line says when tools run without asking.
    if app.permission_bypass_active() {
        line = line.required(
            crate::app::PERMISSION_BYPASS_INDICATOR.to_owned(),
            theme.warning,
            false,
        );
    }
    // Whatever segments the theme shows, the line says when something waits on a person.
    if let Some(counts) = app.attention().indicator_counts() {
        let style = if counts.mine > 0 {
            theme.warning
        } else {
            theme.info
        };
        line = line.optional_forms(
            crate::attention::indicator_forms(counts, app.inbox_open_hint().as_deref()),
            style,
            ATTENTION_INDICATOR_PRIORITY,
        );
    }
    for segment in theme.status.segments.iter() {
        line = push_status_segment(line, segment, app, theme, position);
    }
    line.spans(width)
}

/// The attention indicator outranks every optional status segment: it gives way (form by form)
/// only after they are gone.
const ATTENTION_INDICATOR_PRIORITY: u8 = 120;

/// Append one status line segment to `line`.
fn push_status_segment(
    mut line: ChromeLine,
    segment: bcode_tui_theme::chrome::StatusSegment,
    app: &BmuxApp,
    theme: &TuiTheme,
    position: TranscriptStatusPosition,
) -> ChromeLine {
    use bcode_tui_theme::chrome::StatusSegment;
    let muted = theme.muted;
    match segment {
        StatusSegment::Activity => {
            // With its own row, busy activity leaves the status line to idle and connection
            // states.
            let own_row = app.presented_theme().unit_chrome.activity.placement
                == bcode_tui_theme::chrome::ActivityPlacement::Line
                && app.busy_since().is_some();
            let label = if own_row {
                activity_label(
                    &ActivityState::Idle,
                    app.activity_elapsed(),
                    app.daemon_connection(),
                    app.spinner_step(),
                )
            } else {
                foreground_label(app)
            };
            if !(own_row && label == "ready") {
                line = line.required(label, theme.info, true);
            }
        }
        StatusSegment::Context | StatusSegment::Usage => {
            let mut token_segments =
                compact_statusline_token_segments(&app.token_summary()).into_iter();
            let context = token_segments.next();
            if segment == StatusSegment::Context {
                if let Some((context_segment, _)) = context {
                    line = line.required(context_segment, muted, false);
                }
            } else {
                for (token_segment, priority) in token_segments {
                    line = line.optional(token_segment, muted, priority, false);
                }
            }
        }
        StatusSegment::Children => {
            let child_activity = app.child_activity_text();
            if !child_activity.is_empty() {
                line = line.optional(child_activity, theme.info, 20, true);
            }
        }
        StatusSegment::Progress => {
            if let Some(text) = bcode_session_view::presentation::persistent_activity_text(
                app.session_view_snapshot(),
            ) {
                line = line.required(text, theme.info, true);
            }
        }
        StatusSegment::Plugins => {
            let persistent_activity = bcode_session_view::presentation::persistent_activity_text(
                app.session_view_snapshot(),
            );
            for contribution in app.plugin_status() {
                if persistent_activity.is_some() && contribution.metadata.contains_key("run_id") {
                    continue;
                }
                line = line.optional(
                    contribution.text.clone(),
                    theme.info,
                    u8::try_from(contribution.priority).unwrap_or(u8::MAX - 1),
                    true,
                );
            }
        }
        StatusSegment::Message => {
            let status_text = statusline_status_text(app);
            if !status_text.is_empty() {
                line = line.shrinkable(status_text, muted, 90);
            }
        }
        StatusSegment::Position => {
            if let Some(label) = position.label() {
                line = line.optional(label, muted, 100, false);
            }
        }
        StatusSegment::Hints => {
            let key_hints = compact_key_hints(app.key_hints());
            if !key_hints.is_empty() {
                line = line.optional(key_hints, muted, 10, false);
            }
        }
    }
    line
}

/// The status message on one row: a multi-line message's lines are joined with spaces.
fn statusline_status_text(app: &BmuxApp) -> String {
    let status = app
        .status()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    match app.execution_mode_indicator() {
        Some(indicator) if status.is_empty() => indicator.to_owned(),
        Some(indicator) => format!("{indicator} · {status}"),
        None => status,
    }
}

fn compact_statusline_token_segments(summary: &str) -> Vec<(String, u8)> {
    summary
        .split(" · ")
        .filter_map(|part| match part {
            "reuse on" => Some(("reuse".to_owned(), 50)),
            _ if part.ends_with('%') && part.contains('/') => Some((part.to_owned(), 95)),
            _ => part
                .strip_prefix("spent ")
                .and_then(|value| value.strip_suffix(" tok"))
                .map(|value| (format!("spent {value}"), 30))
                .or_else(|| {
                    part.strip_prefix("cache read ")
                        .and_then(|value| value.strip_suffix(" tok"))
                        .map(|value| (format!("read {value}"), 45))
                })
                .or_else(|| {
                    part.strip_prefix("cache write ")
                        .and_then(|value| value.strip_suffix(" tok"))
                        .map(|value| (format!("write {value}"), 45))
                })
                .or_else(|| {
                    part.strip_prefix("sent ")
                        .and_then(|value| value.strip_suffix(" msgs"))
                        .map(|value| (format!("sent {value}"), 40))
                })
                .or_else(|| {
                    part.strip_prefix("cache points ")
                        .map(|value| (format!("pts {value}"), 40))
                })
                .or_else(|| Some((part.to_owned(), 35))),
        })
        .collect()
}

fn compact_key_hints(hints: &str) -> String {
    hints
        .replace("escape", "esc")
        .replace("ctrl+", "^")
        .replace("palette", "pal")
}

pub fn foreground_label(app: &BmuxApp) -> String {
    if let Some(at_ms) = app.limit_continues_at_ms()
        && app.daemon_connection() == DaemonConnectionState::Connected
    {
        return format!(
            "usage limit reached · goes on in {} · esc to cancel",
            format_remaining(at_ms.div_ceil(1_000))
        );
    }
    let mut label = activity_label(
        app.activity(),
        app.activity_elapsed(),
        app.daemon_connection(),
        app.spinner_step(),
    );
    if let Some(age) = app.native_update_age() {
        use std::fmt::Write as _;
        let seconds = age.as_secs();
        if seconds == 0 {
            label.push_str(" · updated now");
        } else if seconds < 60 {
            let _ = write!(label, " · updated {seconds}s ago");
        } else {
            let _ = write!(label, " · updated {}m {}s ago", seconds / 60, seconds % 60);
        }
    }
    label
}

fn activity_label(
    activity: &ActivityState,
    elapsed: std::time::Duration,
    daemon_connection: DaemonConnectionState,
    activity_frame: usize,
) -> String {
    let elapsed = format_activity_elapsed(elapsed);
    let active = |label: String| format!("{} {label} · {elapsed}", spinner_frame(activity_frame));
    match activity {
        ActivityState::Idle => match daemon_connection {
            DaemonConnectionState::Connecting => {
                format!("{} connecting…", spinner_frame(activity_frame))
            }
            DaemonConnectionState::Starting => {
                format!("{} starting daemon…", spinner_frame(activity_frame))
            }
            DaemonConnectionState::Connected | DaemonConnectionState::IdleOffline => {
                "ready".to_owned()
            }
            DaemonConnectionState::Unavailable => "daemon unavailable".to_owned(),
        },
        ActivityState::PreparingModelRequest => active("preparing model request".to_owned()),
        ActivityState::StartingProviderRequest { provider, round } => active(format!(
            "starting {provider} request{}",
            format_round(*round)
        )),
        ActivityState::WaitingForProvider { provider, round } => active(format!(
            "waiting for {provider} response{}",
            format_round(*round)
        )),
        ActivityState::PreparingToolExecution { name } => {
            active(format!("preparing tool execution · {name}"))
        }
        ActivityState::PreparingFollowUpRequest => {
            active("preparing follow-up model request".to_owned())
        }
        ActivityState::FinalizingModelTurn => active("finalizing model turn".to_owned()),
        ActivityState::RuntimeWork { detail } | ActivityState::ProviderStream { detail } => {
            active(detail.clone())
        }
        ActivityState::Compacting { detail } => active(format!("compacting · {detail}")),
        ActivityState::Streaming { chars } => {
            active(format!("receiving model output · {chars} chars"))
        }
        ActivityState::RetryWait {
            message,
            retry_at_unix,
        } => format!(
            "{} {message} · retrying in {} · esc to cancel",
            spinner_frame(activity_frame),
            format_remaining(*retry_at_unix)
        ),
        ActivityState::RunningTool { name } => active(tool_activity_label(name)),
        ActivityState::WaitingPermission { name } => active(format!(
            "waiting for permission · {}",
            tool_activity_label(name)
        )),
        ActivityState::Cancelling => active("cancelling".to_owned()),
    }
}

fn format_round(round: Option<u32>) -> String {
    round.map_or_else(String::new, |round| format!(" · round {round}"))
}

fn format_activity_elapsed(elapsed: std::time::Duration) -> String {
    let millis = elapsed.as_millis();
    if millis < 1_000 {
        format!("{millis}ms")
    } else {
        format!("{:.1}s", elapsed.as_secs_f64())
    }
}

/// The time left until `at_unix`, to the second in the last hour.
fn format_remaining(at_unix: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    format_countdown(at_unix.saturating_sub(now))
}

fn format_countdown(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m {:02}s", seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

fn tool_activity_label(tool_name: &str) -> String {
    format!("tool {tool_name}")
}

/// Cells the activity shimmer highlights at once.
const SHIMMER_CELLS: usize = 3;

/// The activity row: the spinner frame, then a verb (one per busy period, with an ellipsis)
/// or the detailed activity label, then the busy period's elapsed time in muted text. A
/// shimmering theme sweeps a highlight across the verb or label as motion allows.
fn activity_line(app: &BmuxApp, theme: &TuiTheme, now: std::time::Instant) -> Line {
    use unicode_segmentation::UnicodeSegmentation as _;
    let chrome = app.presented_theme().unit_chrome.activity;
    let (spinner_style, text_style, shimmer_style) =
        theme.activity_styles(app.presented_theme().surfaces);
    let step = app.spinner_step();
    let frame = chrome.spinner.map_or_else(
        || spinner_frame(step).to_owned(),
        |frames| {
            let frames: Vec<&str> = frames.as_str().graphemes(true).collect();
            frames
                .get(step % frames.len().max(1))
                .copied()
                .unwrap_or_default()
                .to_owned()
        },
    );
    let elapsed = app.busy_since().map_or(std::time::Duration::ZERO, |since| {
        now.saturating_duration_since(since)
    });
    let busy_periods = usize::try_from(app.busy_periods()).unwrap_or_default();
    let verb = chrome
        .verbs
        .cycled(busy_periods)
        .filter(|_| app.managed_execution_session().is_none())
        // A countdown is worth more than a verb.
        .filter(|_| !matches!(app.activity(), ActivityState::RetryWait { .. }));
    let text = verb.map_or_else(
        || {
            let label = foreground_label(app);
            // The label leads with its own spinner frame; the row draws the theme's.
            label
                .split_once(' ')
                .map_or_else(|| label.clone(), |(_, rest)| rest.to_owned())
        },
        |verb| format!("{verb}…"),
    );
    let mut spans = vec![Span::styled(frame, spinner_style), Span::raw(" ")];
    if chrome.shimmer
        && !matches!(
            app.motion_policy().motion(),
            bcode_tui_theme::chrome::Motion::None
        )
    {
        let graphemes: Vec<&str> = text.graphemes(true).collect();
        let cycle = graphemes.len().saturating_add(SHIMMER_CELLS * 2).max(1);
        let start = step % cycle;
        for (index, grapheme) in graphemes.iter().enumerate() {
            let lit = index.saturating_add(SHIMMER_CELLS) >= start && index < start;
            let style = if lit { shimmer_style } else { text_style };
            spans.push(Span::styled((*grapheme).to_owned(), style));
        }
    } else {
        spans.push(Span::styled(text, text_style));
    }
    if verb.is_some() {
        spans.push(Span::styled(
            format!(" ({})", format_activity_elapsed_seconds(elapsed)),
            theme.muted,
        ));
    }
    Line::from_spans(spans)
}

/// Whole seconds of a busy period, as activity rows show them (`12s`).
fn format_activity_elapsed_seconds(elapsed: std::time::Duration) -> String {
    format!("{}s", elapsed.as_secs())
}

/// The spinner frame for the `activity_frame`th activity tick.
fn spinner_frame(activity_frame: usize) -> &'static str {
    // Frames repeat, so only the position within a cycle matters.
    let step = u32::try_from(activity_frame % 1_000).unwrap_or_default();
    SPINNER.frame(SPINNER.interval() * step)
}

fn render_composer(app: &mut BmuxApp, area: Rect, frame: &mut PaintCx<'_, '_>, theme: &TuiTheme) {
    if area.is_empty() {
        return;
    }
    let state = RefCell::new(app.composer_state().clone());
    let policy = composer_policy();
    let placeholder = app
        .limit_wait_text(&chrono::Local::now())
        .unwrap_or_else(|| {
            theme.composer.placeholder.map_or_else(
                || {
                    app.managed_label().map_or_else(
                        || super::composer_submit::DEFAULT_PLACEHOLDER.to_owned(),
                        |label| format!("Ask {label}…"),
                    )
                },
                |placeholder| placeholder.as_str().to_owned(),
            )
        });
    // Keyboard ownership is stable across cursor blink phases.
    let focused =
        !app.child_panel_focused() && !app.composer_submit.is_open() && !app.page_keyboard_focus();
    let mut chrome = *theme;
    if !focused {
        chrome.composer_frame = theme.border;
        chrome.composer_surface = app.presented_theme().canvas;
        chrome.focused = theme.muted;
    } else if app.child_panel_open() {
        chrome.composer_frame = theme.focused.add_modifier(Modifier::BOLD);
    }
    let panel = super::composer_submit::panel(
        &state,
        &policy,
        &app.composer_submit,
        &super::composer_submit::ComposerPresentation {
            theme: chrome,
            focused,
            enabled: !app.composer().text().trim().is_empty(),
            size: area.size(),
        },
        &placeholder,
    );
    let layout = panel.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
    app.composer_submit.record_layout(&layout, area);
    frame.with_child(
        i32::from(area.x),
        i64::from(area.y),
        LocalRect::new(0, 0, area.width, area.height),
        |cx| panel.paint(&layout, cx),
    );
    drop(panel);
    *app.composer_state_mut() = state.into_inner();
    let inner = editor_rect(&layout, area);
    app.set_composer_content_area(inner);
    let exclusion =
        super::composer_submit::trailing_exclusion(area.size(), theme.composer.controls);
    for region in [
        Rect::new(
            inner.x,
            inner.y,
            inner.width,
            inner.height.saturating_sub(1),
        ),
        Rect::new(
            inner.x,
            inner.bottom().saturating_sub(1),
            inner.width.saturating_sub(exclusion),
            inner.height.min(1),
        ),
    ] {
        frame.push_hit(
            HitRegion::new("composer", region)
                .role(HitRole::TextInput)
                .layer(1),
        );
    }
    if !focused || !app.cursor_visible() {
        frame.set_cursor(bmux_tui::geometry::Point::new(inner.x, inner.y), false);
    }
}

#[cfg(test)]
mod header_tests {
    use super::*;

    fn text(spans: &[Span]) -> String {
        spans.iter().map(|span| span.content.as_str()).collect()
    }

    #[test]
    fn full_frame_contains_build_version_in_header() {
        let mut app = BmuxApp::new_with_history(None, &[], &[]);
        let mut buffer = bmux_tui::buffer::Buffer::empty(Rect::new(0, 0, 160, 24));
        render(
            &mut app,
            &mut bmux_tui::paint::PaintCx::new(&mut Frame::new(&mut buffer)),
        );
        let header = buffer.row_symbols(0).expect("header row");
        assert!(header.contains(super::super::build_info().display_version()));
    }

    #[test]
    fn header_shows_build_version_when_space_is_available() {
        let app = BmuxApp::new_with_history(None, &[], &[]);
        let rendered = text(&header_spans(&app, 200, &TuiTheme::for_app(&app)));
        drop(app);
        assert!(rendered.contains("bcode"));
        assert!(rendered.contains(super::super::build_info().display_version()));
    }

    #[test]
    fn header_omits_build_version_before_required_context() {
        let app = BmuxApp::new_with_history(None, &[], &[]);
        let rendered = text(&header_spans(&app, 50, &TuiTheme::for_app(&app)));
        assert!(rendered.contains("bcode"));
        assert!(rendered.contains(app.display_agent_id()));
        drop(app);
        assert!(!rendered.contains(super::super::build_info().display_version()));
        assert!(!rendered.ends_with(" · "));
    }
}
