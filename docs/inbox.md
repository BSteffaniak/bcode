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
their run.

### Native agents

What a native agent (Claude Code, Codex, Antigravity, OpenCode) asks through its own harness is listed
beside what Bcode's tools ask, as soon as the daemon has recorded it. What the agent's rules or a
permission bypass answer is not listed: the daemon delivers that answer, with or without a client.
Only when it could not send it at all does the request appear here.

* An approval is a `permission` with the native tool and its input. Approve or deny it like any
  other; there is no rule to remember.
* A question or a request for assistance is a `question`. Answer it in its session, or with
  `bcode interaction respond <id> --payload <file>`. The payload names a `choice` by its id, gives
  a free `text`, or both.

Their ids start with `native-` and stay the same while the request waits. The answer goes to the
native agent through the same admission as an answer in the session, from any directory.

A native request takes one answer. When the answer was recorded but did not reach the native agent
for certain, the request is no longer listed, and `bcode session activity` names it as an issue. If
the agent still waits, interrupt its turn.

Requests of native agents are listed only to clients that name `cap=native_requests` in their
handshake, as every client of this version does. An older one shows them in its session view only.

### Workflow agent steps

A workflow agent step whose session waits on a person appears here as that session's permission
or question, not as a separate item: approving or answering it is what unblocks the step. The
item carries the run, task and step (its `workflow` context, derived from the agent steps of the
inspected active runs), its detail starts with `Workflow: <definition> (run <id>)` and
`Step: <step>`, the list shows `workflow <definition> run <id> step <step>`, and `open --run`
opens the run. The workflow side reports the same wait as an annotation on the step
([blocked on a person](workflows.md#blocked-on-a-person)): the run list's `⚠N`, the graph marker,
`blocked_on_person` in the run summary, the run card and `bcode workflows watch`/`bcode goal`
output. Those are views of the step, not inbox items, so the attention indicator and the inbox
summary count the request once. `/workflows` and those commands name requests with the inbox's
ids and commands (`perm:<id>`, `bcode inbox approve <id>`), built with the same item builders
(`AttentionItem::from_permission`/`from_question` in `bcode_inbox_plugin_models`), and decide
permissions through the same owner call as `bcode inbox approve|deny`. Items are observations: one may be resolved elsewhere before you act on it, and the
inbox then says so.

Tools pre-approved for a run when it was launched
([pre-approving tools for a run](workflows.md#pre-approving-tools-for-a-run)) do not ask in its
agent sessions, so they never become inbox items; everything else the run's agents ask still
appears here.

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

`alt+i` in the chat (action `tui.inbox.open`, scope `chat`) opens the surface directly; rebind it
under `[tui.keybindings.scopes."chat"]`, or unbind it with `"alt+i" = ""`.

The surface refreshes every two seconds while open and immediately after each action. The
selection follows the selected item across refreshes; when that item is resolved, the selection
stays at the same position. Answers to gates whose schema asks for a string are sent as typed;
other gates take JSON, and invalid JSON is refused rather than sent as text.

## Notifications

The TUI tells you when something waits on a person even while the inbox is closed. All of it is
presentation in that terminal: it never changes what is pending or how an item is resolved.

* **Status-line indicator.** While anything is pending daemon-wide, the status line shows, for
  example, `⚠ 1 approval, 2 questions (1 for you) · alt+i inbox`. "For you" counts the items
  related to the session the TUI shows (see [Order and scope](#order-and-scope)); with any such
  item the indicator uses the warning color. Narrow terminals get shorter forms, in order:
  `⚠ 1 approval, 2 questions (1 for you)`, `⚠ 3 waiting (1 for you)`, `⚠ 3 (1)`, and the
  indicator disappears only when even that does not fit. It is shown whatever status segments
  the theme selects, and gives way after every optional segment.
* **Arrival notices.** When a new item appears, a one-time notice is added to the transcript (it
  is not saved to the session): the kind and one-line summary, where it comes from (session,
  workflow run and step), and how to act (`/inbox`, or the item's `bcode inbox approve|deny|
  answer|open` command). Several items appearing together share one notice. Items from the
  session the TUI shows are not noticed, since that session's own UI already shows them; nor are
  requests routed to it (a sub-agent's or a workflow agent step's), which pop up there too. When
  the TUI starts, what is already waiting is summarized in a single notice instead.
* **Session badges.** The session picker and the child monitor (`ctrl+g`) mark sessions with
  pending items: `Needs you` (or `3 need you`; a narrow monitor shows `◆`).
* **Desktop notifications.** An approval or question that is related to the shown session and
  still pending after five seconds raises one desktop notification through the terminal (`OSC 9`
  by default), once per item. Items already waiting when the TUI started are announced by the
  startup notice instead. Workflow gates do not notify by default: they are deliberate pauses in
  a run, not a tool blocked mid-call. Inside tmux the sequence is passed through to the outer
  terminal (tmux needs `allow-passthrough on`). Terminals that do not support the sequence
  ignore it. Nothing is written when no TUI is drawing to a terminal (command-line use, tests).

The TUI reads the `summary` operation every three seconds, and sooner after a permission is
requested or resolved in the shown session; a poll never blocks drawing or input. Notices,
badges and desktop notifications cover the items the summary lists (the first 16 in inbox
order); the indicator counts everything. When the inbox plugin is disabled or the daemon cannot
be reached, nothing is shown, no error is reported, and polling slows to every fifteen seconds.

```toml
[notifications]
indicator = true            # status-line indicator and session badges
notices = true              # arrival and startup notices in the transcript
desktop = true              # desktop notifications through the terminal
desktop_protocol = "osc9"   # or "osc777" (notify;title;body)
bell = false                # also ring the terminal bell
delay_ms = 5000             # how long an item stays pending before it notifies
desktop_scope = "mine"      # or "all": every pending item, not only related ones
poll_interval_ms = 3000     # at least 1000

[notifications.kinds]       # which kinds notify (desktop and bell)
permission = true
question = true
workflow_gate = false
```

With `desktop_scope = "mine"` (the default) only items related to the shown session notify, so
several open terminals do not all notify for the same item; a TUI showing no session notifies for
nothing. Turning `indicator`, `notices`, `desktop` and `bell` all off stops the polling.

## Summary service

The plugin serves `inbox/v1`, declared in BPDL (`plugins/inbox-plugin/models/bpdl/inbox.bpdl`),
with one operation, `summary`, for cheap indicators such as a status line. Typed callers send the
generated client's checked frames; a JSON caller (`bcode plugin call`) sends the operation's
parameters, `{"request": SummaryRequest}`. Request (`SummaryRequest`, every field optional):

```json
{ "session_id": "<optional viewing session>", "limit": 3 }
```

Response (`InboxSummary`):

```json
{
  "version": 1,
  "viewer_session_id": "…",
  "counts": {
    "total": 4, "mine": 1,
    "by_kind": { "permission": 2, "question": 1, "workflow_gate": 1 },
    "by_session": { "…": 3 }
  },
  "items": [ {
    "id": "perm:perm-…", "kind": "permission", "group": "mine", "summary": "shell: cargo test",
    "session_id": "…", "workflow": { "run_id": "…", "step_key": "build" },
    "actions": ["approve", "approve_and_remember", "deny", "open_session"]
  } ],
  "diagnostics": []
}
```

`items` are the first `limit` items in inbox order (default 3, at most 16), each with its session,
workflow context and actions when known. `by_session` counts items by the session they come from,
for at most 64 sessions (the first in inbox order). Requests outside the contract are refused
by the generated decoding; reading pending state fails with `unavailable` or `failed`. The service runs in the
daemon and reads pending state through the same application operations a client uses, as a
client of the daemon serving its state location; it releases its connections after each call so
it never keeps the daemon attached.
