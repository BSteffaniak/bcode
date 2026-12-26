//! The review visual system: one [`ReviewTheme`] with semantic roles, derived from the host's
//! component styles, and the icon set chosen by presentation policy.
//!
//! * Every role is derived from a few semantic [`Tiers`] (surfaces, text levels, accents),
//!   which come from the host theme's component styles, so the review matches the rest of
//!   Bcode under any theme. Without a host theme the review derives the same tiers from a
//!   built-in dark seed palette.
//! * Warning color means "needs you" (a pending decision, unsaved comments, a failure);
//!   status roles never use it: a modified file takes the accent, a renamed one the second
//!   accent.
//! * Panels are rounded unless the theme chooses border glyphs; a focused panel's border and
//!   title take the accent, an unfocused title is muted.
//! * Roles cover file status, `+`/`−` counts and change bars, comment badges, the gutter, hunk
//!   headers, gap rows, sticky headers, the cursor line versus a selected range, pane borders
//!   (focused or not), and muted metadata. BMUX component styles (tree, panels, badges, progress,
//!   key hints, status bar, toasts, the publish button) are derived from the same theme.
//! * [`Icons`] hold every glyph the review paints outside file content, with an ASCII set for
//!   terminals or fonts without the Unicode symbols ([`IconStyle`], a user setting).

mod load;
mod tiers;

pub use load::{DEFAULT_THEME, HostTheme};
pub use tiers::Tiers;

use bcode_code_review_models::ReviewFileStatus;
use bcode_syntax_render::{SyntaxPalette, SyntaxRole};
use bcode_tui_theme::components::{ComponentStyles, FileChromeRoles, ThreadCardRoles};
use bmux_color::{Oklab, Rgb};
use bmux_tui::capabilities::TerminalColorDepth;
use bmux_tui::chrome::BorderSet;
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::badge::BadgeStyles;
use bmux_tui_components::button::ButtonStyles;
use bmux_tui_components::diff_viewer::DiffViewerStyle;
use bmux_tui_components::key_hint_bar::KeyHintBarStyles;
use bmux_tui_components::menu::MenuPolicy;
use bmux_tui_components::panel_group::PanelGroupStyles;
use bmux_tui_components::progress_bar::ProgressBarStyles;
use bmux_tui_components::scrollbar::ScrollbarStyles;
use bmux_tui_components::selectable_list::SelectableListHighlightPolicy;
use bmux_tui_components::split_button::SplitButtonStyles;
use bmux_tui_components::status_bar::StatusBarStyles;
use bmux_tui_components::theme::{
    ComponentChrome, ComponentSurfaces, ComponentTheme, ComponentThemeSeed,
};
use bmux_tui_components::toast_stack::ToastStackStyles;
use bmux_tui_components::tree_view::{TreeViewSelectionBar, TreeViewStyles};
use serde::Deserialize;

/// Which glyph set the review paints.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IconStyle {
    /// Unicode symbols (the default).
    #[default]
    Unicode,
    /// Plain ASCII, for terminals or fonts without the Unicode symbols.
    Ascii,
}

/// Every glyph the review paints outside of file content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Icons {
    /// A viewed file.
    pub viewed: &'static str,
    /// A file not viewed yet.
    pub unviewed: &'static str,
    /// Comment threads.
    pub thread: &'static str,
    /// Draft comments.
    pub draft: &'static str,
    /// AI answers.
    pub ai: &'static str,
    /// The review assistant (the Ask AI button and the panel's title).
    pub assistant: &'static str,
    /// Accent bar at the start of a file header.
    pub accent_bar: &'static str,
    /// Separator between metadata parts.
    pub separator: &'static str,
    /// Rename arrow between the old and the new path.
    pub rename: &'static str,
    /// Minus sign of removed-line counts.
    pub minus: &'static str,
    /// Rule drawn around gap labels.
    pub gap_rule: &'static str,
    /// Rule of the banner that starts each stack layer.
    pub banner_rule: &'static str,
    /// Reveal lines above.
    pub reveal_up: &'static str,
    /// Reveal lines below.
    pub reveal_down: &'static str,
    /// Reveal a small gap entirely.
    pub reveal_all: &'static str,
    /// Elided or loading content.
    pub ellipsis: &'static str,
    /// Filled cell of a change bar.
    pub bar_filled: &'static str,
    /// Empty cell of a change bar.
    pub bar_empty: &'static str,
    /// Filled cell of the viewed progress bar.
    pub progress_filled: &'static str,
    /// Empty cell of the viewed progress bar.
    pub progress_empty: &'static str,
    /// Menu toggle of the publish button.
    pub menu: &'static str,
    /// Bar marking the selected row of a list or tree.
    pub selection_bar: &'static str,
    /// Prompt of the file filter.
    pub filter: &'static str,
    /// A panel's minimize control.
    pub panel_minimize: &'static str,
    /// A minimized panel's restore control.
    pub panel_unminimize: &'static str,
    /// A panel's maximize control.
    pub panel_maximize: &'static str,
    /// A maximized panel's restore control.
    pub panel_restore: &'static str,
    /// A panel's close control.
    pub panel_close: &'static str,
    /// The cap before a panel's window controls, joining its border.
    pub panel_cap_start: &'static str,
    /// The cap after a panel's window controls, joining its border.
    pub panel_cap_end: &'static str,
    /// A collapsed group (the menu toggle marks an expanded one).
    pub collapsed: &'static str,
    /// A running tool call.
    pub running: &'static str,
    /// A failed tool call.
    pub failed: &'static str,
    /// Rule before a line of tool output.
    pub output: &'static str,
    /// An error.
    pub alert: &'static str,
    /// An approval.
    pub approved: &'static str,
    /// A request for changes.
    pub changes: &'static str,
    /// A review still needed.
    pub awaiting: &'static str,
    /// Checks.
    pub checks: &'static str,
    /// Opens a web page.
    pub external: &'static str,
    /// Something new since last looked at.
    pub new: &'static str,
    /// Gutter bar of a line new since a comparison's baseline (one cell wide).
    pub since_bar: &'static str,
    /// A layer changed since a comparison's baseline.
    pub since_changed: &'static str,
    /// A layer only rebased since the baseline.
    pub since_rebased: &'static str,
    /// A layer at the same version as the baseline: never the approval or viewed check mark,
    /// which share its tab.
    pub since_unchanged: &'static str,
    /// A layer the reviewer never looked at.
    pub since_new_to_you: &'static str,
    /// A layer whose rebase could not be taken out.
    pub since_with_rebase: &'static str,
    /// A layer whose baseline commits are gone.
    pub since_unavailable: &'static str,
    /// A push of the stack on the push timeline that only rebased layers.
    pub tick: &'static str,
    /// A push of the stack that changed some layer's own change.
    pub tick_changed: &'static str,
    /// Steps to an earlier version.
    pub step_back: &'static str,
    /// Steps to a later version.
    pub step_forward: &'static str,
    /// The upper half of a cell: a card's bottom edge.
    pub half_upper: &'static str,
    /// The lower half of a cell: the lip of the next card.
    pub half_lower: &'static str,
    /// A plain rule between files.
    pub file_rule: &'static str,
    /// Name of the BMUX spinner preset of busy items (`braille` or `ascii`).
    pub spinner: &'static str,
    /// A guide citation whose quoted text checked out. Never the viewed or approval mark.
    pub guide_verified: &'static str,
    /// A guide citation not checked (no quote, or a problem), shown dimmed.
    pub guide_unverified: &'static str,
    /// A guide section or citation that no longer matches the code.
    pub guide_stale: &'static str,
    /// The guide itself: its panel and its chip.
    pub guide_marker: &'static str,
}

impl Icons {
    /// Unicode glyphs.
    pub const UNICODE: Self = Self {
        viewed: "✓",
        unviewed: "○",
        thread: "💬",
        draft: "✎",
        ai: "✦",
        assistant: "✦",
        accent_bar: "▍",
        separator: " · ",
        rename: " → ",
        minus: "−",
        gap_rule: "┄",
        banner_rule: "━",
        reveal_up: "↑",
        reveal_down: "↓",
        reveal_all: "↕",
        ellipsis: "⋯",
        bar_filled: "■",
        bar_empty: "·",
        progress_filled: "▰",
        progress_empty: "▱",
        menu: "▾",
        selection_bar: "▌",
        filter: "⌕",
        panel_minimize: "▾",
        panel_unminimize: "▸",
        panel_maximize: "⤢",
        panel_restore: "⤡",
        panel_close: "×",
        panel_cap_start: "┤",
        panel_cap_end: "├",
        collapsed: "▸",
        running: "◌",
        failed: "✗",
        output: "│",
        alert: "⚠",
        approved: "✓",
        changes: "✕",
        awaiting: "◌",
        checks: "●",
        external: "↗",
        new: "•",
        since_bar: "▎",
        since_changed: "●",
        since_rebased: "○",
        since_unchanged: "=",
        since_new_to_you: "+",
        since_with_rebase: "≈",
        since_unavailable: "?",
        tick: "│",
        tick_changed: "┃",
        step_back: "◂",
        step_forward: "▸",
        half_upper: "▀",
        half_lower: "▄",
        file_rule: "─",
        spinner: "braille",
        guide_verified: "◈",
        guide_unverified: "◇",
        guide_stale: "⚠",
        guide_marker: "§",
    };

    /// ASCII glyphs.
    pub const ASCII: Self = Self {
        viewed: "v",
        unviewed: "o",
        thread: "\"",
        draft: "~",
        ai: "AI",
        assistant: "*",
        accent_bar: "|",
        separator: " | ",
        rename: " -> ",
        minus: "-",
        gap_rule: "-",
        banner_rule: "=",
        reveal_up: "^",
        reveal_down: "v",
        reveal_all: "<>",
        ellipsis: "...",
        bar_filled: "|",
        bar_empty: ".",
        progress_filled: ":",
        progress_empty: ".",
        menu: "v",
        selection_bar: ">",
        filter: "/",
        panel_minimize: "v",
        panel_unminimize: ">",
        panel_maximize: "+",
        panel_restore: "=",
        panel_close: "x",
        panel_cap_start: "|",
        panel_cap_end: "|",
        collapsed: ">",
        running: "*",
        failed: "x",
        output: "|",
        alert: "!",
        approved: "ok",
        changes: "x",
        awaiting: "o",
        checks: "*",
        external: "->",
        new: "!",
        since_bar: "|",
        since_changed: "*",
        since_rebased: "o",
        since_unchanged: "=",
        since_new_to_you: "+",
        since_with_rebase: "~=",
        since_unavailable: "?",
        tick: "|",
        tick_changed: "#",
        step_back: "<",
        step_forward: ">",
        half_upper: "-",
        half_lower: "-",
        file_rule: "-",
        spinner: "ascii",
        guide_verified: "#",
        guide_unverified: "?",
        guide_stale: "!",
        guide_marker: "S",
    };

    /// The glyph set of `style`.
    #[must_use]
    pub const fn for_style(style: IconStyle) -> Self {
        match style {
            IconStyle::Unicode => Self::UNICODE,
            IconStyle::Ascii => Self::ASCII,
        }
    }
}

/// Semantic styles of the review screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewTheme {
    /// Semantic tiers every role below is derived from.
    pub tiers: Tiers,
    /// Component theme every BMUX component style below is derived from.
    pub component: ComponentTheme,
    /// Component theme of content inside overlays (pickers, the palette, menus), whose canvas
    /// is the overlay.
    pub overlay_component: ComponentTheme,
    /// Diff rows: text, gutter, markers, row tints, and emphasis.
    pub diff: DiffViewerStyle,
    /// Canvas behind the review.
    pub canvas: Style,
    /// Primary text.
    pub text: Style,
    /// Headings.
    pub title: Style,
    /// Title of an unfocused pane.
    pub pane_title: Style,
    /// Title of the focused pane.
    pub pane_title_focused: Style,
    /// A neutral pill (a chip of metadata).
    pub pill: Style,
    /// A pill that stands out: the current mode or a count that matters.
    pub pill_accent: Style,
    /// A pill for something that needs the reviewer.
    pub pill_warning: Style,
    /// Bar marking the selected row of a list or tree.
    pub selection_bar: Style,
    /// Accent for current items.
    pub accent: Style,
    /// Secondary metadata.
    pub muted: Style,
    /// Failed or unavailable content.
    pub error: Style,
    /// Something that needs the reviewer (unsaved work, new commits, a stale review).
    pub notice: Style,
    /// File notices (binary, truncated): information, not a request.
    pub file_notice: Style,
    /// Added-file status.
    pub status_added: Style,
    /// Modified-file status.
    pub status_modified: Style,
    /// Deleted-file status.
    pub status_deleted: Style,
    /// Renamed or copied file status.
    pub status_renamed: Style,
    /// Binary-file marker.
    pub status_binary: Style,
    /// Unknown status.
    pub status_unknown: Style,
    /// File path of a file not viewed yet.
    pub path: Style,
    /// File path of a viewed file.
    pub path_viewed: Style,
    /// Directory name in the file tree.
    pub directory: Style,
    /// Added line count.
    pub additions: Style,
    /// Removed line count.
    pub deletions: Style,
    /// Added share of a change bar.
    pub bar_added: Style,
    /// Removed share of a change bar.
    pub bar_removed: Style,
    /// Unused cells of a change bar.
    pub bar_empty: Style,
    /// Draft comment badge.
    pub badge_draft: Style,
    /// Open thread badge.
    pub badge_open: Style,
    /// Resolved thread badge.
    pub badge_resolved: Style,
    /// Outdated thread badge.
    pub badge_outdated: Style,
    /// AI answer badge.
    pub badge_ai: Style,
    /// Viewed marker.
    pub viewed: Style,
    /// Line numbers and gutter.
    pub gutter: Style,
    /// Hunk header text.
    pub hunk: Style,
    /// Hunk header row fill (it stays pinned below the file header).
    pub hunk_fill: Style,
    /// File headers, the breaks between files, and the pinned headers' edge.
    pub files: FileStyles,
    /// Frames of thread cards.
    pub threads: ThreadStyles,
    /// Source and stack-layer header.
    pub source_header: Style,
    /// Gap row text.
    pub gap: Style,
    /// Interactive gap segments.
    pub gap_action: Style,
    /// Thread and agent rows.
    pub thread: Style,
    /// Cursor line (background only, layered over the row).
    pub cursor: Style,
    /// Selected line range (background only), distinct from the cursor line.
    pub selection: Style,
    /// A search match in diff content.
    pub search_match: Style,
    /// The current search match.
    pub search_current: Style,
    /// Pane border.
    pub border: Style,
    /// Border of the focused pane.
    pub border_focused: Style,
    /// Header bar fill and title.
    pub header_bar: Style,
    /// Footer bar fill.
    pub footer: Style,
    /// Filter input text.
    pub input: Style,
    /// Filter placeholder text.
    pub placeholder: Style,
    /// Scrollbar of the review list.
    pub scrollbar: ScrollbarStyles,
    /// Scrollbar mark of a thread.
    pub mark_thread: Style,
    /// Scrollbar mark of the current file.
    pub mark_file: Style,
    /// File tree rows while the file panel has focus.
    pub tree_focused: TreeViewStyles,
    /// File tree rows while another pane has focus.
    pub tree: TreeViewStyles,
    /// Panel dividers.
    pub panels: PanelGroupStyles,
    /// Source chips and badges.
    pub badges: BadgeStyles,
    /// Viewed progress bar.
    pub progress: ProgressBarStyles,
    /// Footer key hints.
    pub hints: KeyHintBarStyles,
    /// Footer status messages.
    pub status: StatusBarStyles,
    /// Toast notifications.
    pub toasts: ToastStackStyles,
    /// Publish button.
    pub publish: SplitButtonStyles,
    /// What a comparison marks: lines new since its baseline, its markers and summaries.
    pub since: SinceStyles,
    /// What a guided review marks: citation badges and the current section's lines.
    pub guide: GuideStyles,
    /// Glyphs.
    pub icons: Icons,
}

/// Styles of a guided review (see `docs/code-review-guide.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuideStyles {
    /// The gutter of lines the current section cites: a tint of the accent.
    pub focus: Style,
    /// The badge of a verified citation.
    pub badge: Style,
    /// The badge of a citation not verified: dimmed.
    pub unverified: Style,
    /// What says cited code is outside the change (unchanged, outside the review).
    pub context: Style,
    /// A citation problem, or a section whose code changed.
    pub problem: Style,
    /// The active citation's raised card.
    pub lift: LiftStyles,
}

/// How the active guide citation lifts off the diff: a raised card with a titled edge and a
/// drop shadow, its lines on a brighter surface, the code around it faded back.
///
/// * `edge` is the accent; the tab's number is an accent pill and its label strong text.
/// * The surface moves the cited rows' backgrounds toward the text color on a dark canvas
///   ([`LIFT_DARK_SHARE`]) and toward white on a light one ([`LIFT_LIGHT_SHARE`]; toward the
///   accent when the canvas is already white), so diff tints keep their hue.
/// * The shadow is the canvas stepped toward black until it reads ([`SHADOW_CONTRAST`]); on a
///   canvas too dark for that, nearly black ([`SHADOW_DEEPEST`]), set off by the lighter card.
///   Without an RGB canvas it is the dim tier's color, and without colors there is no shadow.
/// * Surrounding code fades toward its background by [`LIFT_FADE`] (dimmed text without
///   RGB colors).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiftStyles {
    /// The card's edges.
    pub edge: Style,
    /// The tab's citation number.
    pub number: Style,
    /// The tab's label.
    pub label: Style,
    /// The shadow: the shadow tone over the canvas.
    pub shadow: Option<Style>,
    /// What the card's surface moves toward, and how far (in thousandths).
    pub surface: Option<(Color, u16)>,
    /// How far code outside the card fades toward its background (in thousandths).
    pub fade: u16,
    /// The canvas, for cells without a background of their own.
    pub base: Option<Color>,
    /// The text color, for cells without a foreground of their own.
    pub ink: Option<Color>,
}

/// Styles of a comparison's marks (see `docs/review-stack-history.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SinceStyles {
    /// Diff rows of lines new since the baseline: the diff styles with a stronger row tint.
    pub diff: DiffViewerStyle,
    /// The gutter bar of such lines.
    pub bar: Style,
    /// Badges saying what changed since the baseline.
    pub badge: Style,
    /// A comparison's summary line and removed-since markers.
    pub note: Style,
    /// Diff rows of lines new since the baseline in the strong mark style: a stronger tint.
    pub strong_diff: DiffViewerStyle,
    /// The gutter bar and `new` label in the strong mark style.
    pub strong_bar: Style,
    /// The words of a line that changed since the baseline line it replaced.
    pub word: Style,
    /// Patched over the content of code removed since the baseline shown inline.
    pub removed_inline: Style,
    /// Patched over hunks with nothing new since the baseline, when they are dimmed.
    pub seen: Style,
    /// A hunk header's label of what in it is new since the baseline.
    pub label: Style,
}

/// Share of the accent in the background of a selected line range.
const RANGE_ACCENT_SHARE: f64 = 0.30;

/// Seed of the built-in palette used without a host theme.
const DEFAULT_SEED: ComponentThemeSeed = ComponentThemeSeed {
    background: Rgb {
        r: 24,
        g: 26,
        b: 33,
    },
    foreground: Rgb {
        r: 214,
        g: 218,
        b: 228,
    },
    accent: Rgb {
        r: 122,
        g: 162,
        b: 247,
    },
    info: Rgb {
        r: 125,
        g: 207,
        b: 255,
    },
    success: Rgb {
        r: 158,
        g: 206,
        b: 106,
    },
    warning: Rgb {
        r: 224,
        g: 175,
        b: 104,
    },
    error: Rgb {
        r: 247,
        g: 118,
        b: 142,
    },
};

impl ReviewTheme {
    /// Theme for the host's component `styles` (or the built-in palette without them) with
    /// `icons`.
    #[must_use]
    pub fn derive(styles: Option<&ComponentStyles>, icons: IconStyle) -> Self {
        let Some(styles) = styles else {
            let component = ComponentTheme::derive(DEFAULT_SEED);
            return Self::from_parts(
                component,
                DiffViewerStyle {
                    hunk: component.info,
                    ..DiffViewerStyle::default()
                },
                Icons::for_style(icons),
            );
        };
        let component = styles.component;
        // Second hues, most preferred first: syntax keyword and type colors read as distinct
        // categories in most palettes; info and link are the fallbacks every theme has.
        let alternates: Vec<Color> = [
            Some(styles.syntax.keyword.to_tui()),
            Some(styles.syntax.type_name.to_tui()),
            component.info.fg,
            component.link.fg,
        ]
        .into_iter()
        .flatten()
        .filter(|color| *color != Color::Default)
        .collect();
        let tiers = Tiers::derive(&component, styles.control_focused.fg, &alternates);
        let mut theme = Self::from_tiers(tiers, component, styles.diff, Icons::for_style(icons));
        theme.since = since_styles(
            &tiers,
            &component,
            &theme.diff,
            &syntax_inks(&styles.syntax),
        );
        theme.files = FileStyles::of(&tiers, styles.files);
        theme.threads = ThreadStyles::of(&tiers, &component, styles.threads);
        theme
    }

    /// Theme from a component theme and diff styles, with tiers derived from the component
    /// theme alone.
    #[must_use]
    pub fn from_parts(component: ComponentTheme, diff: DiffViewerStyle, icons: Icons) -> Self {
        let alternates: Vec<Color> = [component.info.fg, component.link.fg]
            .into_iter()
            .flatten()
            .collect();
        let tiers = Tiers::derive(&component, None, &alternates);
        Self::from_tiers(tiers, component, diff, icons)
    }

    /// Theme from `tiers`, the component theme they came from, and diff styles.
    #[must_use]
    pub fn from_tiers(
        tiers: Tiers,
        component: ComponentTheme,
        diff: DiffViewerStyle,
        icons: Icons,
    ) -> Self {
        let overlay_component = overlay_component(&component, &tiers);
        let component = review_component(&component, &tiers);
        let bold = |style: Style| style.add_modifier(Modifier::BOLD);
        let accent_bg = |style: Style| style.fg.map_or(style, |fg| Style::new().bg(fg));
        // The cursor line is the theme's (inactive) selection; a selected range is the accent
        // mixed into the canvas, so the two never coincide.
        let cursor_bg = component
            .selected_inactive
            .bg
            .or(component.selected.bg)
            .or(tiers.surface_alt.bg)
            .unwrap_or(Color::Rgb(44, 48, 60));
        let selection_bg = mixed(tiers.accent.fg, tiers.canvas.bg, RANGE_ACCENT_SHARE)
            .or(component.selected.bg)
            .filter(|selection| *selection != cursor_bg)
            .unwrap_or(Color::Rgb(54, 70, 110));
        // Counts and change bars use the diff's own added/removed colors, so the tree, the
        // headers, and the rows agree.
        // A theme whose diff roles carry only modifiers (no colors) keeps those modifiers.
        let added = fg_only(diff.added).unwrap_or_else(|| component.success.patch(diff.added));
        let removed = fg_only(diff.removed).unwrap_or_else(|| component.error.patch(diff.removed));
        // Rows paint the theme's row text color, when it has one, over their fills.
        let diff = bcode_tui_components::diff_viewer::with_row_text(diff);
        let gutter = diff.muted;
        let components = components(&component, &tiers, cursor_bg);
        Self {
            tiers,
            component,
            overlay_component,
            diff: DiffViewerStyle {
                muted: gutter,
                ..diff
            },
            canvas: tiers.canvas,
            text: tiers.text,
            title: bold(tiers.accent),
            pane_title: bold(tiers.muted),
            pane_title_focused: bold(tiers.accent),
            pill: pill(&tiers),
            pill_accent: tiers.on_accent,
            pill_warning: pill_warning(&component, &tiers),
            selection_bar: bold(tiers.accent),
            accent: tiers.accent,
            muted: tiers.muted,
            error: component.error,
            notice: component.warning,
            file_notice: tiers.muted.add_modifier(Modifier::ITALIC),
            status_added: bold(added),
            status_modified: modified_status(&tiers, [component.warning, added, removed]),
            status_deleted: bold(removed),
            status_renamed: bold(tiers.accent_alt),
            status_binary: tiers.muted.add_modifier(Modifier::ITALIC),
            status_unknown: tiers.muted,
            path: tiers.strong,
            path_viewed: tiers.muted,
            directory: tiers.strong,
            additions: added,
            deletions: removed,
            bar_added: added,
            bar_removed: removed,
            bar_empty: tiers.dim,
            badge_draft: bold(tiers.accent_alt),
            badge_open: bold(component.info),
            badge_resolved: bold(component.success),
            badge_outdated: tiers.muted.add_modifier(Modifier::ITALIC),
            badge_ai: bold(tiers.accent).add_modifier(Modifier::ITALIC),
            viewed: bold(component.success),
            gutter,
            hunk: diff.hunk,
            hunk_fill: tiers.canvas.patch(diff.hunk),
            files: FileStyles::of(&tiers, FileChromeRoles::default()),
            threads: ThreadStyles::of(&tiers, &component, ThreadCardRoles::default()),
            source_header: bold(tiers.accent),
            gap: tiers.dim,
            gap_action: bold(component.link),
            thread: component.info,
            cursor: Style::new().bg(cursor_bg),
            selection: Style::new().bg(selection_bg),
            search_match: Style::new()
                .fg(Color::Rgb(20, 20, 20))
                .bg(component.warning.fg.unwrap_or(Color::Yellow)),
            search_current: accent_bg(tiers.accent)
                .patch(tiers.on_accent)
                .add_modifier(Modifier::BOLD),
            border: component.border,
            border_focused: tiers.accent,
            header_bar: tiers.surface_alt,
            footer: tiers.surface_alt.patch(tiers.muted),
            input: tiers.text,
            placeholder: tiers.dim.add_modifier(Modifier::ITALIC),
            scrollbar: components.scrollbar,
            mark_thread: component.info,
            mark_file: tiers.accent,
            tree_focused: components.tree_focused,
            tree: components.tree,
            panels: components.panels,
            badges: components.badges,
            progress: components.progress,
            hints: components.hints,
            status: components.status,
            toasts: components.toasts,
            publish: components.publish,
            since: since_styles(&tiers, &component, &diff, &[]),
            guide: guide_styles(&tiers, &component),
            icons,
        }
    }

    /// This theme for a terminal showing `depth` colors.
    ///
    /// Without colors, the cues that relied on a background alone get a modifier: the cursor
    /// line and the selected range are reversed, search matches underlined, filled pills and
    /// the publish button reversed, and selected rows keep their selection bar.
    #[must_use]
    pub fn for_color_depth(mut self, depth: TerminalColorDepth) -> Self {
        if depth == TerminalColorDepth::Monochrome {
            self.cursor = self.cursor.add_modifier(Modifier::REVERSED);
            self.selection = self
                .selection
                .add_modifier(Modifier::REVERSED | Modifier::UNDERLINE);
            self.search_match = self.search_match.add_modifier(Modifier::UNDERLINE);
            self.search_current = self
                .search_current
                .add_modifier(Modifier::UNDERLINE | Modifier::REVERSED);
            self.tree_focused.selected = self.tree_focused.selected.add_modifier(Modifier::BOLD);
            self.pill_accent = self.pill_accent.add_modifier(Modifier::REVERSED);
            self.publish.button.normal =
                self.publish.button.normal.add_modifier(Modifier::REVERSED);
            // No colors, no desk: cards fall back to a rule.
            self.files.desk = Style::new();
            // Nor a shadow or surface: the raised card keeps its edges and title.
            self.guide.lift.shadow = None;
            self.guide.lift.surface = None;
            self.threads.background = None;
            // An unviewed or waiting thread's frame is bold instead of colored.
            self.threads.unviewed = self.threads.unviewed.add_modifier(Modifier::BOLD);
            self.threads.waiting = self.threads.waiting.add_modifier(Modifier::BOLD);
        }
        self
    }

    /// `policy` with the selection bar as its highlight symbol.
    #[must_use]
    pub const fn menu_policy(&self, mut policy: MenuPolicy) -> MenuPolicy {
        policy.list.highlight = SelectableListHighlightPolicy::new(self.icons.selection_bar, true)
            .styled(self.selection_bar);
        policy
    }

    /// Cells the selection bar takes before the text of every menu row (see
    /// [`Self::menu_policy`]).
    #[must_use]
    pub fn selection_bar_width(&self) -> u16 {
        u16::try_from(bmux_tui::text_width::display_width(
            self.icons.selection_bar,
        ))
        .unwrap_or(u16::MAX)
    }

    /// The selection bar of trees and lists.
    #[must_use]
    pub const fn tree_selection_bar(&self) -> TreeViewSelectionBar {
        TreeViewSelectionBar::new(self.icons.selection_bar, self.selection_bar)
    }

    /// A pane title, ` title `: accent when the pane has focus, muted otherwise.
    #[must_use]
    pub fn pane_title(&self, title: &str, focused: bool) -> Line {
        let style = if focused {
            self.pane_title_focused
        } else {
            self.pane_title
        };
        Line::from_spans(vec![Span::styled(format!(" {title} "), style)])
    }

    /// A pane's right title, ` status `, in muted text; nothing when the status is empty.
    #[must_use]
    pub fn pane_status(&self, status: &str) -> Line {
        if status.is_empty() {
            return Line::default();
        }
        Line::from_spans(vec![Span::styled(format!(" {status} "), self.muted)])
    }

    /// Whether the theme has a desk color (cards need one).
    #[must_use]
    pub const fn has_desk(&self) -> bool {
        self.files.desk.bg.is_some()
    }

    /// The status letter as a pill: the status color as fill.
    #[must_use]
    pub fn status_pill(&self, status: ReviewFileStatus) -> Style {
        let style = self.status(status);
        style.fg.map_or_else(
            || style.add_modifier(Modifier::REVERSED),
            |fill| {
                Style::new()
                    .bg(fill)
                    .fg(on(fill, &self.tiers))
                    .add_modifier(Modifier::BOLD)
            },
        )
    }

    /// Style of a status.
    #[must_use]
    pub const fn status(&self, status: ReviewFileStatus) -> Style {
        match status {
            ReviewFileStatus::Added => self.status_added,
            ReviewFileStatus::Modified => self.status_modified,
            ReviewFileStatus::Deleted => self.status_deleted,
            ReviewFileStatus::Renamed | ReviewFileStatus::Copied => self.status_renamed,
            ReviewFileStatus::Unknown => self.status_unknown,
        }
    }
}

/// BMUX component styles of the review, from the same component theme as its roles.
struct Components {
    scrollbar: ScrollbarStyles,
    tree_focused: TreeViewStyles,
    tree: TreeViewStyles,
    panels: PanelGroupStyles,
    badges: BadgeStyles,
    progress: ProgressBarStyles,
    hints: KeyHintBarStyles,
    status: StatusBarStyles,
    toasts: ToastStackStyles,
    publish: SplitButtonStyles,
}

fn components(theme: &ComponentTheme, tiers: &Tiers, cursor_bg: Color) -> Components {
    let component = *theme;
    let bold = |style: Style| style.add_modifier(Modifier::BOLD);
    let tree = component.tree_view_styles();
    let button = tiers.on_accent;
    Components {
        scrollbar: ScrollbarStyles::from(component),
        // The selected file stands out while the panel has focus and stays marked (as the
        // cursor line is) otherwise.
        tree_focused: TreeViewStyles {
            selected: bold(component.selected),
            ..tree
        },
        tree: TreeViewStyles {
            selected: Style::new().bg(cursor_bg),
            ..tree
        },
        panels: PanelGroupStyles {
            divider: Style::new(),
            hovered_divider: tiers.accent,
            active_divider: bold(tiers.accent),
        },
        badges: BadgeStyles {
            default: pill(tiers),
            info: pill(tiers),
            success: pill(tiers).patch(fg_only(component.success).unwrap_or_default()),
            warning: pill(tiers).patch(fg_only(component.warning).unwrap_or_default()),
            error: pill(tiers).patch(fg_only(component.error).unwrap_or_default()),
            muted: pill(tiers).patch(tiers.muted),
        },
        progress: ProgressBarStyles {
            filled: component.success,
            empty: tiers.dim,
            label: tiers.strong,
            complete: bold(component.success),
            indeterminate: component.info,
            background: Style::new(),
        },
        hints: KeyHintBarStyles {
            key: bold(tiers.accent),
            label: tiers.muted,
            separator: tiers.dim,
            disabled: component.disabled,
            background: tiers.surface_alt,
        },
        status: StatusBarStyles {
            background: tiers.surface_alt,
            ..component.status_bar_styles()
        },
        toasts: ToastStackStyles {
            surface: tiers.overlay,
            ..component.toast_stack_styles()
        },
        // Publish is a filled button; its menu toggle shares the fill.
        publish: SplitButtonStyles {
            button: ButtonStyles {
                normal: button,
                focused: button.add_modifier(Modifier::UNDERLINE),
                hovered: button.add_modifier(Modifier::UNDERLINE),
                pressed: button.add_modifier(Modifier::REVERSED),
                disabled: tiers.surface_alt.patch(component.disabled),
            },
            menu: overlay_component(&component, tiers).into(),
            border: tiers.accent,
        },
    }
}

/// The component theme of the review's own surfaces: the tiers' canvas and overlay, rounded
/// panels unless the theme chooses glyphs, and accent focus.
fn review_component(component: &ComponentTheme, tiers: &Tiers) -> ComponentTheme {
    ComponentTheme {
        canvas: tiers.canvas,
        surfaces: ComponentSurfaces {
            normal: tiers.canvas,
            // BMUX pickers and toasts sit on the raised surface; the review shows them as
            // overlays.
            raised: tiers.overlay,
            overlay: tiers.overlay,
            scrim: component.surfaces.scrim,
        },
        accent: tiers.accent,
        title: tiers.accent.add_modifier(Modifier::BOLD),
        border_focused: tiers.accent,
        chrome: ComponentChrome {
            border_set: Some(component.chrome.border_set.unwrap_or(BorderSet::ROUNDED)),
            ..component.chrome
        },
        ..*component
    }
}

/// The component theme of content inside an overlay (lists in pickers, the palette, menus):
/// the overlay is their canvas.
fn overlay_component(component: &ComponentTheme, tiers: &Tiers) -> ComponentTheme {
    let review = review_component(component, tiers);
    ComponentTheme {
        canvas: tiers.overlay,
        surfaces: ComponentSurfaces {
            normal: tiers.overlay,
            ..review.surfaces
        },
        ..review
    }
}

/// The modified-file status: the accent, or neutral strong text when the accent is one of
/// the `taken` colors (warning, which means "needs you", or the added and removed colors).
fn modified_status(tiers: &Tiers, taken: [Style; 3]) -> Style {
    let accent = tiers.accent.fg;
    if accent.is_some() && taken.iter().any(|style| style.fg == accent) {
        tiers.strong
    } else {
        tiers.accent.add_modifier(Modifier::BOLD)
    }
}

/// Frames of thread cards, by the thread's state, and their fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadStyles {
    /// The card's fill: a surface just off the code's canvas, so a card stands apart from the
    /// code around it. None without colors.
    pub background: Option<Style>,
    /// Viewed.
    pub viewed: Style,
    /// Not viewed (or new comments since).
    pub unviewed: Style,
    /// Waiting on you.
    pub waiting: Style,
    /// Resolved.
    pub resolved: Style,
}

impl ThreadStyles {
    fn of(tiers: &Tiers, component: &ComponentTheme, roles: ThreadCardRoles) -> Self {
        let fg = |style: Style| style.fg.map_or(style, |fg| Style::new().fg(fg));
        Self {
            background: roles
                .background
                .and_then(|role| role.bg)
                .map(|bg| Style::new().bg(bg))
                .or_else(|| card_fill(tiers)),
            viewed: roles.border.unwrap_or_else(|| fg(component.border)),
            unviewed: roles.unviewed.unwrap_or_else(|| fg(tiers.accent)),
            waiting: roles.waiting.unwrap_or_else(|| fg(component.warning)),
            resolved: roles
                .resolved
                .unwrap_or_else(|| fg(component.success).add_modifier(Modifier::DIM)),
        }
    }
}

/// Contrast of a thread card's fill against the code's canvas.
const CARD_CONTRAST: f64 = 1.12;

/// A thread card's fill: the canvas stepped toward the text color just far enough to tell
/// apart ([`CARD_CONTRAST`]).
fn card_fill(tiers: &Tiers) -> Option<Style> {
    let (Some(Color::Rgb(r, g, b)), Some(Color::Rgb(tr, tg, tb))) =
        (tiers.canvas.bg, tiers.text.fg)
    else {
        return None;
    };
    let canvas = Rgb::new(r, g, b);
    let text = Rgb::new(tr, tg, tb);
    (1..=40)
        .map(|step| bmux_color::mix(text, canvas, f64::from(step) / 100.0))
        .find(|fill| fill.contrast_ratio(canvas) >= CARD_CONTRAST)
        .map(|fill| Style::new().bg(Color::from(fill)))
}

/// Share of the accent mixed into the canvas for file headers.
const FILE_HEADER_TINT: f64 = 0.16;
/// Contrast of the desk against the page: enough to see the cards, little enough to stay calm.
const DESK_CONTRAST: f64 = 1.18;

/// Styles of files' chrome. A theme sets them with the `source.file.*` roles; the rest are
/// derived from the tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStyles {
    /// File header row fill (it stays pinned at the top): the accent mixed into the canvas, so
    /// it differs from the header and footer bars and from content.
    pub header: Style,
    /// The desk between file cards. No fill when the theme has no RGB canvas to derive one from
    /// (see [`ReviewTheme::has_desk`]).
    pub desk: Style,
    /// A card's bottom edge: the page color over the desk.
    pub page_edge: Style,
    /// The lip of a card's header (and a folded card's bottom): the header color over the desk.
    pub lip: Style,
    /// The rule between files.
    pub rule: Style,
    /// The label on the rule.
    pub label: Style,
    /// The edge under the pinned headers.
    pub pinned_edge: Style,
}

impl FileStyles {
    fn of(tiers: &Tiers, roles: FileChromeRoles) -> Self {
        let header = roles
            .header
            .map_or_else(|| file_header_fill(tiers), |role| tiers.text.patch(role));
        let desk = roles.desk.unwrap_or_else(|| desk_fill(tiers));
        // An edge is drawn with half blocks: the color above (or below) as foreground, the
        // desk as background.
        let edge = |color: Option<Color>| match (color, desk.bg) {
            (Some(color), Some(_)) => desk.fg(color),
            _ => tiers.dim,
        };
        let page_edge = roles
            .edge
            .and_then(|role| role.fg)
            .map_or_else(|| edge(tiers.canvas.bg), |fg| edge(Some(fg)));
        Self {
            header,
            desk,
            page_edge,
            lip: edge(header.bg),
            rule: roles.edge.unwrap_or(tiers.dim),
            label: roles.label.unwrap_or(tiers.muted),
            pinned_edge: Style::new().add_modifier(Modifier::UNDERLINE),
        }
    }
}

/// The file header fill: the accent mixed into the canvas, else the raised surface.
fn file_header_fill(tiers: &Tiers) -> Style {
    mixed(tiers.accent.fg, tiers.canvas.bg, FILE_HEADER_TINT)
        .map_or(tiers.surface_alt, |bg| tiers.text.bg(bg))
}

/// The desk between files: the canvas stepped just far enough to tell apart
/// ([`DESK_CONTRAST`]): darker, or lighter when the canvas is too dark to darken.
fn desk_fill(tiers: &Tiers) -> Style {
    let Some(Color::Rgb(r, g, b)) = tiers.canvas.bg else {
        return Style::new();
    };
    let canvas = Rgb::new(r, g, b);
    let toward = if canvas.contrast_ratio(Rgb::BLACK) < 1.6 {
        tiers.text.fg.unwrap_or(Color::Rgb(255, 255, 255))
    } else {
        Color::Rgb(0, 0, 0)
    };
    let Color::Rgb(tr, tg, tb) = toward else {
        return Style::new();
    };
    let target = Rgb::new(tr, tg, tb);
    (1..=60)
        .map(|step| bmux_color::mix(target, canvas, f64::from(step) / 100.0))
        .find(|desk| desk.contrast_ratio(canvas) >= DESK_CONTRAST)
        .map_or_else(Style::new, |desk| Style::new().bg(Color::from(desk)))
}

/// A neutral pill: text on the overlay fill, which stands apart from the header and footer
/// bars (`surface_alt`) it sits on.
const fn pill(tiers: &Tiers) -> Style {
    tiers.overlay.patch(tiers.text)
}

/// Most of the comparison hue in the row tint of lines new since a baseline.
const SINCE_TINT_SHARE: f64 = 0.22;

/// Most of the comparison hue in the row tint of the strong mark style.
const SINCE_STRONG_TINT_SHARE: f64 = 0.40;

/// Most of the comparison hue behind words changed since the baseline line.
const SINCE_WORD_SHARE: f64 = 0.55;

/// Contrast the row's text keeps on a comparison tint.
const SINCE_TEXT_FLOOR: f64 = 4.5;

/// Contrast the row's syntax colors and gutter keep on a comparison tint.
const SINCE_INK_FLOOR: f64 = 3.0;

/// Share of its own contrast an ink keeps on a comparison tint, when that is less than its
/// floor.
const SINCE_INK_KEEP: f64 = 0.9;

/// Most a comparison tint's lightness is pushed away from the text (in `OKLab` lightness) so it
/// can carry the hue's full share.
const SINCE_MAX_DEEPEN: f64 = 0.08;

/// Steps of each stage of the tint search.
const SINCE_STEPS: u32 = 20;

/// Syntax roles that color code in diff rows (markup-only roles are left out).
const SINCE_CODE_ROLES: [SyntaxRole; 16] = [
    SyntaxRole::Text,
    SyntaxRole::Comment,
    SyntaxRole::Keyword,
    SyntaxRole::Function,
    SyntaxRole::Variable,
    SyntaxRole::String,
    SyntaxRole::Number,
    SyntaxRole::Type,
    SyntaxRole::Operator,
    SyntaxRole::Punctuation,
    SyntaxRole::Constant,
    SyntaxRole::Parameter,
    SyntaxRole::Property,
    SyntaxRole::Builtin,
    SyntaxRole::Tag,
    SyntaxRole::Attribute,
];

/// The colors `palette` paints code with.
fn syntax_inks(palette: &SyntaxPalette) -> Vec<Color> {
    SINCE_CODE_ROLES
        .iter()
        .map(|role| palette.resolve(*role, role.fallback()).to_tui())
        .collect()
}

/// An ink a comparison tint must keep readable, and the contrast it needs.
#[derive(Debug, Clone, Copy)]
struct SinceInk {
    color: Rgb,
    floor: f64,
}

/// Background of a comparison tint over `base`: `share` of `hue`'s color, lit no further than
/// keeps every ink readable.
///
/// Each ink keeps its floor, or nearly all of its contrast on `base` ([`SINCE_INK_KEEP`]) when
/// that is less. The tint takes the hue and chroma of `share` of `hue` mixed into `base`; its
/// lightness moves from `base`'s toward that mix only as far as the inks allow, and is pushed
/// a little further away from `text` (darker under light text, lighter under dark text) when
/// even `base`'s lightness is not enough. Only then is the share lowered; with no share left it
/// is `base` itself. Only the strength of the tint is chosen: the hue, the base, and every ink
/// are the theme's own.
fn readable_tint(
    base: Color,
    hue: Color,
    share: f64,
    text: Option<Color>,
    inks: &[SinceInk],
) -> Option<Color> {
    let base = base.approximate_rgb()?;
    let hue = hue.approximate_rgb()?;
    let needed: Vec<(Rgb, f64)> = inks
        .iter()
        .map(|ink| {
            let own = ink.color.contrast_ratio(base);
            (ink.color, ink.floor.min(own * SINCE_INK_KEEP))
        })
        .collect();
    let readable = |fill: Rgb| {
        needed
            .iter()
            .all(|(ink, needed)| ink.contrast_ratio(fill) >= *needed)
    };
    let text_is_lighter = text
        .and_then(Color::approximate_rgb)
        .is_none_or(|text| text.relative_luminance() > base.relative_luminance());
    let away = if text_is_lighter { -1.0 } else { 1.0 };
    let base_lab = Oklab::from(base);
    let steps = f64::from(SINCE_STEPS);
    let fractions = |from: u32, to: u32| (from..=to).map(move |step| f64::from(step) / steps);
    let tint_at = |share: f64| {
        let mix = Oklab::from(bmux_color::mix(hue, base, share));
        let lit = fractions(0, SINCE_STEPS)
            .rev()
            .map(move |lift| (mix.l - base_lab.l).mul_add(lift, base_lab.l));
        let deepened = fractions(1, SINCE_STEPS)
            .map(move |deepen| (away * SINCE_MAX_DEEPEN).mul_add(deepen, base_lab.l));
        lit.chain(deepened)
            .map(move |l| Oklab::new(l, mix.a, mix.b).to_rgb())
            .find(|fill| readable(*fill))
    };
    let fill = fractions(1, SINCE_STEPS)
        .rev()
        .map(|part| share * part)
        .find_map(tint_at)
        .unwrap_or(base);
    Some(Color::from(fill))
}

/// A comparison's styles: its hue (the second accent, else info) tints changed rows more
/// strongly and colors the gutter bar and badges.
///
/// Tints keep the row's text, its gutter, and the `syntax` colors readable
/// ([`readable_tint`]).
fn since_styles(
    tiers: &Tiers,
    component: &ComponentTheme,
    diff: &DiffViewerStyle,
    syntax: &[Color],
) -> SinceStyles {
    let hue = tiers.accent_alt.fg.or(component.info.fg);
    let text = diff.added_row.fg.or(tiers.text.fg);
    let ink_of = |color: Option<Color>, floor: f64| {
        color
            .and_then(Color::approximate_rgb)
            .map(|color| SinceInk { color, floor })
    };
    let inks: Vec<SinceInk> = [
        ink_of(text, SINCE_TEXT_FLOOR),
        ink_of(diff.muted.fg, SINCE_INK_FLOOR),
    ]
    .into_iter()
    .chain(
        syntax
            .iter()
            .map(|color| ink_of(Some(*color), SINCE_INK_FLOOR)),
    )
    .flatten()
    .collect();
    // Terminal palette colors blend by their usual values, so themes built on the terminal's
    // own colors get tints too.
    let fill = |base: Option<Color>, share: f64| {
        readable_tint(base.or(tiers.canvas.bg)?, hue?, share, text, &inks)
    };
    let tinted = |row: Style, share: f64| fill(row.bg, share).map_or(row, |bg| row.bg(bg));
    let ink = hue.map_or(tiers.accent, |fg| Style::new().fg(fg));
    let accent = tiers.accent.fg.map_or(ink, |fg| Style::new().fg(fg));
    let word = fill(diff.added_row.bg, SINCE_WORD_SHARE)
        .map_or_else(Style::new, |bg| Style::new().bg(bg))
        .add_modifier(Modifier::UNDERLINE);
    SinceStyles {
        diff: DiffViewerStyle {
            added_row: tinted(diff.added_row, SINCE_TINT_SHARE),
            removed_row: tinted(diff.removed_row, SINCE_TINT_SHARE),
            ..*diff
        },
        bar: ink.add_modifier(Modifier::BOLD),
        badge: ink.add_modifier(Modifier::BOLD),
        note: tiers.muted,
        strong_diff: DiffViewerStyle {
            added_row: tinted(diff.added_row, SINCE_STRONG_TINT_SHARE),
            removed_row: tinted(diff.removed_row, SINCE_STRONG_TINT_SHARE),
            ..*diff
        },
        strong_bar: accent.add_modifier(Modifier::BOLD),
        word,
        removed_inline: Style::new().add_modifier(Modifier::CROSSED_OUT | Modifier::DIM),
        seen: Style::new().add_modifier(Modifier::DIM),
        label: ink.add_modifier(Modifier::BOLD),
    }
}

/// A pill for something that needs the reviewer: the warning color filled, readable ink on it.
fn pill_warning(component: &ComponentTheme, tiers: &Tiers) -> Style {
    component
        .warning
        .fg
        .map_or(component.warning, |fg| {
            Style::new().bg(fg).fg(on(fg, tiers))
        })
        .add_modifier(Modifier::BOLD)
}

/// Share of the accent in the gutter tint of the current guide section's lines.
const GUIDE_FOCUS_SHARE: f64 = 0.35;

fn guide_styles(tiers: &Tiers, component: &ComponentTheme) -> GuideStyles {
    let accent = tiers.accent.fg;
    let focus = tiers
        .canvas
        .bg
        .and_then(|canvas| canvas.mix(accent?, GUIDE_FOCUS_SHARE))
        .map_or_else(
            || tiers.accent.add_modifier(Modifier::REVERSED),
            |bg| Style::new().bg(bg).patch(tiers.strong),
        );
    GuideStyles {
        focus: focus.add_modifier(Modifier::BOLD),
        badge: tiers.accent.add_modifier(Modifier::BOLD),
        unverified: tiers.dim,
        context: tiers.muted.add_modifier(Modifier::ITALIC),
        problem: component.warning,
        lift: lift_styles(tiers),
    }
}

/// Share (in thousandths) of the text color a dark canvas's raised card surface takes.
pub const LIFT_DARK_SHARE: u16 = 140;
/// Share (in thousandths) of white a light canvas's raised card surface takes.
pub const LIFT_LIGHT_SHARE: u16 = 600;
/// Share (in thousandths) of the accent a white canvas's raised card surface takes.
const LIFT_WHITE_ACCENT_SHARE: u16 = 60;
/// How far (in thousandths) code outside the raised card fades toward its background.
pub const LIFT_FADE: u16 = 420;
/// Contrast of the raised card's shadow against the canvas.
pub const SHADOW_CONTRAST: f64 = 1.3;
/// Share of black in the shadow of a canvas too dark to reach [`SHADOW_CONTRAST`].
const SHADOW_DEEPEST: f64 = 0.85;

fn lift_styles(tiers: &Tiers) -> LiftStyles {
    let edge = tiers.accent.add_modifier(Modifier::BOLD);
    let number = tiers.on_accent.add_modifier(Modifier::BOLD);
    let label = tiers.strong.add_modifier(Modifier::BOLD);
    let canvas = tiers.canvas.bg.and_then(Color::rgb);
    let ink = tiers.text.fg;
    let Some(canvas) = canvas else {
        return LiftStyles {
            edge,
            number,
            label,
            shadow: Some(tiers.dim.fg.map_or_else(
                || Style::new().fg(Color::BrightBlack),
                |fg| Style::new().fg(fg),
            )),
            surface: None,
            fade: LIFT_FADE,
            base: None,
            ink,
        };
    };
    let dark = canvas.relative_luminance() < 0.18;
    let shadow = (1..=75)
        .map(|step| bmux_color::mix(Rgb::BLACK, canvas, f64::from(step) / 100.0))
        .find(|tone| tone.contrast_ratio(canvas) >= SHADOW_CONTRAST)
        .unwrap_or_else(|| bmux_color::mix(Rgb::BLACK, canvas, SHADOW_DEEPEST));
    let surface = if dark {
        ink.map(|ink| (ink, LIFT_DARK_SHARE))
    } else if canvas.contrast_ratio(Rgb::WHITE) < 1.05 {
        tiers
            .accent
            .fg
            .map(|accent| (accent, LIFT_WHITE_ACCENT_SHARE))
    } else {
        Some((Color::from(Rgb::WHITE), LIFT_LIGHT_SHARE))
    };
    LiftStyles {
        edge,
        number,
        label,
        shadow: Some(Style::new().fg(Color::from(shadow)).bg(Color::from(canvas))),
        surface,
        fade: LIFT_FADE,
        base: Some(Color::from(canvas)),
        ink,
    }
}

/// `a` mixed into `b` by `share`, when both are RGB colors.
fn mixed(a: Option<Color>, b: Option<Color>, share: f64) -> Option<Color> {
    match (a?, b?) {
        (Color::Rgb(ar, ag, ab), Color::Rgb(br, bg, bb)) => Some(Color::from(bmux_color::mix(
            Rgb::new(ar, ag, ab),
            Rgb::new(br, bg, bb),
            share,
        ))),
        _ => None,
    }
}

/// Text color readable on a `fill` background: black or white when the fill is RGB, else the
/// canvas color.
fn on(fill: Color, tiers: &Tiers) -> Color {
    match fill {
        Color::Rgb(r, g, b) => Color::from(tiers::readable_extreme(Rgb::new(r, g, b))),
        _ => tiers.canvas.bg.unwrap_or(Color::Black),
    }
}

/// The foreground of `style` as a style of its own, when it has one.
fn fg_only(style: Style) -> Option<Style> {
    style.fg.map(|color| Style::new().fg(color))
}

/// One-letter status label.
#[must_use]
pub const fn status_letter(status: ReviewFileStatus) -> &'static str {
    match status {
        ReviewFileStatus::Added => "A",
        ReviewFileStatus::Modified => "M",
        ReviewFileStatus::Deleted => "D",
        ReviewFileStatus::Renamed => "R",
        ReviewFileStatus::Copied => "C",
        ReviewFileStatus::Unknown => "?",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyphs_sharing_a_rail_tab_or_file_row_are_distinct_in_every_icon_set() {
        for icons in [Icons::UNICODE, Icons::ASCII] {
            // What a rail tab and a file panel row both can show side by side, pull request
            // numbers (`#3`) among them.
            let badges = [
                ("approved", icons.approved),
                ("changes", icons.changes),
                ("new", icons.new),
                ("draft", icons.draft),
                ("thread", icons.thread),
                ("ellipsis", icons.ellipsis),
                ("pull request number", "#"),
                ("since_changed", icons.since_changed),
                ("since_rebased", icons.since_rebased),
                ("since_unchanged", icons.since_unchanged),
                ("since_new_to_you", icons.since_new_to_you),
                ("since_with_rebase", icons.since_with_rebase),
                ("since_unavailable", icons.since_unavailable),
            ];
            // A tab adds its viewed progress cells; a file row its change bar.
            let tab = [
                ("progress_filled", icons.progress_filled),
                ("progress_empty", icons.progress_empty),
            ];
            let row = [
                ("bar_filled", icons.bar_filled),
                ("bar_empty", icons.bar_empty),
            ];
            for extra in [&tab, &row] {
                let glyphs: Vec<(&str, &str)> =
                    badges.iter().chain(extra.iter()).copied().collect();
                for (index, (name, glyph)) in glyphs.iter().enumerate() {
                    for (other, other_glyph) in &glyphs[index + 1..] {
                        assert_ne!(glyph, other_glyph, "{name} and {other} in {icons:?}");
                    }
                }
            }
            // The viewed mark is the approval mark by design, never a comparison badge.
            for (name, glyph) in &badges[7..] {
                assert_ne!(*glyph, icons.viewed, "{name} in {icons:?}");
            }
        }
    }

    #[test]
    fn marks_of_what_is_new_keep_the_rows_readable_in_every_bundled_theme() {
        let rgb = |color: Option<Color>| color.and_then(Color::approximate_rgb);
        for (name, host) in bundled_hosts() {
            let theme = ReviewTheme::derive(Some(&host.styles), IconStyle::Unicode);
            let since = theme.since;
            let text = theme.diff.added_row.fg.or(theme.tiers.text.fg);
            let inks: Vec<(&str, Option<Color>, f64)> = [
                ("text", text, SINCE_TEXT_FLOOR),
                ("gutter", theme.diff.muted.fg, SINCE_INK_FLOOR),
            ]
            .into_iter()
            .chain(SINCE_CODE_ROLES.iter().map(|role| {
                let color = host.styles.syntax.resolve(*role, role.fallback()).to_tui();
                ("syntax", Some(color), SINCE_INK_FLOOR)
            }))
            .collect();
            let fills = [
                ("added", theme.diff.added_row, since.diff.added_row),
                ("removed", theme.diff.removed_row, since.diff.removed_row),
                (
                    "strong added",
                    theme.diff.added_row,
                    since.strong_diff.added_row,
                ),
                (
                    "strong removed",
                    theme.diff.removed_row,
                    since.strong_diff.removed_row,
                ),
                ("words", theme.diff.added_row, since.word),
            ];
            for (fill, plain, marked) in fills {
                let canvas = theme.tiers.canvas.bg;
                let (Some(plain), Some(marked)) =
                    (rgb(plain.bg.or(canvas)), rgb(marked.bg.or(canvas)))
                else {
                    continue;
                };
                // A mark may cost an ink a little contrast, never its readability: each keeps
                // its floor, or nearly all it had on the plain row when that was less.
                for (ink_name, ink, floor) in &inks {
                    let Some(ink) = rgb(*ink) else { continue };
                    let own = ink.contrast_ratio(plain);
                    let kept = ink.contrast_ratio(marked);
                    assert!(
                        kept + 1e-9 >= floor.min(own * SINCE_INK_KEEP),
                        "{name}: {ink_name} on {fill}: {kept:.2} (plain {own:.2})"
                    );
                }
            }
        }
    }

    #[test]
    fn marks_of_what_is_new_stand_out_in_every_bundled_theme() {
        for (name, theme) in bundled_themes() {
            let since = theme.since;
            // Rows new since are tinted, more deeply in the strong style, wherever the plain
            // row has a background to tint.
            if theme.diff.added_row.bg.is_some() {
                assert_ne!(since.diff.added_row, theme.diff.added_row, "{name}");
                assert_ne!(since.strong_diff.added_row, since.diff.added_row, "{name}");
            }
            assert!(since.word.modifiers.contains(Modifier::UNDERLINE), "{name}");
            assert!(
                since
                    .removed_inline
                    .modifiers
                    .contains(Modifier::CROSSED_OUT),
                "{name}"
            );
        }
    }

    #[test]
    fn roles_are_distinct_where_the_screen_relies_on_them() {
        for theme in [
            ReviewTheme::derive(None, IconStyle::Unicode),
            ReviewTheme::from_parts(
                ComponentTheme::opaque_dark(),
                DiffViewerStyle::default(),
                Icons::UNICODE,
            ),
        ] {
            let statuses = [
                ReviewFileStatus::Added,
                ReviewFileStatus::Modified,
                ReviewFileStatus::Deleted,
                ReviewFileStatus::Renamed,
            ]
            .map(|status| theme.status(status));
            for (index, style) in statuses.iter().enumerate() {
                assert!(
                    statuses[index + 1..].iter().all(|other| other != style),
                    "{statuses:?}"
                );
            }
            assert_ne!(theme.additions, theme.deletions);
            assert_ne!(theme.cursor, theme.selection);
            assert_ne!(theme.border, theme.border_focused);
            assert_ne!(theme.path, theme.path_viewed);
            let badges = [
                theme.badge_draft,
                theme.badge_open,
                theme.badge_resolved,
                theme.badge_outdated,
                theme.badge_ai,
            ];
            for (index, style) in badges.iter().enumerate() {
                assert!(badges[index + 1..].iter().all(|other| other != style));
            }
            assert_ne!(theme.tree.selected, theme.tree_focused.selected);
            // Line numbers are the diff layout's gutter style.
            assert_eq!(theme.gutter, theme.diff.muted);
        }
    }

    /// Every bundled bcode theme, dark and light variants alike.
    fn bundled_hosts() -> Vec<(String, HostTheme)> {
        use bcode_tui_theme::definition::{
            ResolvedThemeVariant, ThemeCatalog, ThemeKind, ThemeSelection,
        };
        let catalog = ThemeCatalog::bundled().expect("bundled themes");
        // Selectable themes on their own; profiles (chrome without colors) over the default.
        let selections: Vec<ThemeSelection> = catalog
            .definitions()
            .filter_map(|definition| match definition.kind() {
                ThemeKind::Theme => Some(ThemeSelection::new(definition.id())),
                ThemeKind::Profile => Some(
                    ThemeSelection::new(DEFAULT_THEME).overlays(vec![definition.id().to_owned()]),
                ),
                ThemeKind::Base => None,
            })
            .collect();
        let mut themes = Vec::new();
        for selection in selections {
            for variant in [ResolvedThemeVariant::Dark, ResolvedThemeVariant::Light] {
                let Ok(resolved) = catalog.resolve(&selection.clone().variant(variant)) else {
                    continue;
                };
                let id = format!("{selection:?}");
                let host = HostTheme::from_definition(Some(&resolved));
                themes.push((format!("{id} ({variant:?})"), host));
            }
        }
        assert!(themes.len() > 20, "{}", themes.len());
        themes
    }

    fn bundled_themes() -> Vec<(String, ReviewTheme)> {
        bundled_hosts()
            .into_iter()
            .map(|(name, host)| {
                let theme = ReviewTheme::derive(Some(&host.styles), IconStyle::Unicode);
                (name, theme)
            })
            .collect()
    }

    #[test]
    fn every_bundled_theme_yields_a_complete_review_theme() {
        for (name, theme) in bundled_themes() {
            let tiers = theme.tiers;
            // Status roles of colored themes are distinct (themes without colors tell statuses
            // apart by their letters), and none of them is the warning color, which means
            // "needs you".
            let statuses = [
                ReviewFileStatus::Added,
                ReviewFileStatus::Modified,
                ReviewFileStatus::Deleted,
                ReviewFileStatus::Renamed,
            ]
            .map(|status| theme.status(status));
            if statuses.iter().all(|style| style.fg.is_some()) {
                for (index, style) in statuses.iter().enumerate() {
                    assert!(
                        statuses[index + 1..].iter().all(|other| other != style),
                        "{name}: {statuses:?}"
                    );
                }
            }
            for style in [theme.status_modified, theme.status_renamed] {
                assert!(
                    style.fg.is_none() || style.fg != theme.notice.fg,
                    "{name}: {style:?}"
                );
            }
            assert_ne!(tiers.accent, tiers.accent_alt, "{name}");
            assert_ne!(theme.cursor, theme.selection, "{name}");
            // RGB canvases get layered surfaces and text that reads on the accent fill.
            if let Some(Color::Rgb(..)) = tiers.canvas.bg {
                assert_ne!(tiers.surface_alt.bg, tiers.canvas.bg, "{name}");
                assert_ne!(tiers.overlay.bg, tiers.canvas.bg, "{name}");
                if let (Some(Color::Rgb(fr, fg, fb)), Some(Color::Rgb(br, bg, bb))) =
                    (tiers.on_accent.fg, tiers.on_accent.bg)
                {
                    let contrast = Rgb::new(fr, fg, fb).contrast_ratio(Rgb::new(br, bg, bb));
                    assert!(contrast >= 4.5, "{name}: {contrast}");
                }
            }
            // Panels are rounded unless the theme chose glyphs.
            assert!(theme.component.chrome.border_set.is_some(), "{name}");
        }
    }

    #[test]
    fn the_raised_card_reads_in_every_bundled_theme() {
        use bmux_tui::blend::CellBlend;
        let mut dark = 0;
        let mut light = 0;
        for (name, theme) in bundled_themes() {
            let lift = theme.guide.lift;
            let tiers = theme.tiers;
            assert_eq!(
                lift.edge.fg, tiers.accent.fg,
                "{name}: edges are the accent"
            );
            let shadow = lift.shadow.expect("every theme casts a shadow");
            let Some(Color::Rgb(r, g, b)) = tiers.canvas.bg else {
                // Terminal colors: a shadow tone, no surface tint, text dims instead.
                assert!(shadow.fg.is_some(), "{name}");
                assert!(lift.surface.is_none(), "{name}");
                continue;
            };
            let canvas = Rgb::new(r, g, b);
            let Some(Color::Rgb(sr, sg, sb)) = shadow.fg else {
                panic!("{name}: an RGB shadow on an RGB canvas");
            };
            let tone = Rgb::new(sr, sg, sb);
            assert!(
                tone.relative_luminance() < canvas.relative_luminance() || canvas == Rgb::BLACK,
                "{name}: shadow {tone:?} darker than {canvas:?}"
            );
            assert_eq!(
                shadow.bg, tiers.canvas.bg,
                "{name}: the shadow falls on the canvas"
            );
            // The surface differs from the canvas, and on dark canvases it is lighter.
            let (color, share) = lift.surface.expect("an RGB canvas has a surface");
            let raised = CellBlend::new()
                .tint(color, f64::from(share) / 1000.0)
                .apply(Style::new().bg(Color::from(canvas)));
            let Some(Color::Rgb(rr, rg, rb)) = raised.bg else {
                panic!("{name}: an RGB surface");
            };
            let surface = Rgb::new(rr, rg, rb);
            assert_ne!(surface, canvas, "{name}");
            if canvas.relative_luminance() < 0.18 {
                dark += 1;
                assert!(
                    surface.relative_luminance() > canvas.relative_luminance(),
                    "{name}: a raised card is lighter on a dark canvas"
                );
            } else {
                light += 1;
            }
            // Faded text still reads on the canvas.
            if let Some(Color::Rgb(tr, tg, tb)) = tiers.text.fg {
                let faded = CellBlend::new().fade(f64::from(lift.fade) / 1000.0).apply(
                    Style::new()
                        .fg(tiers.text.fg.unwrap())
                        .bg(Color::from(canvas)),
                );
                let Some(Color::Rgb(fr, fg, fb)) = faded.fg else {
                    panic!("{name}: faded text is RGB");
                };
                let faded = Rgb::new(fr, fg, fb);
                assert!(faded != Rgb::new(tr, tg, tb), "{name}");
                assert!(faded.contrast_ratio(canvas) >= 1.8, "{name}: {faded:?}");
            }
        }
        assert!(dark > 0 && light > 0, "{dark} dark, {light} light");
    }

    #[test]
    fn without_colors_the_raised_card_keeps_its_edges_only() {
        let plain = ReviewTheme::derive(None, IconStyle::Unicode)
            .for_color_depth(TerminalColorDepth::Monochrome);
        assert!(plain.guide.lift.shadow.is_none());
        assert!(plain.guide.lift.surface.is_none());
    }

    #[test]
    fn without_colors_background_only_cues_get_modifiers() {
        let theme = ReviewTheme::derive(None, IconStyle::Unicode);
        let plain = theme.for_color_depth(TerminalColorDepth::Monochrome);
        assert!(plain.cursor.modifiers.contains(Modifier::REVERSED));
        assert!(plain.selection.modifiers.contains(Modifier::UNDERLINE));
        assert_ne!(plain.cursor, plain.selection);
        assert!(plain.search_match.modifiers.contains(Modifier::UNDERLINE));
        assert!(
            plain
                .publish
                .button
                .normal
                .modifiers
                .contains(Modifier::REVERSED)
        );
        // Other depths keep the theme as it is.
        for depth in [
            TerminalColorDepth::Ansi16,
            TerminalColorDepth::Ansi256,
            TerminalColorDepth::TrueColor,
        ] {
            assert_eq!(theme.for_color_depth(depth), theme);
        }
    }

    #[test]
    fn ascii_icons_are_ascii() {
        let icons = Icons::ASCII;
        for glyph in [
            icons.viewed,
            icons.unviewed,
            icons.thread,
            icons.draft,
            icons.ai,
            icons.accent_bar,
            icons.separator,
            icons.rename,
            icons.minus,
            icons.gap_rule,
            icons.reveal_up,
            icons.reveal_down,
            icons.reveal_all,
            icons.ellipsis,
            icons.bar_filled,
            icons.bar_empty,
            icons.progress_filled,
            icons.progress_empty,
            icons.menu,
            icons.filter,
            icons.panel_minimize,
            icons.panel_unminimize,
            icons.panel_maximize,
            icons.panel_restore,
            icons.panel_close,
            icons.panel_cap_start,
            icons.panel_cap_end,
            icons.running,
            icons.failed,
            icons.output,
            icons.alert,
        ] {
            assert!(glyph.is_ascii(), "{glyph:?}");
        }
    }
}
