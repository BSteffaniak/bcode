# Native delegation

An agent in a Bcode session can delegate a self-contained task to a fresh Bcode child session
through tools, instead of running `bcode` through the shell. The child is created and run by the
same daemon, in the same state location, under host authorization. The agent receives typed,
bounded results.

## Tools

The bundled harness plugin (`bcode.harness`) offers the tools. Native delegation is enabled by
default; external coding agents remain available as configured targets of the same tools (see
[managed external sessions](managed-external-sessions.md)).

| Tool | Purpose |
| --- | --- |
| `harness.delegate` | Create a child of this session, submit `prompt` as its first turn and return its `session_id` immediately. |
| `harness.wait` | Block until any (default) or all named children settle, fail or need attention, or a timeout passes. Accepts queued task IDs (see [work queue](#work-queue)). |
| `harness.result` | Summarize one child: status, latest assistant text, pending prompts. Accepts a queued task ID. |
| `harness.continue` | Submit the next turn to a child. |
| `harness.interrupt` | Interrupt a child's active turn, or one that a daemon restart left behind, and clear its queue. Fails with `native_delegation_not_running` when there was nothing to stop, and with `native_delegation_interrupt_failed` when the child could not be reached. |
| `harness.context` | This session's ID, parent, depth, workspace, model, agent profiles, children, limits, and whether and how much it can still delegate. |
| `harness.enqueue` | Queue one or more Bcode child tasks the host starts as lanes free up (see [work queue](#work-queue)). |
| `harness.queue` | This session's queue: each task's state and the target concurrency. |
| `harness.dequeue` | Cancel or reprioritize queued or blocked tasks. |
| `harness.dispatch` | Set the target concurrency, or pause and resume dispatch. |
| `harness.ledger` | Record the user's requested outcomes and keep their states current (see [outcome ledger](#outcome-ledger)). |

`harness.delegate` targets a Bcode child when `instance_id` is `"bcode"`, or when it is omitted
and no default external instance is configured. Bcode-child-only options:

* `title`, `agent` (an agent profile), `model` (resolved through the model catalog), `cwd` (an
  absolute working directory) and `worktree` (`cwd` must be the top directory of an existing Git
  checkout: a worktree of the parent's repository or of another local repository). A `cwd` outside
  the parent's workspace is declared to the permission policy as a path, by its canonical name, so
  the agent's `external_directory` rule allows, asks about or denies it like any other tool's
  external path. For queued tasks that decision is made when they are enqueued.
* `worktree_name`: create a new Git worktree for the child and run it there (see
  [worktree-backed children](#worktree-backed-children)). Exclusive with `cwd` and `worktree`.
* `permissions`: `inherit` (default), `agent_profile` or `always_ask`. See below.
* `cancel_with_turn` (default `false`): whether interrupting the delegating turn interrupts the
  child.
* `notify_parent` (default `true`): whether this session receives
  [outcome notifications](#outcome-notifications) for the child.

Children run on the parent's provider, model and credential context unless `model` overrides the
model. That context comes from a client attached to the parent when one is; a parent with no
attached client (for example, one working in the background) supplies its own session selection,
so its children never fall back to the daemon's default auth profile. A `model` on the parent's
provider keeps the parent's credential context.

`harness.continue`, `harness.result` and `harness.interrupt` try the native interface first and
fall back to the external managed-session path for external children. `harness.wait`,
`harness.context`, the queue tools and `harness.ledger` apply to Bcode children only. The build
agent receives all of these tools (`harness.ledger` without a permission prompt, since it changes
only the session's own record); the plan agent keeps `harness.result`, `harness.wait`,
`harness.context` and `harness.queue` only, and reads the ledger's summary through
`harness.context`.

A delegated child's replies return to its parent's model rather than to a person, so plugin
prompt contributions for the child are asked with `audience = parent_agent` and can leave out
presentation meant for people. The page plugin, for example, adds no page guidance. The
audience comes only from the host-retained delegation intent; ordinary children created
without delegation are read by people and keep `audience = user`.

## Worktree-backed children

With `worktree_name`, the host creates a worktree of the parent's repository with
`bcode_worktree::create_worktree` before creating the child, and binds the child's working
directory to it. Creation uses the repository's `[worktree]` configuration (root, branch prefix,
setup; see [worktrees](worktrees.md)), the first free `name-N` when the derived directory or
branch is taken, and is serialized with the daemon's other worktree creations. The base is the
parent checkout's `HEAD` unless `worktree.base_ref` names an explicit base; uncommitted changes
are not copied. The delegate result reports `worktree.path`, `branch`, `base_commit` and
`created`, with cleanup guidance.

Use it when several children write concurrently, when they touch the same hot files, or for
maximum parallel throughput; integrate each child's branch afterwards (merge or cherry-pick).

* Credentials are resolved before anything is created on disk, and creation runs under the
  `harness.delegate` permission like any other mutation of this tool.
* Creation is refused with `native_delegation_disk_space_low` when the filesystem that receives
  the worktree (the configured worktree root, or its nearest existing ancestor) has less free
  space than `min_free_disk_bytes` (see [limits](#limits)). Nothing is created; the detail names
  the directory, the free space and the floor. The check runs under the creation serialization,
  so each creation sees the space earlier ones used. A reading is an observation, not a
  reservation: builds in running children can still fill the disk afterwards. A filesystem whose
  free space cannot be read does not refuse creation.
* An identical retry of a delegation whose child exists reuses that child and its directory; it
  never creates a second worktree. A retry after the worktree was created but the child was not
  creates the next free name.
* Delegation never removes worktrees or branches. When the child cannot be started after its
  worktree was created, the failure detail names the kept worktree. That includes a worktree whose
  setup failed: a child works unattended, so none starts there. Remove a worktree with
  `worktree.remove` (or `bcode worktree remove`) once its work is integrated; removal refuses
  uncommitted or unretained work unless forced, and keeps the branch. A finished child does not
  block it; one that still works or waits does, also when forced (see
  [worktrees](worktrees.md#sessions-in-a-worktree-that-is-removed)).

## Authority

Plugins reach the host through the `native-delegation/v1` interface. The route is offered
only to tool invocations, and the host binds every request to the invoking session and tool
call; the payload cannot name a different caller.

* A delegated child is an ordinary child of the invoking session (see
  [child sessions](child-sessions.md)). Its canonical creation event retains an immutable
  delegation intent: the producing plugin and invocation, the delegating turn, the permission
  policy and `cancel_with_turn`.
* Continue, result, wait and interrupt require that the session's canonical parent is the
  invoking session and that its creation retains a delegation intent. Plain children and other
  sessions are refused.
* Child identities are derived from the invoking session, tool call, target and prompt. An
  identical retry reconciles with the existing child instead of creating another. Reusing an
  identity with different options fails closed.
* A client cannot assert a delegation intent through composed spawning; only the host's
  delegation operation creates one.

## Permissions and interactions

Each child turn is admitted with a permission mode derived from the retained policy:

* `inherit`: the child bypasses permission policy only while the parent's delegating turn was
  admitted in bypass, has not been revoked, and the parent session is still in bypass. Stepping
  the parent out of bypass steps such children out at once. A child never runs with more
  authority than its parent. The mode is daemon memory only, like every runtime bypass.
* `agent_profile`: the child's agent policy applies; the parent's bypass is never inherited, so
  under a bypassing parent the child still stops to ask the user. The tool description tells the
  agent to choose it only when the user asked for a restricted child, or to keep a read-only
  agent read-only.
* `always_ask`: every tool call the tool marks as requiring permission asks the user, even when
  an agent preauthorization or remembered skill decision would allow it. Denials still apply.

A child whose agent has `refuse_instead_of_asking` never asks: what would ask is refused, see
[agents that nobody attends](permissions.md#agents-that-nobody-attends).

Child permission requests and questions are routed to the parent session's view through the
existing interaction route, so the user sees them there and can always answer. The daemon
authorizes the route from the child's retained delegation intent; see
[Interaction routing](permissions.md#interaction-routing) for every association it accepts.

The parent agent may answer too, with `harness.respond`; the first answer wins:

* **Approving** needs the authority to run that very call. The host accepts it only when the
  parent's own turn could run the call without asking the user: the turn and its session are in
  bypass, or the parent's agent policy, configuration and active skills allow the call outright. A
  call the parent would have to ask about, an uncertain policy result and a call outside a
  read-only parent's reach are refused, and the request stays with the user. Relative paths are
  judged from the parent's directory when the child works below it, otherwise from the child's.
* **Declining** widens nothing and needs no such authority. The child is told that the
  coordinating agent, not the user, declined, with the reason given.
* **`always_ask` children** are answered by the user only.
* **Questions** are answered with an offered option or free text. The producer validates the answer
  like the user's, and the child is told that the answer came from the coordinating agent.

Approving one request grants nothing beyond it: it does not put the child in bypass or store a
rule. The child's trace records the answering session.

`harness.continue` with `steer` hands a message to a child that is still working, at its next step.
It keeps the running turn's own permissions. An idle child starts its next turn as usual.

So a coordinator can judge or describe what is waiting, each pending entry in a summary carries a
bounded, single-line preview of what is asked (512 bytes per field):

* Permissions: `tool_name`, `arguments_preview` (a descriptive argument such as
  `command: …`, `path: …` or `url: …`, otherwise the compact arguments, with the values of
  secret-named fields such as `token`, `password`, `authorization` or `api_key` withheld),
  `policy_reason` and up to four `resources`.
* Questions: `prompt`, the question text found in the exchange payload, or nothing when the
  producer's payload has no recognizable question text. `harness.result` also carries the request
  itself (`request_json`, up to 4 KB, secret-named fields withheld), such as the offered options.

Previews are untrusted child output, as the user sees it in the parent's view. A
"waiting for an answer" notification names what is asked and the policy's reason.

## Cancellation

Parent lifecycle actions do not cancel children, with one opt-in exception: when the delegating
turn of a child created with `cancel_with_turn` is interrupted, the child's active turn is
interrupted and its queue cleared. The daemon records such children per turn; children it did not
record (for example after a restart) are found through a bounded scan of the parent's active
children and verified against their retained intent.

## Limits

```toml
[plugins.config."bcode.harness".native]
enabled = true            # offer Bcode children (default true)
max_depth = 4             # optional; unlimited when omitted
max_active_children = 32  # default 32
queue_concurrency = 4     # target concurrency of a new work queue (default 4)
min_free_disk_bytes = 4294967296  # free space new worktrees must leave (default 4 GiB; 0 disables)
```

* `max_depth` bounds how deep a delegated child may sit below its root session; a root session's
  child has depth 1. The check walks at most `max_depth` ancestors.
* `max_active_children` bounds a parent's simultaneously running, queued or waiting children.
  Counting reads bounded activity pages.
* `min_free_disk_bytes` is the free space the worktree filesystem must have for a new child
  worktree (`worktree_name`) to be created. The default, 4 GiB, is an absolute floor rather than a
  fraction of the disk: what runs out is room for one more checkout and its build outputs, which
  does not grow with disk size. Delegations without a new worktree are not checked.

Exceeding a limit returns a typed failure (`native_delegation_depth_exceeded`,
`native_delegation_active_children_exhausted`) the model can act on.

`harness.context` reports `can_delegate` (the calling turn's agent is offered `harness.delegate`
under the turn's tool policy and the depth limit allows another level), `remaining_depth`
(`max_depth - depth`; absent when unlimited), `active_children` and
`active_children_headroom` (how many more children may start now). It also reports `disk`:
`workspace_available_bytes` for the session's workspace filesystem, `worktree_root` and
`worktree_available_bytes` when new worktrees go to a different filesystem, `min_free_bytes`,
and `worktree_creation_refused` when a new worktree would be refused now. The plugin adds a
one-sentence `note` sizing worktree fan-out against the floor. The readings cost two volume
queries plus loading the repository's worktree configuration; an unreadable filesystem is
omitted.

## Failures

Invalid arguments are refused before permission is asked, naming the field and the reason, for
example `tasks[2].priority: invalid type: string "high", expected i32`.

Refused operations return a fixed `code` plus a host-authored `detail`: one line of at most 512
bytes built from fixed text, typed codes and caller-supplied identities, such as the inner
spawn stage and code of `native_delegation_spawn_failed`, why the parent's account cannot be
passed to a child for `native_delegation_account_unavailable`, what keeps the account busy for
`native_delegation_account_busy`, or why a worktree could not be
created or set up for `native_delegation_worktree_failed`. Details never contain provider, child or
external-agent output, and the plugin forwards them only from the native delegation interface;
managed external-session failures stay code-only.

A child's latest failed turn is reported in `failure`: the turn's recorded, normalized failure
message, or a description of its outcome when none was recorded.

### Transient failures

A turn whose model provider, account or credentials were unavailable (`ProviderUnavailable`,
for example "account credentials are unavailable") is reported with status `failed_transient`.
That outcome is recorded only while a turn prepares its model request, before any model output
or tool call. Recovery is `harness.continue` on the same child once the account is available: the
child keeps its transcript, so it resumes rather than restarts. Delegation does not resubmit such
turns automatically, because retry interpretation belongs to providers and the provider
runtime, an automatic resubmission would add an unobserved user turn to the child, and a
credential problem rarely clears within a short backoff. Spawning itself still retries
reconcilable creation and admission failures with the identical request, and waits up to 10 seconds
for a credential refresh that is in progress. A parent's account that no caller has verified since
the daemon started is verified again with the stored context of the parent's latest turn.

## Outcome notifications

When a delegated child's turn settles, fails, is interrupted, or starts waiting on the user, the
parent receives a [session notification](orchestration-runtime.md#1-session-notifications), so a
coordinator learns about finished lanes while it integrates or reviews instead of only inside
`harness.wait`. `harness.wait` keeps its contract.

* **Detection and authority are host-owned.** After a child's settlement is persisted, and when
  a child's turn registers a permission request or question routed to the parent, the host reads
  the child's retained delegation intent and its canonical parent link; both must name the same
  parent, and the intent must not opt out. Notifications go to that parent only. Nothing in a
  plugin's answer names a target session.
* **Wording is plugin-owned.** The host asks the plugin that delegated the child (the intent's
  producer) to compose the message through `child-outcome-notifier/v1`
  (`bcode_plugin_sdk::child_outcome`), passing the outcome and a bounded child summary whose
  latest result is cut to 1 KiB. The plugin may decline. The harness plugin writes a short update
  framed as an automatic message from Bcode: child ID and title, the failure or the pending
  request when there is one, a single-line preview of at most 600 bytes of the latest result
  (marked as untrusted child output), and a pointer to `harness.result`. Disabling the plugin
  disables its notifications.
* **Once per outcome.** The idempotency key is the child, its turn and the outcome, so a
  recovered or handed-off settlement is not reported twice. Waiting on the user is reported once
  per child turn, at its first routed request. A settled child that already has more input
  pending is not reported; its next turn is.
* **Not after a wait or result.** An outcome the parent already saw in a `harness.wait` or
  `harness.result` answer is not reported again. When either answer reports a settled, failed or
  interrupted turn, or a turn waiting on the user, the host records that child, turn and outcome
  (the notification's key) as observed by the parent, then cancels the matching notification if
  it is still pending, including the follow-up that replaced stranded steering. A notification
  produced afterwards for an observed outcome is not delivered, and one whose delivery raced with
  the observation is cancelled right after it is accepted. Activation and cancellation both hold
  the session's turn admission lock, so a notification is cancelled before a turn sees it or not
  at all. Observations are daemon memory (bounded to the most recent 4096): a notification
  delivered before the observation is a durable submission whose cancellation is durable, and a
  cancelled notification still counts as delivered. When the daemon ends just after the parent
  looked, or a restarted daemon routes a prompt again, the parent may be told once what it saw.
* **After its own children.** A child that settled while children of its own still work is reported
  when it settles after it was told of them. A failed or interrupted one is reported at once.
* **Tried again.** A notification that could not be delivered is tried again after one minute, and
  then after longer pauses of up to ten. Until the parent was told, a
  [reminder](session-persistence-architecture.md) of the child stays on disk, so the next daemon
  tells what one that ended did not.
* **Opt-out.** `notify_parent: false` is retained in the delegation intent. Only the opt-out is
  stored, and a child that records one requires the read-incompatible storage feature
  `delegation_notify_opt_out`, because earlier builds reject the field.

The settled-turn observer contract does not carry these: an interrupted turn's observers are
cancelled before they may request application work, and waiting on the user is not a settlement.

## Work queue

A coordinator may queue tasks instead of, or in addition to, delegating them directly. Each
`harness.enqueue` task takes the Bcode child options of `harness.delegate` (except
`cancel_with_turn`, since queued work outlives the enqueuing turn) plus:

* `key`: a name unique in the session's queue, named by `depends_on` and accepted by
  `harness.dequeue`;
* `priority` (default 0, between -1000 and 1000): higher starts first; equal priorities start in
  enqueue order;
* `depends_on`: keys of tasks already queued or earlier in the same call whose children must
  settle first (so dependencies cannot form cycles);
* `ledger_refs`: references to [outcome ledger](#outcome-ledger) items (item ids), stored with
  the task. They are not checked against the ledger, so tasks may be queued before their items
  are recorded.

A task's identity (`task_id`) is the child session it starts, derived from the enqueuing
invocation, the task's position and its prompt, so an identical retry finds its tasks already
queued. States are `queued`, `blocked` (with a host-authored `reason`), `started` (its
`child_session_id` is the `task_id`) and `cancelled`.

**Waiting on tasks.** `harness.wait` and `harness.result` accept a `task_id` wherever they accept
a child. The host looks the ID up among the caller's delegated children first and then in the
caller's own queue only; a task of another session's queue stays `native_delegation_not_found`.
Before its child starts, a task reports status `queued`, `blocked` (its reason in `failure`) or
`cancelled`, with its title. A wait keeps waiting for a queued task, follows its child once it
starts until the child settles, fails or needs attention, and returns a task that is or becomes
blocked or cancelled with that status, under the usual `until` and timeout. Queue changes publish
no activity, so a wait that follows a task also rechecks the queue every 500 ms. These statuses
are additions to `NativeChildStatus` that only queued task IDs produce, which earlier builds
refused as unknown sessions.

**Dispatch.** The host dispatcher starts the highest-priority queued task whose dependencies
settled whenever the session has fewer active children than its target concurrency (default
`queue_concurrency`, at most `max_active_children`) and dispatch is not paused. It starts the task
through the same path as `harness.delegate`: the same limits and reservations, credentials, worktree
creation, spawn, permission policy and interaction routing. A task whose start finds no free
delegation slot stays queued. A task whose new worktree is refused for low disk space
(`native_delegation_disk_space_low`) also stays queued, because freeing space can clear it:
blocking it would also block its dependents and need each one restored by hand. The pass stops
there, keeping priority order, and the session is told once per low-space episode (a `deferred`
notification with the refusal as its reason); the episode ends when a later start gets past the
space check. The task is retried at the next trigger, and every `harness.dispatch` call triggers a
pass, so a coordinator that freed space with nothing running retries with `harness.dispatch`
(for example `paused: false`). A session waiting for space does not keep the daemon from stopping
for idleness, but its marker stays, so the next startup retries it. A task whose parent's provider
account cannot be used right now (`native_delegation_account_busy`, for example during a
credential refresh) or cannot be passed on yet (`native_delegation_account_unavailable`) is
deferred the same way, and the dispatcher also retries by itself after 2 seconds, doubling to
5 minutes, because nothing announces that the account works again. A task that cannot start for
another reason, such as an account the configuration no longer has or a worktree failure, becomes
blocked with that reason instead of being retried. The dispatcher runs after
enqueue and dispatch changes, after a delegated child of the session settles (once the child's
runtime is idle, so the freed lane is visible), when a daemon recovers a session a stopped
daemon left behind, and at daemon startup for every session marked as holding dispatchable work.
A queue with queued tasks and dispatch not paused is marked by a small file in the session store's
`delegation-queues/` directory; startup scans it (bounded) instead of opening every session, so a
queue whose session a daemon released cleanly, as on a normal restart, dispatches again without
waiting for a queue change or child settlement. The marker only selects sessions to recheck: the
canonical queue event decides what starts, and a stale marker is removed after one queue read. One
pass runs per session at a time.

**Dependencies.** A dependency is satisfied when its child settled. A dependency whose child
failed or was interrupted, or a dependency task that was cancelled or is blocked, blocks its
dependents (transitively) instead of starting them. `harness.dequeue` with `reprioritize` returns
a blocked task to the queue; it is evaluated again on the next pass.

**Authority.** Dispatched children are delegated children of the session with an intent naming
the enqueuing plugin, the invocation `queue:<task_id>`, no delegating turn and the task's
permission policy. They run with the context the parent supplies to delegated turns, as for a
detached parent (see above), so dispatch works without a connected client. An `inherit` task
bypasses permission policy only when the enqueuing turn could pass bypass to children, has not
been revoked since, and the session is still in bypass; that link is daemon memory only, so after
a daemon restart queued `inherit` tasks start enforcing.

**Notifications.** Each start, each task found blocked, and each low-space deferral is reported to
the session through a [session notification](orchestration-runtime.md#1-session-notifications)
worded by the enqueuing plugin (`dispatch-notifier/v1` in
`bcode_plugin_sdk::dispatch_notification`). The idempotency key
`queue:<task_id>:<attempt>:<started|blocked>` delivers each at most once; the attempt grows each
time a blocked task is returned to the queue. A deferral's key adds the episode's start time
(`queue:<task_id>:<attempt>:deferred:<unix_ms>`); episodes are daemon memory, so a restarted
daemon may report a continuing low-space episode once more. The children's own outcomes are
reported as usual.

**Bounds.** At most 32 tasks per call and 1 MiB of prompt text per call, 64 queued or blocked
tasks, 128 retained tasks (the oldest finished tasks no open task depends on are dropped), 16
dependencies and 8 ledger references per task. Queued tasks of a session whose dispatch is not
paused keep the daemon from stopping for idleness; blocked tasks and paused queues do not.

Coordinators that never queue are unaffected: no queue state is written, and a child settlement
only checks, once per parent, that the parent has no queue.

## Outcome ledger

`harness.ledger` keeps the session's record of the outcomes the user asked for. Called without
changes it reads the ledger; otherwise it applies `changes` in order, all or none:

* `add` (`id`, `text`, optional `state`): record an outcome. `id` is short, stable and unique in
  the ledger; an identical retry changes nothing, other text under an existing id conflicts.
* `update` (`id`; `state`, `evidence`, `text`): `blocked` requires a `reason` and leaving it drops
  the reason; evidence entries are appended and the oldest beyond the bound are dropped.
* `link` (`id`; `tasks`, `children`): `tasks` (queue task IDs or keys) adds the item to each
  task's `ledger_refs`, reporting tasks it could not link as `skipped`; `children` must be
  delegated children of the session.
* `remove` (`id`): drop an item recorded by mistake.

States are `not_started`, `in_progress`, `delivered` (with evidence of how it was verified) and
`blocked` (with the reason). The host stores and summarizes; it never changes a state itself.
When a change newly blocks an item or changes its reason, the response lists its ID in
`verify_blockers` so the coordinator can check the reason before answering. Reads and unchanged
blockers do not trigger verification or extend the turn.
Each item is shown with its evidence, linked children and the queue tasks whose `ledger_refs` name
it. `harness.queue` adds the state and text of the items its listed tasks reference
(`ledger_items`); `harness.context` adds the ledger's counts and its open items (`ledger`).

The ledger is durable session state: canonical `outcome_ledger_changed` events, each holding the
whole bounded ledger, read as the latest such event (storage feature `outcome_ledger`, `compat`).
A turn does not end while items are actionable; see [open work](open-work.md).

**Coordinators only.** The ledger records the user's requested outcomes for the coordinating
session. A delegated worker reports its outcome, evidence and anything unfinished through its
final response, which is its handoff; the tool description and the default delegation guidance
say so. When the caller is a delegated child with no active
children and no queue tasks, the call still applies but the response sets `delegated_worker` and
the harness plugin adds a note pointing at the handoff. It warns rather than refuses because a
child that coordinates may record outcomes just before it delegates or queues its first task, and
a refusal would fail that call while a note costs an ordinary worker nothing.

**Bounds.** At most 64 items of 512 bytes, 4 evidence entries of 256 bytes per item, a 256-byte
reason, 16 linked children per item, and 32 changes per call. Sessions that never record outcomes
write no ledger state.

## Results

Summaries are bounded and non-mutating. They read observed activity, the child's first canonical
event and at most four 64-event pages of its history tail. They never replay a child's history.
`latest_result` is the latest assistant text of the child's latest turn (8 KiB at most) and is
untrusted child output. `settled` means idle, not accepted.

A `harness.wait` answer of a session that keeps a work queue or an outcome ledger also carries
`lanes`: active children, queued tasks and the actionable ledger items no active child or open
task covers (see [orchestration runtime](orchestration-runtime.md#3-work-queue-and-dispatch)).
The harness plugin turns it into a refill cue in `pipeline` when lanes are draining; child-outcome
and dispatcher notifications receive the same facts and cue.

`harness.context` lists direct children one page at a time (`children_limit`, 16 by default and 32
at most). `children_after` in the answer is the cursor of the next page. `compact: true` leaves out
latest results and keeps status, title, failure, pending prompts and `working_directory`.

`harness.wait` and `harness.context` render all listed children within one output budget (12 KiB), well inside the
host's projection of a tool result into model context, so no child is cut from the middle. Every
child keeps its `session_id`, `title`, `status`, `failure` and pending prompts (compacted when
several children are listed: shorter titles and failures, at most three pending entries with
shorter previews and a `pending_omitted` count). When even that would not fit, every child is
reduced step by step, down to its `session_id`, `status` and first pending prompt's `request_id` and
`kind`, which `harness.respond` needs, but none is left out. Latest results share the remaining budget,
shorter ones first; a shortened result keeps its beginning and end and sets
`latest_result_truncated`, and `harness.result` returns the longer text.

## Shell commands

Commands started by the shell tool reach the same Bcode even when they run `bcode` directly. The
daemon publishes `<state root>/runtime/cli/<artifact>/bcode`, linking to its pinned executable,
and the shell tool places that directory first on `PATH`. It also exports `BCODE_EXECUTABLE`,
`BCODE_STATE_DIR`, `BCODE_SESSION_STORE_DIR`, `BCODE_SESSION_ID` and, when the session's client was
started with a single explicit configuration file, `BCODE_CONFIG`. A `bcode` in a command does not
inherit what the client chose by name (`--context`, `--profile`, `--model`, `--account`): it uses the
defaults of that file and the user's saved startup choice, and has to name another choice itself. With
several files or other inline settings, `BCODE_CONFIG` is not set.

The daemon's own values of the variables that choose configuration, a model or an account belong to
the client that started it. Commands, background jobs, `shell.exec` workflow steps, `postSetup`
commands of worktrees and Codex never inherit them; [workflows](workflows.md) lists their names. A
workflow step can name one in `inherit_env`.

In-process hosts have no verified Bcode executable: they publish no directory and export no
`BCODE_EXECUTABLE`, but the other variables.

## Persistence

Event schema 60 and writer epoch 29 retain the delegation intent in
`child_session_created.spawning.delegation` and admit the `always_ask` turn permission mode. An
intent's `notify_parent: false` uses the `delegation_notify_opt_out` storage feature; intents
without the field mean `true` and need no feature.
The work queue is stored as `delegation_queue_changed` events in the queueing session, under
the compatible storage feature `delegation_queue`.
Historical classification and upgrades are owned by session migration; see
[session persistence](session-persistence-architecture.md).
