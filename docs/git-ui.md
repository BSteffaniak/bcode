# Git client (`bcode git`)

`bcode git` is an interactive, lazygit-style terminal git client. The same UI ships as the
standalone `bcode-git` binary, which depends only on the git, keymap, theme and BMUX crates and
none of bcode's agent, daemon, provider or session code.

```sh
bcode git            # inside full bcode (requires the `git-ui` build feature)
bcode git -C ../repo
bcode-git            # standalone binary
bcode-git --print-config-paths
```

## Architecture

| Crate | Responsibility |
|---|---|
| `bcode_git_models` | Portable repository models (status, diffs, commits, refs, stash, worktrees, rebase todo items). |
| `bcode_git` | Runs the user's `git` CLI with machine-readable output and parses it. Builds and applies partial patches for hunk and line staging. |
| `bcode_git_live` | Live status and line counts kept current from filesystem events: change sources per operating system, the engine that narrows git queries to what changed, full-scan strategies, and the hub that serves a repository's clients together. |
| `bcode_git_daemon` | The shared `bcode-git` daemon: its socket protocol, server and client. |
| `bcode_git_ui` | The BMUX program: panels, popups, keymap actions, theme roles and diff presentation. |
| `bcode_git_ui_cli` | The `bcode-git` binary. |
| `bcode_git_plugin` (`git-ui` feature) | Registers the `bcode git` subcommand. |
| `bcode_keymap`, `bcode_tui_theme` | Keybinding registry and theme definitions shared with the main TUI. |

Git is invoked as a subprocess so hooks, credential helpers, signing, attributes, LFS and
configuration behave exactly as they do in a terminal. Every invocation forces stable output
(`color.ui=never`, `core.quotepath=false`, standard diff prefixes, `--no-pager`), and read-only
commands set `GIT_OPTIONAL_LOCKS=0` so refreshing never contends with other git processes.
`GIT_TERMINAL_PROMPT=0` makes credential prompts fail fast instead of hanging the UI; use a
credential helper or SSH agent for remotes that require authentication. Git is never left waiting
for an editor nobody sees either: `GIT_EDITOR` and `GIT_SEQUENCE_EDITOR` are `true`, which keeps
the text git prepared. Hooks inherit them. Committing with `$EDITOR` runs in the terminal instead.

All repository work runs off the input thread. Panel data loads in parallel and repeated
navigation coalesces to the latest request, so large repositories stay responsive. Mutations run
one at a time in order and are recorded in the command log (`@`).

### Live updates

Status and line counts follow filesystem events; nothing polls while watching works. Each kind
of change runs only the git queries it needs:

| Change | Work |
|---|---|
| A file in the worktree | `git status` and `git diff --numstat` limited to the changed paths (bursts are widened to their directories); untracked files are recounted only when their size or modification time changed. |
| A path git ignores | Nothing: the repository's ignore rules filter events before git runs. A tracked path that matches a rule (`git add -f`) counts as a file in the worktree. |
| Inside a submodule: a file, its index, a commit or checkout | `git status` limited to the submodule, which git tells of as a whole. Its own ignore rules apply inside. |
| The index (`git add`, `git restore --staged`, …) | `git ls-files --stage`, compared with the last reading, then the paths whose entries changed. Rewrites that only refresh stat data cost that one read. |
| `HEAD` or a branch (commit, checkout, reset) | The paths the old and new commits differ in, then those paths. |
| Upstream refs (`fetch`) | The branch header alone. |
| A `.gitignore` | The paths it governs. |
| Refs, stashes, tags, configuration, worktrees | The side panels' metadata. |

A full scan happens at startup, on refresh (`shift+r`), and when the watcher reports that it lost
events. Events arriving while work runs are batched into the next round (after 15 ms of quiet, at
most 100 ms later), so work never overlaps however busy the repository is.

How files are watched is pluggable behind one interface (`refresh.watcher`): one native
recursive watch per worktree (`FSEvents` on macOS, `ReadDirectoryChangesW` on Windows), or one
watch per directory git does not ignore or that holds tracked files all the same (inotify on
Linux), following directories as they appear. How full scans run is pluggable too (`refresh.scanner`): plain `git status`, or git's
filesystem monitor and untracked cache, which git saves in the index and serves from its monitor
daemon (macOS and Windows; plain elsewhere).

On macOS, native events can stop without any error: a wedged `fseventsd` accepts new streams
and never reports a change. Recursive watching therefore also watches a private probe directory.
After 10 seconds without events it writes a probe file. If two probes in a row go unseen for 2
seconds each, every watched location is polled each second instead (one poll per directory git
does not ignore), and the status bar shows `⚠ FSEvents stalled · polling` until native events
return. While polling, a fresh native watcher is tried every 10 seconds. Once one sees its probe
(for example after `sudo killall fseventsd`), watching goes native again. Each switch is followed
by a full scan, since changes made during the switch may have been missed.

A watch that cannot start, or is lost (at a system limit, or because its worktree was moved away),
is reported and tried again after a second, then at growing intervals of up to a minute. Until it
is back the UI also scans every `refresh.poll_seconds`, as it does without watching; then
everything is scanned once, since changes may have been missed. A directory that may not be read
is no lost watch: git cannot look into it either.

The repository's other worktrees are watched the same way when branch flashes or branch line
counts need them (at most 16).

### Shared daemon

Every client of a repository shares one set of watches and one round of git work per change,
through the `bcode-git` daemon. The first client starts it (`bcode-git --git-daemon <socket>`, or
`bcode git --git-daemon <socket>`, run detached in its own process group; clients starting at once
queue on a lock so only one daemon starts). It serves each repository from one hub: every client
gets its own worktree in detail and the others as totals, and a worktree shown by several clients
is scanned and checked once.

* **One per build.** The socket is `$XDG_STATE_HOME/bcode-git/daemon/<identity>.sock`, where the
  identity covers the executable (path, size, modification time) and the protocol version. A
  rebuilt binary starts its own daemon; clients of the old build keep theirs. When that path is
  too long for a socket, it lives in `/tmp/bcode-git-<uid>/` instead. Either directory must
  belong to the user and be private, or the client serves itself.
* **Warm.** A client gets its own worktree first; the other worktrees' totals follow once they
  are scanned (several at once). A worktree stays watched and up to date for ten minutes after
  its last client leaves, so opening it again shows it at once, without scanning.
* **Disposable.** The daemon exits after ten minutes without clients. If it goes away while clients run, each client serves
  itself in-process from then on, starting with a full scan, without interruption. If it cannot
  be reached at all, clients serve themselves from the start.
* **Protocol.** Newline-delimited JSON over the socket, versioned by a handshake; a daemon of
  another protocol version refuses the client, which then serves itself.
* **Stopping it.** `bcode-git --stop-daemon` (or `bcode git --stop-daemon`) stops every daemon of
  the state directory, of every build, and prints what it stopped. Each is asked to exit; one
  that does not (an older build, or a stuck one) is terminated by signal, and sockets nothing
  listens on are removed. What listens but does not answer as a daemon of this protocol keeps its
  socket and is reported. Running clients carry on serving themselves; the next client to start
  launches a fresh daemon.
* `refresh.daemon = false` (or `refresh.watch = false`) keeps every client to itself. Unix only;
  elsewhere clients always serve themselves.

Work that reaches the network is shared through the repository too, with or without the daemon,
and with other tools: automatic fetches count any fetch of the repository (by age of
`FETCH_HEAD`), and a client whose pull request lookup is due takes another client's cached answer
when it is fresher than `pull_requests.refresh_seconds`. So clients of a repository together fetch
once per `auto_fetch_seconds` and ask GitHub once per refresh interval.

Git commands shown in the command log run on a pseudo-terminal, so their output looks as it does
in a terminal: progress counters, colors and hook output (for example pre-commit checks) appear
live under the running command, and stay with it afterwards (the most recent 100 commands keep
their output, up to 1 MiB each). Standard output stays a plain pipe, so what the client parses is
unaffected. Commands it only reads with (status, log, diffs) run on pipes and are not logged.

### Partial staging

Hunk, line and range staging build a minimal patch from the selected lines and apply it with
`git apply` (`--cached` for the index, `--reverse` for unstaging and discarding). Unselected
changes are neutralised so the side the patch applies to stays untouched, and git verifies context,
so a stale selection fails instead of corrupting the index. A diff shown without context gives git
nothing to verify: it is applied by its line numbers (`--unidiff-zero`), and only while the file
and the index still hold what the diff was read from. CRLF content, files without a final
newline, renames and untracked files (via intent-to-add) are supported; binary files are refused.

### Language-aware diffs

Both sides of a changed file (old and new) are highlighted as whole files and the tokens are
projected onto diff lines by line number. Block comments, strings and other multi-line constructs
therefore keep their colors inside every hunk. Files above `highlight.max_file_bytes`, or diffs
touching more than 40 files, fall back to highlighting each hunk side as a contiguous sequence.
Paired removed/added lines get word-level emphasis on the changed span.

## Layout

By default the left column holds five windows and the right side is the main view.

1. **Status**: repository, branch, ahead/behind, operation in progress.
2. **Files** · Worktrees · Submodules: changes as a collapsible tree (`` ` `` toggles a flat list).
3. **Local** · Remotes · Tags: branches with age, tracking state and tip subject.
4. **Commits** · Reflog: history with a colored graph; unpushed commits are highlighted.
5. **Stash**.

`]`/`[` switch tabs, `1`–`9` focus side windows by position and `0` the main view. `+`/`_` cycle
the screen mode:

* **normal**: every side window beside the main view.
* **half**: only the focused side window expanded; the others in its column shrink to one-line
  titles you can click (or disappear with `collapsed_windows = "hidden"`). While the main view
  has focus, the side window focused last stays the expanded one.
* **full**: the focused window fills the screen.

Every window is a panel:

* **Resize** by dragging the border between two panels (the side column's right edge, or the
  bottom edge of a side window, the main view or a staged/unstaged section); it lights up on
  hover. `ctrl+w >`/`ctrl+w <` widen or narrow the side column and `ctrl+w +`/`ctrl+w -` grow or
  shrink the focused panel.
* **Tabs in titles** are clickable: click `Worktrees` in `[2] Files · Worktrees · Submodules` to
  switch to it (a collapsed window expands). Tabs clipped off a narrow title are not clickable.
* **Title buttons**: `▾`/`▸` collapses a side window to its title row or expands it, `□`
  maximizes, `✕` closes. Double-click a title to maximize or restore that panel. The command log
  has its own `✕`.
* **Move** a panel by dragging its title (off its tabs): drop it on another panel's middle to
  swap them, near one of its edges to dock beside it, on its title row to stack the two behind
  tabs, or along the screen's edge to dock beside everything. Drag a tab out of a stack to undock
  it. `ctrl+w shift+h/j/k/l` move the focused panel and `ctrl+w ]`/`ctrl+w [` show the next or
  previous panel stacked with it.
* **Narrow terminals**: below `portrait_below_width` columns the side windows stack above the
  main view, and the staged and unstaged sections stack when the main view is narrow. These
  rules follow the panels wherever you moved them and never change your arrangement.
* **Closed windows** come back through the layout menu (`ctrl+w r`) or by focusing them by
  number. `ctrl+w =` resets the layout.
* **Reopens where you left it**: everything about the session is saved for the directory
  `bcode git` was started in (`$XDG_STATE_HOME/bcode-git/layouts`, by default
  `~/.local/state/bcode-git/layouts`): the panel arrangement and sizes, collapsed and closed
  windows (by their tabs, so a saved layout keeps matching after editing `windows`), the screen mode
  (including a maximized panel), the command log, the focused window and each window's tab, the
  selected row (followed by identity, so it survives history changes) and scroll position of
  every list, filters,
  tree or flat files and collapsed directories, diff context, the graph toggle, diffing mode,
  the main view's position and line staging, drilled-in views (a remote's branches, a ref's
  commits, a commit's or stash's files), copied commits, and undo/redo history. Changes are saved
  as they happen and on quit; messages, open menus and running operations are not kept. The
  configuration is the starting point for a directory without saved state; `ctrl+w =` resets the
  layout and `layout.remember = false` turns saving off.

Scrolling moves the page, not the selection. The mouse wheel scrolls the panel under the pointer
without moving its selected row or the focus, so the main view keeps showing what is selected;
moving the selection with the keyboard scrolls it back into view. The main view reads as a page
with no highlighted row: `j`/`k`, page keys, `home`/`end` and the hunk keys (`n`/`N`) scroll it.
Only the staging view shows a cursor, for picking lines; clicking a line there moves it. Panels
whose content overflows show a scrollbar on their right border, which can be dragged or clicked;
popups show theirs inside the frame. Scroll positions are kept with the session.

While a popup such as the commit editor is open, the mouse wheel still scrolls the panel under
the pointer behind it (outside the popup); clicks behind a popup are ignored. Over a menu (help,
palette, option menus), a text viewer or a command's terminal, the wheel scrolls the popup.

Terminals narrower than 84 columns stack the side windows above the main view. Mouse clicks focus
windows and select rows; clicking the selected row again opens it. Every part of this is
configurable; see [Layout settings](#layout-settings).

## Features

* **Files**: stage/unstage files or whole directories, stage all, discard (all or unstaged only),
  reset menu (`D`), ignore or exclude, stash variants (`S`), edit or open files, resolve conflicts
  with ours/theirs.
* **Line counts**: files show the lines they add and remove (`+12 -3`, `bin` for binary
  files), folders in the tree show the total of everything beneath them, and the files panel's
  bottom border shows the total of the files listed (only those matching a filter). Untracked
  files count as added, up to 2000 files of at most 4 MiB each. Commit and stash file lists show
  the same. See [`[files.line_counts]`](#configuration) for what they measure and where they sit.
  With `[branches] line_counts = true`, branches and worktrees show the lines changed where each
  branch is checked out.
* **Change flashes**: when changes land, a row whose content grew briefly turns green and one
  whose content shrank turns red (when removal is at least `removed_percent` of the change),
  then fades back. Files, the folders above them (collapsed too), the branch checked out in this
  worktree, and newly appearing files, branches and worktrees flash. Branches checked out in
  other worktrees flash too, as their changes land (see [Live updates](#live-updates)). Nothing
  flashes on the first load or for rows
  whose `HEAD` moved (commit, checkout, reset, …). See [`[flash]`](#configuration).
* **Staging view** (`enter` on a file): stage, unstage or discard single lines, ranges (`v`) or
  hunks (`a`); `tab` switches between unstaged and staged changes; `e` opens the file at the line.
* **Commits**: commit (stages everything when nothing is staged), commit without hooks, amend,
  commit with `$EDITOR`. The commit editor floats over the screen with a one-line summary and an
  optional description, which together form one message (summary, blank line, description).
  `tab` switches fields, `enter` commits from the summary and adds a line in the description,
  `alt+enter` or `ctrl+s` commits from either, pasting a multi-line message splits it, the summary
  shows a length guide, `ctrl+a` toggles amend and `ctrl+l` clears the message. Rewording uses the
  same editor. The editor is prefilled; see [Commit message prefill](#commit-message-prefill).
* **History**: squash, fixup, drop, edit, reword and reorder commits (`ctrl+j`/`ctrl+k`) through
  interactive rebase; create fixup commits and autosquash; amend staged changes into an older
  commit; revert; cherry-pick copy (`C`) and paste (`V`); soft/mixed/hard reset; tags; new branch
  from a commit; bisect; commit file lists with per-file checkout and custom patches.
* **Branches and remotes**: checkout (including by name), create, rename, delete (local, forced,
  remote), merge (fast-forward, no-ff, squash), rebase, fast-forward to upstream (`f`: fetches
  first; a branch checked out in another worktree is fast-forwarded there, files included), upstream
  management, remote branch checkout, add/edit/remove/fetch remotes, push tags.
* **Errors**: a failed git command shows git's reason in a toast, with its full output in a popup
  when long; the command log keeps its terminal output, ending with the reason.
* **Sync**: fetch, pull (merge or rebase), push with upstream setup and force-with-lease when
  behind. Optional periodic background fetch.
* **Running work**: what an operation affects shows it while it runs. A pushed branch reads
  `⠹ pushing 45%`, a fetched remote and the branches tracking it read `⠹ fetching`, waiting
  operations read `queued`, and for a moment afterwards the row reads `✓ pushed` or `✗ failed`.
  The status bar shows the running operation with git's own progress
  (`⠹ Pushing main · Writing objects 45% · 3s  +1 queued`); clicking it opens the command log
  with its live output. Pane titles show a spinner while their content loads (a branch's commits,
  older history, the main view, pull requests in the branches title). Local work shows only once
  it has run for a moment, so quick work never flickers; network work shows at once. Automatic
  background fetches show only in the status bar, muted. See `[activity]` below.
* **Only what you chose**: selected paths are always literal, so discarding `[id].ts` never
  touches `i.ts`.
* **Stashes** are checked by their commit: an operation stops when the list changed and the chosen
  entry is no longer in its place. A pop that cannot restore what was staged keeps the stash.
* **History you saw**: amending, resetting, rewriting and undoing stop when `HEAD` moved since.
* **Merge commits**: rebasing a branch that contains merges asks whether to keep or flatten them,
  and a rebasing pull asks before it flattens ones not pushed yet. Autosquash and amending into an
  older commit keep them. Other rewrites (reword, squash, drop, move) refuse to cross a merge.
* **Removing a worktree** names the ignored files (such as `.env`) that would be deleted with it,
  and stops if others appeared since.
* **Operations in progress**: merges, rebases, cherry-picks and reverts show a banner; `m` offers
  continue, abort and skip.
* **Undo/redo** (`z`, `ctrl+z`): a journal of `HEAD` positions for every operation that moves it.
  Undo uses `git reset --keep`, so local changes that would be overwritten abort the undo.
* **Diffing mode** (`W`): compare any selected ref or commit against a marked one.
* **Search and discovery**: `/` filters any list live, `?` lists the keybindings of the focused
  view and runs the chosen action, `ctrl+p` is a command palette over all actions, and a popup
  shows continuations while a key sequence (such as `g g`) is pending.
* **Custom commands**: user-defined shell commands with prompts, placeholders and confirmation.
* **Shell commands** (`:`): run on a terminal shown live in a popup, with colors, progress and
  full-screen programs as a terminal shows them. `ctrl+c` stops a running command; the popup stays
  open with how it ended, and `escape` closes it (stopping it if it still runs). Up and down recall
  earlier commands (down past the newest restores what was being typed); the history is kept with
  the session for the directory.

## Configuration

The git UI has one settings schema with two homes, and both `bcode git` and `bcode-git` read both:

* **`bcode.toml`**, under `[plugins.config."bcode.git".ui]`, so bcode users (including generated
  configurations such as a Nix-built `bcode.toml`) need nothing else.
* **Dedicated `bcode-git` files**, which use the same schema at their root, without the prefix.

The schema is one Rust type (`GitUiConfig`), so every key below works in either place:

| Dedicated file | `bcode.toml` |
|---|---|
| `diff_context = 3` (root keys) | `[plugins.config."bcode.git".ui]` `diff_context = 3` |
| `[layout]`, `[files]`, `[commit]`, `[refresh]`, … | `[plugins.config."bcode.git".ui.layout]`, … |
| `[keybindings."git.files"]` | `[plugins.config."bcode.git".ui.keybindings."git.files"]` |
| `[theme]` | `[plugins.config."bcode.git".ui.theme]` |
| `[[custom_commands]]` | `[[plugins.config."bcode.git".ui.custom_commands]]` |

Layers, lowest first (later layers override earlier ones; tables merge key by key, while values
and arrays such as `windows` or `custom_commands` are replaced):

1. Built-in defaults.
2. The `bcode.toml` family, composed exactly as bcode composes it: the user file
   `$XDG_CONFIG_HOME/bcode/bcode.toml`, `bcode.toml` and `.bcode/bcode.toml` at the repository root,
   the `$BCODE_CONFIG` file (which must exist when set), inline `$BCODE_CONFIG_TOML`, and that
   family's `[composition]` profiles.
3. The dedicated family's own `[composition]` profiles (`active_profile`, `profiles.<name>.patch`,
   `layer_order`), applied over the `bcode.toml` result.
4. `$XDG_CONFIG_HOME/bcode-git/config.toml` (default `~/.config/bcode-git/config.toml`).
5. `bcode-git.toml` and `.bcode-git/config.toml` at the repository root (shareable), then
   `bcode-git.toml` in the git directory (per clone, never committed; per worktree for linked
   worktrees).
6. The `$BCODE_GIT_CONFIG` file (must exist when set).
7. Inline `$BCODE_GIT_CONFIG_TOML`.
8. `--config FILE`, then `--config-toml TEXT` (both entry points).

Keybindings and the theme also honour bcode's shared sections: `[tui.keybindings.scopes."git.*"]`
is the base that `keybindings` refines key by key, and each unset `theme` field falls back to
bcode's theme selection (see [Themes](#themes) below), so the git UI follows your bcode theme
unless told otherwise.

Problems are reported in the UI (and by `--print-config-paths`) with the file, profile and key
that caused them, for example
`~/.config/bcode-git/config.toml (profile laptop): layout.screen_mode: unknown variant ...`;
affected settings use defaults.

```sh
bcode-git --print-config-paths      # both families: each file, read or missing; active profiles
bcode-git --print-config            # effective settings as a dedicated file
bcode-git --print-config --nested   # the same, as the bcode.toml section
```

A profile in a dedicated file:

```toml
[composition]
active_profile = "laptop"

[composition.profiles.laptop.patch.layout]
screen_mode = "half"
```

The examples below use the dedicated form; in `bcode.toml`, put each table under
`plugins.config."bcode.git".ui`.

```toml
enabled = true                  # false hides `bcode git` (the standalone binary ignores it)
diff_context = 3
log_page_size = 300
show_graph = true
relative_dates = true
editor = "nvim"                 # default: $GIT_EDITOR, $VISUAL, $EDITOR, then vi

[files]
tree = true                     # false lists files flat; `` ` `` toggles for the session

[files.line_counts]
show = "total"                  # total: staged and unstaged against HEAD; split: staged · unstaged
                                # side by side; off: none (and no counting)
align = "after-name"            # or "right": against the panel's right edge
floating = false                # true shortens long names (…) so the counts stay visible

[flash]
enabled = true                  # rows flash when their changes grow (green) or shrink (red)
duration_ms = 600               # how long a flash lasts, fade included
removed_percent = 90            # share of a change that must be removal for red
fade = true                     # false holds the color, then stops
files = true                    # files and folders
branches = true                 # branches and worktrees

[highlight]
enabled = true
max_file_bytes = 1048576

[diff]
wrap_lines = true               # wrap long diff lines; continuation rows keep the gutter blank

[staging]
hunk_mode = false               # start the staging view selecting whole hunks

[pull_requests]
enabled = true                  # pull requests from GitHub (see Pull requests)
transport = "auto"              # "auto" (HTTPS API, then gh) | "http" | "cli" (gh)
refresh_seconds = 120
remote = "origin"               # whose host and repository are asked about
enterprise_hosts = []           # GitHub Enterprise hosts to treat as GitHub (not read from
                                # files committed in a repository; nor is token_env)
# token_env = "MY_TOKEN"        # variable with the token of github.com, read before the standard
                                # ones; with enterprise_hosts, name the variable of each host:
# token_env = { "github.com" = "MY_TOKEN", "ghe.example.com" = "GHE_TOKEN" }

[branches]
dim_merged = true               # dim branches already merged into the base branch
line_counts = false             # lines changed where each branch is checked out, beside
                                # branches and worktrees (placed like files.line_counts)
colors = [                      # checked in order before the state colors; see Branch colors
  { pattern = "^release/", color = "bright-cyan", bold = true },
]

[activity]
spinner = "braille"             # "braille" | "dot" | "ascii", or frames: ["◐", "◓", "◑", "◒"]
rate_ms = 80                    # each frame's time
show_delay_ms = 150             # local work shows after this long; network work at once
result_ms = 1500                # how long "✓ pushed" / "✗ failed" stays; 0 turns it off
animate = true                  # false shows a still "…"

[refresh]
watch = true                    # filesystem watching; falls back to polling
daemon = true                   # share watching and git work through the bcode-git daemon
watcher = "auto"                # auto | recursive | pruned (see Live updates)
scanner = "plain"               # plain | fsmonitor: how full scans run
poll_seconds = 10               # only while watching is off, unavailable or incomplete
auto_fetch_seconds = 0          # 0 disables background fetch

[confirm]
discard = true
force_push = true
hard_reset = true
delete = true

[[custom_commands]]
key = "ctrl+b"
scope = "git.branches"
command = "gh pr create --head {branch} --title {prompt.title}"
description = "Open a pull request"
prompts = [{ name = "title", title = "PR title" }]
confirm = false
interactive = false             # true hands the terminal to the command
show_output = true              # keep the live output popup open when it succeeds
```

### Layout settings

```toml
[layout]
screen_mode = "normal"          # normal | half | full at startup; `+`/`_` change it
side_panel_width = 33           # percent of the width (10–90); one width for every screen mode
half_side_panel_width = 50      # starting width instead of side_panel_width when starting in half mode
collapsed_windows = "titles"    # half mode: other windows as clickable titles, or "hidden"
initial_window = "files"        # any view name below, or "main"
windows = [                     # top to bottom; each window lists its tabs; omit views to hide them
  ["status"],
  ["files", "worktrees", "submodules"],
  ["branches", "remotes", "tags"],
  ["commits", "reflog"],
  ["stash"],
]
expand_focused = true           # give the focused side window more height
expanded_weight = 3             # its height relative to the others
main_split = "flexible"         # staged/unstaged sections: flexible | stacked | side-by-side
main_split_min_width = 180      # flexible: side by side from this terminal width (the main view's share of it)
portrait = "auto"               # stack side windows above the main view: auto | always | never
portrait_below_width = 84
status_bar = true               # false hides key hints; progress and messages still show
collapsed = []                  # side windows that start collapsed, e.g. ["stash"]
remember = true                 # reopen each directory as it was left (layout and session)

[layout.command_log]
show = false                    # `@` toggles it
height = 8
```

View names are `status`, `files`, `worktrees`, `submodules`, `branches`, `remotes`, `tags`,
`commits`, `reflog` and `stash`. Unknown or repeated names are reported and skipped. Number keys
follow the configured order, and the `focus-<view>` actions (unbound by default) jump to a view
wherever it lives. For example, one window on the left and the changes on the right, with a flat
file list:

```toml
[layout]
screen_mode = "half"
initial_window = "files"

[files]
tree = false
```

### Branch colors

A branch name's color says something about the branch, and the same branch has the same color
everywhere it appears: the branches list, branch labels on commits (in the commits list and the
commit details), sub-commit titles, worktrees and the status overview. By default the color
shows the branch's state:

| State | Meaning | Default color |
|---|---|---|
| `current` | Checked out here (also marked `✱`) | bold green |
| `synced` | Level with its upstream | accent (cyan) |
| `ahead` | Has commits to push (`↑N`) | blue |
| `behind` | Has commits to pull (`↓N`) | yellow |
| `diverged` | Both (`↑N ↓M`) | orange (bright red without a theme `orange`) |
| `gone` | Its upstream was deleted (`⊘ gone`) | red |
| `local` | Has no upstream | normal text |

With `dim_merged` (the default), branches already merged into the base branch, so safe to
delete, are dimmed on top of their color. The base branch is the remote's default branch
(`origin/HEAD`), else a local `main` or `master`; the current branch is never dimmed.

Rules in `[branches] colors` are checked first, in order; the first that applies sets the color
(and `bold`), and a branch no rule applies to keeps its state's color. A rule can name a
`pattern` (a regular expression over the branch name), a `state` (one state or a list), or both,
in which case both must hold:

```toml
[plugins.config."bcode.git".ui.branches]
colors = [
  { pattern = "^(main|master|develop)$", color = "blue", bold = true },
  { pattern = "^feature/", state = "ahead", color = "magenta" },
  { state = ["behind", "diverged"], color = "#ff8800" },
]
```

Colors are names (`cyan`, `bright-magenta`, `gray`, …), `#rrggbb`, or a color from the theme's
palette. A rule without `color` keeps the state color and only adds `bold`. Invalid patterns and
unknown colors are reported at startup and skipped. A rule matching the current branch also
overrides its green; put `{ state = "current", color = "green", bold = true }` first to keep it.

Remote branches have no state of their own: in `origin/feature/x` the `origin/` prefix is in the
remote color (purple by default), and the branch part takes the first rule without a `state`
whose `pattern` (if any) matches, else the remote color too. Author initials and graph lanes use a separate set
of bright colors, so they are not mistaken for a branch state. `?` on a view showing branches
starts with a legend of these colors.

### Pull requests

For a repository whose remote (`origin`, or `remote`) is on GitHub, branches show their pull
request: `#12 open`, `draft`, `merged` or `closed`, then `✓`, `✗` or `●` for checks passing,
failing or running, and `✔` or `✎` for approved or changes requested. A branch's log in the main
view starts with its pull request (title, state, review, checks and link), the status overview
shows the current branch's, and `o` on a branch opens it in the browser.

A local branch matches the pull request whose head is its upstream branch (`origin/feature-x` →
`feature-x`), or its own name without an upstream, in the same repository; pull requests from
forks are ignored, and an open one wins over older closed or merged ones. A merged pull request
also marks the branch merged (dimmed, safe to delete) even after a squash or rebase merge, but
only when the branch has nothing newer than what was merged.

Branch color rules can test pull requests: `pr` (`open`, `draft`, `merged`, `closed`, or `none`
for no pull request), `review` (`approved`, `changes-requested`, `review-required`) and `checks`
(`passing`, `failing`, `pending`):

```toml
[plugins.config."bcode.git".ui.branches]
colors = [
  { checks = "failing", color = "red" },
  { pr = "merged", color = "gray" },
]
```

Pull requests load in the background at startup, after fetch, pull and push, and every
`refresh_seconds`; they are cached per repository (in `$XDG_CACHE_HOME/bcode-git/pull-requests`),
so the next launch shows them at once. With `transport = "auto"`, the client asks GitHub's GraphQL
API over HTTPS with a token from `token_env`, the standard variables below or `gh auth token`, and
falls back to `gh api graphql`, which uses `gh`'s own login and network settings. The standalone
`bcode-git` binary has no HTTP client (it stays lightweight), so it always uses `gh`, which reads the
standard variables but not `token_env`. The status overview says which answered, or why pull
requests are unavailable; nothing pops up.

A token goes only to the host it belongs to:

| Token | Host |
|---|---|
| `token_env = "NAME"` | github.com. With any host in `enterprise_hosts` it is refused, since it does not say which host it is for; the message shows the table to write. |
| `token_env = { "host" = "NAME", … }` | Each host its own variable. Quote the hosts. A host that is neither github.com nor in `enterprise_hosts` is reported. |
| `GITHUB_TOKEN`, `GH_TOKEN` | github.com. When `GH_HOST` names a host under `ghe.com`, that host instead. |
| `GH_ENTERPRISE_TOKEN`, `GITHUB_ENTERPRISE_TOKEN` | The Enterprise host that `GH_HOST` names. When it names none, the one host of `enterprise_hosts`; with several, none. |
| `gh auth login --hostname HOST` | That host, when no variable above belongs to it or is set. |

When a variable is set but belongs to another host, and no other token is found or works, the
message names the variable and the `GH_HOST` that would change it.

What is sent: the repository's owner and name, with your token, to the remote's GitHub host
(`api.github.com` for github.com, `https://<host>/api/graphql` for an Enterprise host), one
request per refresh. Nothing is sent for other hosts, or with `enabled = false`. Which Enterprise
hosts get a token (`enterprise_hosts`) and where it is read from (`token_env`) is for you to say:
both are ignored, with a notice, in the files committed in a repository. These settings are the git
UI's own; code reviews have [their own rule](code-review-app.md#github-enterprise).

### Commit message prefill

A new commit editor starts with the first message found in these sources:

| Source (`sources` name) | Where | Notes |
|---|---|---|
| `env` | `$BCODE_GIT_COMMIT_MSG` environment variable | The message itself; used by the first commit editor of the session only. |
| `bcode-draft` | `BCODE_GIT_COMMIT_MSG` in the git directory | bcode's draft; anything may write it. |
| `lazygit-draft` | `LAZYGIT_PENDING_COMMIT` in the git directory | lazygit's unsent message; read, and removed once a commit uses it. |
| `merge` | `MERGE_MSG` | Left by a merge, cherry-pick or revert that stopped. |
| `squash` | `SQUASH_MSG` | Left by `git merge --squash`. |
| `edit-msg` | `COMMIT_EDITMSG` | Only when it differs from `HEAD`'s message, that is, a commit that did not land. |
| `template` | `commit.template` | Resolved like git (relative to the worktree, `~` expanded). |

The git directory is per worktree, so each worktree has its own draft. Git-generated files and
templates lose their comment lines; drafts keep lines starting with `#`, which are message
content (messages are committed with `--cleanup=whitespace`). The editor title names the source
and says when a draft replaces a `MERGE_MSG` or `SQUASH_MSG`.

While the editor is open, these files are watched (the worktree's git directory and the
`commit.template` file). When one is written, created or removed, the sources are read again and
the editor is filled, but only if both fields are empty at that moment. Typed text is never
replaced; an editor emptied by deleting what was typed counts as empty. The environment message
is not offered again. Without filesystem watching, the poll interval does the same.

Drafts follow the message:

* Cancelling an edited editor saves the text as the bcode draft; cancelling an emptied editor
  removes it. Untouched text from git's own files is not copied into a draft.
* Submitting saves the draft first, so a commit that fails (for example a rejecting hook) keeps it.
  Once the commit lands, every file it consumed is removed, so its message is never offered again:
  the bcode draft, the file the editor was prefilled from (whichever tool wrote it: lazygit's
  draft, `MERGE_MSG`, `SQUASH_MSG`), and `COMMIT_EDITMSG`, which would otherwise come back as "a
  commit that did not land" once `HEAD` moves. Files ranked below the prefill, which the editor
  never showed, stay. A `commit.template` is never removed: it is meant to be reused.
* Amending leaves drafts alone.

When committing, description lines longer than `wrap_width` are wrapped at word boundaries
(indented lines, such as code, are kept as written; the summary is never wrapped), and a summary
starting with `skip_hook_prefix` commits with `--no-verify`.

```toml
[commit]
prefill = true
sources = ["env", "bcode-draft", "lazygit-draft", "merge", "squash", "edit-msg", "template"]
save_draft = true               # false: never write BCODE_GIT_COMMIT_MSG (still read it)
wrap_width = 72                 # wrap description lines at commit (0 keeps them as typed)
skip_hook_prefix = ""           # e.g. "WIP": summaries starting with it commit without hooks
```

For example, `BCODE_GIT_COMMIT_MSG="$(generate-message)" bcode-git`, or have a tool write the
draft file and open the editor with `c`.

### Importing a lazygit configuration

`bcode-git --import-lazygit [CONFIG_YML]` (or `bcode git --import-lazygit`) prints settings
converted from a lazygit `config.yml`, as a dedicated config file. Without a path it uses `$LG_CONFIG_FILE` or lazygit's default
location. The output covers layout, file tree, line counts (`gui.showNumstatInFilesView`), diff context and line wrapping, staging hunk
mode, commit message wrapping and hook-skip prefix, graph, refresh settings, branch color
patterns (`gui.branchColorPatterns`, and the older `gui.branchColors`), the spinner
(`gui.spinner`) and keybindings;
values equal to bcode's defaults are left out, and anything without a bcode equivalent, or a key a
panel binding would shadow, is listed in `# note:` comments. Review it and
append it to a dedicated file, or add `--nested` for the `bcode.toml` form:

```sh
bcode-git --import-lazygit >> ~/.config/bcode-git/config.toml
bcode-git --import-lazygit --nested >> ~/.config/bcode/bcode.toml
```

Custom command placeholders are `{file}`, `{branch}`, `{commit}`, `{remote}`, `{tag}`, `{stash}`,
`{current_branch}`, `{repo}` and `{prompt.<name>}`. The command runs in `$SHELL` (`cmd` on Windows)
and reads each value from an environment variable, so a file or branch name is never part of what
the shell parses, and a placeholder needs no quotes. A `$SHELL` that does not read any value of
`"$NAME"` as one word, such as Nushell, `csh` or `tcsh`, gives way to `sh` for commands with
placeholders. In a `case` within `"$(…)"`, write patterns as `(x)`, not `x)`: the latter ends what
counts as the substitution, and values after it are split at spaces. A command that starts
another shell should pass the value on as an argument, as in `sh -c 'wc -l "$1"' sh {file}`; a
placeholder within the inner command is parsed by the inner shell.
On Windows, `cmd` reads commands with placeholders with delayed expansion, which drops a `!` of
their own.

### Themes

The theme is selected as bcode's chat interface selects it, through
`bcode_tui_theme::appearance`, from these inputs, highest precedence first:

1. The git UI's own `[theme] name`. It is chosen for the git UI specifically in configuration,
   so it wins over every saved palette; the appearance picker then shows the palette as pinned
   by that key instead of listing palettes, and only the profile applies.
2. The git UI's own saved palette and profile (`[apps.git.theme]` in bcode's user state:
   `$BCODE_TUI_STATE`, else `tui.toml` in `$BCODE_STATE_DIR`, `$XDG_STATE_HOME/bcode` or
   `~/.local/state/bcode`), written by the git UI's appearance picker.
3. bcode's saved palette and profile (`[theme]` in the same file), written by bcode's appearance
   picker. Without a choice of its own the git UI follows these.
4. `[tui.theme]` in `bcode.toml` (`name`, default `terminal-native`; `profile`, applied over the
   palette before other overlays; `overlays`; `variant`, `auto`, `dark` or `light`; extra theme
   files or directories in `paths`), with the git UI's own `overlays` and `paths` replacing the
   matching fields.

A saved choice that does not resolve is reported and the configured one is kept. With
`variant = "auto"` the UI asks the terminal for its colors and presents the light variant on a
light background (else `COLORFGBG`, else dark). The theme follows changes while the UI runs:
configuration files of both families, the user state file and theme files are checked every
750 ms, so choosing a palette in bcode's appearance picker restyles an open `bcode git` that
follows bcode, and leaves one with its own choice alone.

#### Appearance picker

`ctrl+w t` (or "Appearance" in the command palette) opens a picker listing **Follow Bcode**
(with bcode's current palette and profile), the palettes and the profiles; its first line says
which mode is active. Moving the cursor previews the row on the whole UI without saving; `f`
jumps to Follow Bcode. `enter` applies: a palette or profile row saves the git UI's own choice
(`[apps.git.theme]`), the Follow Bcode row removes it. `esc` restores what was presented. The
appearance watcher's results wait while the picker previews, and results read before an apply
are dropped, so the applied appearance never flickers back. bcode's own `[theme]` choice is never
written by the git UI, and bcode's picker never touches `[apps.git.theme]`.

Below the list, a contrast slider, a minimum-contrast row and vibrance, richness and
background-tint sliders adjust the contrast and color of the palette the cursor previews (for
Follow Bcode, the palette bcode presents). `tab` moves from the list through each row and back
(`shift+tab` in reverse); on a row, `←`/`→` change the value (the sliders in steps of 0.05, the
floor through off, 3.0, 4.5 and 7.0), `↑`/`↓` move between the rows and `0` resets it to the
value that keeps the theme's colors. A click focuses a row and the wheel over it steps it. Every change
previews on the whole UI; `enter` also saves the changed values per theme in
`[theme.overrides.<theme-id>]`, shared with bcode's and the review's pickers, and `esc` restores
them. Narrow pickers drop the row labels, and pickers too short to keep the list above them do
not show the rows (the keys still adjust them). See
[TUI themes](tui-themes.md#contrast) and
[vibrance, richness and background tint](tui-themes.md#vibrance-richness-and-background-tint).

Besides the standard roles the UI reads optional `git.*` roles; see
[TUI themes](tui-themes.md#git-client-roles).

## Keybindings

Every action is registered in the shared keymap registry. Override or unbind keys per scope in
the git UI schema (a dedicated file shown; `[plugins.config."bcode.git".ui.keybindings."git.files"]`
in `bcode.toml`):

```toml
[keybindings."git.files"]
"x" = "bcode.git.files.toggle-staged"
"space" = ""                    # unbind ("none" and "unbind" work too)

[keybindings."git.global"]
"g s" = "bcode.git.global.focus-status"   # key sequences are space-separated strokes
```

bcode's shared `[tui.keybindings.scopes."git.*"]` tables in `bcode.toml` work as well; the git
UI schema's `keybindings` are applied over them.

A key is resolved in the focused view's scope first, then `git.list` (list navigation), then
`git.global`. The main view uses `git.main` (or `git.staging` while staging) before `git.global`.
Popups use `git.menu`, `git.input` and `git.confirm`. `?` always shows the effective bindings.

## Opting out

`bcode git` is part of the `distribution` build through the `git-ui` feature. Build without it to
leave the client and its dependencies out of bcode entirely:

```sh
cargo xtask release --features static-bundled-plugins,bundled-ocr-tesseract,web-renderer
```

At runtime, `[plugins] disabled = ["bcode.git"]` or
`[plugins.config."bcode.git".ui] enabled = false` makes `bcode git` refuse to start.

## Extension seam

`bcode_git_ui::host::GitUiHost` lets an embedding host name the UI and contribute command-palette
entries for the current context (staged changes, a commit or a file). Entries run ordinary UI
effects, so a host can add agent-backed actions without the UI depending on it. Both entry points
currently use `StandaloneHost`, which contributes nothing.

## Default keybindings

### `git.global`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.global.quit` | Quit | `q`, `ctrl+c` |
| `bcode.git.global.back` | Back / close | `escape` |
| `bcode.git.global.next-panel` | Focus next panel | `tab`, `l`, `right` |
| `bcode.git.global.previous-panel` | Focus previous panel | `shift+tab`, `h`, `left` |
| `bcode.git.global.focus-window-1` | Focus side window 1 | `1` |
| `bcode.git.global.focus-window-2` | Focus side window 2 | `2` |
| `bcode.git.global.focus-window-3` | Focus side window 3 | `3` |
| `bcode.git.global.focus-window-4` | Focus side window 4 | `4` |
| `bcode.git.global.focus-window-5` | Focus side window 5 | `5` |
| `bcode.git.global.focus-window-6` | Focus side window 6 | `6` |
| `bcode.git.global.focus-window-7` | Focus side window 7 | `7` |
| `bcode.git.global.focus-window-8` | Focus side window 8 | `8` |
| `bcode.git.global.focus-window-9` | Focus side window 9 | `9` |
| `bcode.git.global.focus-status` | Focus the status view | — |
| `bcode.git.global.focus-files` | Focus the files view | — |
| `bcode.git.global.focus-worktrees` | Focus the worktrees view | — |
| `bcode.git.global.focus-submodules` | Focus the submodules view | — |
| `bcode.git.global.focus-branches` | Focus the local branches view | — |
| `bcode.git.global.focus-remotes` | Focus the remotes view | — |
| `bcode.git.global.focus-tags` | Focus the tags view | — |
| `bcode.git.global.focus-commits` | Focus the commits view | — |
| `bcode.git.global.focus-reflog` | Focus the reflog view | — |
| `bcode.git.global.focus-stash` | Focus the stash view | — |
| `bcode.git.global.focus-main` | Focus main view | `0` |
| `bcode.git.global.previous-tab` | Previous tab | `[` |
| `bcode.git.global.help` | Keybindings for this view | `?` |
| `bcode.git.global.palette` | Command palette | `ctrl+p` |
| `bcode.git.global.appearance` | Appearance: the git UI's palette and profile… | `ctrl+w t` |
| `bcode.git.global.refresh` | Refresh | `shift+r` |
| `bcode.git.global.push` | Push | `shift+p` |
| `bcode.git.global.pull` | Pull | `p` |
| `bcode.git.global.fetch` | Fetch all remotes | `f` |
| `bcode.git.global.operation-menu` | Merge / rebase options | `m` |
| `bcode.git.global.undo` | Undo last action | `z` |
| `bcode.git.global.redo` | Redo | `ctrl+z` |
| `bcode.git.global.screen-mode-next` | Enlarge focused view | `+` |
| `bcode.git.global.screen-mode-previous` | Shrink focused view | `_` |
| `bcode.git.global.scroll-main-up` | Scroll main view up half a page | `ctrl+u`, `shift+k` |
| `bcode.git.global.scroll-main-down` | Scroll main view down half a page | `ctrl+d`, `shift+j` |
| `bcode.git.global.diff-context-more` | More diff context | `}` |
| `bcode.git.global.diff-context-less` | Less diff context | `{` |
| `bcode.git.global.diffing-menu` | Diff against selection | `shift+w` |
| `bcode.git.global.panel-wider` | Widen the side column | `ctrl+w >` |
| `bcode.git.global.panel-narrower` | Narrow the side column | `ctrl+w <` |
| `bcode.git.global.panel-taller` | Make the focused panel taller | `ctrl+w +` |
| `bcode.git.global.panel-shorter` | Make the focused panel shorter | `ctrl+w -` |
| `bcode.git.global.panel-collapse` | Collapse / expand the focused window | `ctrl+w z` |
| `bcode.git.global.panel-close` | Close the focused window | `ctrl+w c` |
| `bcode.git.global.panel-maximize` | Maximize / restore the focused panel | `ctrl+w o` |
| `bcode.git.global.panel-reset` | Reset the panel layout | `ctrl+w =` |
| `bcode.git.global.layout-menu` | Layout menu (reopen closed windows) | `ctrl+w r` |
| `bcode.git.global.panel-move-left` | Move the focused panel left | `ctrl+w shift+h` |
| `bcode.git.global.panel-move-down` | Move the focused panel down | `ctrl+w shift+j` |
| `bcode.git.global.panel-move-up` | Move the focused panel up | `ctrl+w shift+k` |
| `bcode.git.global.panel-move-right` | Move the focused panel right | `ctrl+w shift+l` |
| `bcode.git.global.panel-next-stacked` | Show the next panel stacked with the focused one | `ctrl+w ]` |
| `bcode.git.global.panel-previous-stacked` | Show the previous panel stacked with the focused one | `ctrl+w [` |
| `bcode.git.global.shell-command` | Run shell command | `:` |
| `bcode.git.global.command-log` | Toggle command log | `@` |

### `git.list`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.list.up` | Previous item | `k`, `up` |
| `bcode.git.list.down` | Next item | `j`, `down` |
| `bcode.git.list.page-up` | Previous page | `,`, `pageup` |
| `bcode.git.list.page-down` | Next page | `.`, `pagedown` |
| `bcode.git.list.top` | First item | `<`, `home`, `g g` |
| `bcode.git.list.bottom` | Last item | `>`, `end`, `shift+g` |
| `bcode.git.list.filter` | Filter list | `/` |
| `bcode.git.list.copy` | Copy to clipboard | `ctrl+o` |

### `git.status`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.status.open-config` | Edit bcode config | `e` |

### `git.files`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.files.toggle-staged` | Stage / unstage file | `space` |
| `bcode.git.files.stage-all` | Stage / unstage all | `a` |
| `bcode.git.files.enter` | Stage lines / open directory | `enter` |
| `bcode.git.files.commit` | Commit | `c` |
| `bcode.git.files.commit-no-verify` | Commit without hooks | `w` |
| `bcode.git.files.amend` | Amend last commit | `shift+a` |
| `bcode.git.files.commit-editor` | Commit using $EDITOR | `shift+c` |
| `bcode.git.files.discard` | Discard changes | `d` |
| `bcode.git.files.reset-menu` | Reset / clean options | `shift+d` |
| `bcode.git.files.edit` | Edit file | `e` |
| `bcode.git.files.open` | Open file | `o` |
| `bcode.git.files.ignore` | Ignore / exclude file | `i` |
| `bcode.git.files.stash` | Stash all changes | `s` |
| `bcode.git.files.stash-menu` | Stash options | `shift+s` |
| `bcode.git.files.toggle-tree` | Toggle file tree | `` ` `` |
| `bcode.git.files.collapse-all` | Collapse all directories | `-` |
| `bcode.git.files.expand-all` | Expand all directories | `=` |
| `bcode.git.files.conflict-ours` | Resolve conflict with ours | `ctrl+o` |
| `bcode.git.files.conflict-theirs` | Resolve conflict with theirs | `ctrl+t` |

### `git.worktrees`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.worktrees.switch` | Switch to worktree | `space`, `enter` |
| `bcode.git.worktrees.new` | New worktree | `n` |
| `bcode.git.worktrees.remove` | Remove worktree | `d` |

### `git.submodules`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.submodules.enter` | Open submodule | `enter` |
| `bcode.git.submodules.update` | Update submodules | `u` |

### `git.branches`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.branches.checkout` | Checkout | `space` |
| `bcode.git.branches.new` | New branch | `n` |
| `bcode.git.branches.delete` | Delete branch | `d` |
| `bcode.git.branches.rename` | Rename branch | `shift+r` |
| `bcode.git.branches.merge` | Merge into current branch | `shift+m` |
| `bcode.git.branches.rebase` | Rebase current branch onto | `r` |
| `bcode.git.branches.checkout-by-name` | Checkout by name | `c` |
| `bcode.git.branches.fast-forward` | Fast-forward to upstream | `f` |
| `bcode.git.branches.open-pull-request` | Open pull request in browser | `o` |
| `bcode.git.branches.upstream` | Upstream options | `u` |
| `bcode.git.branches.tag` | Tag branch tip | `shift+t` |
| `bcode.git.branches.view-commits` | View commits | `enter` |
| `bcode.git.branches.copy-name` | Copy branch name | `y` |

### `git.remotes`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.remotes.view` | View remote branches | `enter` |
| `bcode.git.remotes.new` | Add remote | `n` |
| `bcode.git.remotes.delete` | Remove remote | `d` |
| `bcode.git.remotes.edit` | Edit remote | `e` |
| `bcode.git.remotes.fetch` | Fetch remote | `f` |

### `git.remote-branches`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.remote-branches.checkout` | Checkout as local branch | `space` |
| `bcode.git.remote-branches.delete` | Delete remote branch | `d` |
| `bcode.git.remote-branches.merge` | Merge into current branch | `shift+m` |
| `bcode.git.remote-branches.rebase` | Rebase current branch onto | `r` |
| `bcode.git.remote-branches.set-upstream` | Set as upstream of current branch | `u` |
| `bcode.git.remote-branches.view-commits` | View commits | `enter` |

### `git.tags`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.tags.checkout` | Checkout tag | `space` |
| `bcode.git.tags.new` | New tag | `n` |
| `bcode.git.tags.delete` | Delete tag | `d` |
| `bcode.git.tags.push` | Push tag | `shift+p` |
| `bcode.git.tags.view-commits` | View commits | `enter` |

### `git.commits`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.commits.view-files` | View changed files | `enter` |
| `bcode.git.commits.checkout` | Checkout commit | `space` |
| `bcode.git.commits.squash` | Squash into parent | `s` |
| `bcode.git.commits.fixup` | Fixup into parent | `f` |
| `bcode.git.commits.create-fixup` | Create fixup commit for this | `shift+f` |
| `bcode.git.commits.autosquash` | Apply fixups above this commit | `shift+s` |
| `bcode.git.commits.reword` | Reword | `r` |
| `bcode.git.commits.drop` | Drop commit | `d` |
| `bcode.git.commits.edit` | Edit (stop rebase here) | `e` |
| `bcode.git.commits.move-down` | Move commit down | `ctrl+j` |
| `bcode.git.commits.move-up` | Move commit up | `ctrl+k` |
| `bcode.git.commits.amend-into` | Amend staged changes into commit | `shift+a` |
| `bcode.git.commits.revert` | Revert commit | `t` |
| `bcode.git.commits.cherry-pick-copy` | Copy for cherry-pick | `shift+c` |
| `bcode.git.commits.cherry-pick-paste` | Paste (cherry-pick) copied commits | `shift+v` |
| `bcode.git.commits.reset-menu` | Reset to this commit | `g` |
| `bcode.git.commits.tag` | Tag commit | `shift+t` |
| `bcode.git.commits.new-branch` | New branch from commit | `n` |
| `bcode.git.commits.bisect` | Bisect options | `b` |
| `bcode.git.commits.copy-sha` | Copy commit SHA | `y` |
| `bcode.git.commits.toggle-graph` | Toggle graph | `ctrl+g` |
| `bcode.git.commits.load-more` | Load more commits | `shift+l` |

### `git.commit-files`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.commit-files.view` | View diff / select lines | `enter` |
| `bcode.git.commit-files.checkout` | Checkout file from this commit | `c` |
| `bcode.git.commit-files.toggle-patch` | Toggle file in custom patch | `space` |
| `bcode.git.commit-files.patch-menu` | Custom patch options | `ctrl+p` |

### `git.reflog`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.reflog.checkout` | Checkout entry | `space` |
| `bcode.git.reflog.reset-menu` | Reset to entry | `g` |
| `bcode.git.reflog.view-files` | View changed files | `enter` |

### `git.stash`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.stash.apply` | Apply stash | `space` |
| `bcode.git.stash.pop` | Pop stash | `g` |
| `bcode.git.stash.drop` | Drop stash | `d` |
| `bcode.git.stash.rename` | Rename stash | `r` |
| `bcode.git.stash.branch` | New branch from stash | `n` |
| `bcode.git.stash.view-files` | View stashed files | `enter` |

### `git.main`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.main.line-up` | Scroll up | `k`, `up` |
| `bcode.git.main.line-down` | Scroll down | `j`, `down` |
| `bcode.git.main.page-up` | Previous page | `,`, `pageup` |
| `bcode.git.main.page-down` | Next page | `.`, `pagedown` |
| `bcode.git.main.top` | Top | `<`, `home`, `g g` |
| `bcode.git.main.bottom` | Bottom | `>`, `end`, `shift+g` |
| `bcode.git.main.next-hunk` | Next hunk | `n`, `]` |
| `bcode.git.main.previous-hunk` | Previous hunk | `shift+n`, `[` |

### `git.staging`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.staging.line-up` | Previous line | `k`, `up` |
| `bcode.git.staging.line-down` | Next line | `j`, `down` |
| `bcode.git.staging.previous-hunk` | Previous hunk | `shift+n`, `[` |
| `bcode.git.staging.toggle` | Stage / unstage selection | `space` |
| `bcode.git.staging.range` | Toggle range selection | `v` |
| `bcode.git.staging.hunk-mode` | Toggle hunk selection | `a` |
| `bcode.git.staging.switch-side` | Switch staged / unstaged | `tab` |
| `bcode.git.staging.discard` | Discard selection | `d` |
| `bcode.git.staging.edit` | Edit file at line | `e` |
| `bcode.git.staging.commit` | Commit | `c` |

### `git.menu`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.menu.up` | Previous option | `k`, `up`, `ctrl+p` |
| `bcode.git.menu.down` | Next option | `j`, `down`, `ctrl+n` |
| `bcode.git.menu.confirm` | Choose option | `enter` |
| `bcode.git.menu.close` | Close | `escape`, `q` |
| `bcode.git.menu.interrupt` | Interrupt running command | `ctrl+c` |

### `git.input`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.input.submit` | Submit | `enter` |
| `bcode.git.input.cancel` | Cancel | `escape` |
| `bcode.git.input.toggle-amend` | Toggle amend (commit editor) | `ctrl+a` |
| `bcode.git.input.switch-field` | Switch summary / description (commit editor) | `tab`, `shift+tab` |
| `bcode.git.input.clear` | Clear the message (commit editor) | `ctrl+l` |
| `bcode.git.input.submit-any-field` | Submit from any field (commit editor) | `alt+enter`, `ctrl+s` |

### `git.confirm`

| Action ID | Description | Default keys |
|---|---|---|
| `bcode.git.confirm.yes` | Confirm | `enter`, `y` |
| `bcode.git.confirm.no` | Cancel | `escape`, `n`, `q` |
