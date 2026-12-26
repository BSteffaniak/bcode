//! Git UI configuration and its loader.
//!
//! Settings live in the ordinary bcode configuration files so `bcode git` and the standalone
//! `bcode-git` binary read identical values:
//!
//! * `[plugins.config."bcode.git".ui]` — [`GitUiConfig`]
//! * `[tui.keybindings.scopes."git.*"]` — keybinding overrides
//! * `[tui.theme]` — theme selection shared with the rest of bcode, under the palette and profile
//!   saved in user state: the git UI's own choice (`[apps.git.theme]`, saved by its appearance
//!   picker) when it has one, else bcode's ([`appearance_sources`]); a `[theme] name` in the git
//!   UI schema pins the palette over both
//!
//! Files are discovered and composed by `bcode_config_layers`, the same policy bcode uses.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use bcode_config_layers::user_state::{
    SavedAppAppearance, SavedTuiAppearance, default_tui_state_path_with_environment,
};
use bcode_config_layers::{ConfigEnvironment, ConfigLoadOverrides, ProcessConfigEnvironment};
use bcode_git::models::CommitMessageSource;
use bcode_tui_theme::appearance::{AppearanceSources, SavedAppearance, ThemePreferences};
use serde::{Deserialize, Serialize};

/// Behavior and presentation settings.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
// Each flag is an independent user-facing toggle in the configuration file.
#[allow(clippy::struct_excessive_bools)]
pub struct GitUiConfig {
    /// Whether `bcode git` is available. The standalone binary ignores this.
    pub enabled: bool,
    /// Lines of diff context.
    pub diff_context: u32,
    /// Window arrangement and sizing.
    pub layout: LayoutConfig,
    /// Files panel settings.
    pub files: FilesConfig,
    /// Commit editor settings.
    pub commit: CommitConfig,
    /// Diff presentation in the main view.
    pub diff: DiffConfig,
    /// Staging view settings.
    pub staging: StagingConfig,
    /// Branch colors and merged-branch dimming.
    pub branches: crate::branches::BranchesConfig,
    /// Pull request state from the repository's forge.
    pub pull_requests: PullRequestsConfig,
    /// Maximum commits loaded per page.
    pub log_page_size: usize,
    /// Show the commit graph.
    pub show_graph: bool,
    /// Syntax highlighting settings.
    pub highlight: HighlightConfig,
    /// Refresh settings.
    pub refresh: RefreshConfig,
    /// Brief row highlights when changes land.
    pub flash: FlashConfig,
    /// How running work is shown.
    pub activity: ActivityConfig,
    /// Confirmation settings.
    pub confirm: ConfirmConfig,
    /// Editor command; defaults to `$GIT_EDITOR`, `$VISUAL`, `$EDITOR`, then `vi`.
    pub editor: Option<String>,
    /// Relative ("3h ago") or absolute dates.
    pub relative_dates: bool,
    /// User-defined commands.
    pub custom_commands: Vec<CustomCommand>,
    /// Keybinding overrides, `scope -> key -> action id` (`""`, `"none"` or `"unbind"`
    /// removes a binding). Applied over `[tui.keybindings.scopes."git.*"]` in `bcode.toml`.
    pub keybindings: BTreeMap<String, BTreeMap<String, String>>,
    /// Theme; unset fields fall back to `[tui.theme]` in `bcode.toml`.
    pub theme: ThemeSettings,
}

impl Default for GitUiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            diff_context: 3,
            layout: LayoutConfig::default(),
            files: FilesConfig::default(),
            commit: CommitConfig::default(),
            diff: DiffConfig::default(),
            staging: StagingConfig::default(),
            branches: crate::branches::BranchesConfig::default(),
            pull_requests: PullRequestsConfig::default(),
            log_page_size: 300,
            show_graph: true,
            highlight: HighlightConfig::default(),
            refresh: RefreshConfig::default(),
            flash: FlashConfig::default(),
            activity: ActivityConfig::default(),
            confirm: ConfirmConfig::default(),
            editor: None,
            relative_dates: true,
            custom_commands: Vec::new(),
            keybindings: BTreeMap::new(),
            theme: ThemeSettings::default(),
        }
    }
}

/// How much of the screen the focused window takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ScreenMode {
    /// Every side window beside the main view.
    #[default]
    Normal,
    /// Only the focused side window beside the main view.
    Half,
    /// The focused window fills the screen.
    Full,
}

/// How side windows other than the focused one appear in half screen mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CollapsedWindows {
    /// One-line title bars that can be clicked.
    #[default]
    Titles,
    /// Not shown.
    Hidden,
}

/// How the staged and unstaged sections of the main view are arranged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MainSplit {
    /// Side by side on wide terminals, stacked otherwise.
    #[default]
    Flexible,
    /// One above the other.
    Stacked,
    /// Next to each other.
    SideBySide,
}

/// When side windows are stacked above the main view instead of beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Portrait {
    /// Below `portrait_below_width` columns.
    #[default]
    Auto,
    /// Always.
    Always,
    /// Never.
    Never,
}

/// Window arrangement and sizing (`[plugins.config."bcode.git".ui.layout]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LayoutConfig {
    /// Screen mode at startup; `+` and `_` change it for the session.
    pub screen_mode: ScreenMode,
    /// Percentage of the width used by the side windows (10–90). Normal and half mode share
    /// one width, which the user can drag; this is its starting value.
    pub side_panel_width: u16,
    /// Starting side width instead of `side_panel_width` when starting in half mode (10–90).
    pub half_side_panel_width: u16,
    /// How other side windows appear in half mode.
    pub collapsed_windows: CollapsedWindows,
    /// View focused at startup: a view name (`files`, `branches`, `commits`, …) or `main`.
    pub initial_window: String,
    /// Side windows from top to bottom, each an ordered list of tabs. Views left out are
    /// hidden. Names: `status`, `files`, `worktrees`, `submodules`, `branches`, `remotes`,
    /// `tags`, `commits`, `reflog`, `stash`.
    pub windows: Vec<Vec<String>>,
    /// Give the focused side window more height.
    pub expand_focused: bool,
    /// Height weight of the focused side window relative to the others.
    pub expanded_weight: u16,
    /// Arrangement of the staged and unstaged sections.
    pub main_split: MainSplit,
    /// Terminal width from which the flexible split puts sections side by side. The sections
    /// compare the main view's width with its starting share of this width, so they follow
    /// the side column's width and wherever the user moved them.
    pub main_split_min_width: u16,
    /// When to stack side windows above the main view.
    pub portrait: Portrait,
    /// Terminal width below which the automatic portrait layout applies.
    pub portrait_below_width: u16,
    /// Command log settings.
    pub command_log: CommandLogConfig,
    /// Show the bottom key-hint bar. When hidden, it still appears for progress and messages.
    pub status_bar: bool,
    /// Side windows that start collapsed to their title, by any of their view names.
    pub collapsed: Vec<String>,
    /// Reopen each launch directory as it was left: layout, focus, tabs, selections, modes
    /// and history (in `$XDG_STATE_HOME/bcode-git/layouts`). The configuration is the
    /// starting point.
    pub remember: bool,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            screen_mode: ScreenMode::Normal,
            side_panel_width: 33,
            half_side_panel_width: 50,
            collapsed_windows: CollapsedWindows::Titles,
            initial_window: "files".to_owned(),
            windows: [
                &["status"][..],
                &["files", "worktrees", "submodules"],
                &["branches", "remotes", "tags"],
                &["commits", "reflog"],
                &["stash"],
            ]
            .iter()
            .map(|tabs| tabs.iter().map(|tab| (*tab).to_owned()).collect())
            .collect(),
            expand_focused: true,
            expanded_weight: 3,
            main_split: MainSplit::Flexible,
            main_split_min_width: 180,
            portrait: Portrait::Auto,
            portrait_below_width: 84,
            command_log: CommandLogConfig::default(),
            status_bar: true,
            collapsed: Vec::new(),
            remember: true,
        }
    }
}

/// Command log settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CommandLogConfig {
    /// Show the command log at startup; `@` toggles it.
    pub show: bool,
    /// Height in rows, including the border.
    pub height: u16,
}

impl Default for CommandLogConfig {
    fn default() -> Self {
        Self {
            show: false,
            height: 8,
        }
    }
}

/// Files panel settings (`[plugins.config."bcode.git".ui.files]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct FilesConfig {
    /// Show files as a directory tree rather than a flat list; `` ` `` toggles it.
    pub tree: bool,
    /// Lines added and removed beside files, folders and the panel title.
    pub line_counts: LineCountsConfig,
}

impl Default for FilesConfig {
    fn default() -> Self {
        Self {
            tree: true,
            line_counts: LineCountsConfig::default(),
        }
    }
}

/// Line count settings (`[plugins.config."bcode.git".ui.files.line_counts]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LineCountsConfig {
    /// What the counts measure.
    pub show: LineCountsShow,
    /// Where the counts sit on a row.
    pub align: LineCountsAlign,
    /// Keep the counts visible by shortening names that would push them out of view.
    pub floating: bool,
}

/// What file line counts measure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LineCountsShow {
    /// Staged and unstaged changes together, against `HEAD`.
    #[default]
    Total,
    /// Staged and unstaged changes side by side.
    Split,
    /// No counts.
    Off,
}

/// Where line counts sit on a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LineCountsAlign {
    /// Right after the name.
    #[default]
    AfterName,
    /// Against the right edge of the panel.
    Right,
}

/// Commit editor settings (`[plugins.config."bcode.git".ui.commit]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CommitConfig {
    /// Prefill the commit editor from the first source with text.
    pub prefill: bool,
    /// Prefill sources in precedence order; omitted sources are not read. Names: `env`,
    /// `bcode-draft`, `lazygit-draft`, `merge`, `squash`, `edit-msg`, `template`.
    pub sources: Vec<String>,
    /// Keep an unsent message in `BCODE_GIT_COMMIT_MSG` in the git directory.
    pub save_draft: bool,
    /// Wrap description lines longer than this many columns when committing (git's
    /// convention is 72); `0` keeps lines as typed. The summary is never wrapped.
    pub wrap_width: u16,
    /// Commit without hooks (`--no-verify`) when the summary starts with this text, for
    /// example `"WIP"`; empty disables it.
    pub skip_hook_prefix: String,
}

impl Default for CommitConfig {
    fn default() -> Self {
        Self {
            prefill: true,
            sources: CommitMessageSource::ALL
                .iter()
                .map(|source| source.name().to_owned())
                .collect(),
            save_draft: true,
            wrap_width: 72,
            skip_hook_prefix: String::new(),
        }
    }
}

impl CommitConfig {
    /// Prefill sources in order, with problems reported and the bad entries skipped.
    #[must_use]
    pub fn resolve_sources(&self) -> (Vec<CommitMessageSource>, Vec<String>) {
        let mut sources = Vec::new();
        let mut diagnostics = Vec::new();
        if !self.prefill {
            return (sources, diagnostics);
        }
        for name in &self.sources {
            match CommitMessageSource::from_name(name) {
                Some(source) if !sources.contains(&source) => sources.push(source),
                Some(_) => diagnostics.push(format!(
                    "commit.sources: \"{name}\" appears more than once; later uses are ignored"
                )),
                None => diagnostics.push(format!(
                    "commit.sources: unknown source \"{name}\" (expected one of {})",
                    CommitMessageSource::ALL
                        .iter()
                        .map(|source| source.name())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            }
        }
        (sources, diagnostics)
    }
}

/// Diff presentation in the main view (`[diff]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DiffConfig {
    /// Wrap long lines to the view width instead of cutting them off. Continuation rows keep
    /// the line-number gutter blank.
    pub wrap_lines: bool,
}

impl Default for DiffConfig {
    fn default() -> Self {
        Self { wrap_lines: true }
    }
}

/// Pull request state from GitHub (`[pull_requests]`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PullRequestsConfig {
    /// Show pull requests for repositories on GitHub (or a listed Enterprise host).
    pub enabled: bool,
    /// How GitHub is reached: `auto` (HTTPS API with a token, falling back to `gh`), `http`,
    /// or `cli` (`gh`).
    pub transport: bcode_forge_models::Transport,
    /// Seconds between refreshes while the client is open, at least 30 (also refreshed after
    /// fetch, pull and push).
    pub refresh_seconds: u64,
    /// Remote whose host and repository are asked about; if it is missing or its URL names no
    /// repository, the first remote whose URL does.
    pub remote: String,
    /// GitHub Enterprise hosts to treat as GitHub, which get the user's token. Ignored, like
    /// [`Self::token_env`], in the files a repository brings along.
    pub enterprise_hosts: Vec<String>,
    /// Which environment variables hold tokens, read before the standard ones. See
    /// [`Self::token_variables`].
    pub token_env: Option<TokenEnv>,
}

/// The `token_env` setting: a token belongs to one host.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(
    untagged,
    expecting = "expected a variable's name, or a table from host to variable with quoted hosts, such as { \"ghe.example.com\" = \"GHE_TOKEN\" }"
)]
pub enum TokenEnv {
    /// The variable of github.com, when there are no Enterprise hosts.
    Only(String),
    /// The variable of each host.
    ByHost(BTreeMap<String, String>),
}

impl PullRequestsConfig {
    /// The variable that holds each host's token, by host.
    ///
    /// # Errors
    /// When `token_env` is one variable and there are Enterprise hosts, so that it does not say
    /// whose token it holds. The message shows the table that does.
    pub fn token_variables(&self) -> Result<BTreeMap<String, String>, String> {
        let variable = match &self.token_env {
            None => return Ok(BTreeMap::new()),
            Some(TokenEnv::ByHost(variables)) => {
                return Ok(variables
                    .iter()
                    .map(|(host, variable)| (normal_host(host), variable.clone()))
                    .collect());
            }
            Some(TokenEnv::Only(variable)) => variable,
        };
        let enterprise = self.normal_enterprise_hosts();
        if enterprise.is_empty() {
            return Ok(BTreeMap::from([(GITHUB_HOST.to_owned(), variable.clone())]));
        }
        // Placeholders, so that a copy sends no token to a host the user did not choose.
        let table: Vec<String> = std::iter::once(GITHUB_HOST)
            .chain(enterprise.iter().map(String::as_str))
            .enumerate()
            .map(|(index, host)| format!("\"{host}\" = \"VARIABLE_{}\"", index + 1))
            .collect();
        // Without the value: somebody may have written the token itself there.
        Err(format!(
            "pull_requests.token_env as one name is not used, since with enterprise_hosts it \
             does not say which host the token is for; name the variable of each host that has \
             one: token_env = {{ {} }}",
            table.join(", ")
        ))
    }

    /// Drop a `token_env` that does not say whose token it holds. Returns what is wrong with the
    /// setting, which can also name hosts that are neither github.com nor in `enterprise_hosts`.
    fn check_token_env(&mut self) -> Vec<String> {
        let variables = match self.token_variables() {
            Ok(variables) => variables,
            Err(refused) => {
                self.token_env = None;
                return vec![refused];
            }
        };
        let enterprise = self.normal_enterprise_hosts();
        variables
            .keys()
            .filter(|host| *host != GITHUB_HOST && !enterprise.contains(*host))
            .map(|host| {
                format!(
                    "pull_requests.token_env: the variable of \"{host}\" is not used, since \
                     enterprise_hosts does not list that host"
                )
            })
            .collect()
    }

    fn normal_enterprise_hosts(&self) -> BTreeSet<String> {
        self.enterprise_hosts
            .iter()
            .map(|host| normal_host(host))
            .filter(|host| host != GITHUB_HOST)
            .collect()
    }
}

fn normal_host(host: &str) -> String {
    host.trim().to_ascii_lowercase()
}

impl Default for PullRequestsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            transport: bcode_forge_models::Transport::Auto,
            refresh_seconds: 120,
            remote: "origin".into(),
            enterprise_hosts: Vec::new(),
            token_env: None,
        }
    }
}

/// Staging view settings (`[staging]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct StagingConfig {
    /// Start in hunk selection instead of line selection.
    pub hunk_mode: bool,
}

/// Syntax highlighting settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct HighlightConfig {
    /// Enable language-aware highlighting.
    pub enabled: bool,
    /// Highlight whole files up to this size; larger files highlight per hunk.
    pub max_file_bytes: u64,
}

impl Default for HighlightConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_file_bytes: 1024 * 1024,
        }
    }
}

/// Refresh settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RefreshConfig {
    /// Watch the worktrees and git directory for changes.
    pub watch: bool,
    /// Share watching and git work with every other client through the `bcode-git` daemon
    /// (started on demand); otherwise each client does its own.
    pub daemon: bool,
    /// How files are watched.
    pub watcher: WatcherBackend,
    /// How full status scans run (at startup, on refresh, after lost events).
    pub scanner: StatusScanner,
    /// Poll interval in seconds when watching is off or unavailable; `0` disables polling.
    pub poll_seconds: u64,
    /// Background fetch interval in seconds; `0` disables automatic fetching.
    pub auto_fetch_seconds: u64,
}

impl Default for RefreshConfig {
    fn default() -> Self {
        Self {
            watch: true,
            daemon: true,
            watcher: WatcherBackend::Auto,
            scanner: StatusScanner::Plain,
            poll_seconds: 10,
            auto_fetch_seconds: 0,
        }
    }
}

/// How files are watched (`refresh.watcher`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WatcherBackend {
    /// The best backend for the operating system: `recursive` on macOS and Windows,
    /// `pruned` elsewhere.
    #[default]
    Auto,
    /// One native recursive watch per worktree (`FSEvents`, `ReadDirectoryChangesW`).
    Recursive,
    /// One watch per directory git does not ignore (inotify), following new directories.
    Pruned,
}

impl From<WatcherBackend> for bcode_git_live::source::SourceKind {
    fn from(backend: WatcherBackend) -> Self {
        match backend {
            WatcherBackend::Auto => Self::Auto,
            WatcherBackend::Recursive => Self::Recursive,
            WatcherBackend::Pruned => Self::Pruned,
        }
    }
}

/// How full status scans run (`refresh.scanner`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusScanner {
    /// Plain `git status`.
    #[default]
    Plain,
    /// git's filesystem monitor and untracked cache, saved in the index (starts git's monitor
    /// daemon per worktree; plain where git cannot monitor).
    Fsmonitor,
}

impl From<StatusScanner> for bcode_git_live::scan::ScannerKind {
    fn from(scanner: StatusScanner) -> Self {
        match scanner {
            StatusScanner::Plain => Self::Plain,
            StatusScanner::Fsmonitor => Self::Fsmonitor,
        }
    }
}

/// Row highlights when changes land (`[plugins.config."bcode.git".ui.flash]`).
///
/// A row whose line counts change between refreshes, or that newly appears, briefly takes a
/// green background (content added) or a red one (content removed) that fades back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
// Each flag is an independent user-facing toggle in the configuration file.
#[allow(clippy::struct_excessive_bools)]
pub struct FlashConfig {
    /// Whether rows flash at all.
    pub enabled: bool,
    /// How long a flash lasts, in milliseconds, fade included.
    pub duration_ms: u64,
    /// Share of a change, in percent, that must be removed lines for a red flash; otherwise
    /// it is green.
    pub removed_percent: u8,
    /// Fade back gradually; `false` shows the color for the whole duration and then stops.
    pub fade: bool,
    /// Flash file and folder rows.
    pub files: bool,
    /// Flash branch and worktree rows, watching the repository's other worktrees for them.
    pub branches: bool,
}

impl Default for FlashConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            duration_ms: 600,
            removed_percent: 90,
            fade: true,
            files: true,
            branches: true,
        }
    }
}

impl FlashConfig {
    /// Whether file rows flash.
    #[must_use]
    pub const fn files(&self) -> bool {
        self.enabled && self.files
    }

    /// Whether branch and worktree rows flash.
    #[must_use]
    pub const fn branches(&self) -> bool {
        self.enabled && self.branches
    }

    /// How long a flash lasts.
    #[must_use]
    pub const fn duration(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.duration_ms)
    }
}

/// Spinner frames: a preset name or the frames themselves.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum SpinnerSetting {
    /// `braille`, `dot` or `ascii`.
    Preset(String),
    /// Frames shown in order.
    Frames(Vec<String>),
}

/// How running work is shown (`[activity]`): spinners on what it affects, git's progress,
/// and a brief result mark.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ActivityConfig {
    /// Spinner: `braille`, `dot`, `ascii`, or a list of frames.
    pub spinner: SpinnerSetting,
    /// Milliseconds each spinner frame shows.
    pub rate_ms: u64,
    /// Milliseconds local work runs before it shows (network work shows at once), so quick
    /// work does not flicker.
    pub show_delay_ms: u64,
    /// Milliseconds a finished operation's `✓` or `✗` stays on what it affected; `0` turns
    /// the mark off.
    pub result_ms: u64,
    /// Animate spinners; when off, running work shows a still `…`.
    pub animate: bool,
}

impl Default for ActivityConfig {
    fn default() -> Self {
        Self {
            spinner: SpinnerSetting::Preset("braille".into()),
            rate_ms: 80,
            show_delay_ms: 150,
            result_ms: 1500,
            animate: true,
        }
    }
}

/// Which destructive actions ask first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
// Each flag independently controls one confirmation prompt.
#[allow(clippy::struct_excessive_bools)]
pub struct ConfirmConfig {
    /// Discarding changes.
    pub discard: bool,
    /// Force pushes. Has no effect at present: a force push is offered as a menu choice and
    /// runs without a further question.
    pub force_push: bool,
    /// Hard resets.
    pub hard_reset: bool,
    /// Dropping commits or stashes and deleting tags. This does not change what deleting a
    /// branch asks.
    pub delete: bool,
}

impl Default for ConfirmConfig {
    fn default() -> Self {
        Self {
            discard: true,
            force_push: true,
            hard_reset: true,
            delete: true,
        }
    }
}

/// A user-defined command bound to a key in a scope.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CustomCommand {
    /// Default key (any bcode key spelling, including sequences such as `g c`).
    pub key: String,
    /// Scope name such as `git.files`, `git.commits` or `git.global`.
    #[serde(default = "default_custom_scope")]
    pub scope: String,
    /// Shell command template. Placeholders: `{file}`, `{branch}`, `{commit}`, `{remote}`,
    /// `{tag}`, `{stash}`, `{current_branch}`, `{repo}` and `{prompt.<name>}`. The shell reads
    /// each value from an environment variable, as one word (empty when there is none), so
    /// placeholders need no quotes.
    pub command: String,
    /// Help text.
    #[serde(default)]
    pub description: Option<String>,
    /// Values collected before running.
    #[serde(default)]
    pub prompts: Vec<CustomPrompt>,
    /// Ask for confirmation first.
    #[serde(default)]
    pub confirm: bool,
    /// Suspend the UI and attach the command to the terminal.
    #[serde(default)]
    pub interactive: bool,
    /// Keep the command's live output popup open when it succeeds (it always stays open when
    /// the command fails).
    #[serde(default)]
    pub show_output: bool,
}

/// A prompt shown before a custom command runs.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CustomPrompt {
    /// Placeholder name (`{prompt.<name>}`).
    pub name: String,
    /// Prompt title.
    pub title: String,
    /// Initial value.
    #[serde(default)]
    pub initial: String,
}

fn default_custom_scope() -> String {
    "git.global".to_owned()
}

/// Theme settings in the git UI schema. Each unset field falls back to `[tui.theme]`; a `name`
/// here also takes precedence over the palette saved by bcode's appearance picker.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeSettings {
    /// Theme id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Overlays applied after the base theme.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlays: Option<Vec<String>>,
    /// Extra theme files or directories.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<PathBuf>>,
}

/// Name of the git UI's own appearance choice in user state (`[apps.git.theme]`).
pub const APPEARANCE_APP: &str = "git";

/// The host a `token_env` without Enterprise hosts belongs to.
const GITHUB_HOST: &str = "github.com";

/// Where the git UI settings live inside `bcode.toml`; the dedicated files use the same schema
/// at their root.
pub const BCODE_SECTION: [&str; 4] = ["plugins", "config", "bcode.git", "ui"];
/// Environment variable naming an extra dedicated config file (layered on top; must exist).
pub const GIT_CONFIG_ENV: &str = "BCODE_GIT_CONFIG";
/// Environment variable holding inline dedicated config TOML.
pub const GIT_CONFIG_TOML_ENV: &str = "BCODE_GIT_CONFIG_TOML";
/// Dedicated config file name in the user directory.
pub const GIT_CONFIG_FILE_NAME: &str = "config.toml";

/// Command-line configuration layers, the topmost of the dedicated family.
#[derive(Debug, Clone, Default)]
pub struct ConfigOptions {
    /// `--config FILE`.
    pub file: Option<PathBuf>,
    /// `--config-toml TEXT`.
    pub toml: Option<String>,
}

/// Candidate files of both configuration families, in precedence order (later wins).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigPaths {
    /// `bcode.toml` family.
    pub bcode: Vec<PathBuf>,
    /// Dedicated `bcode-git` family.
    pub git: Vec<PathBuf>,
}

/// Everything the UI reads from configuration files.
#[derive(Debug, Clone, Default)]
pub struct LoadedConfig {
    /// UI settings, keybindings and theme included as configured.
    pub ui: GitUiConfig,
    /// Effective `scope -> key -> action` overrides for `git.*` scopes.
    pub keybindings: BTreeMap<String, BTreeMap<String, String>>,
    /// Configured theme selection: `[tui.theme]` with the git UI schema's theme fields over it.
    pub theme: ThemePreferences,
    /// Palette and profile Bcode's appearance picker saved in user state.
    pub saved_appearance: SavedAppearance,
    /// The git UI's own palette and profile saved in user state (`[apps.git.theme]`), which
    /// replace Bcode's while present.
    pub app_appearance: Option<SavedAppearance>,
    /// Where the git UI schema's `[theme] name` is set, when it is: that palette is chosen
    /// for the git UI specifically and wins over every saved palette.
    pub theme_pinned_by: Option<String>,
    /// The user state file, where the git UI's appearance picker saves its choice.
    pub state_file: PathBuf,
    /// Files whose change may change the theme: configuration candidates of both families,
    /// present or not, and the user state file.
    pub appearance_files: Vec<PathBuf>,
    /// Problems found while loading.
    ///
    /// One invalid or unknown git UI setting leaves all of [`Self::ui`] at its defaults.
    pub diagnostics: Vec<String>,
    /// bcode user configuration directory.
    pub config_dir: PathBuf,
    /// `bcode.toml` family files that were read, in precedence order.
    pub files: Vec<PathBuf>,
    /// Dedicated `bcode-git` files that were read, in precedence order.
    pub git_files: Vec<PathBuf>,
    /// Active `[composition]` profile of the `bcode.toml` family.
    pub bcode_profile: Option<String>,
    /// Active `[composition]` profile of the dedicated family.
    pub git_profile: Option<String>,
    /// Whether `[plugins] disabled` lists the `bcode.git` plugin.
    pub plugin_disabled: bool,
    /// Command-line layers this configuration was loaded with, for reloading it.
    pub options: ConfigOptions,
}

impl LoadedConfig {
    /// Whether `bcode git` may run: the plugin is not disabled and `ui.enabled` is set.
    #[must_use]
    pub const fn ui_enabled(&self) -> bool {
        self.ui.enabled && !self.plugin_disabled
    }
}

/// bcode user configuration directory (`$XDG_CONFIG_HOME/bcode` or `~/.config/bcode`).
#[must_use]
pub fn default_config_dir() -> PathBuf {
    user_config_home(&ProcessConfigEnvironment).join("bcode")
}

/// Dedicated user configuration file (`$XDG_CONFIG_HOME/bcode-git/config.toml` or
/// `~/.config/bcode-git/config.toml`).
#[must_use]
pub fn user_git_config_file() -> PathBuf {
    user_git_config_file_in(&ProcessConfigEnvironment)
}

fn user_git_config_file_in(environment: &impl ConfigEnvironment) -> PathBuf {
    user_config_home(environment)
        .join("bcode-git")
        .join(GIT_CONFIG_FILE_NAME)
}

fn user_config_home(environment: &impl ConfigEnvironment) -> PathBuf {
    if let Some(home) = environment.non_empty_var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(home);
    }
    if let Some(home) = environment.non_empty_var_os("HOME") {
        return PathBuf::from(home).join(".config");
    }
    std::env::temp_dir()
}

/// Candidate configuration files for a starting directory, existing or not.
#[must_use]
pub fn config_files(start: &Path, options: &ConfigOptions) -> ConfigPaths {
    config_files_in(start, options, &ProcessConfigEnvironment)
}

fn config_files_in(
    start: &Path,
    options: &ConfigOptions,
    environment: &impl ConfigEnvironment,
) -> ConfigPaths {
    let mut bcode =
        bcode_config_layers::default_config_paths_from_with_environment(start, environment);
    bcode.extend(
        ConfigLoadOverrides::from_config_environment_with_cli(environment, None, None)
            .env_config_path,
    );
    let mut git = git_config_paths_in(start, environment);
    let overrides = git_overrides(options, environment);
    git.extend(overrides.env_config_path);
    git.extend(overrides.cli_config_path);
    ConfigPaths { bcode, git }
}

/// Dedicated files discovered for `start`.
///
/// These are the user file, then the repository's `bcode-git.toml` and
/// `.bcode-git/config.toml`, then the per-clone `bcode-git.toml` in the git directory (per
/// worktree for linked worktrees).
#[must_use]
pub fn git_config_paths(start: &Path) -> Vec<PathBuf> {
    git_config_paths_in(start, &ProcessConfigEnvironment)
}

fn git_config_paths_in(start: &Path, environment: &impl ConfigEnvironment) -> Vec<PathBuf> {
    let mut paths = vec![user_git_config_file_in(environment)];
    if let Some(root) = bcode_config_layers::discover_config_root(start) {
        paths.push(root.join("bcode-git.toml"));
        paths.push(root.join(".bcode-git").join(GIT_CONFIG_FILE_NAME));
        if let Some(git_dir) = git_dir(&root) {
            paths.push(git_dir.join("bcode-git.toml"));
        }
    }
    paths
}

/// The git directory of a worktree root: `.git` itself, or where a `.git` file points.
fn git_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let target = text
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:"))?
        .trim();
    Some(root.join(target))
}

fn git_overrides(
    options: &ConfigOptions,
    environment: &impl ConfigEnvironment,
) -> ConfigLoadOverrides {
    let var = |name: &str| {
        environment
            .var(name)
            .filter(|value| !value.trim().is_empty())
    };
    ConfigLoadOverrides {
        env_config_path: var(GIT_CONFIG_ENV).map(PathBuf::from),
        env_config_toml: var(GIT_CONFIG_TOML_ENV),
        cli_config_path: options.file.clone(),
        cli_config_toml: options.toml.clone(),
        ..ConfigLoadOverrides::default()
    }
}

/// Load configuration with no command-line layers. See [`load_with`].
#[must_use]
pub fn load(start: &Path) -> LoadedConfig {
    load_with(start, &ConfigOptions::default())
}

/// Load configuration: bcode's `bcode.toml` family composed exactly as bcode does, then the
/// dedicated `bcode-git` family composed on top of its git UI section, each with its own
/// `[composition]` profiles.
///
/// Order, lowest first: defaults; `bcode.toml` layers (user, repository, `$BCODE_CONFIG`,
/// `$BCODE_CONFIG_TOML`); the dedicated family's active profile; dedicated files (user,
/// repository, per clone); `$BCODE_GIT_CONFIG`; `$BCODE_GIT_CONFIG_TOML`; `options`.
#[must_use]
pub fn load_with(start: &Path, options: &ConfigOptions) -> LoadedConfig {
    load_in(start, options, &ProcessConfigEnvironment)
}

/// [`load_with`] reading environment variables (including `$XDG_CONFIG_HOME` and `$HOME`,
/// which locate the user files) from `environment` instead of the process.
#[must_use]
pub fn load_in(
    start: &Path,
    options: &ConfigOptions,
    environment: &impl ConfigEnvironment,
) -> LoadedConfig {
    let mut loaded = LoadedConfig {
        config_dir: user_config_home(environment).join("bcode"),
        options: options.clone(),
        ..LoadedConfig::default()
    };
    let bcode_candidates =
        bcode_config_layers::default_config_paths_from_with_environment(start, environment);
    let git_candidates = git_config_paths_in(start, environment);
    let committed = committed_files(start);
    let bcode = match load_family(
        &bcode_candidates,
        &committed,
        &ConfigLoadOverrides::from_config_environment_with_cli(environment, None, None),
        toml::Table::new(),
        &BCODE_SECTION,
        &mut loaded.diagnostics,
    ) {
        Ok(layered) => Some(layered),
        Err(error) => {
            loaded
                .diagnostics
                .push(format!("bcode.toml configuration not loaded: {error}"));
            None
        }
    };
    let bcode_table = bcode
        .as_ref()
        .map_or_default(|layered| layered.value.clone());
    let base = section(&bcode_table);
    let git = match load_family(
        &git_candidates,
        &committed,
        &git_overrides(options, environment),
        base.clone(),
        &[],
        &mut loaded.diagnostics,
    ) {
        Ok(layered) => Some(layered),
        Err(error) => {
            loaded
                .diagnostics
                .push(format!("bcode-git configuration not loaded: {error}"));
            None
        }
    };
    if let Some(layered) = &bcode {
        loaded.files.clone_from(&layered.files);
        loaded
            .bcode_profile
            .clone_from(&layered.resolution.selected_profile);
    }
    if let Some(layered) = &git {
        loaded.git_files.clone_from(&layered.files);
        loaded
            .git_profile
            .clone_from(&layered.resolution.selected_profile);
    }
    let ui = git.as_ref().map_or(base, |layered| layered.value.clone());
    let locate = |path: &[String]| -> String {
        let git_origin = git.as_ref().and_then(|layered| {
            layered
                .origin(path)
                .filter(|origin| origin.layer != bcode_config_layers::LayerOrigin::Defaults)
        });
        if let Some(origin) = git_origin {
            return format!(
                "{}: {}",
                describe_origin(&origin, GIT_CONFIG_TOML_ENV),
                dotted(path)
            );
        }
        let mut full: Vec<String> = BCODE_SECTION.iter().map(|key| (*key).to_owned()).collect();
        full.extend_from_slice(path);
        bcode
            .as_ref()
            .and_then(|layered| layered.origin(&full))
            .map_or_else(
                || dotted(&full),
                |origin| {
                    format!(
                        "{}: {}",
                        describe_origin(&origin, bcode_config_layers::BCODE_CONFIG_TOML_ENV),
                        dotted(&full)
                    )
                },
            )
    };
    apply(&bcode_table, &ui, &locate, &mut loaded);
    let problems = loaded.ui.pull_requests.check_token_env();
    loaded.diagnostics.extend(problems);
    if loaded.ui.theme.name.is_some() {
        loaded.theme_pinned_by = Some(locate(&["theme".to_owned(), "name".to_owned()]));
    }
    load_appearance(&mut loaded, bcode_candidates, git_candidates, environment);
    loaded
}

/// The configuration files for `start` that a repository can bring along, existing or not. The
/// per-clone file in the git directory is the user's.
fn committed_files(start: &Path) -> [PathBuf; 4] {
    let root = bcode_config_layers::discover_config_root(start).unwrap_or_else(|| start.into());
    [
        root.join("bcode.toml"),
        root.join(".bcode").join("bcode.toml"),
        root.join("bcode-git.toml"),
        root.join(".bcode-git").join(GIT_CONFIG_FILE_NAME),
    ]
}

/// Load one configuration family, whose git UI settings are at `section`, without the token
/// settings of any file but the user's own: whoever wrote a repository does not decide which hosts
/// get the user's token, or which variable it is read from. Each ignored setting is noted in
/// `diagnostics`.
fn load_family(
    candidates: &[PathBuf],
    committed: &[PathBuf],
    overrides: &ConfigLoadOverrides,
    defaults: toml::Table,
    section: &[&str],
    diagnostics: &mut Vec<String>,
) -> Result<bcode_config_layers::Layered, bcode_config_layers::LayersError> {
    // The loader can spell a path differently. A file that is not recognized counts as committed.
    let located = |path: &Path| Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?));
    let own: Vec<PathBuf> = candidates
        .iter()
        .filter(|path| !committed.contains(path))
        .chain(&overrides.env_config_path)
        .chain(&overrides.cli_config_path)
        .filter_map(|path| located(path))
        .collect();
    let raw = bcode_config_layers::load_raw_layers(candidates, overrides, |path, document| {
        if located(path).is_some_and(|path| own.contains(&path)) {
            return Ok(());
        }
        for setting in take_token_settings(document, section) {
            diagnostics.push(format!(
                "{}: pull_requests.{setting} is ignored: only your own configuration says where \
                 your tokens go",
                path.display()
            ));
        }
        Ok::<(), bcode_config_layers::LayersError>(())
    })?;
    let (value, resolution) = bcode_config_layers::resolve_composition(&raw.value, defaults)?;
    Ok(bcode_config_layers::Layered {
        value,
        resolution,
        files: raw.files,
        origins: raw.origins,
    })
}

/// Remove the token settings of `document` and of its profiles' patches; returns those it had.
fn take_token_settings(document: &mut toml::Value, section: &[&str]) -> BTreeSet<&'static str> {
    fn take(
        value: &mut toml::Value,
        section: &[&str],
        taken: &mut BTreeSet<&'static str>,
    ) -> Option<()> {
        let settings = section
            .iter()
            .chain(&["pull_requests"])
            .try_fold(value, |value, key| value.get_mut(key))?
            .as_table_mut()?;
        for setting in ["enterprise_hosts", "token_env"] {
            if settings.remove(setting).is_some() {
                taken.insert(setting);
            }
        }
        Some(())
    }
    let mut taken = BTreeSet::new();
    let _ = take(document, section, &mut taken);
    let profiles = document
        .get_mut("composition")
        .and_then(|composition| composition.get_mut("profiles"))
        .and_then(toml::Value::as_table_mut);
    for (_, profile) in profiles.into_iter().flatten() {
        if let Some(patch) = profile.get_mut("patch") {
            let _ = take(patch, section, &mut taken);
        }
    }
    taken
}

/// Read the saved appearance and list the files the theme depends on.
fn load_appearance(
    loaded: &mut LoadedConfig,
    bcode_candidates: Vec<PathBuf>,
    git_candidates: Vec<PathBuf>,
    environment: &impl ConfigEnvironment,
) {
    let state = default_tui_state_path_with_environment(environment);
    match SavedAppAppearance::load(&state, APPEARANCE_APP) {
        Ok(saved) => {
            loaded.saved_appearance = saved_appearance(saved.bcode);
            loaded.app_appearance = saved.app.map(saved_appearance);
        }
        Err(error) => loaded
            .diagnostics
            .push(format!("saved appearance not loaded: {error}")),
    }
    // Contrast saved per theme by Bcode's appearance picker refines the configured values.
    match bcode_config_layers::user_state::load_saved_theme_overrides(&state) {
        Ok(saved) => loaded.theme.contrast.apply_saved(&saved),
        Err(error) => loaded
            .diagnostics
            .push(format!("saved theme contrast not loaded: {error}")),
    }
    let mut files = bcode_candidates;
    files.extend(git_candidates);
    files.extend(loaded.files.iter().cloned());
    files.extend(loaded.git_files.iter().cloned());
    files.push(state.clone());
    files.sort();
    files.dedup();
    loaded.appearance_files = files;
    loaded.state_file = state;
}

/// A choice read from the state file, as the theme crate takes it.
fn saved_appearance(saved: SavedTuiAppearance) -> SavedAppearance {
    SavedAppearance {
        theme: saved.theme,
        profile: saved.profile,
    }
}

/// The theme inputs of `loaded` for a repository at `project_root`, which also holds project
/// themes.
#[must_use]
pub fn appearance_sources(loaded: &LoadedConfig, project_root: &Path) -> AppearanceSources {
    AppearanceSources {
        configured: loaded.theme.clone(),
        saved: loaded.saved_appearance.clone(),
        app_saved: loaded.app_appearance.clone(),
        watched_files: loaded.appearance_files.clone(),
        user_config_dir: loaded.config_dir.clone(),
        project_root: project_root.to_path_buf(),
        theme_pinned_by: loaded.theme_pinned_by.clone(),
        // The git UI schema has no profile setting.
        profile_pinned_by: None,
    }
}

/// Name an origin, spelling inline layers as the variable or flag that supplied them.
fn describe_origin(origin: &bcode_config_layers::ValueOrigin, environment: &str) -> String {
    use bcode_config_layers::{InlineLayer, LayerOrigin};
    let layer = match &origin.layer {
        LayerOrigin::Inline(InlineLayer::Environment) => format!("${environment}"),
        LayerOrigin::Inline(InlineLayer::Cli) => "--config-toml".to_owned(),
        other => other.to_string(),
    };
    match &origin.profile {
        Some(profile) => format!("{layer} (profile {profile})"),
        None => layer,
    }
}

/// Interpret an already-merged `bcode.toml` table, with no dedicated files.
#[must_use]
pub fn from_table(table: &toml::Table) -> LoadedConfig {
    from_tables(table, None)
}

/// Interpret an already-merged `bcode.toml` table and, optionally, an already-merged dedicated
/// table composed over its git UI section.
#[must_use]
pub fn from_tables(bcode: &toml::Table, git: Option<&toml::Table>) -> LoadedConfig {
    let mut loaded = LoadedConfig {
        config_dir: default_config_dir(),
        ..LoadedConfig::default()
    };
    let mut ui = section(bcode);
    if let Some(git) = git {
        let mut merged = toml::Value::Table(ui);
        bcode_config_layers::merge_config_values(&mut merged, toml::Value::Table(git.clone()));
        ui = match merged {
            toml::Value::Table(table) => table,
            _ => toml::Table::new(),
        };
    }
    apply(bcode, &ui, &|path: &[String]| dotted(path), &mut loaded);
    loaded
}

/// The git UI section of a `bcode.toml` table.
fn section(bcode: &toml::Table) -> toml::Table {
    lookup(bcode, &BCODE_SECTION)
        .and_then(toml::Value::as_table)
        .cloned()
        .unwrap_or_default()
}

fn dotted(path: &[String]) -> String {
    path.iter()
        .map(|key| {
            if key
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
            {
                key.clone()
            } else {
                format!("\"{key}\"")
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// Decode the composed git UI table and combine it with bcode's shared sections.
fn apply(
    bcode: &toml::Table,
    ui: &toml::Table,
    locate: &dyn Fn(&[String]) -> String,
    loaded: &mut LoadedConfig,
) {
    loaded.plugin_disabled = string_list(lookup(bcode, &["plugins", "disabled"]))
        .iter()
        .any(|id| id == "bcode.git");
    match toml::Value::Table(ui.clone()).try_into::<GitUiConfig>() {
        Ok(config) => loaded.ui = config,
        Err(error) => {
            // The location is reported separately, with the file it came from.
            let message = error.to_string();
            let message = message.lines().next().unwrap_or_default().trim();
            loaded
                .diagnostics
                .push(format!("{}: {message}", locate(&failing_path(ui))));
        }
    }

    // Keybindings: bcode's shared scopes first, then the git UI schema's own.
    if let Some(toml::Value::Table(scopes)) = lookup(bcode, &["tui", "keybindings", "scopes"]) {
        for (scope, bindings) in scopes {
            if !scope.starts_with("git.") {
                continue;
            }
            let toml::Value::Table(bindings) = bindings else {
                loaded
                    .diagnostics
                    .push(format!("keybinding scope {scope} must be a table"));
                continue;
            };
            let resolved = loaded.keybindings.entry(scope.clone()).or_default();
            for (key, action) in bindings {
                match action.as_str() {
                    Some(action) => {
                        resolved.insert(key.clone(), binding(action));
                    }
                    None => loaded
                        .diagnostics
                        .push(format!("keybinding {scope}.{key} must be an action id")),
                }
            }
        }
    }
    for (scope, bindings) in &loaded.ui.keybindings {
        if !scope.starts_with("git.") {
            loaded.diagnostics.push(format!(
                "keybindings.\"{scope}\": git UI scopes start with \"git.\""
            ));
            continue;
        }
        let resolved = loaded.keybindings.entry(scope.clone()).or_default();
        for (key, action) in bindings {
            resolved.insert(key.clone(), binding(action));
        }
    }

    // Theme: bcode's shared selection, with the git UI schema's fields taking precedence.
    if let Some(theme) = lookup(bcode, &["tui", "theme"]) {
        match ThemePreferences::from_toml(theme) {
            Ok(theme) => loaded.theme = theme,
            Err(error) => loaded.diagnostics.push(format!("tui.theme: {error}")),
        }
    }
    let own = &loaded.ui.theme;
    if let Some(name) = &own.name {
        loaded.theme.name.clone_from(name);
    }
    if let Some(overlays) = &own.overlays {
        loaded.theme.overlays.clone_from(overlays);
    }
    if let Some(paths) = &own.paths {
        loaded.theme.paths.clone_from(paths);
    }
}

fn binding(action: &str) -> String {
    if matches!(action, "none" | "unbind") {
        String::new()
    } else {
        action.to_owned()
    }
}

/// Key path of the first value the schema rejects, for locating it in a file.
fn failing_path(ui: &toml::Table) -> Vec<String> {
    use bmux_config_composition::{Document, PathSegment, SourceId, TomlCodec};
    let Ok(value) = TomlCodec::from_toml(toml::Value::Table(ui.clone())) else {
        return Vec::new();
    };
    match Document::new(value, SourceId(0)).decode_located::<GitUiConfig>() {
        Ok(_) => Vec::new(),
        Err(failure) => failure
            .path
            .iter()
            .map_while(|segment| match segment {
                PathSegment::Key(key) => Some(key.clone()),
                PathSegment::Index(_) => None,
            })
            .collect(),
    }
}

/// The effective settings as a dedicated config file (or, with `nested`, as the `bcode.toml`
/// section), with keybindings and theme as configured.
///
/// # Errors
/// * The settings cannot be expressed as TOML.
pub fn to_toml(config: &GitUiConfig, nested: bool) -> Result<String, String> {
    let value = toml::Value::try_from(config).map_err(|error| error.to_string())?;
    let toml::Value::Table(mut table) = value else {
        return Err("settings are not a table".into());
    };
    if nested {
        for key in BCODE_SECTION.iter().rev() {
            let mut parent = toml::Table::new();
            parent.insert((*key).to_owned(), toml::Value::Table(table));
            table = parent;
        }
    }
    toml::to_string(&table).map_err(|error| error.to_string())
}

/// Human-readable report of both configuration families: each candidate file with whether it
/// was read, the active profiles, and any problems.
#[must_use]
pub fn describe_files(start: &Path, options: &ConfigOptions) -> String {
    let loaded = load_with(start, options);
    let paths = config_files(start, options);
    let mut out = String::new();
    let mut family =
        |title: &str, candidates: &[PathBuf], read: &[PathBuf], profile: &Option<String>| {
            out.push_str(title);
            out.push('\n');
            for path in candidates {
                let state = if read.contains(path) {
                    "read   "
                } else {
                    "missing"
                };
                let _ = writeln!(out, "  {state} {}", path.display());
            }
            if let Some(profile) = profile {
                let _ = writeln!(out, "  profile {profile}");
            }
        };
    family(
        "bcode.toml ([plugins.config.\"bcode.git\".ui], tui.keybindings, tui.theme):",
        &paths.bcode,
        &loaded.files,
        &loaded.bcode_profile,
    );
    family(
        "bcode-git (same schema at the root, composed on top):",
        &paths.git,
        &loaded.git_files,
        &loaded.git_profile,
    );
    for (variable, inline) in [
        (bcode_config_layers::BCODE_CONFIG_TOML_ENV, "bcode.toml"),
        (GIT_CONFIG_TOML_ENV, "bcode-git"),
    ] {
        if std::env::var(variable).is_ok_and(|value| !value.trim().is_empty()) {
            let _ = writeln!(out, "inline ${variable} ({inline})");
        }
    }
    if options.toml.is_some() {
        out.push_str("inline --config-toml (bcode-git)\n");
    }
    for diagnostic in &loaded.diagnostics {
        let _ = writeln!(out, "problem: {diagnostic}");
    }
    out
}

/// A configuration command offered by both `bcode-git` and `bcode git`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigCommand {
    /// `--print-config-paths`.
    PrintPaths,
    /// `--print-config [--nested]`.
    Print {
        /// Emit the `bcode.toml` form instead of a dedicated file.
        nested: bool,
    },
    /// `--import-lazygit [FILE] [--nested]`.
    ImportLazygit {
        /// lazygit `config.yml`; found automatically when absent.
        source: Option<PathBuf>,
        /// Emit the `bcode.toml` form instead of a dedicated file.
        nested: bool,
    },
}

/// Run a configuration command and return what it prints.
///
/// # Errors
/// * The lazygit configuration cannot be found, read or parsed, or settings cannot be written
///   as TOML.
pub fn run_command(
    start: &Path,
    options: &ConfigOptions,
    command: ConfigCommand,
) -> Result<String, String> {
    match command {
        ConfigCommand::PrintPaths => Ok(describe_files(start, options)),
        ConfigCommand::Print { nested } => {
            let loaded = load_with(start, options);
            let mut text = String::new();
            for diagnostic in &loaded.diagnostics {
                let _ = writeln!(text, "# problem: {diagnostic}");
            }
            text.push_str(&to_toml(&loaded.ui, nested)?);
            Ok(text)
        }
        ConfigCommand::ImportLazygit { source, nested } => {
            let (path, import) = crate::lazygit::import_file(source, nested)?;
            Ok(format!("# Source: {}\n{}", path.display(), import.toml))
        }
    }
}

fn string_list(value: Option<&toml::Value>) -> Vec<String> {
    value
        .and_then(toml::Value::as_array)
        .map_or_default(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect()
        })
}

fn lookup<'a>(table: &'a toml::Table, path: &[&str]) -> Option<&'a toml::Value> {
    let (first, rest) = path.split_first()?;
    let mut value = table.get(*first)?;
    for key in rest {
        value = value.as_table()?.get(*key)?;
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No variables at all, with the user configuration home inside the test's own directory,
    /// so the developer's real user files and `$BCODE_*` variables never leak into a test.
    struct IsolatedEnvironment {
        config_home: PathBuf,
    }

    impl ConfigEnvironment for IsolatedEnvironment {
        fn var(&self, name: &str) -> Option<String> {
            self.var_os(name)?.into_string().ok()
        }

        fn var_os(&self, name: &str) -> Option<std::ffi::OsString> {
            match name {
                "XDG_CONFIG_HOME" => Some(self.config_home.clone().into_os_string()),
                // Bcode's user state lives beside the configuration home.
                "XDG_STATE_HOME" => Some(self.config_home.join("state").into_os_string()),
                _ => None,
            }
        }

        fn current_dir(&self) -> PathBuf {
            self.config_home.clone()
        }
    }

    // Shadow the process-environment loaders for every test in this module.
    fn load_with(start: &Path, options: &ConfigOptions) -> LoadedConfig {
        let environment = IsolatedEnvironment {
            config_home: start.join(".test-config-home"),
        };
        load_in(start, options, &environment)
    }

    fn load(start: &Path) -> LoadedConfig {
        load_with(start, &ConfigOptions::default())
    }

    #[test]
    fn bcode_contrast_settings_and_saved_theme_contrast_reach_the_git_ui() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path();
        std::fs::create_dir_all(repo.join(".git")).expect("repo");
        let state = repo.join(".test-config-home/state/bcode/tui.toml");
        std::fs::create_dir_all(state.parent().expect("state dir")).expect("state dir");
        std::fs::write(
            &state,
            "[theme.overrides.nord]\nminimum_contrast = 7\nvibrance = 0.3\n",
        )
        .expect("user state");
        std::fs::write(
            repo.join("bcode.toml"),
            "[tui.theme]\nname = \"nord\"\ncontrast = 1.4\nbackground_tint = 0.5\n\
             [tui.theme.overrides.nord]\nminimum_contrast = 3\nvibrance = -0.4\n",
        )
        .expect("config");
        let loaded = load(repo);
        assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
        let settings = loaded.theme.contrast.settings_for("nord");
        assert_eq!(settings.factor.get(), 1.4);
        // The saved value replaces the configured override's.
        assert_eq!(settings.minimum.ratio(), Some(7.0));
        assert_eq!(settings.vibrance.get(), 0.3);
        assert_eq!(settings.background_tint.get(), 0.5);
        let resolution = appearance_sources(&loaded, repo)
            .resolve(bmux_tui::capabilities::TerminalBackground::Dark);
        let exact = resolution
            .catalog
            .resolve(
                &bcode_tui_theme::definition::ThemeSelection::new("nord")
                    .variant(resolution.variant),
            )
            .expect("exact nord");
        assert_ne!(
            resolution.resolved.expect("adjusted nord").fingerprint,
            exact.fingerprint
        );
    }

    #[test]
    fn the_appearance_saved_in_user_state_applies_unless_the_git_ui_names_a_theme() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path();
        std::fs::create_dir_all(repo.join(".git")).expect("repo");
        let state = repo.join(".test-config-home/state/bcode/tui.toml");
        std::fs::create_dir_all(state.parent().expect("state dir")).expect("state dir");
        std::fs::write(
            &state,
            "[theme]\nname = \"catppuccin-mocha\"\nprofile = \"structured\"\n",
        )
        .expect("user state");
        std::fs::write(
            repo.join("bcode.toml"),
            "[tui.theme]\nname = \"nord\"\nvariant = \"dark\"\n",
        )
        .expect("config");
        let loaded = load(repo);
        assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
        assert!(loaded.appearance_files.contains(&state));
        let resolution = appearance_sources(&loaded, repo)
            .resolve(bmux_tui::capabilities::TerminalBackground::Light);
        assert_eq!(resolution.preferences.name, "catppuccin-mocha");
        assert_eq!(
            resolution.preferences.profile.as_deref(),
            Some("structured")
        );
        assert_eq!(
            resolution.variant,
            bcode_tui_theme::definition::ResolvedThemeVariant::Dark
        );

        std::fs::write(repo.join("bcode-git.toml"), "[theme]\nname = \"dracula\"\n")
            .expect("git config");
        let loaded = load(repo);
        let resolution = appearance_sources(&loaded, repo)
            .resolve(bmux_tui::capabilities::TerminalBackground::Light);
        assert_eq!(resolution.preferences.name, "dracula");
        assert_eq!(
            resolution.preferences.profile.as_deref(),
            Some("structured")
        );
        assert!(
            loaded
                .theme_pinned_by
                .as_deref()
                .is_some_and(|origin| origin.contains("theme.name")),
            "{:?}",
            loaded.theme_pinned_by
        );

        // The git UI's own saved choice replaces bcode's, still under the pinned palette.
        std::fs::remove_file(repo.join("bcode-git.toml")).expect("unpin");
        bcode_config_layers::user_state::save_app_tui_appearance(
            &state,
            APPEARANCE_APP,
            Some(&SavedTuiAppearance {
                theme: Some("dracula".to_owned()),
                profile: None,
            }),
        )
        .expect("app choice");
        let loaded = load(repo);
        let resolution = appearance_sources(&loaded, repo)
            .resolve(bmux_tui::capabilities::TerminalBackground::Light);
        assert_eq!(resolution.preferences.name, "dracula");
        assert_eq!(resolution.preferences.profile, None);
        assert_eq!(
            loaded.saved_appearance.theme.as_deref(),
            Some("catppuccin-mocha")
        );
    }

    #[test]
    fn reads_ui_keybindings_and_theme_sections() {
        let table: toml::Table = r#"
            [plugins.config."bcode.git".ui]
            diff_context = 5
            show_graph = false
            [[plugins.config."bcode.git".ui.custom_commands]]
            key = "ctrl+b"
            scope = "git.branches"
            command = "gh pr create --head {branch}"

            [tui.keybindings.scopes."git.files"]
            "x" = "bcode.git.files.commit"
            "d" = "none"
            [tui.keybindings.scopes."chat"]
            "x" = "ignored"

            [tui.theme]
            name = "nord"
            overlays = ["high-contrast"]
        "#
        .parse()
        .unwrap();
        let loaded = from_table(&table);
        assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
        assert_eq!(loaded.ui.diff_context, 5);
        assert!(!loaded.ui.show_graph);
        assert_eq!(loaded.ui.custom_commands[0].scope, "git.branches");
        assert_eq!(loaded.keybindings.len(), 1);
        assert_eq!(loaded.keybindings["git.files"]["d"], "");
        assert_eq!(loaded.theme.name, "nord");
        assert_eq!(loaded.theme.overlays, ["high-contrast"]);
        assert!(loaded.ui_enabled());
    }

    #[test]
    fn loads_project_files_and_composition_profiles_like_bcode() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join(".bcode")).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(
            root.join("bcode.toml"),
            r#"
            [plugins.config."bcode.git".ui]
            diff_context = 7
            [composition]
            active_profile = "laptop"
            [composition.profiles.laptop.patch.plugins.config."bcode.git".ui.layout]
            screen_mode = "half"
            "#,
        )
        .unwrap();
        std::fs::write(
            root.join(".bcode").join("bcode.toml"),
            "[plugins.config.\"bcode.git\".ui.files]\ntree = false\n",
        )
        .unwrap();
        // Discovery walks up from a subdirectory to the repository root.
        let loaded = load(&root.join("sub"));
        assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
        assert_eq!(loaded.ui.diff_context, 7);
        assert_eq!(loaded.ui.layout.screen_mode, ScreenMode::Half);
        assert!(!loaded.ui.files.tree);
        assert!(
            loaded
                .files
                .contains(&root.join(".bcode").join("bcode.toml"))
        );
    }

    /// The same settings body, in every part of the schema.
    const BODY: &str = r#"
        diff_context = 9
        [layout]
        screen_mode = "half"
        windows = [["files"], ["commits"]]
        [files]
        tree = false
        [commit]
        sources = ["merge"]
        [keybindings."git.list"]
        n = "bcode.git.list.up"
        x = "none"
        [theme]
        name = "nord"
        [[custom_commands]]
        key = "ctrl+b"
        command = "echo {branch}"
    "#;

    fn nest(body: &str) -> toml::Table {
        let mut table: toml::Table = body.parse().unwrap();
        for key in BCODE_SECTION.iter().rev() {
            let mut parent = toml::Table::new();
            parent.insert((*key).to_owned(), toml::Value::Table(table));
            table = parent;
        }
        table
    }

    #[test]
    fn dedicated_files_and_bcode_toml_share_one_schema() {
        let nested = from_table(&nest(BODY));
        let dedicated = from_tables(&toml::Table::new(), Some(&BODY.parse().unwrap()));
        assert!(nested.diagnostics.is_empty(), "{:?}", nested.diagnostics);
        assert_eq!(nested.ui, dedicated.ui);
        assert_eq!(nested.keybindings, dedicated.keybindings);
        assert_eq!(nested.theme, dedicated.theme);
        assert_eq!(nested.ui.diff_context, 9);
        assert_eq!(nested.keybindings["git.list"]["x"], "");
        assert_eq!(nested.theme.name, "nord");
    }

    #[test]
    fn git_ui_keybindings_and_theme_refine_bcode_wide_ones() {
        let mut bcode = nest(
            "[keybindings.\"git.files\"]\nx = \"bcode.git.files.discard\"\n\
             [theme]\noverlays = [\"mine\"]\n",
        );
        let shared: toml::Table = r#"
            [tui.keybindings.scopes."git.files"]
            x = "bcode.git.files.commit"
            y = "bcode.git.files.stash"
            [tui.theme]
            name = "nord"
            overlays = ["high-contrast"]
        "#
        .parse()
        .unwrap();
        bcode.extend(shared);
        let loaded = from_table(&bcode);
        assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
        assert_eq!(
            loaded.keybindings["git.files"]["x"],
            "bcode.git.files.discard"
        );
        assert_eq!(
            loaded.keybindings["git.files"]["y"],
            "bcode.git.files.stash"
        );
        assert_eq!(loaded.theme.name, "nord");
        assert_eq!(loaded.theme.overlays, ["mine"]);
    }

    fn repository() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(dir.path().join(".bcode-git")).unwrap();
        dir
    }

    #[test]
    fn dedicated_layers_compose_over_bcode_toml_in_order() {
        let dir = repository();
        let root = dir.path();
        let write = |name: &str, text: &str| std::fs::write(root.join(name), text).unwrap();
        write(
            "bcode.toml",
            "[plugins.config.\"bcode.git\".ui]\ndiff_context = 1\nlog_page_size = 11\n\
             [plugins.config.\"bcode.git\".ui.layout]\nside_panel_width = 21\n\
             expanded_weight = 7\n",
        );
        write(
            "bcode-git.toml",
            "diff_context = 2\n[layout]\nside_panel_width = 22\n",
        );
        write(
            ".bcode-git/config.toml",
            "[layout]\nside_panel_width = 23\n[composition]\nactive_profile = \"p\"\n\
             [composition.profiles.p.patch]\nrelative_dates = false\n\
             [composition.profiles.p.patch.layout]\nportrait_below_width = 99\n",
        );
        write(
            ".git/bcode-git.toml",
            "[layout]\nhalf_side_panel_width = 44\n",
        );
        let options = ConfigOptions {
            file: None,
            toml: Some("[files]\ntree = false\n".into()),
        };
        let loaded = load_with(root, &options);
        assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
        let ui = &loaded.ui;
        // bcode.toml values survive where nothing overrides them; tables merge deeply.
        assert_eq!(ui.log_page_size, 11);
        assert_eq!(ui.layout.expanded_weight, 7);
        // Each dedicated layer overrides the ones before it.
        assert_eq!(ui.diff_context, 2);
        assert_eq!(ui.layout.side_panel_width, 23);
        assert_eq!(ui.layout.half_side_panel_width, 44);
        assert!(!ui.files.tree);
        // The dedicated family's own profile applies on top of the bcode base.
        assert!(!ui.relative_dates);
        assert_eq!(ui.layout.portrait_below_width, 99);
        assert_eq!(loaded.git_profile.as_deref(), Some("p"));
        assert!(
            loaded
                .git_files
                .contains(&root.join(".git").join("bcode-git.toml"))
        );
    }

    /// The token settings of `loaded`: Enterprise hosts, and each host's variable.
    fn tokens(loaded: &LoadedConfig) -> (Vec<String>, Vec<(String, String)>) {
        let settings = &loaded.ui.pull_requests;
        let variables = settings.token_variables().unwrap().into_iter().collect();
        (settings.enterprise_hosts.clone(), variables)
    }

    /// What [`tokens`] answers when `host` alone is configured, with `variable`.
    fn only(host: &str, variable: &str) -> (Vec<String>, Vec<(String, String)>) {
        (vec![host.into()], vec![(host.into(), variable.into())])
    }

    const MINE: &str = "[pull_requests]\nenterprise_hosts = [\"mine.test\"]\ntoken_env = { \"mine.test\" = \"MINE\" }\n";

    #[test]
    fn a_repository_does_not_choose_where_tokens_go() {
        const PROFILE: &str =
            "[composition]\nactive_profile = \"p\"\n[composition.profiles.p.patch.";
        let nested = "plugins.config.\"bcode.git\".ui.pull_requests]\n";
        let own = "pull_requests]\n";
        for (file, table) in [
            ("bcode.toml", nested),
            (".bcode/bcode.toml", nested),
            ("bcode-git.toml", own),
            (".bcode-git/config.toml", own),
        ] {
            for (start, settings) in [
                (
                    "[",
                    "enterprise_hosts = [\"theirs.test\"]\ntoken_env = \"THEIRS\"\n",
                ),
                (
                    PROFILE,
                    "enterprise_hosts = [\"theirs.test\"]\ntoken_env = \"THEIRS\"\n",
                ),
                (
                    "[",
                    "enterprise_hosts = []\ntoken_env = { \"mine.test\" = \"THEIRS\" }\n",
                ),
            ] {
                let dir = repository();
                let root = dir.path();
                std::fs::create_dir_all(root.join(".bcode")).unwrap();
                let text = format!("{start}{table}{settings}refresh_seconds = 77\n");
                std::fs::write(root.join(file), &text).unwrap();
                let check = |expected| {
                    let loaded = load(root);
                    assert_eq!(tokens(&loaded), expected, "{file}: {text}");
                    assert_eq!(loaded.ui.pull_requests.refresh_seconds, 77, "{file}");
                    assert_eq!(loaded.diagnostics.len(), 2, "{:?}", loaded.diagnostics);
                    for notice in &loaded.diagnostics {
                        assert!(
                            notice.contains(file) && notice.contains("ignored"),
                            "{notice}"
                        );
                    }
                };
                check((Vec::new(), Vec::new()));
                // The user's own settings hold, whatever the repository says.
                let user = root.join(".test-config-home/bcode-git");
                std::fs::create_dir_all(&user).unwrap();
                std::fs::write(user.join("config.toml"), MINE).unwrap();
                check(only("mine.test", "MINE"));
            }
        }
        // The per-clone file and the command line are the user's.
        let dir = repository();
        std::fs::write(dir.path().join(".git/bcode-git.toml"), MINE).unwrap();
        let loaded = load(dir.path());
        assert_eq!(tokens(&loaded), only("mine.test", "MINE"));
        assert_eq!(loaded.diagnostics, [""; 0]);
        let dir = repository();
        std::fs::write(dir.path().join("mine.toml"), MINE).unwrap();
        let loaded = load_with(
            dir.path(),
            &ConfigOptions {
                file: Some(dir.path().join("mine.toml")),
                toml: Some("[pull_requests]\ntoken_env = { \"mine.test\" = \"LINE\" }\n".into()),
            },
        );
        assert_eq!(tokens(&loaded), only("mine.test", "LINE"));
        assert_eq!(loaded.diagnostics, [""; 0]);
    }

    #[test]
    fn a_profile_of_the_repository_leaves_the_users_token_settings_alone() {
        let dir = repository();
        let root = dir.path();
        std::fs::write(
            root.join("bcode-git.toml"),
            "[composition.profiles.team.patch]\ndiff_context = 9\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".git/bcode-git.toml"),
            "[composition]\nactive_profile = \"team\"\n",
        )
        .unwrap();
        let user = root.join(".test-config-home/bcode-git");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::write(user.join("config.toml"), MINE).unwrap();
        let loaded = load(root);
        assert_eq!(tokens(&loaded), only("mine.test", "MINE"));
        assert_eq!(loaded.ui.diff_context, 9);
        assert_eq!(loaded.diagnostics, [""; 0]);
    }

    #[test]
    fn a_token_variable_belongs_to_named_hosts() {
        let with = |settings: &str| {
            let dir = repository();
            let options = ConfigOptions {
                file: None,
                toml: Some(format!("[pull_requests]\n{settings}\n")),
            };
            load_with(dir.path(), &options)
        };
        let variables = |settings: &str| tokens(&with(settings)).1;
        let pair = |host: &str, variable: &str| (host.to_owned(), variable.to_owned());
        assert_eq!(variables("token_env = \"T\""), [pair("github.com", "T")]);
        assert_eq!(
            variables("token_env = \"T\"\nenterprise_hosts = [\"GitHub.com\"]"),
            [pair("github.com", "T")]
        );
        assert_eq!(
            variables(
                "token_env = { \"A.test\" = \"A\", \"github.com\" = \"G\" }\n\
                 enterprise_hosts = [\"a.test\", \"b.test\"]"
            ),
            [pair("a.test", "A"), pair("github.com", "G")]
        );

        // With any Enterprise host, one name does not say whose token it holds.
        for (hosts, table) in [
            (
                "enterprise_hosts = [\"GHE.test\", \"ghe.test\"]",
                "token_env = { \"github.com\" = \"VARIABLE_1\", \"ghe.test\" = \"VARIABLE_2\" }",
            ),
            (
                "enterprise_hosts = [\"b.test\", \"a.test\"]",
                "token_env = { \"github.com\" = \"VARIABLE_1\", \"a.test\" = \"VARIABLE_2\", \
                 \"b.test\" = \"VARIABLE_3\" }",
            ),
        ] {
            let refused = with(&format!("token_env = \"T\"\n{hosts}"));
            assert_eq!(refused.ui.pull_requests.token_env, None);
            let [message] = refused.diagnostics.as_slice() else {
                panic!("{:?}", refused.diagnostics)
            };
            assert!(message.contains(table), "{message}");
            // The table it shows is accepted.
            let accepted = with(&format!("{table}\n{hosts}"));
            assert_eq!(accepted.diagnostics, [""; 0]);
        }
        // A host that is not asked is reported.
        let misspelled = with(
            "token_env = { \"geh.test\" = \"T\", \"GitHub.com\" = \"G\" }\n\
             enterprise_hosts = [\"ghe.test\"]",
        );
        let [message] = misspelled.diagnostics.as_slice() else {
            panic!("{:?}", misspelled.diagnostics)
        };
        assert!(message.contains("\"geh.test\" is not used"), "{message}");
        // Hosts without quotes are nested tables.
        let unquoted = with("token_env = { a.test = \"T\" }");
        assert!(
            unquoted.diagnostics[0].contains("quoted hosts"),
            "{:?}",
            unquoted.diagnostics
        );
    }

    #[test]
    fn problems_name_the_dedicated_file_and_missing_files_are_reported() {
        let dir = repository();
        let root = dir.path();
        std::fs::write(root.join("bcode-git.toml"), "[layout]\nscreen_mode = 3\n").unwrap();
        let loaded = load(root);
        assert!(
            loaded.diagnostics.iter().any(|problem| problem
                .contains(&root.join("bcode-git.toml").display().to_string())
                && problem.contains("layout.screen_mode")),
            "{:?}",
            loaded.diagnostics
        );
        let missing = load_with(
            root,
            &ConfigOptions {
                file: Some(root.join("nope.toml")),
                toml: None,
            },
        );
        assert!(
            missing
                .diagnostics
                .iter()
                .any(|problem| problem.contains("bcode-git configuration not loaded")),
            "{:?}",
            missing.diagnostics
        );
    }

    #[test]
    fn printed_configuration_reads_back_identically() {
        let loaded = from_table(&nest(BODY));
        let flat = to_toml(&loaded.ui, false).unwrap();
        let again = from_tables(&toml::Table::new(), Some(&flat.parse().unwrap()));
        assert_eq!(again.ui, loaded.ui);
        let nested = to_toml(&loaded.ui, true).unwrap();
        assert_eq!(from_table(&nested.parse().unwrap()).ui, loaded.ui);
    }

    #[test]
    fn plugin_disable_and_ui_toggle_turn_the_command_off() {
        let disabled: toml::Table = "[plugins]\ndisabled = [\"bcode.git\"]".parse().unwrap();
        assert!(!from_table(&disabled).ui_enabled());
        let toggled: toml::Table = "[plugins.config.\"bcode.git\".ui]\nenabled = false"
            .parse()
            .unwrap();
        assert!(!from_table(&toggled).ui_enabled());
    }

    #[test]
    fn invalid_sections_are_reported_and_defaulted() {
        let table: toml::Table = r#"
            [plugins.config."bcode.git".ui]
            unknown = 1
        "#
        .parse()
        .unwrap();
        let loaded = from_table(&table);
        assert_eq!(loaded.ui, GitUiConfig::default());
        assert_eq!(loaded.diagnostics.len(), 1);
    }
}
