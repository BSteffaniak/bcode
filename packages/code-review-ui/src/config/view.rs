//! Diff layout policy and glyph set of the review screen.
//!
//! The default follows bcode's `[tui.diff_viewer]` settings, the review's own configuration
//! (`[plugins.config."bcode.code_review".review_v2]`) overrides it, and the in-review toggle
//! overrides both for the session without writing configuration. The same table selects the
//! review's glyph set (`icons = "ascii"` for terminals without the Unicode symbols).
//!
//! `viewed_reset` in the plugin table itself (`[plugins.config."bcode.code_review"]`) chooses
//! when a viewed file stops counting as viewed: `"diff"` (the default) while its changes stay
//! the same, `"file"` when either side of the file changes.

use bcode_code_review::document::LayoutMode;
use serde::Deserialize;

/// Diff layout policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLayout {
    /// Unified below `breakpoint` columns, side-by-side at or above it.
    Auto {
        /// Width at which the layout becomes side-by-side.
        breakpoint: u16,
    },
    /// Always unified.
    Unified,
    /// Always side-by-side.
    SideBySide,
}

/// Side-by-side breakpoint when nobody configures one.
pub const DEFAULT_BREAKPOINT: u16 = 120;

/// Tab stop interval of diff text when the configuration sets none.
pub const DEFAULT_TAB_WIDTH: u16 = 4;

/// Largest configurable tab stop interval.
const MAX_TAB_WIDTH: u16 = 16;

/// Layout configured in the code review plugin's section
/// (`[plugins.config."bcode.code_review".review_v2]`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct ReviewViewConfig {
    /// `auto`, `unified`, or `side_by_side`.
    #[serde(default)]
    pub diff_layout: Option<ConfiguredLayout>,
    /// Width at which `auto` switches to side-by-side.
    #[serde(default)]
    pub side_by_side_breakpoint: Option<u16>,
    /// Glyph set: `unicode` (default) or `ascii`.
    #[serde(default)]
    pub icons: Option<crate::theme::IconStyle>,
    /// Tab stop interval of diff text, in cells (default [`DEFAULT_TAB_WIDTH`]).
    #[serde(default)]
    pub tab_width: Option<u16>,
    /// How much a file's header shows: `auto` (by the pane's size), `compact`, `comfortable`,
    /// or `spacious`.
    #[serde(default)]
    pub file_header: FileHeaderDensity,
    /// What separates files: `card` (the default), `rule`, `gap`, or `none`.
    #[serde(default)]
    pub file_separator: FileSeparator,
    /// Rows of the break between files (1 to 3); unset follows the header density.
    #[serde(default)]
    pub file_separator_rows: Option<u8>,
    /// Whether a `rule` names the next file's position (default true).
    #[serde(default)]
    pub file_separator_label: Option<bool>,
    /// Whether cards keep a column of desk at each side of their edges.
    #[serde(default)]
    pub file_separator_inset: bool,
    /// Whether a viewed file folds to its header by itself (default true). A file folded or
    /// opened by hand stays so until it is marked viewed or unviewed again.
    #[serde(default)]
    pub fold_viewed_files: Option<bool>,
    /// Whether files read as pages on a desk: `auto` (when the theme gives a desk color), `on`,
    /// or `off`.
    #[serde(default)]
    pub file_page: FilePage,
    /// How the file panel lists files when a review has no choice saved: `tree` (the default)
    /// or `flat`.
    #[serde(default)]
    pub file_layout: FileLayoutChoice,
    /// Order of a flat file list: `document` (the default) or `path`.
    #[serde(default)]
    pub flat_order: crate::files::FlatOrder,
    /// Source groups in a flat file list: `keep` (the default) or `merge`.
    #[serde(default)]
    pub flat_groups: FlatGroups,
    /// Reviews of files, folders, and the repository as they are now (the plugin table's
    /// `files` table, not `review_v2`).
    #[serde(skip)]
    pub files: FilesConfig,
    /// What makes a viewed file stale (`viewed_reset` in the plugin table, not `review_v2`).
    #[serde(skip)]
    pub viewed_reset: bcode_code_review::viewed::ViewedReset,
    /// Colors the terminal shows, resolved at the terminal boundary from `[tui] color_depth`
    /// and the environment; `None` (tests, previews) means full color.
    #[serde(skip)]
    pub color_depth: Option<bmux_tui::capabilities::TerminalColorDepth>,
    /// How the active guide citation lifts off the diff: `animated` (the default), `still`, or
    /// `off`.
    #[serde(default)]
    pub citation_lift: CitationLift,
    /// bcode's `[tui] reduce_motion`: motion such as the citation lift's rise is skipped.
    #[serde(skip)]
    pub reduce_motion: bool,
}

/// How the active guide citation lifts off the diff (`citation_lift`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CitationLift {
    /// A raised card that rises in briefly.
    #[default]
    Animated,
    /// A raised card, shown at once.
    Still,
    /// No card: the cited lines keep only their gutter tint.
    Off,
}

/// Reviews of files, folders, and the repository as they are now
/// (`[plugins.config."bcode.code_review".files]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FilesConfig {
    /// Whether whole working-tree files mark their lines changed since `HEAD` (default true);
    /// `w` toggles it per review.
    pub uncommitted_marks: bool,
    /// Whether folder, glob, and repository sources and the path picker list ignored files
    /// (default false); `alt+i` toggles it per review.
    pub show_ignored: bool,
    /// Files one browse source lists at most (default 5,000, at most 100,000).
    pub max_files: Option<u32>,
}

impl Default for FilesConfig {
    fn default() -> Self {
        Self {
            uncommitted_marks: true,
            show_ignored: false,
            max_files: None,
        }
    }
}

/// How much a file's header shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileHeaderDensity {
    /// By the review pane's size.
    #[default]
    Auto,
    /// One header row.
    Compact,
    /// A header row and a row of details and buttons.
    Comfortable,
    /// Two header rows and up to two rows of details.
    Spacious,
}

/// What separates files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileSeparator {
    /// Files as cards on a desk (`torn`, from before, reads as this).
    #[default]
    #[serde(alias = "torn")]
    Card,
    /// A rule, labeled with the next file's position.
    Rule,
    /// Blank rows (`space` reads as this).
    #[serde(alias = "space")]
    Gap,
    /// Nothing.
    None,
}

/// How the file panel lists files by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileLayoutChoice {
    /// Directories and the files in them.
    #[default]
    Tree,
    /// Files by their whole paths.
    Flat,
}

/// Source groups in a flat file list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlatGroups {
    /// One list per source (or part), under its group row.
    #[default]
    Keep,
    /// One list for every source.
    Merge,
}

/// Whether files read as pages on a desk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilePage {
    /// When the theme gives a desk color.
    #[default]
    Auto,
    /// Always (a theme without a desk color falls back to a rule).
    On,
    /// Never: cards are drawn as rules.
    Off,
}

/// Configured layout choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfiguredLayout {
    /// Unified below the breakpoint, side-by-side at or above it.
    Auto,
    /// Always unified.
    Unified,
    /// Always side-by-side.
    SideBySide,
}

impl ReviewViewConfig {
    /// Read the `review_v2` table and `viewed_reset` of the plugin's configuration value.
    #[must_use]
    pub fn from_plugin_config(value: Option<&toml::Value>) -> Self {
        value
            .and_then(toml::Value::as_table)
            .map(Self::from_plugin_table)
            .unwrap_or_default()
    }

    /// Read the `review_v2` and `files` tables and `viewed_reset` of the review's plugin
    /// configuration table. An unreadable value makes its whole table fall back to the
    /// defaults.
    #[must_use]
    pub fn from_plugin_table(table: &toml::Table) -> Self {
        let mut config: Self = table
            .get("review_v2")
            .and_then(|table| table.clone().try_into().ok())
            .unwrap_or_default();
        config.viewed_reset = table
            .get("viewed_reset")
            .and_then(|value| value.clone().try_into().ok())
            .unwrap_or_default();
        config.files = table
            .get("files")
            .and_then(|value| value.clone().try_into().ok())
            .unwrap_or_default();
        config
    }

    /// The review theme for the host's component `styles`, with this configuration's glyphs and
    /// adapted to its color depth.
    #[must_use]
    pub fn theme(
        self,
        styles: Option<&bcode_tui_theme::components::ComponentStyles>,
    ) -> crate::theme::ReviewTheme {
        crate::theme::ReviewTheme::derive(styles, self.icons.unwrap_or_default()).for_color_depth(
            self.color_depth
                .unwrap_or(bmux_tui::capabilities::TerminalColorDepth::TrueColor),
        )
    }

    /// The flat list's arrangement.
    #[must_use]
    pub const fn flat_layout(self) -> crate::files::FlatLayout {
        crate::files::FlatLayout {
            order: self.flat_order,
            merge_groups: matches!(self.flat_groups, FlatGroups::Merge),
        }
    }

    /// The file panel's layout: flat when `flat` (a review's saved choice), else as configured.
    #[must_use]
    pub const fn file_layout(self, flat: Option<bool>) -> crate::files::FileLayout {
        let flat = match flat {
            Some(flat) => flat,
            None => matches!(self.file_layout, FileLayoutChoice::Flat),
        };
        if flat {
            crate::files::FileLayout::Flat(self.flat_layout())
        } else {
            crate::files::FileLayout::Tree
        }
    }

    /// The file panel's view before a review's saved choices apply.
    #[must_use]
    pub const fn file_view(self) -> crate::files::FilePanelView {
        crate::files::FilePanelView {
            hide_viewed: false,
            layout: self.file_layout(None),
            flat_choice: None,
            uncommitted_marks: None,
            show_ignored: None,
        }
    }

    /// Whether viewed files fold by themselves.
    #[must_use]
    pub fn fold_viewed(self) -> bool {
        self.fold_viewed_files.unwrap_or(true)
    }

    /// Tab stop interval of diff text: the configured width clamped to `1..=16`, else
    /// [`DEFAULT_TAB_WIDTH`].
    #[must_use]
    pub fn tab_width(self) -> u16 {
        self.tab_width
            .map_or(DEFAULT_TAB_WIDTH, |width| width.clamp(1, MAX_TAB_WIDTH))
    }

    /// The effective policy: this configuration over bcode's preference over the default.
    #[must_use]
    pub fn policy(self, preference: Option<DiffLayout>) -> DiffLayout {
        let preferred_breakpoint = match preference {
            Some(DiffLayout::Auto { breakpoint }) => breakpoint,
            _ => DEFAULT_BREAKPOINT,
        };
        let breakpoint = self.side_by_side_breakpoint.unwrap_or(preferred_breakpoint);
        match self.diff_layout {
            Some(ConfiguredLayout::Auto) => DiffLayout::Auto { breakpoint },
            Some(ConfiguredLayout::Unified) => DiffLayout::Unified,
            Some(ConfiguredLayout::SideBySide) => DiffLayout::SideBySide,
            None => match preference {
                Some(DiffLayout::Auto { .. }) | None => DiffLayout::Auto { breakpoint },
                Some(fixed) => fixed,
            },
        }
    }
}

/// Document layout for `policy` at a list width of `width` cells.
#[must_use]
pub const fn resolve(policy: DiffLayout, width: u16) -> LayoutMode {
    match policy {
        DiffLayout::Auto { breakpoint } if width >= breakpoint => LayoutMode::SideBySide,
        DiffLayout::Auto { .. } | DiffLayout::Unified => LayoutMode::Unified,
        DiffLayout::SideBySide => LayoutMode::SideBySide,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_configuration_overrides_the_bcode_preference() {
        let none = ReviewViewConfig::default();
        assert_eq!(
            none.policy(None),
            DiffLayout::Auto {
                breakpoint: DEFAULT_BREAKPOINT
            }
        );
        assert_eq!(none.policy(Some(DiffLayout::Unified)), DiffLayout::Unified);
        assert_eq!(
            none.policy(Some(DiffLayout::Auto { breakpoint: 90 })),
            DiffLayout::Auto { breakpoint: 90 }
        );
        let value: toml::Value = toml::from_str(
            "[review_v2]\ndiff_layout = \"side_by_side\"\nside_by_side_breakpoint = 150\n",
        )
        .unwrap();
        let configured = ReviewViewConfig::from_plugin_config(Some(&value));
        assert_eq!(
            configured.policy(Some(DiffLayout::Unified)),
            DiffLayout::SideBySide
        );
        let auto: toml::Value =
            toml::from_str("[review_v2]\nside_by_side_breakpoint = 150\n").unwrap();
        assert_eq!(
            ReviewViewConfig::from_plugin_config(Some(&auto))
                .policy(Some(DiffLayout::Auto { breakpoint: 90 })),
            DiffLayout::Auto { breakpoint: 150 }
        );
        let tabs: toml::Value = toml::from_str("[review_v2]\ntab_width = 8\n").unwrap();
        assert_eq!(
            ReviewViewConfig::from_plugin_config(Some(&tabs)).tab_width(),
            8
        );
        assert_eq!(none.tab_width(), DEFAULT_TAB_WIDTH);
        let zero: toml::Value = toml::from_str("[review_v2]\ntab_width = 0\n").unwrap();
        assert_eq!(
            ReviewViewConfig::from_plugin_config(Some(&zero)).tab_width(),
            1
        );
        let invalid: toml::Value = toml::from_str("[review_v2]\ndiff_layout = 3\n").unwrap();
        assert_eq!(
            ReviewViewConfig::from_plugin_config(Some(&invalid)),
            ReviewViewConfig::default()
        );
    }

    #[test]
    fn icon_style_is_read_from_the_plugin_configuration() {
        let ascii: toml::Value = toml::from_str("[review_v2]\nicons = \"ascii\"\n").unwrap();
        assert_eq!(
            ReviewViewConfig::from_plugin_config(Some(&ascii)).icons,
            Some(crate::theme::IconStyle::Ascii)
        );
        assert_eq!(ReviewViewConfig::default().icons, None);
    }

    #[test]
    fn auto_switches_at_the_breakpoint() {
        let auto = DiffLayout::Auto { breakpoint: 120 };
        assert_eq!(resolve(auto, 119), LayoutMode::Unified);
        assert_eq!(resolve(auto, 120), LayoutMode::SideBySide);
        assert_eq!(resolve(DiffLayout::SideBySide, 10), LayoutMode::SideBySide);
    }
}
