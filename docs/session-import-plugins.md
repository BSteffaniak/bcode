# Session import plugins

Bcode can discover conversations created by other coding agents and import a selected conversation into a native Bcode session. The bundled distribution includes importers for Claude Code, Codex, Pi and OpenCode, and an importer for conversation files written by the Bcode SDK (`sdk-json`).

Import is a one-time copy, not synchronization. After import, continuation uses Bcode's selected provider, agent, tools, and permissions. External tool calls become inert history and are never replayed.

## Use the TUI

Open the [session list](sessions.md). It has the sessions that other agents' programs began in this
directory. To search for them again, run:

```text
/rescan-imports
```

The command searches again, waits for the result, and shows how many sessions each source offers or why a source failed.

Their rows say which program they are from and that they open as a copy. `Enter` loads the session through the source plugin, creates a normal Bcode session, records import provenance, and switches to the new session. A notice in the session lists what could not be represented exactly and what happened to an earlier import.

## Use the CLI

List available import sources:

```sh
bcode session import sources
```

Discover candidates from one source:

```sh
bcode session import discover --source claude-code
bcode session import discover --source codex
bcode session import discover --source pi
bcode session import discover --source opencode
```

With thousands of sessions the command lists the newest that fit its response. Older ones can
still be imported by their id, and `--diagnostics` tells how many are not listed.

A source that cannot be read does not stop the others. The list then has a row for it that says so.

Include bounded source diagnostics:

```sh
bcode session import discover --source pi --diagnostics
```

Import one external session:

```sh
bcode session import open --source claude-code <external-session-id>
bcode session import open --source codex <external-session-id>
bcode session import open --source pi <external-session-id>
bcode session import open --source opencode <external-session-id>
```

Import from an OpenCode database you name:

```sh
bcode session import file --source opencode --session <session-id> path/to/opencode.db
```

Without `--session`, a database with one session imports it, and one with several lists their ids
and titles. A session you continued in OpenCode since its import counts as different content.

## Import SDK JSON conversation files

Applications that embed the Bcode SDK keep conversations as `PersistedSession` JSON files (for
example through `LocalSessionStore`). The `sdk-json` source imports files you name; it has no
default roots and never scans directories:

```sh
bcode session import file --origin bdata --origin-name bdata conversations/*.json
```

* Each file becomes its own canonical session with import provenance and, when given, the
  application origin. Failures are reported per file and the other files continue.
* Files are only read. Importing the same content again returns the existing session; a file
  with the same session id but different content is reported as a conflict and nothing is merged.
* Text turns become messages, tool calls and results become inert history, images become a note,
  and persisted memories are imported as their messages, each with a warning.
* Disable it like any bundled plugin (`bcode.sdk-session-import`).

## Claude Code and Codex sessions

Both importers (`bcode.claude-code-session-import` and `bcode.codex-session-import`) read the
session logs of the other agent and nothing else:

* Claude Code: `projects/*/*.jsonl`. Subagent logs (`agent-*.jsonl` and deeper directories) are
  not sessions.
* Codex: `sessions/<year>/<month>/<day>/rollout-*.jsonl`, and the same files compressed to
  `.jsonl.zst`. Rollouts of subagents are not sessions, and archived sessions are not listed.

Discovery reads at most the first 256 KiB and the last 64 KiB of each file. The title is the name
the user gave the session, else the one the agent made up, else the first prompt. For a compressed
rollout only the beginning is read, so a later name is not seen.

Files are opened for reading only. A path outside the configured directories, or behind a
symbolic link below them, is refused, so sign-in files and settings are never read.

### What is kept

| Source entry | In Bcode |
| --- | --- |
| Text of the user and of the assistant | Messages under the same speaker |
| A prompt queued while Claude worked | User message |
| Slash commands and `!` commands of Claude Code | User message such as `/model opus` or `!git status` |
| Readable reasoning or reasoning summaries | Reasoning |
| Tool calls, results and whether they failed | Inert history |
| Tool calls the model provider ran itself (web search, image generation) | Inert history; Codex records only their status |
| Model, whenever it changes | Model change; continuing uses Bcode's own selection |
| Time and identity of each entry | Provenance of the imported event |
| Compaction with a readable summary | Compaction at the same place; the history before it stays readable |
| Turns taken back in Codex | Kept in the order of the file; a note marks the place |

A tool call without a result, for example in a session that is still running, is closed as failed.
No imported call is open, and none ever runs.

Codex records the outcome of a tool call only for some tools: an exit code above the output of a
command, or a success flag. A result without either ends with "Codex did not record whether this
call succeeded", since Bcode's history knows only failed and not failed. The import reports the
number of such results.

### Rewound Claude Code sessions

After a rewind the log holds the abandoned messages, too. The import follows the branch that Claude
Code itself would resume, and only that becomes history and model context. A note in the history
tells how many messages of abandoned branches were left out; the source keeps them. The title is
the first prompt in the file when the session has no other, even if that prompt was rewound.

### What is not kept

The import reports these with their number:

* messages of branches abandoned by a rewind in Claude Code;
* side chains and messages between agents;
* images, with a note in their place;
* text that the other agent added for the model, such as `AGENTS.md`, reminders, environment,
  command output and the files and selections of an IDE;
* reasoning that the source keeps only encrypted;
* compactions whose summary the source keeps only encrypted (the history before them is kept);
* messages of Claude Code itself, such as API errors;
* damaged lines, lines over 64 MiB, and an unfinished last line;
* repeated entries and tool results, and entries and content blocks of an unknown kind.

These are left out without a count: token usage and cost, permission and file-history state,
progress and display events that repeat the conversation, and large tool results that Claude Code
moved to a file of its own (the preview in the session is kept).

An import is a copy of the moment. Importing the session again returns the first copy, also when
the other agent has continued it since. To take a newer state, delete the imported session first.

## Configuration

Session import and its automatic discovery are enabled by default:

```toml
[session_import]
enabled = true
auto_discover_on_startup = true
hide_already_imported = true

[session_import.claude_code]
enabled = true
path_mode = "defaults_and_custom"
paths = []

[session_import.codex]
enabled = true
path_mode = "defaults_and_custom"
paths = []

[session_import.pi]
enabled = true
path_mode = "defaults_and_custom"
paths = []

[session_import.opencode]
enabled = true
path_mode = "defaults_and_custom"
paths = []
```

With `auto_discover_on_startup = true`, the first session list after the daemon starts looks for
importable sessions. With `false` it lists only Bcode's own sessions, until you ask for others with
`/rescan-imports` or `bcode session refresh`; from then on they are listed until the daemon stops.
`bcode session import` works either way.

The daemon decides this for all its clients, as it does with `enabled`. It reads the setting from
your `bcode.toml` and from the directory and environment it was started in, not from the project file
or the options of a client that connects later, so set it in your own `bcode.toml`. While the daemon
cannot read its configuration, for example because of a typing error, automatic discovery is on.

`path_mode` accepts:

* `defaults_only`
* `custom_only`
* `defaults_and_custom`

The default root of Claude Code is `projects` below `CLAUDE_CONFIG_DIR`, or `~/.claude/projects`. The default root of Codex is `sessions` below `CODEX_HOME`, or `~/.codex/sessions`. The variables are read from the daemon's environment. A path in `paths` stands for such a `projects` or `sessions` directory itself.

Pi's default root is `~/.pi/agent/sessions`. The OpenCode importer checks `~/.local/share/opencode/opencode.db` and `~/.local/share/opencode/opencode-stable.db`. Set `custom_only` when Bcode should scan only explicitly listed roots.

Import plugins do not recursively scan arbitrary home directories. They inspect known application roots or configured paths, and they read source-owned files without modifying them.

## Earlier imports

One import runs at a time and waits for the session catalog, so a conversation is not imported
twice. An import is stored whole or not at all.

Importing a conversation from the list again returns the session of the first import. Sessions
that an earlier version of Bcode imported from Pi or OpenCode can be cut short, and those from
OpenCode show the user's prompts as replies. They are returned unchanged with an
`unverified_earlier_import` warning. To replace such a session, delete it and import the
conversation again; anything added to it in Bcode is lost.

## Normalization

The shared import contract can represent:

* user and assistant messages;
* reasoning and token usage;
* tool requests and results;
* model and agent changes;
* context compaction;
* system messages.

When source data cannot be represented exactly, the importer emits an `ImportWarning` and may add a visible system message for continuity. For example, referenced image blocks may be reported as lossy when their source artifacts are not copied.

Tool call ids that a source repeats get a suffix (`_2`), because a session holds each id once. When the
last agent of a conversation does not exist in Bcode, the session continues with the default agent
(`unknown_agent`).

The OpenCode importer reads both storage layouts: `session`, `message` and `part` of version 1, and
`session_v2`, `session_message` and `session_part` of version 2:

* Attachments are named in the message they belong to; their content is not imported.
* A shell command of the user becomes the message `!command`. Its output, the text of skills and
  context that OpenCode added become the results of closed tool calls (`opencode_shell`,
  `opencode_skill`, `opencode_context`, `opencode_update`).
* A compaction keeps the messages and tool results that OpenCode kept beside its summary.
* Messages undone in OpenCode are left out and counted (`undone_messages`).
* Token usage is converted to Bcode's counts: input includes the cache, output the reasoning.

Its system messages hold only text that the importer itself wrote.

## Architecture boundary

Import plugins implement the versioned `session-import/v1` service, declared in BPDL (`packages/session-import/bpdl/session-import.bpdl`). Plugins own source discovery and decoding; the Bcode server owns duplicate detection, provenance, and canonical session creation. Import plugins never write Bcode's canonical event history directly.
