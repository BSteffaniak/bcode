# Permissions

Bcode uses an agent-scoped permission model with three verbs: `allow`, `ask`, and `deny`. Declarative rules live in `bcode.toml` under `[agent.<agent_id>]` sections. Runtime rules written by the TUI "always allow" prompt live in a separate state file (see [Runtime rule persistence](#runtime-rule-persistence) below), so a read-only declarative config (for example on NixOS / home-manager) is never mutated.

## Per-launch execution modes

Bcode provides two mutually exclusive CLI modes for turns admitted by the current launch:

```text
bcode --dangerously-bypass-all-permissions  # alias: --yolo
bcode --disable-all-tools                   # alias: --no-tools
```

The flags work with the default TUI, `--new`, `tui`, `send`, and plugin commands that admit agent turns (`review` takes `--dangerously-bypass-all-permissions`). They are rejected by commands that do not admit ordinary agent turns. They do not modify `bcode.toml`, runtime permission state, or a permanent session setting; relaunching without a flag restores normal behavior for future turns.

In the TUI, `--dangerously-bypass-all-permissions` keeps each session the launch creates or opens in bypass, through the [runtime session permission mode](#runtime-session-permission-mode), including sessions started from the startup or model picker and managed external sessions. Because the daemon holds the mode in memory, the launch steps the session in again whenever it attaches or resynchronizes (after a daemon restart or a recovered managed session) and retries a step in that failed. `/yolo off` steps a session out for the rest of the launch; `/yolo on` puts it back. `send` applies the flag to the turn it sends.

`--dangerously-bypass-all-permissions` allows otherwise valid, available tool operations without evaluating configured agent or skill permission rules and without prompting. It can enable destructive commands, data loss, secret exposure, repository modification, and arbitrary effects from enabled tools. Canonical operation validation, tool and plugin availability, read-only or disabled turn ceilings, path confinement, provider authentication, and operating-system privileges still apply. The same holds for approvals a managed external session's native agent asks for (including Antigravity's own subagents): bypass approves them without consulting the agent's rules, so a configured `deny` does not block them.

`--disable-all-tools` exposes no agent tools to the model and rejects a tool call if a provider emits one anyway. Model generation, session context, project instructions, and non-tool application behavior remain available, so this mode is intentionally not described as hermetic.

## Runtime session permission mode

A client can step a running session into or out of permission bypass without relaunching (`SessionApplication::set_session_permission_mode`; IPC `SetSessionPermissionMode`, read with `SessionPermissionMode`). The daemon keeps the mode in memory per session: it is never written to `bcode.toml`, the runtime permission state file, or the session's history, and it is gone when the daemon restarts. A session with no mode set is `enforce`.

* **Stepping in** applies to turns admitted afterwards: a turn admitted while its session is in bypass is admitted in bypass, exactly as if its client had asked for it. The running turn keeps the mode it started with.
* **Stepping out** applies to turns admitted afterwards and to queued turns when they start. With `permissions.bypass_step_out = "immediate"` (the default) it also revokes the running turn's bypass before its next tool call, and the running turn then accepts steering messages from enforcing clients; with `"next_turn"` the running turn finishes as it started.
* **Restarts.** A turn's permission mode is recorded with it, but a turn resumed after a daemon restart does not bypass until its session is stepped into bypass again. This includes turns started with `--dangerously-bypass-all-permissions`.
* **Visibility.** Every client attached to the session receives a live `PermissionModeChanged` event when the mode changes; a client that missed it reads the mode again after attach or resync. Calls that skip permission policy are traced as `bypassed_by_turn_permission_mode`, as with the launch flag.
* **Child sessions** do not inherit the mode: the application that creates a child sets the child's mode itself. [Native delegation](native-delegation.md) is such an application: an `inherit` child bypasses only while its parent's delegating turn and session do, and stepping the parent out steps those children out too.
* **`always_ask`** is a turn permission mode used only for delegated children; it cannot be set as a session's runtime mode. Such turns ask before every tool call the tool marks as requiring permission, ignoring discretionary allowances (agent preauthorizations and remembered skill decisions). Policy denials and structural checks still apply.
* **Waiting prompts.** `permissions.bypass_waiting_prompts` tells frontends what stepping in does with the permission prompts the session is already waiting on: `approve` them once each, `ask` whether to (the default), or `leave` them.

```toml
[permissions]
bypass_step_out = "immediate"     # immediate | next_turn
bypass_waiting_prompts = "ask"    # approve | ask | leave
```

### In the TUI

* `/yolo` toggles the attached session; `/yolo on` and `/yolo off` say which way. A draft has no session yet: send a message first.
* The first step in of a launch asks first: `/yolo` again confirms it for the rest of the launch, and `/yolo always` steps in and stops asking. That choice is kept in `permission-bypass.toml` in the state directory (next to `permissions.toml`); delete it to be asked again.
* While the viewed session is in bypass the status line shows `DANGER: PERMISSION BYPASS ACTIVE`, whichever client stepped it in.
* With `bypass_waiting_prompts = "ask"`, stepping in while prompts wait opens the permission review; `approve` approves them once each.
* `/yolo` works in managed external sessions too: the daemon applies the session's bypass when it answers the native agent's approvals. Approvals already waiting when you step in are not answered retroactively; answer them or let the native agent ask again.

### In the code review app

The review app steps its own agents in and out: review-wide, per AI card, per assistant
conversation, with guide agents included or not, and starts with review-wide bypass on under
`bcode review --yolo` (see [Permission bypass](code-review-app.md#permission-bypass)).

### Plugin commands

A plugin CLI command that admits agent turns opts into the launch's execution mode with
`StaticCliRegistration::invoke_with_execution`, which receives a typed `StaticCliExecution`
(permission mode and tool policy). Commands without it reject `--dangerously-bypass-all-permissions`
and `--disable-all-tools`.

The same structural checks as the launch flag still apply in bypass: canonical operation validation, tool and plugin availability, read-only or disabled ceilings, path confinement, provider authentication, and operating-system privileges.

## Config shape

```toml
# ~/.config/bcode/bcode.toml (or $XDG_CONFIG_HOME/bcode/bcode.toml)

[agent.build.tools]
"shell.run"       = true
"filesystem.write" = true
"filesystem.edit" = true

[agent.build.permission]
external_directory = "ask"
command  = { "*" = "ask", "cargo *" = "allow", "git push *" = "deny" }
read  = { "**" = "allow" }
write = { "**" = "ask", "**/target/**" = "allow" }
edit  = { "**" = "ask" }

[agent.plan.tools]
"filesystem.write"      = false
"filesystem.edit"       = false
"filesystem.multi_edit" = false
"vim_edit.apply"        = false

[agent.plan.permission]
external_directory = "allow"
command  = { "*" = "deny", "cargo check *" = "allow", "git diff *" = "allow", "ls *" = "allow", "rg *" = "allow" }
read  = { "**" = "allow" }
write = { "**" = "deny" }
edit  = { "**" = "deny" }
```

### When changed rules apply

Rules are read when a tool call or a native agent asks. A request that waits already keeps waiting
after the rules change, even if they would now allow or deny it: it was put to you, and you answer
it. The next request follows the new rules. This is the same for Bcode's own sessions and for
managed external sessions.

### Agents that nobody attends

An agent on a machine, in a workflow or in CI has nobody who answers its questions. Say so, and
whatever would ask is refused at once instead of waiting:

```toml
[agent.build.permission]
refuse_instead_of_asking = true
command = { "*" = "allow", "git push *--force" = "deny", "git push *--force *" = "deny", "git push -f*" = "deny", "git push * -f*" = "deny" }
```

This makes the policy **stricter, never looser**. It allows nothing: rules that allow or deny keep
their effect, and only `ask` changes, to a refusal. To let such an agent do more, allow more.

* **What is refused.** Everything that would wait for a permission: a rule or default that says
  `ask`, a shell command that [cannot be judged](#shell-command-analysis) for certain, an active
  skill that asks, an `always_ask` turn, a native tool that no rule covers or whose input cannot be
  read, and a call that the policy could not be evaluated for.
* **What the agent is told.** Which rule asks or what could not be judged. When the question was about
  a command, path or address, it also learns that another form may be allowed. When no other form can
  help, as for a tool that asks as a whole, it is told to go on without the call.
  A call that a rule for the whole tool denies names that rule, with this setting or without it.
* **Where it holds.** For Bcode's own agent, for what the native agents of the harnesses ask to
  approve, for the Bcode tools that those use, and for delegated agents. Two harnesses have
  [limits](#limits-of-codex-and-antigravity).
* **Which agent.** It belongs to the agent whose rules it stands with, and a delegated session follows
  the setting of its own agent. `plan` follows `build` unless `[agent.plan.permission]` sets it to
  `true` or `false`, because a session switches between the two. An agent without a section of its own
  follows `build` too. Any other agent needs the setting in its own section.
* **What still waits.** Questions that an agent asks the user are not permissions and wait as
  before. So do requests that were already waiting when you changed the setting.
* **What a person already decided** stays decided: [turn pre-approvals](#turn-pre-approvals) answer
  the questions they would have answered, and permission bypass asks nothing, so nothing is refused.

`bcode permission check` decides with the setting and says so, and `bcode permission status` lists the
agents that it holds for.

#### Limits of Codex and Antigravity

* **Codex: everything it asks to approve is refused.** Codex describes its approvals as text that the
  rules cannot read. Without the setting they all wait for you, also where a rule allows or denies the
  command. Only what a tool asks that the agent [has off](#tool-enablement) is refused: one that you
  turned off, and patches in `plan`, which changes no files. With the setting they are all refused,
  **even what a rule allows**. What Codex does without asking, by its own settings, and the
  Bcode tools it uses are not affected.
* **Codex and Antigravity: the reason comes later.** Their protocols carry no reason with a refusal.
  The agent sees at once only that the call was refused, and the reason at the start of the next
  message it gets. In a run without further messages it never sees it. Claude Code and OpenCode get
  the reason with the refusal.

### Deny rules and the settings of native agents

A native agent has permission settings of its own, and does not ask for what they allow. What your
rules `deny` holds all the same in Claude Code sessions: Claude Code reports each call to Bcode before
its own settings apply, and is refused what the agent of the session denies. That includes `plan`,
whose rules deny edits and every command that they do not list. Rules that say `ask` or `allow` add
nothing there: what Claude Code's settings allow runs without a question, unless a part of your
[configuration cannot be read](#when-the-configuration-cannot-be-read).

A native search returns names and lines from files that Bcode does not see one by one. So a search
such as `Grep` or `Glob` of Claude Code is refused if a `read` rule denies anything below the directory
that it searches, or could: with `"**/.env*" = "deny"`, that is every directory. Only what a rule for the
whole directory allows, such as `/work/**` in front of a denial of `**`, is searched. Where rules can
refuse a search, the agent also gets Bcode's `filesystem.grep` and `filesystem.find`, which
[leave out what is denied](#files-found-below-a-named-directory). The refusal names those that the agent
has. A single file is judged as a read. This holds for what Antigravity asks to search as well, and there
a rule that asks about anything below the directory makes the search ask. A search that a shell command
makes, such as `rg`, follows the command rules only, and a listing (`LS`) is judged as a read of its
directory, so it can show the names of denied files. A read or search whose path Bcode cannot make out is
asked for.

The rules do not reach tools that Bcode does not know (those of your own MCP servers, and
`PowerShell`, whose commands Bcode cannot read), files that a prompt pulls in with `@`, commands that
a skill runs while it loads, and what another hook of yours makes of a call after Bcode judged it.

In OpenCode sessions the rules hold as well: Bcode has OpenCode ask for every use of a tool that reads,
searches, edits, runs a command or fetches, and judges it. The
[plugin's README](../plugins/opencode-harness-plugin/README.md#permissions) names the limits.

Codex and Antigravity report only what they ask to approve, so rules do not reach what their own
settings allow. See [managed external sessions](managed-external-sessions.md#agents-in-native-conversations).

### Requests of native agents

`bcode permission list`, `approve` and `deny` include the approvals that native agents of managed
external sessions wait for (`native_request` in the JSON names the harness's own request). They
cannot be remembered or decided in batches. A client answers them with the same authority as any
other pending permission: it must be connected to the daemon that runs the session, but need not
be in the session's directory. The same holds for `bcode harness respond`, which takes the harness's
own ids instead. A client that is not admitted gets an authorization error.

A request takes one answer: of two clients that answer at once, one does, and the other is told that
the request no longer waits. See [the inbox](inbox.md#native-agents), also for answers that did not
arrive and for older clients.

## Categories

* `command` — legacy Pi/OpenCode-style text globs matched against each shell command subject. Only `*` is special; it stands for any text, including none and spaces. A rule matches a command if some choice of text for its stars gives the whole command: `git *--force` matches `git push --force origin --force`.
* `command_patterns` — word patterns matched against parsed, static shell words. A rule such as `"git [--no-pager] diff ..." = "allow"` accepts the optional **literal** `--no-pager` word and any number of remaining arguments; `"git stash ..." = "deny"` covers both `git stash` and its subcommands. `...` must be final and matches zero or more words. Quotes around a word do not change the matched word. No option is removed or interpreted by Bcode.

`command_patterns` is separate from `command`: existing globs retain their original meaning. A matching word pattern wins over legacy globs unless an exact legacy deny matches; the exact deny remains effective. A word-pattern allow can refine a legacy `* = deny`, and a word-pattern deny can refine `* = allow`. If no word pattern matches, legacy glob resolution applies unchanged. Among word patterns, `deny > ask > allow` wins when multiple patterns match; within the same action, more required literal words win, then more optional words, then lexical order. An invalid word pattern fails shell authorization closed, even if a legacy `* = allow` would otherwise match. The executable must be static. Assignment prefixes and dynamic arguments do not, by themselves, turn a configured legacy allow into a prompt. Word-pattern allows require definite coverage of the parser-owned argument shapes: `<arg>` covers one quoted scalar value, while `...` covers an unresolved argument sequence. Assignment prefixes are retained as operation facts rather than suppressing matching. Possible word-pattern denies and asks remain conservative when arguments are unresolved. Normal analysis completeness checks still apply.

For example, add this under `[agent.plan.permission.command_patterns]` to allow a reviewed no-pager form without a Git-specific parser exception:

```toml
"git [--no-pager] diff ..." = "allow"
```

`command_patterns` does **not** inspect arbitrary interpreter scripts (`python -c`) or infer program-specific options. Such commands require separate policy decisions; matching a wrapper does not authorize the enclosed operation automatically. The commands of an `sh -c` script are [judged on their own](#shell-command-analysis).

* `read` — path globs for read-only filesystem tools (`filesystem.read`, `filesystem.list`, `filesystem.find`, `filesystem.grep`, `filesystem.stat`, `filesystem.exists`) and the artifact tools.
  `artifact.read`, `artifact.grep` and `artifact.metadata` open only the saved tool output of their own session, by its real path, which is also the path that `read` rules judge. That directory belongs to the session, so `external_directory` does not apply to them. Any other path is refused with a pointer to `filesystem.read`.
* `write` — path globs for `filesystem.write`.
* `edit` — path globs for `filesystem.edit`.

  Native agents' tools follow them too: one that changes a file follows `edit`, and one that writes a whole file (`Write` of Claude Code) follows both, where the stricter matching rule decides. Where no rule matches, the agent needs Bcode's tool of that name to be enabled.
* `external_directory` — a single action governing any tool argument that names a place outside the session working directory, by its text or [through a symbolic link](#the-place-that-a-path-names). When the session working directory is the main checkout of a Git repository (`.git` is a directory) and the session is explicitly bound to an assigned linked worktree (`authorized_worktree`), that worktree—verified in both directions (`.git/worktrees/<name>/gitdir` and `<worktree>/.git`)—counts as part of its folder for `external_directory`; other sibling worktrees of the same repository stay external, a session rooted in a linked worktree or a subdirectory stays confined to its own directory, symlinks escaping the worktree remain external, and all `read`/`write`/`edit` path rules still apply. This short-circuits before path-category matching: if a write path resolves outside `cwd` and `external_directory = "deny"`, the call is denied even when a more permissive `write` rule would match. With `"ask"`, a call that a path rule denies is still denied.

## Generic tool overrides

Generic mutating and read-only tools support exact-name overrides (no wildcard matching).
These rules apply only to the generic mutating and read-only operations; they do not override
filesystem, shell, or web operation rules or disabled tools. Declarative and runtime-state
overlays retain their usual precedence. Unlisted mutating tools still ask by default, and
unlisted read-only tools are still allowed; a read-only tool listed as `ask` or `deny` asks or is
refused. A file change that no `write` or `edit` rule matches counts as a mutating tool here. A
`deny` also holds for a read or search that no `read` rule matches: `"filesystem.read" = "deny"`
refuses `filesystem.read` and the reads and searches of native agents, except where a `read` rule
allows the path. For a tool without an entry of its own, a `deny` for an alias counts, so
`"filesystem.edit" = "deny"` and `"web.search" = "deny"` also stop the edit tools and web searches of
native agents. A native tool that is itself called `edit` is denied by either name, whatever the
other one says:

```toml
[agent.build.permission.tools]
"code_review.add_comment" = "allow"   # a review write that asks by default
"code_review.file_content" = "ask"    # a review read that is allowed by default
```

## Profile preauthorizations

A contributed agent profile (see `bcode_agent_profile::client_profile`) only narrows its base
agent and carries no permission rules. The bundled default agents' policy may still name tools a
specific profile runs without asking, under `[agent_defaults.profile_preauthorizations]` in its
manifest; the host tells the policy which profile a call runs under. The allowance belongs to the
policy, not to the application contributing the profile, and applies only when the base agent
has no exact `permission.tools` rule for the tool, so a configured `ask` or `deny`, or the tool
turned off, still decides:

```toml
[agent.build.permission.tools]
"harness.delegate" = "ask"   # ask the review assistant before each sub-agent again
```

The one bundled entry lets the code review assistant (`bcode.code-review.assistant`) start and
follow up sub-agents (`harness.delegate`, `harness.continue`) while it writes a guide; other
sessions of the base agent still ask. Delegated children's tool calls keep their own permission
checks, `always_ask` turns ignore the allowance, and `harness.interrupt` still asks.

## Reviewing pending requests

The TUI's `/permissions` command refreshes requests addressed to the viewed session and opens the normal approval/denial dialog. Requests are also available through the supported application CLI:

```sh
bcode permission list --session-id SESSION_ID --json
bcode permission approve PERMISSION_ID
bcode permission deny PERMISSION_ID
bcode permission resolve-batch BATCH_ID --approve
bcode permission resolve-batch BATCH_ID --deny
```

Use the matching executable, state root, and configuration context for the serving daemon. Approval resumes pending work; denial refuses it. `approve --remember` is supported only when the request advertises remember capability.

To see every pending request in the daemon (including those of other sessions and of workflow agent steps) together with questions and workflow gates, use the [inbox](inbox.md): `bcode inbox` or `/inbox`.

Permission registration fences list/resolve calls across canonical persistence and pending-map insertion. Canonical append may wake subscribers, but their fetch cannot return until registration completes. Failed persistence never exposes an approvable request. Plugin publication and routed invalidations happen after registration and outside the queue lock; notifications are invalidations, not execution authority. Refresh reconciles resolved dialogs, and fetch failures remain visible rather than silently leaving the UI waiting.

### Interaction routing

A turn may carry an interaction route naming another session whose view should also show its
permission requests and questions. The route is a notification destination only: a routed request
is still resolved in its source session, under that session's policy, and the route gives the
destination's agent no authority over it. (A delegating agent may answer its own children within
its own permissions; see [native delegation](native-delegation.md#permissions-and-interactions).) The daemon admits a route only when the destination is one of:

* the session itself;
* the interactive parent recorded in the session's execution-session provenance;
* the session's canonical parent, when the session's immutable creation record declares that
  parent as its interaction destination. Two creations declare it: a native delegation intent
  ([native delegation](native-delegation.md)), and a composed spawn whose initial admission
  carried a route to that same parent (how [workflow agent steps](workflows.md#where-an-agents-prompts-appear)
  spawn their children).

The association is read from canonical state (one creation event), never from the caller's claim:
a route cannot be attached later to a session created without one, a spawn may declare only its
own parent (or the child itself), and any other destination or an unknown route version is
refused before anything is created or admitted. Any client that may spawn a child under a session
may declare the route for that new child; it cannot redirect the prompts of sessions that already
exist.

### Turn pre-approvals

A turn may carry exact tool names a person pre-approved for it when they launched the work that
admitted it (`TurnExecutionOptions::pre_approved_tools`). Workflow runs use it: the person launching
a run can pre-approve tools for its agent steps' turns (see
[Pre-approving tools for a run](workflows.md#pre-approving-tools-for-a-run)).

* It answers only a prompt the agent policy itself would show for a call of a named tool: the
  call's canonical tool name must match exactly, and the policy's decision must be a definite
  `ask`. Policy and skill denials, uncertain shell analyses (a denial that would turn into a
  prompt), a skill's own prompt, `always_ask` turns, read-only or disabled turn tool policies,
  invalid authorization facts and every other structural check stand. Calls it allows are traced
  as `pre_approved_for_turn`.
* It is not permission bypass and never turns bypass on. It is fixed at admission like the rest of
  the turn's options: nothing widens it later, and a steering message joins a running turn only when
  its options are identical, so it cannot borrow that turn's pre-approvals. It is recorded with the turn, so a turn
  resumed after a daemon restart keeps exactly it, and no other turn (in the same session or any
  other) gains it.
* Entries are at most 256 distinct exact tool names; empty names, whitespace and pattern characters
  (`*`, `?`, `[`, `]`, `{`, `}`) are refused at admission.
* The field is additive and safe to ignore: a build that does not know it drops it and asks as
  before, so it needs no execution-options version of its own.
* Managed external sessions (native agents that ask through their own harness) do not use it.

For anything broader or lasting, use rules: `bcode permission add`, `approve --remember`, or
`[agent.<id>.permission.*]` in `bcode.toml`.

## Actions

* `allow` — run the tool immediately. No prompt.
* `ask` — prompt the user for approval (the permission modal in the TUI, or the daemon's pending-permission queue over IPC). Refused for an [agent that nobody attends](#agents-that-nobody-attends).
* `deny` — refuse without prompting.

## Rule resolution

Within a category, the **most specific** matching rule wins:

1. Exact literal patterns outrank wildcard patterns.
2. Among patterns of the same shape, the one with the longest literal content wins, then the longer pattern.
3. Any remaining tie is decided by the order of the patterns: the lexicographically smaller path or URL pattern wins, and the larger `command` pattern.

If no rule matches, the operation decides:

* Reading a file and other read-only operations → `allow`.
* Writing or editing a file, fetching a URL and other changes → `ask` if the tool is enabled for the agent, otherwise `deny`.
* A shell command → `deny`. The built-in `plan` and `build` agents have a `"*"` rule that matches every command; a custom agent needs one of its own, such as `"*" = "ask"`, or it runs only the commands that its rules allow.
* A shell redirection that writes to a file → `deny`, unless a `write` rule matches its path. One that reads a file → `allow`.

Path globs use the same syntax as ripgrep (`globset`): `*` and `**` match any number of characters, including `/`; `?` matches a single character, `[...]` character classes, `{a,b}` alternation. A glob must match the whole path as the tool reports it; a rule that asks or denies also holds for [other names of the same place](#the-place-that-a-path-names). The bundled filesystem tools report absolute paths, so `src/**` does not match their files; write `**/src/**` or `/path/to/repository/src/**`.

A glob ending in `/**` matches what is below a directory, not the directory itself: `/work/secret/**` does not match `/work/secret`. Write `/work/secret{,/**}` to cover both, for example so that `filesystem.list` cannot list it. In an `allow` rule, the empty alternative does not match.

### The place that a path names

Path rules first judge the text of a path, as the tool reports it. Then they judge the place that the path names, and the stricter answer counts. So the place can add a question or a denial, but never allows what the text that the tool reports does not. `shell.run` with `cwd` reports the files of redirections from that directory: with `cwd = "sub"`, `> .env.local` is judged as `sub/.env.local`, and a rule for `.env*` does not match it. Between equally specific rules for a place, the longer one wins, counted with the name of the place, then the stricter. This holds for every path rule: for the paths that tools declare, for shell redirections and for [files found below a directory](#files-found-below-a-named-directory).

* `.`, `..` and repeated separators are folded: a rule that denies `/work/secret/**` applies to `/work/./secret/a`, `/work//secret/a` and `/work/src/../secret/a`. After a symbolic link, `..` is the parent of the link's target on Unix, and the name before the link on Windows; both are judged. The beginning of a glob, up to its first special character, is read in the same way.
* A relative path is judged as an absolute one too, seen from the session working directory. Relative globs match relative paths only, and rank as if they were written with the working directory: `.env* = "deny"` wins over `/work/** = "allow"`. A redirection is relative to the `cwd` argument of `shell.run`.
* Symbolic links are followed. A rule that asks about or denies a place holds when a link leads there, also for a file that does not exist yet and through a dangling link. If no rule matches the target, the name decides. Questions and refusals say where a link leads.
* A glob may itself name a place through a link, such as `/tmp/**` on macOS. Which of several rules is the most specific depends on the place that each names, not on the length of the link's name.
* A rule that allows the name of a link allows its target too, unless the link is inside the workspace: the work that the rule allows could replace it. This holds for links on the way to the place, not for links that the glob's special characters match. A rule above such a link does not allow its target if another rule asks about that: with `"**" = "ask"` and `"/home/me/**" = "allow"`, reading `/home/me/.config/app.toml` asks when it links into `/nix/store`. Allow the target too, here with `"/nix/store/**" = "allow"`. **A link outside the workspace can be replaced as well**, by whoever may write there. An `allow` rule such as `/tmp/build/**` reaches wherever `/tmp/build` leads at the time, so give one only for directories that you trust to stay what they are.
* On Unix, a rule that asks about or denies a file or directory that exists holds for its other names too: hard links, bind mounts, and names that differ only in case or Unicode form where the system ignores that. The part of the glob before its first special character counts, so `/work/secret/**` works this way and `**/.env` does not.
* `external_directory` applies to a path that leads out of the working directory, by its text or through links. Another name of the working directory is outside.

This is known before a call as far as it can be, with these limits:

* A link that changes between the decision and the access is not seen. A program that is allowed to run can create one.
* A redirection after a `cd` in the same command is judged from where the command starts. The arguments of commands are text: command rules see `cat secret/a`, path rules do not.
* Other names are compared for what exists, and only for the beginning of a glob. A hard link to a file below `/work/secret` is not known to be one, and names that the special characters match are compared as text, also in case.
* `/dev/fd/N`, `/dev/stdin`, `/dev/stdout` and `/dev/stderr` are judged by these names, not by the file that is open there. Links below `/proc/self` are followed as the policy's process sees them.
* A link that cannot be read counts as a plain name.

### Files found below a named directory

A call is judged by the paths its arguments name. A tool that finds more files below them can ask the host which of those it may read (`read-admission/v1` in `packages/tool/bpdl/admission.bpdl`; plugins call `bcode_plugin_sdk::read_admission`). The host answers for each file by the `read` and `external_directory` rules of the call's agent, and never prompts:

* A file that a rule denies may not be read.
* A file that a rule asks about may not be read either, unless the same rule already asked about the directory that the call names, and the call was approved. So a call approved for a directory outside the workspace, or under `"**" = "ask"`, reads the files there, but not those that a rule of their own asks about.
* With permission bypass, or without an agent policy provider, every file may be read, as for calls.

`filesystem.grep`, `filesystem.list` and `filesystem.find` work this way, whatever directory they were given. They leave out what may not be read, report only its number as `skipped.denied`, and mark the result as `partial`. `filesystem.grep` leaves out files, the other two the names of files and directories. This includes a symbolic link that leads to such a place. A directory that is left out is still searched, since a more specific rule may allow something in it. A file that a rule asks about can be read by naming it as `path`.

The tools for code reviews declare the paths they are given in the repository of the review, which may be another one than that of the session. They ask about each file before they give its content, by its path in that repository. This includes the other name of a renamed file, the files that a guide cites, and its context files. `code_review.search_code` and `code_review.related_files` leave out the files that may not be read and report only their number as `not_readable`, as does a citation check that suggests where a symbol is defined.

In the SDK the agent's permission policy answers (`PermissionPolicy::readable_paths`). A custom policy that does not implement it, or a custom authorization coordinator without a service router that answers, gives no answer, and these three tools then refuse to search directories.

### Shell command analysis

On Unix, `shell.run` is analyzed as one complete Bash program before authorization, as `bash` runs it. Quotes, escapes, heredoc bodies, assignment prefixes, pipelines, lists, newlines, background execution, groups, loops, conditionals, subshells, and command substitutions are interpreted as shell syntax rather than split as plain text. Every executable leaf is evaluated independently, including leaves nested in control flow and substitutions. The aggregate decision is `deny > ask > allow`, so an allowed preamble or sibling can never hide a denied command.

The analysis visits every word that the shell expands: arguments, assignment values, loop values, `case` subjects and patterns, the operands of `[[ … ]]`, redirection targets, heredoc bodies with an unquoted delimiter, arithmetic, process substitutions, and the operands of `${…}`, also with a process substitution as in `${name:-<(command)}`. `$((command); other)` and `((command) )` are commands and no arithmetic, as in Bash. A command found there needs an `allow` like any other. `$'…'` is decoded, and a brace list such as `{a,b}` counts as several unknown words. A program that runs no command, such as `[[ -f file ]]`, is matched as a whole.

The commands of a function are judged where it is defined, whether or not the program calls it, with `$1`, `$@` and the like as unknown values. A call is a command with the name of the function, so an agent that may run only listed commands needs an `allow` for that name too. A function such as `run() { "$@"; }` runs a program that is known only at runtime, so it fails closed.

The scripts that a command hands to a shell are judged too: the one after `-c`, a heredoc or here-string that is the standard input of a shell, a piped script (`cat <<EOF | sh`, `echo '…' | sh`, `printf '…' | bash`), a process substitution (`bash <(echo '…')`, `bash < <(printf '…')`, `--rcfile <(...)`), a static readable file on stdin (`bash < file.sh` before mutating commands), and those of `trap` and `mapfile -C`. This holds for `sh`, `bash`, `rbash`, `dash`, `ash`, `ksh` and `mksh`, also behind `env`, `command`, `exec`, `builtin`, `time`, `busybox`, `timeout`, `nohup`, `nice`, `stdbuf` or `setsid`. Piped or redirected shell scripts whose text is not certain (such as `curl … | sh`, `cat file.sh | bash`, or `bash <(curl …)`) fail closed so a person is asked. Both the shell command itself and each command of its script need an `allow`. `bash` scripts are read as Bash, the others as POSIX `sh`.

Three additional forms are judged precisely when the result is certain:

* **A sourced file followed by commands** (`source ./env.sh && cargo test`, `[ -f ./env.sh ] && . ./env.sh && cargo test`): when `source`/`.` names a static readable file containing `/` (or under `~/` / `$HOME/` / `$PWD/`) before any potentially file-mutating command, both `read` rules and `external_directory` are preflight-checked across all independently known script paths (with `deny` beating `ask`) before opening any file, its contents are analyzed together with the following commands (so variables, functions, and commands inside it are judged against all rules), and the `source`/`.` command itself is still evaluated against `command` rules. Effective execution directories from `env -C`/`--chdir` and `shell.run`'s `cwd` override are tracked separately from the session permission root. Dynamic paths, missing/unreadable files, bare `$PATH`-searched names, and files sourced after mutating commands still fail closed.
* **A program named by a variable set in the same command** (`BIN=./target/debug/bcode; "$BIN" --version`, `for cmd in cargo rustc; do "$cmd" --version; done`): when every control-flow path reaching the command definitely assigns the variable to a small finite set of static values in the same command, every possible resolved executable is evaluated against all rules (including nested shell, `eval`, and file-write checks). Unassigned environment variables, subshell/conditional assignments, builtin variable mutations (including quoted/wrapped `printf -v` and `unset`), and dynamic values still fail closed.
* **A redirection into a file whose folder is known** (`cargo test > /tmp/test-$$.log`, `tmp=$(mktemp -d /tmp/x.XXXX) && cargo test > "$tmp/out.log"`, `echo ok > ~/out.log`, `out=/tmp/run.log; cargo test > "$out"`): statically resolved targets are judged as exact paths, and dynamic filenames proven free of `..` and `/` traversal inside a known folder are judged against all rules reaching below that folder (including symlink parents, matching child and nested symlinks within a bounded scan, and `cd` guards). `mktemp -d` targets resolve slashless templates against the current working directory (matching GNU `mktemp`), fail closed on unsupported option combinations, and require direct success-guarded control flow (`&&`, immediate `|| exit [N]`, or `if ...; then`) so a failed `mktemp` cannot leave the variable empty. Any `deny` or `ask` rule that can match below the folder still applies, and dynamic targets without a proven folder fail closed.

A program with a part that the analysis cannot judge fails closed. When it also contains a command that a rule denies by more than `*`, it is denied for certain, with that rule as the reason. Otherwise the refusal names the part and an accepted form:

| Not judged | Write instead |
|---|---|
| A function named `mktemp`, or with other characters than letters, digits and `_-.:` | Another name. |
| `env 'BASH_FUNC_f%%=() { …; }' command` | The commands in place. |
| `time -- command` | `time command` |
| A shell without a script in a program that gives a heredoc or here-string to a group, a loop, a function or `exec`, or to another shell around it, as in `{ sh; } <<EOF` and `bash -c sh <<EOF`; a script such as `/dev/fd/3` | `sh <<EOF` |
| `eval`, `source`, a script or a program name that is known only at runtime | The command itself. For a script, single quotes with the values as arguments: `bash -c 'ls "$1"' name "$value"`. |
| `sh "$file" argument`, where the program sets `$file` to `-c` or to something unknown | `sh -- "$file" argument` |
| `env NAME=$value command`, where the program sets `$value` to several words or to something unknown, or can set `IFS`, as arithmetic such as `$((n + 1))` can | `env NAME="$value" command` |
| `alias name=…`, or setting `BASH_ALIASES` | The command itself. |
| `PS4`, `BASH_ENV` or `ENV` with a backquote, a backslash or another `$` than that of `$name` in its value; the first two also with an unknown value, or set by `printf -v` or `read` | Fixed text. |
| Setting a variable whose name is not known and can be one of these, as in `export "$name=$value"`, `export $(cat .env)`, `printf -v "$name"`, `read "$name"`, `${!name:=value}` or `declare -n` | The name. `printf -- "$format"` when the format is not known. |
| `read`, `mapfile`, `printf -v`, `getopts`, `declare`, `export` and the like with an argument that is not of a known form: an unknown option, a name that is no name, or a variable without quotes, as in `read -t $time line` | Options and names as they are, and `"$time"` in quotes. |
| `{name}>file command` | `command {name}>file` |
| `$'…'` with a byte that is no text, such as `\0`, beside `$`, `[` or a backquote | Two words. |
| Quotes, backslashes or backquotes in arithmetic or a subscript | Numbers, names, operators and `$(…)`. |
| `${name@P}`, `${ command; }` | `"$name"`, `$(command)` |
| Bash syntax in the script of `sh -c` | `bash -c` |
| A script for `zsh`, `fish`, `csh` or `tcsh` | `bash -c` |
| A heredoc after `((`, or commands between `((` and `))` | `( (` with a space. |
| Text such as `name[$(command)]`, also in several parts such as `"name[$part]"` and `'$(command)'`, in a program that also evaluates values as arithmetic | Two calls. |
| Substitutions nested more than 12 deep, brackets or compound commands more than 100 deep | Variables, or several commands. |

A script in double quotes may contain variables, as in `bash -c "cd $dir && ls"` or `trap "rm -rf $tmp" EXIT`, when their values are known to be harmless. A variable that the program never sets comes from the environment and counts as known. One that it sets is known when every assignment gives it one of these:

* literal text of letters, digits and `_-./:@%+,=~`, but no unquoted `~`;
* a number: `$((…))`, `$!`, `$$`, `$?` or `$#`, also beside such text;
* `$(mktemp …)` with fixed arguments or `$TMPDIR` in them, when the program does not set `TMPDIR`; or
* in a `for` loop, such words or a range such as `{1..3}`.

Any other value is unknown, also `$other`, `$1`, `$(pwd)`, and `$PWD` after a `cd`, and so is what `read`, `printf -v`, `mapfile` and `getopts` set. Variables that the shell sets itself, such as `$_`, `$REPLY`, `$OPTARG`, `$IFS` and `$BASH_COMMAND`, are never known. When the program can set a variable whose name is not known, no variable is: a builtin that takes names is judged only when each of its arguments has a form that is known exactly. In the braces of a script, as in `bash -c "ls {$name}"`, no variable is known either, because a comma in it makes a list.

By the same rule, the value in `env NAME=$value command` stays one word, unless the program can set `IFS` to anything but nothing. `$file` in `bash "$file" argument` is no option when the program does not set it, or only to text that cannot be an option, such as `tests/run.sh`, `$1/run.sh`, or `for file in tests/*.sh`.

Some things stay outside of the analysis:

* **Values at runtime.** Arithmetic evaluates the value of a variable, so a value that a program reads from a file or a command, and that has the form `name[$(command)]`, runs that command. A variable from the environment in a double-quoted script becomes part of the script; one in `env NAME=$value command` can add words, and one in `bash "$file" argument` can be an option. Do not evaluate input that you do not trust.
* **Scripts from elsewhere.** Every script handed to a shell is inspected when statically verifiable: `-c` scripts, piped scripts (`… | sh`), here-documents/here-strings, process substitutions (`bash <(...)`, `bash < <(...)`), stdin-redirected files (`sh < ./file.sh`), positional script files (`sh ./script.sh`, `bash ./script.sh`), startup files (`bash --rcfile ./init.sh`, `bash --init-file ./init.sh`, and `BASH_ENV` before non-interactive `bash`), and scripts behind wrapper launchers (`timeout`, `nohup`, `nice`, `stdbuf`, `setsid`). Static file handoffs are checked against `read` and `external_directory` rules and bounded by file size and count before inspection; dynamic, unreadable, or uncheckable script handoffs fail closed.
* **Programs that run others.** `find -exec`, `xargs`, `timeout`, `nohup`, `sudo` and interpreters such as `python -c` are matched as written.
* **A `)` without a partner in a substitution.** The parser ends `$(…)` there, so `$(cat <<'EOF' … EOF)` with text such as `1) fix`, or a `case` in a substitution, makes the program fail closed. Use a file or standard input, as in `git commit -F -`, and write the patterns of `case` as `(pattern)`.

Environment assignment prefixes do not independently change a command's permission, except as described under [variables before a command](#variables-before-a-command). `MODE=test git status` and `env MODE=test git status` match ordinary rules for `git status`, preserving allow, ask, and deny. The original source and parsed assignments remain available: explicit legacy globs such as `MODE=restricted *` or `env MODE=restricted *` still participate in normal rule precedence. Structured argument patterns match effective executable/argv values, not environment assignments. No new environment-specific schema is implied.

The recognized `env`, `/usr/bin/env`, and `/bin/env` forms support assignments whose value stays in one word, `-i`/`--ignore-environment`, `-u NAME`/`--unset NAME`/`--unset=NAME`, and `--`. Unsupported options (including split-string execution) and unresolved dynamic `env` argv fail closed instead of hiding a utility behind the wrapper. `env` without a utility remains an environment-printing command. Dynamic executable protections and redirection checks remain unchanged; argument values use the symbolic matching described below. Substitutions in assignment values are evaluated as separate executable leaves. Variables such as `PATH`, loader options, and application configuration can alter behavior; restricting them requires explicit policy rather than an implicit ask for every assignment.

Input redirections with static paths are evaluated through `read` rules. Output, append, and read/write redirections with static paths are evaluated through `write` rules. `>&word` and `<&word` duplicate a descriptor when the word is a number or `-`; any other word after `>&` is a file that the shell writes, so `write` rules apply. Dynamic redirection targets fail closed, also after `>&` and `<&`. A heredoc body is data for most commands and is then not judged as commands itself. As the standard input of a shell it is a script, and its commands are judged. Unless its delimiter is quoted, the shell also expands the body, so the command substitutions in it are judged in any case.

Analysis is bounded. Restriction-only wrapper views borrow argv/source and are consumed once rather than retaining cloned suffix commands. Their cumulative source-byte/argument traversal has a 1 MiB work allowance; exceeding it fails closed before constructing further candidates. This is a work budget, not a wrapper-depth limit. Symbolic rule classifications are local to each subject/view evaluation and reused for enforcement and diagnostics. Every exposed executable is validated, including `eval`, `.`, or `source` behind `command`/`exec`/`builtin`/`time`/`env`; query-only `command -v/-V` operands remain data. Syntax errors, missing or mismatched analysis, unsupported constructs, dynamic executable identities, dynamic shell source such as unresolved `eval` or `source`, and exceeded limits cannot produce automatic `allow`. Depending on the authorization path, they are denied or surfaced for explicit permission; Bcode never falls back to raw command splitting.

A parser error means Bcode could not safely understand the shell program. A complete parse followed by denial may instead mean no configured command wildcard allows that executable subject. Add a narrow policy rule only after verifying the reported subject; parser correctness does not imply policy expansion.

#### Parsed argument patterns

`command_patterns` matches parsed argument **values**, not raw shell text or joined argv. Matching is whole-command and whole-value; quoting and empty arguments survive shell analysis. There are no tool-specific option catalogs or automatic basename/wrapper normalization.

```toml
[agent.build.permission.command_patterns]
"git [--no-pager] commit ..." = "deny"
"git [--no-pager | -C <arg> | -c <arg>]* commit ..." = "deny"
"git <options>* commit ..." = "deny"
'printf /hello world/i' = "ask"
```

* Literal values match exactly. Quote literals with single/double quotes or backslash-escape DSL punctuation; `''` matches an empty argument.
* `<arg>` matches exactly one argument. `[a | b c]` is an optional group of alternative sequences. A following `*` repeats whole branches, including zero occurrences. Groups do not nest.
* `...` matches zero or more remaining arguments and is legal only at the end. The first value must be a literal executable.
* `/expression/imsx` is a first-class whole-value Rust regex, usable wherever an argument predicate is accepted, including optional/repeated groups. Flags mean case-insensitive, multiline, dot-matches-newline, and ignore-pattern-whitespace. Unicode is enabled. Duplicate/unsupported regex flags, including `g`, are errors. This is not ECMAScript syntax. Escaped `/` and `/` inside a character class are not delimiters. Executable tokens remain literal; ordinary absolute paths such as `/usr/bin/git` and `/tmp/path` remain literals. To resolve slash-led argument collisions, `/tmp/` and `/tmp/i` select regex, `/tmp/g` rejects reserved `g`, while plain unknown suffixes such as `/tmp/z` remain paths. Explicit regex constructs with unknown flags are rejected. Quote ambiguous paths (`'/tmp/i'`) and slash-shaped literal values; escape internal regex slashes or put them in classes.

Separate option/value pairs are explicit sequences: `-C <arg>` consumes both words atomically. Thus `git -C commit status` does not match the precise repeated-group commit rule, but `git -C repo commit` does. Attached and equals spellings are separate single-value predicates, such as `/-C.+/` or `/--directory=.+/`; a pair does not imply either spelling. In particular this DSL makes no claim that Git accepts `-C=value`.

`<options>*` deliberately explores generic ambiguous interpretations. Each dash-led value other than lone `-` or `--` can be an option; an option without `=` may additionally consume one following non-dash-led argument (or lone `-`) as its value. Clusters, negative numbers, and attached values are simply option-looking values; inline `=value` stays in one word. A consumed `--` ends that options segment. Any complete matching interpretation counts; this **static, explicitly selected grammar ambiguity does not itself require approval**. No CLI-specific option semantics are inferred: false positives remain possible, including command-looking option values. Use precise pairs or ordered exceptions when necessary. Dynamic shell expansion instead uses definite/possible matching: grammar ambiguity never makes an unknown literal or option predicate a proven match.

Pattern bytes, grammar size, regex compilation, argv size, and matching work are bounded. Invalid patterns fail closed rather than becoming legacy globs. Assignment prefixes preserve ordinary command matching. Only the documented `env` forms are normalized; `command`, aliases, arbitrary executable paths, scripts, and subprocesses are not transparently normalized. A matcher is not a sandbox.

#### Symbolic argument matching

An unknown argument value is data, not an implicit `ask`. With a known executable, a configured broad `"*" = "allow"` authorizes `exit "$result"`, while `ask` and `deny` retain their configured actions. No command-name exception or shell execution is used to decide permission.

Shell analysis preserves exactly-one quoted scalar arguments, including proven literal prefixes/suffixes, separately from zero-or-more arguments (unquoted splitting/globbing and `"$@"`). An unquoted path pattern with a literal beginning, such as `src/port*`, keeps that beginning: it is still zero or more words, but a rule word that cannot start that way does not match it. Quoted literal glob characters remain literal. Default, alternative, error, pattern and replacement operands are recursively inspected for nested executable substitutions. Arithmetic, lengths and quoted scalar forms such as `"${sha:0:7}"` or `"${name//a/b}"` are exactly one unknown value; `"${list[@]}"` and `"${!name}"` are zero or more. Unsupported syntax never becomes an allow merely because policy is broad.

The existing argv DSL is compiled to the same NFA and classified as:

* **Definite:** every represented argument expansion is covered. Only definite matches can grant DSL allows. `<arg>` covers `"$result"`; `...` covers arbitrary trailing values. A literal `0` or numeric regex does not authorize an unknown scalar as if its value were known.
* **Possible:** some represented expansion may match, or the bounded proof cannot exclude it. Possible `deny` and `ask` rules retain their actions; possible allows are diagnostic-only. Possible regex/option intersections are conservative, not evaluated by resolving variables.
* **Absent:** the represented expansions cannot match. A known `git diff` prefix excludes a `git stash ...` restriction even when later data is unknown.

Proof uses bounded state exploration, not concrete expansion enumeration. A proof-budget exhaustion cannot grant allow. Ordered layers retain their existing static exceptions; a later definite allow cannot erase an earlier unresolved restriction. Sibling leaves still aggregate `deny > ask > allow`.

Legacy `command` entries remain source globs, not a second argv DSL. They match original/effective command-source candidates. Dynamic argv no longer universally downgrades their allows. A conservative literal-prefix check also retains potentially applicable legacy ask/deny restrictions (including exact restrictions whose expanded values are unknown); complex glob intersections may overrestrict and should be expressed with the argv DSL for precision. Source-glob allows never serve as proof of an unknown expanded literal value. This is a permission matcher, not a shell sandbox.

Preview and enforcement share the evaluator. Preview matches mark unresolved applicability with `uncertain`, including non-granting possible allows. Word previews expose `one`/`many` cardinality without variable values. Shell diagnostics report configured action, match certainty, and final action separately, and name the command policy layer of the rule and whether it matched the command without prefix and path.

#### Opt-in ordered command policy

Existing policies keep their old resolution and exact legacy-deny protection. To permit intentional carve-outs, opt into version 1 explicitly:

```toml
[agent.build.permission.command_policy]
version = 1

[[agent.build.permission.command_policy.layers]]
[agent.build.permission.command_policy.layers.command_patterns]
"git <options>* commit ..." = "deny"

[[agent.build.permission.command_policy.layers]]
[agent.build.permission.command_policy.layers.command_patterns]
"git -C commit status" = "allow"
```

Existing `permission.command` and `permission.command_patterns` form an implicit base layer. Each explicit layer contains `command` legacy globs and/or `command_patterns` parsed patterns. **Last matching layer wins for each individual command.** Within one layer, action precedence is `deny > ask > allow`, with deterministic specificity/pattern tie-breaking; map serialization order is never policy order. In this opt-in mode an exact base legacy deny is not an unoverrideable guard: a later explicit exception can replace it. Unknown versions and malformed patterns fail closed.

Layers do not override disabled tools, resource/path/external-directory/skill authorization, invalid or incomplete shell analysis, dynamic executable identity, or unresolved dynamic execution into automatic allow. Configured legacy allows retain their behavior for environment assignments and argument expansions; possible argv denials still fail closed. Redirections retain their path rules. After leaf resolution, whole-program aggregation remains `deny > ask > allow`: `allowed; denied` cannot launder a denied sibling. Policy identities include the ordered configuration, so a pinned policy does not silently acquire later exceptions. Deploy runtime support before emitting this configuration; old binaries must not be used to interpret advanced policies.

#### Variables before a command

A command with variables before it is matched by every layer like the command without them. When all
of its variables are on the short list below, the result is the same too:
`GIT_EDITOR=true git rebase --continue` is allowed when a later layer `"*" = "allow"` allows
`git rebase --continue`, and denied when a later layer denies that.

| Variables | Values |
|---|---|
| `GIT_EDITOR`, `GIT_SEQUENCE_EDITOR` | `true`, `:` |
| `EDITOR`, `VISUAL` | `true` |
| `PAGER`, `GIT_PAGER`, `GH_PAGER` | `cat` |
| `CI` | `1`, `true` |
| `GIT_TERMINAL_PROMPT`, `GIT_OPTIONAL_LOCKS` | `0` |
| `GH_PROMPT_DISABLED`, `NO_COLOR` | `1` |

Names and values match exactly. Each entry was reviewed: it makes no program run, load or read
something else, and weakens no check.

Every other variable or value may change which program runs or what it does, so the command also keeps
every restriction that names it, in whichever layer, although a later `"*" = "allow"` would lift it
without the variable. That includes harmless ones such as `RUST_LOG=debug`, because Bcode cannot
know what a variable means to a program. Variables that switch off a check, such as the one of TLS
certificates, are left out on purpose. To allow such a command, name the command itself in a later
layer.

#### Compiled policy reuse

The permission evaluator retains compiled command policies in the daemon's plugin
process, keyed by the exact base command tables and ordered layers (including
versions and actions). Sessions with identical policies share compiled snapshots;
configuration or runtime permission changes select a new snapshot. Invalid
snapshots fail closed with the compilation reason rather than using an older
valid policy. Cache entries are disposable and least-recently-used snapshots are
evicted; eviction never rejects a policy or invalidates in-flight evaluations.

There is no aggregate rule-count, layer-count, pattern-byte, compiled-state, or
regex-count ceiling. Individual patterns and regexes retain complexity/memory
budgets. Static executable indexes select relevant argv rules for evaluation and
preview while preserving sorted configuration locators and rule precedence.
Dynamic executables and oversized subjects retain conservative deny handling.

#### Non-executing preview

```sh
bcode permission check --agent build --command 'git --no-pager commit -m example' --json
```

This read-only interface parses the supplied string and calls the agent-policy service; it never runs the command. It previews the effective **declarative** policy through the enforcement evaluator, not a separately implemented matcher. Output includes the decision, source spans, static/dynamic word metadata, assignment counts, and matched-rule locators. Layer 0 is the implicit base; subsequent indices identify explicit layers in list order. Rule indices refer to sorted keys within the named `command` or `command_patterns` map. Match entries identify broad rules, the winner, regex flags, and conservative dynamic handling without echoing argument or assignment values. A preview allow is not an execution grant: session-specific runtime rules, skill restrictions, resources, and other authorization still apply when an operation is actually requested. Use synthetic values when checking sensitive commands.

For Nix-generated configurations, keep ordered lists and advanced strings intact for Bcode. The shared Nix compiler lowers supported patterns centrally for OpenCode/Pi: finite literal expansions, diagnosed finite allow subsets, and conservative restriction globs. Required dynamic allows and ordered policies fail generation rather than silently broaden access; permission files do not need target-specific compatibility tables. Raw globs are not equivalent to Bcode's parsed operation facts. Serialize OpenCode output with the generator's backend-aware serializer to preserve rule precedence. Upgrade/build Bcode first, run non-executing checks and pure Nix tests, then separately review and authorize activation. No rebuild or switch is part of implementing these changes.

#### Canonical command candidates

Bcode retains the exact original command subject and may add narrowly reviewed aliases. Alias candidates participate in normal specificity matching and cannot erase a more specific restrictive match against the original subject.

The initial Git aliases remove only reviewed behavior-neutral global options before a subcommand: `--no-pager`, `--no-replace-objects`, `--literal-pathspecs`, `--no-optional-locks`, and explicit `--color=...`. Bcode does not remove behavior-changing options such as `-C`, `-c`, `--config-env`, `--git-dir`, `--work-tree`, `--exec-path`, or `--namespace`. Assignment-prefixed commands use the effective command matching described above; this does not add Git-specific option stripping.
Express policies for other Git global options explicitly, for example `"git <options>* push ..." = "deny"`. This generic options pattern deliberately retains both option/value interpretations; a deny can therefore conservatively reject a rare command whose directory or option value is named `push`. Read-only allows should use explicit option/value sequences instead of broad generic options.

The permission evaluator additionally derives restriction-only views for executable basenames and reviewed `command`, `exec`, `builtin` and `time` launcher forms. Views are derived from parsed words, retain original diagnostic spans, and can only make the effective command decision more restrictive. They never grant basename identity or authorize a wrapper by stripping its prefix. Assignment prefixes and supported `env` forms retain the effective-command matching described above, including existing allows; see [variables before a command](#variables-before-a-command) for when they also keep an earlier restriction. Both direct and wrapped `env` use the same reviewed option grammar, including static `-C`/`--chdir` values. Restriction views do not reapply universal legacy defaults such as `* = "deny"` or `* = "ask"` to invalidate an explicit grant for the original subject; command-specific restrictions still apply using the normal specificity and ordered-layer rules. In an ordered policy, later layers that match a view only through a universal rule can relax what the last command-specific rule restricts there. Only the last of these universal rules counts, and it relaxes to its own action: `* = "allow"` lifts the restriction, `* = "ask"` lowers a deny to ask, and `* = "deny"` leaves the restriction as it is, also when a universal rule between them allowed everything. So a layer that allows everything also holds for `GIT_EDITOR=true git rebase`, `command git rebase`, and `/usr/bin/git rebase`. A command-specific rule in the same or a later layer still restricts all these forms, and so does an unresolved possible restriction of any layer. Behind [variables](#variables-before-a-command) that are not on the reviewed list, a universal rule relaxes nothing. Unknown or dynamic launcher syntax fails closed; `command -v/-V` remains a nonexecuting query. Apart from [shell scripts](#shell-command-analysis), interpreter scripts and arbitrary wrappers are not recursively interpreted.

The optional cross-repository integration test `generated_nix_policies` accepts `BCODE_GENERATED_POLICIES_JSON`, a JSON object keyed by `normal`, `restricted`, and `yolo`, each containing the pure Nix-generated Bcode agent configuration with `bash` normalized to `command`. Run `cargo test -p bcode_agent_policy --test generated_nix_policies -- --ignored` with this environment variable set. It evaluates actual generated policies without executing their commands or activating Nix.

Rules that allow command runners or arbitrary execution remain powerful even when parsing is correct. Review broad rules for `python -c *`, `python3 -c *`, `cargo run *`, `go run *`, `find *`, `xargs *`, `curl *`, and `timeout *` carefully: each can execute arbitrary or mutating behavior. Bcode does not add implicit code-level allows for missing entries such as `printf *` or `command -v *`.

## Tool enablement

`[agent.<id>.tools]` maps exact model-callable tool IDs to booleans. Disabling a tool short-circuits the category rules with a hard `deny`. Enabling a tool only lets it run if the category rules also permit it. Removed shorthand IDs such as `bash`, `command`, `read`, `write`, or `edit` are rejected; use exact IDs like `shell.run`, `filesystem.read`, `filesystem.write`, and `filesystem.edit`.

A tool can also be named by an alias that its plugin declares or by its permission category, for example `edit` in the runtime state file. The most specific name decides:

1. The tool's own ID, if your configuration names it.
2. An alias that turns the tool off. When several aliases of a tool are configured, `false` wins over `true`.
3. The [built-in default](#built-in-defaults) for the tool's own ID. An alias that says `true` does not turn on a tool that this turns off; use the tool's ID.
4. An alias that says `true`, for a tool without a default.

A tool that you turn off is off in native agents too, wherever [your rules reach them](#deny-rules-and-the-settings-of-native-agents):

| Off in Bcode | Off in the native agent | In Claude Code | In OpenCode |
| --- | --- | --- | --- |
| `shell.run` or `command` | running commands | `Bash`, `Monitor` | `shell` |
| `filesystem.read` or `read` | reading and searching files | `Read`, `Grep`, `Glob`, `LS` | `read`, `grep`, `glob` |
| `filesystem.write` or `write` | writing whole files | `Write` | `edit` |
| `filesystem.edit` or `edit` | changing files | `Edit`, `MultiEdit`, `NotebookEdit` | `edit` |
| `web.fetch` or `web` | fetching web pages | `WebFetch` | `webfetch` |
| `web.search` | searching the web | `WebSearch` | `websearch` |

* This holds for `false` in the agent's `tools` and for an entry in `[tools] disabled`. For a native tool both names in a row are aliases, so `false` for either turns it off: `edit = false` with `"filesystem.edit" = true` leaves Bcode's edit tool on and the native one off. That holds too when the native tool itself has a name that Bcode uses, as the ID, the category or a declared alias of a tool, such as `edit`, `read` or `grep`: `true` for one name never undoes `false` for the other. Only a name that belongs to the native tool alone, such as `Edit` or `glob`, decides before both.
* Bcode's own `filesystem.grep` and `filesystem.find` are tools of their own; turn them off by name too.
* A tool that is off stays off when Bcode cannot make out what a call is for, such as a search whose path it cannot read. That goes for what an agent has off by itself too, as `plan` has everything that changes files.
* `[tools] default = "none"` does **not** stop native commands, reads and web searches, because you may want just the agent's own tools. To stop them, turn off `shell.run`, `filesystem.read` and `web.search` by name. Native writes, edits and web fetches that no rule matches do need Bcode's tool to be enabled, so `none` denies them unless `enabled` lists it.

An agent whose own `tools` map enables no tool that changes files (`filesystem.write`, `filesystem.edit`, `filesystem.multi_edit` and `vim_edit.apply` are `false` or missing) is also denied the shell equivalents `tee`, `touch`, `cp`, `mv`, `rm`, `mkdir` and `sed -i` in `shell.run`, even where `"*" = "allow"`. The built-in `plan` agent is one.

* A command rule that names the command wins, so `"mkdir *" = "allow"` or `"tee /tmp/*" = "allow"` permits what it matches. For `sed`, the rule has to name `-i` or `--in-place`, as in `"sed -i *"`.
* Only the agent's own map counts, with the built-in one below it for `build` and `plan`. The global `[tools]` selection takes tools away from an agent without making it a read-only one, and an agent without a `tools` map is not covered.
* It applies to the command itself, by any path, to the commands behind `env`, `command`, `exec`, `builtin` and `time`, and to those in substitutions and shell scripts.
* It only restricts: a command that it does not cover still needs a rule that allows it. Other programs can write files too, so allow only commands that you reviewed.
* A `sed` argument that is not known could be `-i`. Where that would edit a file, as in `sed s/a/b/ $files`, the command is denied as one that cannot be checked. Put `--` before such arguments: `sed -e s/a/b/ -- $files`.
* A redirection to a file is denied as always unless a `write` rule matches its path.

> **Upgrading:** earlier versions documented this denial for two tools and did not apply it. Name the commands that such an agent needs in its rules.

## Built-in defaults

Bcode starts from these built-in defaults:

| Agent   | `command` permission rules                                                                                    | `read` | `write`           | `edit`            | `external_directory` |
|---------|-------------------------------------------------------------------------------------------------------------|--------|-------------------|-------------------|----------------------|
| `plan`  | `* = deny`, plus `allow`: `cargo check`, `cargo test`, `git diff`, `git status` and `ls`, alone or with arguments, and `rg *`     | allow  | deny (tool off)   | deny (tool off)   | allow                |
| `build` | `* = ask`                                                                                                   | allow  | unmatched → ask   | unmatched → ask   | allow                |

Both agents also start with `web = { "*" = "ask" }`.

`[agent.<id>]` sections in `bcode.toml` are merged over these defaults key by key, so configure only what should differ: a rule replaces the built-in rule with the same pattern, and every other rule, tool and agent keeps its default.

## Custom agents

Any `[agent.<id>]` you declare is usable via `/agent <id>` in the TUI and the CLI. If no agent-profile plugin registers the ID, Bcode logs a warning at startup (`agent defined in bcode.toml but not registered by any agent-profile plugin`), and the agent won't appear in agent pickers, but policy evaluation and `/agent <id>` switching still work.

### Authorization fact schema migration

Shell authorization facts (`TOOL_POLICY_AUTHORIZATION_SCHEMA_VERSION`) and shell analysis (`SHELL_ANALYSIS_SCHEMA_VERSION`) are versioned and require parser-owned symbolic argument shapes. Older/future authorization versions and older/future analysis are rejected; missing shape fields never default to a permissive interpretation. Rebuild shell, default-agents, and other native consumers together with the host. No durable session history is migrated by this change. Policy/profile digests include the shell semantics version (`SHELL_POLICY_SEMANTICS_VERSION`) as well as configuration: policies pinned to earlier semantics fail policy-identity verification and require explicit reauthorization, not silent reinterpretation.

Existing declarative command wildcard syntax does not need migration. Runtime rules that were remembered from raw full commands or broadened first words remain ordinary wildcard rules, but users should review and remove misleading entries. New prompts identify the executable subject; broaden behavior deliberately with explicit command rules rather than relying on old first-word derivation.

## Runtime rule persistence


The TUI permission prompt offers an "always allow" / "always deny" action that writes a rule into a **runtime state file**, never into `bcode.toml`. This means Nix / home-manager users (and anyone with a read-only declarative config) can still click "always allow" without their config being touched.

The state file lives at `$BCODE_PERMISSIONS_STATE` if set, otherwise `$BCODE_STATE_DIR/permissions.toml`, otherwise `$XDG_STATE_HOME/bcode/permissions.toml`, otherwise `$HOME/.local/state/bcode/permissions.toml`. It uses the same `[agent.<id>.permission.<category>]` schema as `bcode.toml`, so rules can be promoted to declarative config by copying entries verbatim.

At load time, the state file is merged **on top of** `bcode.toml` per `(agent, category, pattern)`. State entries win over same-pattern declarative entries, and commands that the state denies stay denied under every [command layer](#precedence). Patterns present only in declarative config survive untouched.

The rule is scoped to the currently selected agent, with category inferred from the tool:

* `shell.run` → `command`. Persists the relevant executable subject shown in the permission prompt. Broaden command permissions deliberately with an explicit wildcard rule; Bcode does not derive remembered rules from assignment prefixes, shell keywords, dynamic executable names, or malformed raw fragments.
* `filesystem.write` → `write` (literal path).
* `filesystem.edit`  → `edit` (literal path).
* `filesystem.{read,list,find,grep,stat,exists}` → `read` (literal path).

Filesystem paths are persisted literally by default because implicit directory globs can grant unintended access. To broaden a persisted path rule, edit the state file (or `bcode.toml`) directly — for example, replace `"/work/repo/src/foo.rs" = "allow"` with `"/work/repo/src/**" = "allow"`.

The CLI equivalent also writes to the state file:

```sh
bcode permission add --agent build --category command --pattern 'cargo *' --action allow
```

### Promoting runtime rules to declarative config

Because both files share the same schema, promoting a runtime rule into your declarative `bcode.toml` is a straightforward copy: open `$BCODE_STATE_DIR/permissions.toml`, pick the `[agent.<id>.permission.<category>]` entries you want permanent, and move them to your `bcode.toml`. Deleting them from the state file afterward keeps the two sources in sync.

### Why state wins

If your declarative config sets `"rm -rf /" = "ask"` and you then click **always allow**, the state file records `"rm -rf /" = "allow"` and it will win. That is deliberate: declarative config that opts into `ask` has already delegated the final decision to you. To make a rule truly unoverridable from the TUI, declaratively set it to `allow` or `deny` — the TUI never prompts for rules the evaluator short-circuits, so no "always allow" button can be clicked for them in the first place.

## Precedence

The effective policy for an agent comes from these sources, merged in order (later sources override earlier ones key by key, so per `(agent, category, pattern)` for rules):

1. The [built-in defaults](#built-in-defaults).
2. `$XDG_CONFIG_HOME/bcode/bcode.toml` (or `$HOME/.config/bcode/bcode.toml`) — declarative user config.
3. `<repository>/bcode.toml`, then `<repository>/.bcode/bcode.toml` — per-project declarative overrides.
4. Runtime permissions state file (see [Runtime rule persistence](#runtime-rule-persistence)) — highest priority.

With [ordered command layers](#opt-in-ordered-command-policy), a `command` or `command_patterns` rule of
source 4 that says `deny` also stands in a layer after all others, so no layer lifts it. Its `allow` and
`ask` rules stay in the base layer, where a later layer can still override them: they cannot lift what a
layer denies.

A source never removes rules for other patterns that an earlier source set. To undo such a rule, set the same pattern to another action.

### When the configuration cannot be read

A mistyped action, a restriction whose pattern is not a valid glob, or a damaged file never turns your other restrictions off:

* **What can be read stays in force.** Only the entry that cannot be read is left out, in either file. A `command_policy` with a mistake is left out as a whole, because its layers count only together. A file that is not TOML at all is left out as a whole. Rules that deny still deny.
* **Everything that changes something asks**, even where a rule allows it, because the entry that cannot be read may forbid it. That covers writes, edits, shell commands, web requests and mutating tools.
* **Reading** follows the rules that can be read. It asks as well when a whole file cannot be read, or when the entry that cannot be read is one of `read`, `external_directory` or `tools`, or a whole `agent`, `agent.<id>` or `permission` entry that could hold them, for any agent. A search counts as reading, and while reading asks for such a reason, native agents also get Bcode's `filesystem.grep` and `filesystem.find`. The saved tool output of its own session stays readable for the artifact tools, unless a rule that can be read decides otherwise.
* **Claude Code** calls that ask for one of these reasons are asked about, whatever Claude Code's own settings allow. What a rule that can be read denies is refused.
* **Only a person answers.** [Turn pre-approvals](#turn-pre-approvals) do not answer these questions, and the answer cannot be remembered. An [agent that nobody attends](#agents-that-nobody-attends) is refused instead. In [permission bypass](#runtime-session-permission-mode) nothing asks, as always.
* **The session shows a note** that names the entry and the file. It stays in the session's history, and the model does not see it. A problem that lasts is told once, not at every call; the session may be told again after the daemon restarts, or when the problem comes back. `bcode permission status` lists the problems of the daemon's own configuration.
* **Pinned policy profiles** do not match such a policy, so work that is pinned to one is denied until the file is corrected.

A key that Bcode does not know, such as a misspelled category, is ignored without a note, because it may belong to another version.

Most commands refuse to start with a `bcode.toml` that cannot be read. The rules above are for a file that breaks while Bcode runs, and for the runtime state file.
