# Orchestration runtime

Bcode coordinators orchestrate delegated child sessions with the native
delegation tools (`docs/native-delegation.md`). This document defines the
runtime support that lets a coordinator keep many lanes busy without blocking
on them. The coordinator still decides what to delegate, how to split work,
and how to integrate it. The host supplies events, durable state, and
mechanical dispatch. Plugins own the tools, the policy, and the wording the
model sees.

## Problems this addresses

* The coordinator learns about child outcomes only while it is inside
  `harness.wait`. While it integrates, reviews, or runs a long command, nothing
  observes the lanes, so finished lanes are not replaced.
* Long builds and test runs block the coordinator's turn in the foreground.
* Refilling lanes depends on the model remembering to do it, so batches drain
  to one running child.
* The continuation gate infers remaining work by scraping the final response.
  It has no structured record of the requested outcomes.

## 1. Session notifications

A session notification is a short, bounded, model-visible message the host
delivers to a session on behalf of a producer: a delegated child that reached
an outcome, a background command that exited, or a dispatcher that started
queued work.

Delivery:

* If the target session has an active turn that accepts steering, the
  notification is accepted as a `Steer` submission targeting that turn. It is
  activated at the next round boundary, never between a tool call and its
  result, so tool exchanges stay intact. Pending steering at `EndTurn` keeps
  the turn running, as for user steering.
* Otherwise it is accepted as a `FollowUp` submission for its own turn, using
  the execution context of the session's latest turn.
* A steering notification whose target turn ended before activation is
  re-accepted as a follow-up instead of remaining blocked as
  `steering_target_unavailable`: when the turn ends without being cancelled, and
  when queue discovery finds it after the turn is gone (for example after a
  daemon restart). Notification steering for a cancelled turn is cancelled with
  it, like user steering; whoever cancelled the turn decides what runs next.
  User steering keeps its existing behavior.
* Notifications are user-role messages framed as automatic messages from
  Bcode, attributed by `TurnOrigin` to the producer. They never use the system
  role, which providers hoist into the cached system prefix.
* Frontends present any submission that carries a `TurnOrigin` as the
  producer's, not the user's: the shared session view marks it with
  `attributed_producer`, and the TUI titles it `Bcode · <display label>`
  (for example `Bcode · Work queue update · Steer · waiting for next step`, then
  `Bcode · Work queue update` once activated). Such submissions do not enter the
  composer's live input history or replace the user's status line.
* Each notification has an idempotency key derived from the producer and the
  outcome it reports (for example child session and turn), so recovery and
  daemon handoff never deliver one outcome twice.
* Text is bounded. Child output is untrusted and is summarized, not quoted in
  full; the full result stays available through `harness.result`.

Producers:

* **Child outcomes.** When a delegated child's turn settles, fails, is
  interrupted, or starts waiting on the user, the host verifies the durable
  delegation link and asks the plugin that delegated the child to word a
  notification (`bcode.child-outcome-notifier/v1`); the plugin may decline. The
  host delivers it to the verified parent, never to a session named by a
  plugin. Children created with `notify_parent: false` are not reported.
  Detection is host-side rather than a settled-turn observer because an
  interrupted turn's observers are cancelled before they may request
  application work, and waiting on the user is not a settlement. See
  [native delegation](native-delegation.md#outcome-notifications).
* **Background commands** (section 2).
* **Dispatcher events** (section 3): a queued task started, or was found
  blocked. Worded by the enqueuing plugin (`bcode.dispatch-notifier/v1`) and
  delivered to the session that owns the queue, keyed by task, attempt and
  event.

`harness.wait` keeps its contract. Because notifications arrive at round
boundaries, a coordinator can work between waits and still see outcomes
promptly. A child outcome that a `harness.wait` or `harness.result` answer
returns to the parent is not reported again: its notification is not
delivered, or, when it is already pending, it is cancelled before any turn
activates it. Outcomes the parent has not seen are delivered as before. The
host keeps which outcomes a parent observed in daemon memory; see
[native delegation](native-delegation.md#outcome-notifications) for why that is
enough across restarts.

This replaces the earlier position that no inter-session report protocol or
automatic wakeup is required. Worker progress reports are still not
notifications: only outcomes are.

## 2. Background commands

`shell.run` accepts `background: true`. The command starts as a job owned by
the shell plugin and the tool returns at once with a job handle, the log path,
and the bounded first output. A `shell.job` tool reads status and bounded
output, waits with a timeout, or terminates the job. When the job exits, the
session receives a notification with the exit status and the log path.

* Jobs run under a supervisor process detached from the daemon, in their own
  process group (a Job Object on Windows), with stdin closed and stdout and
  stderr written to a capped log file under the session's artifact directory.
  Cancelling the turn or stopping the daemon does not kill background jobs;
  deleting the session, an explicit terminate, or the job's optional
  `timeout_ms` does.
* Jobs are bounded per session and per daemon.
* Jobs survive daemon restarts. Each job's record, process identities (process
  id and start time, which defeats process-id reuse) and exit status are files
  under the session's artifact directory, and the host's registrations are
  files in the session store. The next daemon resumes following running jobs,
  reports exits that happened while no daemon ran (once: the idempotency key
  is unchanged), and reports a job whose processes vanished without an exit
  status as `lost`.
* Permission and process admission apply exactly as for a foreground command:
  preparation, the authorization facts and the command's working directory and
  environment are the same; `background` changes only how the process runs.

The host side is generic (`bcode.background-job-host/v1` and
`bcode.background-job/v1` in `bcode_plugin_sdk::background_job`). During the
invocation that starts a job, the plugin registers it through the nested host
service; the host binds it to the invoking plugin and to the session that owns
the invocation, so a plugin never names the session it notifies. The host polls
the plugin for the job's state and delivers the plugin-worded exit notification
to that session, keyed `job:<job>:exit` under the plugin's producer identity.
The plugin sends no notification for an exit the session already saw in a tool
result (the job exited while `shell.run` waited for first output, or a
`shell.job` call reported it). Registrations are durable and claimed by one live
daemon at a time; requests name the session's artifact directory so the plugin
can find a job an earlier daemon started. Deleting the session asks the plugin
to terminate its jobs (at the next startup, for a session deleted while no
daemon followed them), and followed jobs keep the daemon from stopping for
idleness. The continuation gate reviews turns started by these notifications
by default (`notification_producers` includes `bcode.shell`). See
[background commands](background-commands.md).

## 3. Work queue and dispatch

A coordinator may enqueue delegation tasks instead of, or in addition to,
delegating directly:

* `harness.enqueue`: one or more tasks, each with the `harness.delegate`
  arguments (except `cancel_with_turn`) plus an optional key, priority,
  `depends_on` keys, and ledger item references.
* `harness.queue`: the queue with each task's state (`queued`, `blocked`,
  `started` with child session, `cancelled`) and the session's target
  concurrency.
* `harness.wait` and `harness.result` accept a task's ID (the child it will
  start): a queued, blocked or cancelled task reports that status, and a wait
  follows a queued task until its child settles. Only the caller's own queue
  is consulted.
* `harness.dequeue`: cancel or reprioritize queued tasks; reprioritizing a
  blocked task returns it to the queue.
* `harness.dispatch`: set the target concurrency (bounded by
  `max_active_children`) or pause and resume dispatch.

The queue is durable parent-session state: canonical `delegation_queue_changed`
events, each holding the whole bounded queue, read as the latest such event
without replaying history (storage feature `delegation_queue`, `compat`). The
host dispatcher starts the highest-priority ready task whenever the parent has
fewer active children than its target and a delegation slot is free, using the
same admission, limits, worktree creation, and spawn path as `harness.delegate`
(`native_delegation::start_child`). It runs after enqueue and dispatch changes,
after a delegated child of the parent settles, when a daemon recovers a
session a stopped daemon left behind, and at daemon startup for every session
whose queue is marked dispatchable (a small coordination file in the session
store's `delegation-queues/` directory, found by a bounded scan; the canonical
queue event still decides what starts), so a queue of a session released cleanly
also dispatches after a restart. Each start sends
a dispatcher notification, worded by the enqueuing plugin
(`bcode.dispatch-notifier/v1`), so the coordinator knows which lane began. A
task whose dependency failed, was interrupted, or was cancelled becomes
`blocked` and is reported, not started. A task that cannot start because the
parent's execution context is unavailable, or for another reason than a full
delegation slot, also becomes `blocked` with the reason instead of being
retried. Dispatcher notifications come from the harness plugin, which
`notification_producers` already lists, so the continuation gate reviews the
turns they start without a configuration change.

**Refill cue.** When a queue drains, lanes fall idle while the ledger may
still list actionable work. The host attaches bounded lane facts to
`harness.wait` answers, child-outcome notification requests and dispatcher
notification requests of a session that keeps a queue or a ledger
(`NativeLaneFacts`): active children, queued tasks, pause state, target
concurrency, the actionable ledger count, and the actionable items that no
active child (through the item's linked children) and no queued or blocked
task (through its `ledger_refs`) covers, at most four, with bounded
single-line text. The harness plugin words the cue: when fewer children run
than the target (the default target without a queue), nothing is queued and
some actionable items are uncovered, the wait answer's `pipeline` hint and the
notification say so, name up to three such items (each at most 120 bytes,
quoted as the coordinator's own record) and cue splitting them into queued
tasks with `harness.enqueue`. The host only gathers facts; wording and the
threshold are the plugin's. `lanes` is an optional field of the `v1` notifier
requests, omitted for sessions without a queue or ledger; a notifier built
against an older SDK, whose requests deny unknown fields, fails requests that
carry it, so those notifications are not delivered (as with the gate's
`orchestration` field); the bundled notifier is built with the host.

Queued tasks whose dispatch is not paused count as daemon work for idle
shutdown; blocked tasks and paused queues do not. Coordinators that do not use
the queue delegate exactly as before. See
[native delegation](native-delegation.md#work-queue).

## 4. Outcome ledger

`harness.ledger` records the user's requested outcomes for the session: add,
update state (`not_started`, `in_progress`, `delivered`, `blocked` with a
reason), attach bounded evidence, and link queue tasks (adding the item to each
task's `ledger_refs`) or delegated children. The ledger is durable session
state with bounded item text and counts: canonical `outcome_ledger_changed`
events, each holding the whole ledger, read as the latest such event (storage
feature `outcome_ledger`, `compat`). `harness.queue` shows the items its tasks
reference and `harness.context` the ledger's counts and open items. The ledger
is for coordinators: delegated workers report through their final handoff, a
worker's ledger does not make it a coordinator for the continuation gate, and
`harness.ledger` called from a delegated child with no children or queue of its
own answers with a note saying so. See
[native delegation](native-delegation.md#outcome-ledger).

The continuation gate asks the host for orchestration context and receives a
bounded summary: counts per state, actionable and blocked items, queued tasks
(and whether dispatch is paused), and running children. The host only gathers
it; the policy is the loop plugin's. When actionable items remain and nothing
is running or queued, the gate continues the turn without consulting a judge,
naming the items, within the usual chain limits. When every item is delivered
with evidence and nothing runs, it leaves the turn ended without a judge. A
judge is consulted only when the ledger is empty or inconclusive (work in
flight, blocked items, delivered items without evidence). See
[continuation gate](continuation-gate.md#outcome-ledger).

## 5. Resource budgets

Fan-out is bounded by `max_active_children`, and disk space by a floor on new
child worktrees: `min_free_disk_bytes` in the native delegation settings,
default 4 GiB, zero to disable. It is an absolute floor because what runs out
is room for one more checkout and its build outputs, which does not grow with
disk size.

* Creating a child worktree (`harness.delegate` with `worktree_name`, or a
  queued task with one) reads free space on the filesystem that receives it
  (the configured worktree root, or its nearest existing ancestor) under the
  daemon's worktree creation serialization. Below the floor it refuses with
  `native_delegation_disk_space_low`, naming the directory, the free space
  and the floor, before anything is created. A reading is an observation, not
  a reservation, and an unreadable filesystem does not refuse creation. The
  reading reuses `bcode_confined_fs` volume queries; no dependency was added.
* The dispatcher treats the refusal as transient: the task stays queued
  rather than blocked (blocking would block its dependents and need each one
  restored by hand), the pass stops there to keep priority order, and the
  session gets one `deferred` dispatcher notification per low-space episode.
  The task is retried at the next trigger; every `harness.dispatch` call
  triggers a pass, so a coordinator that freed space with nothing running can
  retry. A session waiting for space does not keep the daemon from stopping
  for idleness; its marker stays, so the next startup retries it.
* `harness.context` reports `disk` alongside delegation headroom: free space
  on the workspace's filesystem, on the worktree root's filesystem when it
  differs, the floor, and whether a new worktree would be refused now. It
  costs two volume queries and loading the repository's worktree
  configuration. The harness plugin adds a sentence sizing worktree fan-out
  against the floor.
* Background shell jobs are not checked: their logs are already capped, and
  the floor belongs to the harness plugin's settings, which the shell plugin
  does not read.

See [native delegation](native-delegation.md#limits).

## Execution context for host-produced work

Notifications, gate follow-ups, dispatch, and judges run without a connected
client. They use the execution context of the session's latest turn,
including an account-routed selection, recorded in a secret-free recovery
recipe. Work whose context can no longer be resolved is reported as blocked.
The daemon does not treat itself as idle while executable submissions are
pending.
