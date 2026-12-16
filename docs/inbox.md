# Inbox

The inbox shows everything in the daemon that is waiting on a person, in one place, and lets you
act on it. It exists because a request made far from your terminal (for example by an agent step
of a workflow run) can otherwise block silently until someone knows to run
`bcode permission list`.

The inbox is the bundled `bcode.inbox` plugin (`plugins/inbox-plugin`). It is enabled by default
and can be disabled like any bundled plugin; nothing else depends on it.

## What it lists

The inbox aggregates three existing daemon-wide sources. It owns no pending state of its own.

| Kind            | Source                                                | Id form                              |
| --------------- | ----------------------------------------------------- | ------------------------------------ |
| `permission`    | pending permission checkpoints (`bcode permission list`) | `perm:<permission id>`             |
| `question`      | pending tool exchanges: questions and forms (`bcode interaction list`) | `ask:<exchange id>` |
| `workflow_gate` | open approval and input gates of active workflow runs | `gate:<run>:<task>:<signal>/<key>`   |

Each item (`AttentionItem` in `bcode_inbox_plugin_models`) carries its kind, the session it comes
from and that session's title when known, the workflow run, task and step when known, a one-line
summary (for permissions, the tool and its most telling argument), the full request (for
permissions, the complete arguments exactly as `bcode permission list` shows them), the time the
wait began when the source records one, and the actions that apply.

Permissions and questions do not record when they were made; workflow gates report the start of
their run. Items are observations: one may be resolved elsewhere before you act on it, and the
inbox then says so.

When the workflow plugin is disabled or a run cannot be read, the inbox still lists everything
else and reports the gap as a diagnostic (a `note:` line, or `diagnostics` in JSON). Reads are
bounded: at most 32 active runs are inspected and 64 session summaries read per refresh; anything
left out is reported, never silently dropped.

## Order and scope

Everything pending in the daemon is shown; nothing is hidden. Items related to the viewing
session are listed first:

* requests from the session itself;
* requests whose source routed its notifications to the session;
* requests from the session's descendants (child sessions, their children, and so on);
* requests from workflow runs the session (or a descendant) started, including the sessions of
  those runs' agent steps, and those runs' gates.

Everything else follows. Within each group, items with a known start time come first, oldest
first; the rest keep the order their source lists them in. In the TUI the viewing session is the
one `/inbox` was opened from; on the command line it is `--session <id>`. Without one, all items
form a single group.

## Actions

Every action is resolved through the item's own source; the inbox grants no authority.

| Action                | Applies to                    | Resolved by                                          |
| --------------------- | ----------------------------- | ---------------------------------------------------- |
| approve               | permissions, approval gates   | the permission owner / the workflow engine (signal)  |
| approve and remember  | permissions whose policy offers it | the permission owner, as `bcode permission approve --remember` |
| deny                  | permissions, approval gates   | the permission owner / the workflow engine           |
| answer                | input gates                   | the workflow engine (signal with the value)          |
| open session          | items with a source session   | the host opens the session                            |
| open run              | items in a workflow run       | the `/workflows <run>` surface                       |

Questions and forms are schema-driven, so they are answered in their session's own UI (open the
session), or with `bcode interaction respond <exchange id> --payload <file>`.

## Command line

`bcode inbox` needs the daemon (it starts it as other daemon commands do).

```sh
bcode inbox [--session <id>] [--json]      # list, grouped; --json prints the InboxSnapshot
bcode inbox show <id> [--json]             # one item in full
bcode inbox approve <id> [--remember]      # permission or approval gate
bcode inbox deny <id>
bcode inbox answer <id> <text>             # input gate, text sent as a JSON string
bcode inbox answer <id> --json <value>     # input gate, any JSON value
bcode inbox open <id> [--run]              # open the item's session (or its workflow run)
```

`<id>` is an item id, a unique prefix of one, or a permission or exchange id as
`bcode permission list` and `bcode interaction list` print them. A query matching more than one
item is refused and the candidates are listed. Each listed item shows the commands that act on
it. Every error says what to do next.

`--json` prints the versioned `InboxSnapshot` (`version: 1`): `viewer_session_id`, `items` in
inbox order, and `diagnostics`. Fields may be added within a version; removing or changing the
meaning of a field or enum value bumps it.

## TUI

`/inbox` (or "Inbox: Open" in the palette) opens the inbox surface: the item list grouped
"related to this session" then "everything else", a detail pane with the selected item's full
request, and a key-hint bar showing only the actions that apply to the selection. Wide terminals
place the detail beside the list; narrower ones place it below, and short ones show the list
alone. The list drops its kind, origin and age columns below 60 columns.

Default keys (scope `inbox`, configurable under `[tui.keybindings.scopes."inbox"]`, see
[TUI keybindings](tui-keybindings.md)):

| Key            | Action             |
| -------------- | ------------------ |
| `up`/`k`, `down`/`j`, `home`, `end` | move the selection |
| `a`            | approve            |
| `m`            | approve and remember |
| `d`            | deny               |
| `i`            | answer an input gate (`enter` sends, `esc` cancels; scope `inbox-answer`) |
| `o`/`enter`    | open the item's session |
| `w`            | open the item's workflow run |
| `pageup`/`pagedown` | scroll the detail |
| `r`            | refresh now        |
| `q`/`escape`   | close              |

The surface refreshes every two seconds while open and immediately after each action. The
selection follows the selected item across refreshes; when that item is resolved, the selection
stays at the same position. Answers to gates whose schema asks for a string are sent as typed;
other gates take JSON, and invalid JSON is refused rather than sent as text.

## Summary service

The plugin serves `bcode.inbox/v1` with one operation, `summary`, for cheap indicators such as a
status line. Request (`SummaryRequest`, empty payload allowed):

```json
{ "session_id": "<optional viewing session>", "limit": 3 }
```

Response (`InboxSummary`):

```json
{
  "version": 1,
  "viewer_session_id": "…",
  "counts": { "total": 4, "mine": 1, "by_kind": { "permission": 2, "question": 1, "workflow_gate": 1 } },
  "items": [ { "id": "perm:perm-…", "kind": "permission", "group": "mine", "summary": "shell: cargo test", "session_id": "…" } ],
  "diagnostics": []
}
```

`items` are the first `limit` items in inbox order (default 3, at most 16). Errors use the codes
`invalid_request`, `unavailable`, `unsupported_operation` and `failed`. The service runs in the
daemon and reads pending state through the same application operations a client uses, as a
client of the daemon serving its state location; it releases its connections after each call so
it never keeps the daemon attached.
