# Managed external session architecture

## Boundary and ownership

An external harness is an execution backend for an ordinary Bcode session, not a
model provider. Session parentage, workspace selection and canonical history retain
their existing ownership. Unrelated native conversations remain import-plugin scope.

The application boundary admits interactive, tool and command operations.
It resolves the configured harness instance and verifies execution ownership before
calling the native plugin. Selecting a session or naming a parent is not authority.
Plugins interpret native protocols and capabilities; they do not schedule Bcode tools
from observed native tool calls. Native subagents are observations unless a separate
application operation explicitly creates an independently controlled Bcode child.

Portable contracts live in `bcode_harness_models`, plugin registration/routing in the
plugin domains, and canonical external evidence in session models and persistence.
`bcode_claude_code` is a protocol/process library independent of Bcode's application
and persistence implementations. Antigravity, Claude Code, Codex and OpenCode integrations are
separately disableable plugins, as is the generic managed-session tool plugin.

## Identity and evidence

Do not collapse these identities:

* Bcode session and immutable parent association;
* configured harness instance and credential/configuration namespace;
* native conversation;
* submission, attempt, native turn/run and mutation;
* execution ownership generation and connection generation;
* outstanding interaction and its response.

Transport preparation and native identity confirmation are distinct. A successful
control initialization may retain a requested native UUID without proving a native
conversation exists. The first admitted submission can use that prepared live
transport; only matching native identity evidence promotes it to a confirmed
binding. Preparation never authorizes resume, replay after process loss, or an
artificial prompt to force identity discovery.

Execution, connection health, attention, continuation and observation completeness
are separate facts. An empty observation page is not settlement. Neither native
result delivery, interrupt acknowledgment, quiet time nor process exit independently
proves that background work has settled. Unknown native support remains unknown or
constrained; capability declarations must not infer support from a vendor name.

`SubmissionAccepted` records native proof linking an exact submission and attempt
to a native turn, under the enclosing observation's session and generation. Request
acknowledgments cannot supply that mapping. Codex supplies genuine native turn
identities; Claude's prompt/result UUIDs identify native frames, not native turns.
The legacy strict settlement path retains its stronger correlation requirements.

### Separated lifecycle contract

The `harness/v1` interface adds `Execution` observations without changing the
schema-one request envelope. Schema 55 / writer epoch 20 fences their durable
representation; earlier history is converted by session-migration and does not
acquire invented lifecycle evidence.

* `SubmissionTerminal` retains the exact Bcode submission and attempt, native
  terminal evidence, disposition, and complete output when available. A genuine
  result frame suffices structurally without fabricating a native turn identity.
* `BackgroundWork` retains adapter-owned work identity, optional genuine native
  task identity and exact origin, state, parent relationship, and notification
  status. Completed work can still owe a completion notification.
* `Continuation` identifies a distinct automatic native follow-up and its causal
  origin. It cannot reopen the terminal foreground attempt or authorize Bcode
  worker dispatch. Native turn identity remains optional, never synthesized.
* `Coverage` describes supported tracking through the current observation. It is
  not a no-future-work certificate, does not erase retained work or notifications,
  and cannot make an unobserved native activity class authoritative.

Foreground turn admission is separate from settlement. An adapter may admit the
next interactive turn once the previous foreground result arrived with no queued
native input or pending callback, even when settlement support is unknown. That
admission never satisfies a completion boundary below and never erases retained
background work.

Callers choose a completion boundary: foreground, associated work (the default),
or workspace release. Foreground requires authoritative exact-attempt outcome and
complete attributed output, not universal quiescence. Associated work additionally
requires complete relevant tracking, resolved background work, notifications and
required continuations. Uncorrelated outstanding work fences session-wide safety;
unknown tracking is not an empty authoritative roster. Workspace release additionally
requires host-owned release authority; coverage alone cannot establish it.
Background failure can fail an enclosing assignment while its foreground success
remains unchanged. Native continuation execution and explicit asynchronous handoff
must retain responsibility separately; neither may be inferred from idle or a
successful response.

These are compatibility and implementation contracts, not a claim of completed
native or frontend acceptance. Each adapter's supported tracking and the
production persistence/policy journey require separate verification.

## Canonical delivery and recovery

The session writer persists ownership-fenced mutation intent before native delivery.
An identical retry returns recorded evidence when available. Conflicting reuse of an
identity fails. If delivery or acknowledgment is ambiguous, retain uncertainty and
reconcile; never repeat the native mutation merely because a client disconnected,
a timeout elapsed or a daemon restarted.

Normalized observations are appended/deduplicated through the canonical session
writer before publication. Projections and cursors are disposable derived data, not
a plugin-owned recovery journal. Routine history and current-state access are bounded
and indexed. Missing or incompatible projections report degraded/maintenance state;
normal attach and catalog paths do not silently replay or repair history.

Native plugin availability is independent of stored-history availability. Disabling
a plugin or losing a native executable must not erase canonical evidence or prevent
unrelated sessions from opening. Resuming native work requires current ownership,
compatible exact native identity and supported reconciliation semantics.

## Input while the native agent is busy

In a managed TUI conversation, Enter or Send starts an ordinary turn when idle. During
foreground work it requests steering using the observed native turn ID. `/native composer
steer <native-turn>` selects an explicit target; `/native composer next` selects next-turn
input. **Queue as follow-up** (default Ctrl+Shift+Enter) always requests next-turn input,
even with a steering target selected.

Whether a running turn can be steered is the harness plugin's declaration. Supported and
constrained steering are routed to the plugin, which enforces its own native constraint (for
example, Codex and OpenCode steer only the exact expected native turn ID). When ordinary input (Enter or Send) cannot steer — the harness declares steering unsupported
(Claude Code, and Antigravity, whose ACP transport has no mid-turn input), or the running
native turn has no observed turn ID yet — it is queued as next-turn input instead, and the
status line and its pending row say so (`Follow-up · queued`) with the plugin's stated reason.
Explicit steering of a named native turn (`/native composer steer <native-turn>`) stays exact:
it is refused before delivery with that reason, keeping the draft in the composer and offering
**Queue as follow-up** or interrupting the turn (default Esc).

Next-turn input that arrives while a native foreground turn is running, or while earlier input
still waits, is held with the session (`native_input_queue` in the session database) instead
of being refused. A held input claims nothing: its later delivery claims exactly its submission
and attempt identities, so it becomes canonical history only when it is actually sent. The
client receives an `accepted` receipt and shows the input as queued.

The daemon sends the oldest held input once committed evidence shows the native turn ended,
after any committed page from the attachment watch or an explicit observe, so input queued
without an attached client is not stranded. A native agent can still refuse it as busy, for
example because it began a turn by itself that the daemon has not seen yet. Then the input keeps
its place in the queue under fresh identities (`ID.retry1`, `ID.retry2`, ...), however often that
happens, and is tried again only after new evidence about the agent's turns: the text of a running
turn is none, but the answer to a request that the agent waited for is, and so is its withdrawal.
What the daemon could not even admit, for example because storage did not answer, waits as it was.
Where that cannot heal, because the input is invalid or the harness does not support it, the daemon
records the refusal, so that the conversation tells it. An input leaves the queue only when it was
withdrawn or when canonical history tells what became of it: that it was sent, that it was refused
for a reason other than being busy, or that the outcome is uncertain. An uncertain one is never
re-sent, and a definite refusal never blocks later input. A client may list held input and withdraw
one before it is sent; withdrawal and release are serialized, so an input is either withdrawn or
sent, never both.

### Turns that show no end

An agent can stop without telling, or tell it in a way that Bcode does not know. No input waits for
such an end for good. The daemon knows since when nothing came of a turn: background work and what it
tells do not count. When input is held, or the session waits for a usage limit, and

* the native side said that it is idle, or that a usage limit stopped it, and then nothing for a
  minute, or
* a turn has shown nothing for 30 minutes, with no foreground tool running and no request open,

the daemon asks the native agent to stop, as `bcode cancel` does. If it agrees and shows nothing of a
turn within ten seconds, there is none: the input goes out, and background work was not disturbed. The
record of the turn that got lost stays unresolved, since no end is made up for it. An agent that does
not agree, or agrees and refuses the input all the same, is let go, which ends its background work too,
and the conversation resumes in a new native process, which gets the input. Without anything that
waits, a silent agent is left alone.

An agent whose process ended while the daemon runs is resumed as soon as a client attaches or input
waits for it. A harness only has to support `interrupt` for the first and resuming for the second.

## Agents without a terminal

`bcode session start` starts a session with its first message and returns once the agent has it.
It prints the session's ID.

```sh
bcode session start --harness claude-code --model opus --cwd ~/web 'Fix the failing test'
bcode send ID 'Also update the docs'   # another message, queued while the agent is busy
bcode session activity ID              # running, permission_wait, limit_wait, idle, ...
bcode cancel ID                        # end what it does now
bcode tui ID                           # look at it, answer it, go on by hand
```

* **Which agent.** `--harness` names an instance that is set up in Bcode, or a tool: `claude-code`
  is the only instance of `bcode.claude-code`. A tool that is installed and signed in but not set up
  in Bcode is set up by this, as first-run setup would. Without `--harness`, Bcode's own agent
  works, with `--provider` and `--model` or its usual model. If its turn ends before it could ask
  the model, for example because there is none, `start` fails with the reason. It returns as soon as
  the model is asked, and after 15 seconds at the latest.
* **Which model.** One that the harness lists, by its ID or shown name, or one that it takes
  without listing it: Claude Code lists `opus`, and takes `claude-opus-5-6`. Bcode asks the harness
  whether it does. For an ID that it does not list, Claude Code finds out with a request of one
  token to that model, up to three times for one start. An unknown one starts nothing, and the
  error lists what there is. If the harness cannot find out, for example because of a rate limit,
  Bcode asks again for some minutes.
* **It keeps going.** The daemon delivers permission decisions and queued input to a native agent
  only while a client is attached (see [dormancy](daemon-dormancy.md)). A small process of `bcode`
  is that client. It outlives the shell and an SSH connection, and ends when the agent has nothing
  left to do. A question or a permission that needs somebody waits in the session meanwhile.
* **It may start by itself.** When a background command ends, Claude Code can begin a turn that no
  message asked for. A message sent during that turn is queued, as during any other, and
  `bcode cancel` ends the turn. In the moment before Bcode sees such a turn the agent can refuse a
  message; `bcode send` then gives it again, and it is queued. One that was queued is never dropped
  for that: it goes on waiting until the agent takes it.
* **A turn can end without a word**, as when a usage limit stops it. The next message is taken all the
  same, at the latest after Bcode [asked the agent](#turns-that-show-no-end).
* **Permissions are the usual ones.** Nothing is approved that would not be in a terminal. What the
  agent of the session (`build`, unless changed) may do without asking is set in
  [`[agent.ID.permission]`](permissions.md#config-shape), and applies to native agents as described
  below. Everything else waits for an answer, and is in [the inbox](inbox.md#native-agents) with
  what Bcode's own tools ask.
* **`send` resumes.** A session whose native agent was let go, or whose daemon ended, is resumed
  first. `--steering`, `--wait`, `--background` and `--idempotency-key` are for Bcode's own agent
  and refused here.

## Usage limits

A turn that ends because the usage limit of the sign-in is reached is no failure like others. Its
session waits, with the activity `limit_wait`, and goes on by itself after the reset.

```sh
bcode session limits       # what waits, and until when; --json for programs
bcode session go-on ID     # do not wait any longer
bcode session go-on --all  # the same for all of them, such as after a new sign-in
bcode cancel ID            # do not go on; so do Esc and /stop in the terminal
```

* **The harness reports it** as a `bcode.harness.usage_limit` observation in the page that ends the
  turn, with the time of the reset and the kind of limit where it knows them. Claude Code, Codex
  and OpenCode do, from their structured events. A server that is only busy, or a budget that is not reset, is
  no usage limit.
* **The daemon decides.** It asks the agent once to go on where it stopped, half a minute to one and
  a half minutes after the reset. The sessions of one sign-in go on at least 15 seconds apart, also
  when you let them go on. A permission or a question still waits for somebody, as always.
* **Going on before the reset can cost money.** If the account allows paid extra usage, an agent that
  you let go on, or send a message, before the limit is reset can spend it.
* **Without a known reset**, or when the limit is still reached, it tries again after 5, 10, 20 and 40
  minutes, and then every hour, until there is usage again or you end it. Only when its message does
  not reach the agent ten times does it stop, and the session tells that it needs you: write to it or
  use `go-on`.
* **Your own message** goes to the agent at once and ends the wait. Messages that were queued before
  stay queued and follow once the session goes on. The terminal counts down to the time when it goes on.
* **After you cancelled it**, queued messages stay queued until you send something or the reset has
  passed, since they would only reach the limit again. You can cancel until the agent has the message,
  also a `go-on` that is queued behind other work.
* **It survives restarts.** Each wait is a file in `usage-limits` beside the sessions, which the next
  daemon takes over. It is marked before the agent is asked, so a daemon that ends in between leaves
  the session as it is, and never asks twice. `session limits` still lists such a session, and
  `go-on` tells it. A daemon with waiting sessions does not stop for
  idleness; when the computer was off at the reset, they go on once a daemon runs.
* **Other daemons**, as of a newer build beside an older one, show the same waits, and cancelling
  there works too. When a session got a message through another daemon, its history tells: the wait
  is dropped and the agent is not asked.
* **All at once.** `go-on --all` tells every agent that a limit stopped to go on, whether its
  session waits, gave up, or does not go on by itself. It keeps them apart too, so many agents take
  some minutes, and tells which have the message, and why others do not. One that went on meanwhile,
  or whose wait somebody cancelled meanwhile, gets no message; with `--json`, `went_on` tells which
  it was. `--text TEXT` or `--stdin` replaces what they are told. Each such text arrives, or the
  command says that it was not sent, with `text_sent` in `--json`. When a message to go on is queued
  already, another one is queued only for a text that is new, and the daemon sends none of its own.
  Your text takes the place of Bcode's words that are still queued. If those are being sent already,
  the agent goes on with them, and the command says that yours was not sent.
  An agent that ended normally, whose wait you cancelled or that got a message since is left alone.
  `bcode machine go-on` does this on [machines](../plugins/machines-plugin/README.md#usage-limits).
  Agents that were stopped before Bcode recorded limits are not known to it; send them a message.
  One that did not go on is forgotten a week after the reset, or when you `bcode cancel` it.
* **Child sessions do not wait.** The turn's outcome goes to the parent, which decides what to do.

To leave going on to you, set this. It counts from the next start of the daemon:

```toml
[harness]
continue_after_limit = false
```

`bcode machine` can [stop a machine](../plugins/machines-plugin/README.md#usage-limits) on which
every agent waits.

### Going on with another sign-in

With more than one sign-in, a session does not have to wait for the reset. Claude Code is the first agent
that can change its sign-in between two turns. Its own one is `own`, and Bcode can keep others beside it:

```sh
bcode auth login claude-code --profile work --method setup_token   # another subscription
bcode auth login claude-code --profile api --method api_key        # an API key
bcode harness sign-ins                        # all of them, which one is used, and why
bcode harness sign-ins --at-limit wait        # turn it off: nothing is sent with another sign-in
bcode harness sign-ins --use api-credit       # by hand; also a name, "subscription", or "auto" again
```

For a subscription, `claude setup-token` makes the token that you paste. It works for a year. Scripts use
`bcode auth import claude-code … --stdin`, and `bcode auth logout claude-code --profile NAME` takes one away again.

**This is on as soon as there is more than one sign-in, also with an API key that you kept earlier.** When the
one in use is at its limit, the session goes on with the next one of a list, in the same conversation. The
agent is asked once to go on, as after a reset. After the reset, the session goes back before its next message.
A turn that runs is never changed.

What costs money or credit comes last, unless you put it first. The conversation says each time which sign-in
follows and why, and names the command that turns it off. The terminal, `bcode session status` and
`bcode machine status` show the one in use.

| Option | Setting | |
| --- | --- | --- |
| `--use NAME` | `use` | the one to use first |
| `--order A,B` | `order` | the order. Those that you leave out follow: subscriptions first, then what costs, each as they were added |
| `--off NAME`, `--on NAME` | `off`, `on` | never use this one, also when `--use` named it. Only `--on` with its name takes that back |
| `--at-limit` | `at_limit` | `next` goes on with the next one. `wait` waits for the reset. `ask` waits too, and tells which other one is free and the command that goes on with it |
| `--sessions` | `sessions` | `all`, or `new`: sessions that run keep what they began with |
| `--back` | `back` | `reset` goes back after the reset. `never` stays until the other one is at its limit too |
| `--per-day USD`, `--per-month USD` | `per_day_usd`, `per_month_usd` | what each sign-in that costs may use |

Without `--session ID` an option counts for everything on this computer. `bcode session start` takes `--sign-in` and
`--at-limit` for one task. The same settings can stand in the configuration, which also goes to
[machines](../plugins/machines-plugin/README.md#api-credit-at-the-limit) that get your settings:

```toml
[harness.sign_ins]
at_limit = "next"
order = ["own", "work"]
per_day_usd = 20
```

What is set for a session counts before what is set for the computer, and that before the configuration. What is turned
off on one of them stays off. `--reset` forgets what the command set there. The command counts at once, also for
sessions that run or wait. The configuration counts from the next start of the daemon.

* **A limit of spending is an estimate.** It adds up what the agent says that its turns cost, by UTC days and
  months, on this computer only. It is looked at before a message is sent, so that the turn that reaches it still
  ends. The service's own spending limit is the one to rely on.
* **The other one can end too:** no credit, a spending limit of the organization, or a key that is refused. Then the
  session waits for the reset of the subscription, and `bcode session limits` says which one it waits for. The one
  that ended is left out for a day, or until `--retry NAME`.
* **When Claude Code's own subscription is refused**, as after signing out, nothing else is used in its place. That is
  no limit, and it is for you to see. When one that Bcode keeps is refused, the session goes on with the next one and
  says so.
* **When the settings or the record of what was used cannot be read**, sessions wait at a limit, and no API credit is
  used that stands beside the agent's own sign-in. When the agent's plugin does not answer, what you turned off stays
  off too.
* **An instance with a [plan of its operator](claude-sign-ins.md)** uses that plan alone. This list and these commands do
  not apply to it.
* **The key** stays in the vault. Claude Code gets it in a settings file that only you can read and that is
  deleted when its process ends. It is not in the conversation, a log or a command line.
* **Child sessions** change as others do for their next message, but do not go on by themselves.

Services have terms about using several accounts, and you are responsible for keeping to them.

A plugin takes part with the optional interface `harness-sign-ins/v1`: `list` tells the names, titles and whether each
costs, or nothing for an instance that it decides for itself, and `use_next` prepares the next process of a session.
The daemon knows nothing about a service. It releases the resting process, and the conversation goes on in a new one.

## Agents in native conversations

A native conversation uses the same Bcode agents as any conversation:

* A read-only agent runs as the native agent's plan permission mode; any other agent runs in its
  default mode.
* Harness plugins declare how their native tools map onto Bcode's tool policy
  (`[[native_tools]]`: a shell command, reads, searches, writes or edits of paths, a web fetch). For each native
  approval the daemon evaluates that operation under the conversation's agent **before** the
  page that raised it is committed, and commits its decision with the page
  (`host_decisions`, event schema 61 / writer 30). An allowed or denied approval is therefore
  never offered to the user: clients show one settled line ("Claude Code may not run Bash:
  …"), and the daemon then delivers exactly the committed answer (a `host-decision-` response
  identity). Anything the agent would ask about, and any tool or input the declarations do not
  cover, is left for the user, or refused with the reason when
  [nobody attends the agent](permissions.md#agents-that-nobody-attends). Permission bypass approves every native approval without
  consulting the agent's policy, overriding its denials, exactly as for Bcode's own tools.
* A native agent does not ask for what its own permission settings allow. Claude Code therefore
  reports every native tool call to Bcode before its settings apply (a `PreToolUse` hook that the
  plugin registers), and the call waits for the daemon's verdict. What the conversation's agent
  denies is refused with the reason, also when an allow rule, `acceptEdits`, `bypassPermissions` or a
  hook of the user's Claude Code settings would run it. A call that the rules cannot judge for
  certain becomes an ordinary native approval. Everything else is left to Claude Code's settings:
  Bcode's rules only take away here, so a rule that says `ask` does not ask again for what those
  settings allow. While a part of the rules [cannot be
  read](permissions.md#when-the-configuration-cannot-be-read), it does ask. Permission bypass, tools
  without a `[[native_tools]]` declaration, bridged Bcode tools and Claude Code's own plan file in
  plan mode are left to them too. A waiting call is carried beside an observation page
  (`native_calls`) and its verdict by the next request (`native_verdicts`); neither is recorded. When
  no verdict comes, Claude Code refuses the call.
  OpenCode reports in this way the edits that "accept edits" would answer for the user. It asks for the
  other uses of its tools, and those are ordinary native approvals.
  Codex and Antigravity still report only what they ask to approve.
* The daemon keeps a decision until its answer is recorded. A delivery that fails is logged without
  contents and tried again with the same response identity, with a pause that grows from 250
  milliseconds to 30 seconds. Meanwhile the user may answer the request too. When the session steps
  out of permission bypass, what bypass approved and was not sent yet is not sent any more, and the
  user is asked instead; with `permissions.bypass_step_out = "next_turn"` it is still sent. An
  answer is claimed in the canonical record before it is sent, so a request takes only one, and an
  answer whose result is uncertain is never sent twice. A withdrawn request or a closed native
  transport drops the decision. Decisions are kept in memory only: when the daemon ends, so does the
  native process that waited.
* An attached client whose observation is refused, for example because it works in another directory,
  is passed over for 30 seconds. When no other attached client may observe the session, the daemon
  observes it on its own while native work runs, as it does [when no client is
  attached](daemon-dormancy.md).
* A denial always says why. The decision carries the policy's reason (or a plain default),
  and approval answers carry an optional `reason` that plugins deliver through the native
  protocol where it has a place for one (Claude Code's deny `message`); the user's own denial
  says the user refused it. Because some protocols (Codex, Antigravity) carry no reason, the
  next message to the native agent starts with a marked host note listing the requests denied
  since the previous message and why. Like the agent block, the note is part of the canonical
  submission and is hidden from presentation.
* The agent's instructions reach the native agent in a marked block at the start of the next
  message after the agent changes, and again after the native agent reports (through a
  `bcode.harness.context` vendor observation) that it summarized earlier turns. The block
  is part of the canonical submission; presentation shows only the message, labelled with the
  agent.

A native question is presented as one transcript card listing its options, updated in place
with the answer once the answer's delivery is claimed. Typing while an option is focused
writes a custom answer, and a message sent while a question is open answers it.

## Bcode context for native agents

Native agents keep their own system prompts. Bcode adds a short supplement of Bcode-specific
instructions, composed by the daemon for each native process. It is not Bcode's native system
prompt: the harness already brings its base instructions, environment and git facts, tool
rules and repository instruction files (`AGENTS.md`, `CLAUDE.md`), so those are not repeated.
What it does not know is your own `AGENTS.md` in the Bcode configuration directory, so that is
included.

* **Contents.** A one-paragraph preamble, then the sections `[harness.context]` enables, in
  this order: plugin contributions (`prompt-contribution/v1`, such as page or feedback
  guidance), asked with the harness instance and the bridged tools as the offered tools;
  your user instructions; and the user-authority guidance. Configured `text` comes last.
* **User instructions.** `AGENTS.md` in the Bcode configuration directory, the same file and
  the same bounded reading as for Bcode's own agents: a file over 256 KiB, not valid UTF-8 or
  otherwise unreadable is left out whole and the session shows a note saying why. The setting
  `user_instructions` turns it off, for all harnesses or for one instance.
* **Limits.** At most `max_chars` characters and 64 KiB are delivered. Your instructions get
  the room the other sections leave; when they do not fit they are cut with a visible marker
  and the session shows a note. Any other section that would pass the limit is left out whole.
* **Delivery.** The daemon attaches the text to each Open it delivers, new or resumed, as
  `HarnessOpenRequest::context`. The harness plugin delivers it through the native mechanism:

  | Harness | Mechanism |
  |---|---|
  | Claude Code | `--append-system-prompt`, given on every spawn |
  | Codex | `developerInstructions` on `thread/start` and `thread/resume` |
  | Antigravity | A `<bcode-instructions>` text block before the first prompt after the session is created or resumed (ACP has no system-prompt field) |
  | OpenCode | An instruction entry of the session, set on every Open |

* **Request-only.** The context is attached to the delivered copy of the request, never to the
  admitted or canonical one. It is not stored with the session, and a retried Open stays an
  exact retry when configuration changes. Callers cannot supply one: managed-session admission
  rejects an Open or selected start that carries a context.
* **When it changes.** The context is composed when a process opens, so configuration and
  plugin changes reach a running conversation when its native process next starts or
  resumes.
* **Audience.** A harness process opened for a parent session's tool call (`harness.delegate`,
  `harness.continue`) answers that parent's model, so contributors are told
  `audience = parent_agent` and leave out guidance meant for people, such as pages. A process
  you open or attach to yourself answers you. Your user instructions go to both, because they
  describe the environment both work in.

```toml
[harness.context]
mode = "append"          # or "off"
text = ""                # extra instructions, appended last
max_chars = 16000
[harness.context.sections]
plugin_contributions = true
user_instructions = true # your AGENTS.md in the Bcode configuration directory
user_authority = true
[harness.context.instances.codex]   # per-instance overrides
mode = "off"
```

## Managed host tool bridge

External harnesses can call Bcode's own ordinary tools (for example `ocr.extract` or
`harness.delegate`) through a single host-owned asynchronous bridge without giving any harness
plugin direct execution authority, credentials, or synchronous daemon callbacks.

* **Shared host contract.** Harness plugins declare the optional service
  `harness-tool-queue/v1` (`MANAGED_TOOL_QUEUE_INTERFACE_ID`). The daemon owns
  `ManagedToolBridge` and `ToolQueueHost`: on an admitted `Submit`, the host binds a
  session-and-generation-scoped queue (`Bind`), drains queued `Catalog` / `Prepare` / `Invoke` /
  `Inspect` requests outside the plugin's lock, evaluates Bcode agent policy and user approvals,
  claims canonical tool invocations, and replies (`Complete`) or revokes (`Revoke`) on close,
  cancellation, agent change, or owner change. On daemon stop, the host revokes grants locally
  and closes the whole transport. For queues with requests in flight it skips the live queue's
  `Revoke` RPC because that can send failure replies for calls waiting on a question. Canonical dotted names map deterministically and
  reversibly to harness-safe wire identifiers via `ManagedToolNameMap` (for example
  `ocr.extract` ↔ `ocr_extract`, with deterministic disambiguation when two canonical names
  collide). Before the first `Submit` binds a live queue, `HarnessOpenRequest::bridged_tools`
  may carry read-only `ManagedToolAdvertisement` entries so the native transport can register
  tool schemas at session open; advertisements confer zero execution authority and any tool
  call before a live queue is bound fails closed.
* **An idle queue waits.** The host does not poll. A `Drain` carries `wait_millis`, and the plugin
  holds it until a request is queued, the binding ends or the wait elapses. Held drains have a
  lane of their own (`bcode_plugin::MAX_HELD_INVOCATIONS`), so they never take the capacity tool
  calls need; there is a place for every live queue. A plugin that declares a concurrency limit is
  asked not to wait, and drained every 50 ms, backing off to 500 ms while nothing arrives.
* **Authority is checked when it may have changed.** A live queue checks its grant again when the
  client's runtime context, a session namespace or the session's agent selection changes, when the
  session (or a delegating parent) records a workspace or ownership change, and when the daemon
  stops. A check every 30 seconds covers what has no notification, such as a workspace path that
  resolves elsewhere. This only decides how soon an unused queue stops: every request, preparation
  and invocation is checked against its grant on its own before it runs. A check that gets no answer
  in time, as on a busy computer, stops nothing and is repeated.
* **Per-harness transports.**
  * *Claude Code* (`bcode.claude-code`): in-band SDK MCP server `bcode-tools` exposing bridged
    tools as `mcp__bcode-tools__<wire_name>` over the existing stdio control stream.
  * *Codex* (`bcode.codex-harness`): native in-band `thread/start` `dynamicTools` declarations
    and `item/tool/call` callbacks (reserving `bcode_parent_assistance` for parent assistance),
    keeping the ephemeral threads of `CodexSession::open_ephemeral` `no_mcp`-isolated with no
    bridged tools. Inspection and authentication start no thread.
  * *Antigravity* (`bcode.antigravity-harness`): per-session ephemeral loopback `127.0.0.1:0`
    Streamable HTTP MCP server (`bcode-tools` at `/mcp`), authenticated by a per-session random
    Bearer token and passed to `agy` via ACP `mcpServers`; serves read-only `bridged_tools` on
    pre-open `tools/list` and fails closed on `tools/call` whenever no queue is bound.
    Antigravity and OpenCode ask for the tools once. When other tools are offered later, as after a
    change of agent or rules, they learn of it when the conversation is closed and opened again.
  * *OpenCode* (`bcode.opencode-harness`): the same MCP server (`bcode_harness_mcp_bridge`), added
    to the running private server over its API as `bcode-tools_<wire_name>`. It is not in
    OpenCode's configuration, which the commands that OpenCode runs can read.
* **Exposure configuration (`[harness.tools]`).** Global and per-instance configuration controls
  which eligible Bcode tools are exposed to a managed harness:
  * `mode = "complement" | "all" | "none"` (default `"complement"`): `complement` omits tools
    listed in the target harness plugin's manifest `[managed_tools].covered_tools` while
    exposing Bcode-unique tools (and Bcode's searches where a `read` rule can refuse
    [native ones](permissions.md#deny-rules-and-the-settings-of-native-agents)); `all` exposes covered tools as well; `none` exposes no bridged
    tools (overriding `include`).
  * `include` and `exclude` adjust the canonical tool set (`exclude` takes precedence over
    `include`), and `[harness.tools.instances.<instance-id>]` overrides `mode`, `include`, and
    `exclude` per configured harness instance. Active agent-profile tool ceilings (for example
    read-only `plan`) still apply on top of exposure filtering.
* **Single-hop native approval delegation.** Harnesses whose native runtime prompts for MCP tool
  approvals declare `[managed_tools].bridge_tool_prefix` (currently `"mcp__bcode-tools__"` for
  Claude Code and Antigravity, `"bcode-tools_"` for OpenCode; unset for Codex). While a live tool queue is bound for the
  session, `native_policy::decide_page` auto-approves native approval requests matching that
  prefix with a non-empty suffix so the real Bcode agent policy and user approval run once
  inside `ManagedToolBridge`. When no live queue is bound, matching requests are left for the
  user.
* **Session-scoped permission bypass.** Interactive `Client` callers may step a managed session
  into `TurnPermissionMode::Bypass`. Bypass widens only at the next `Submit` admission (re-binding
  the queue under `Bypass` so bridged tools skip discretionary agent policy and prompts);
  stepping back to `Enforce` narrows an in-flight bridge immediately via `revoke_running_turn`
  (`revoke_tool_queue_bypass`), before its next tool call. Runtime bypass lives only in daemon
  memory and resets to `Enforce` on daemon restart. `Workflow` callers remain `Enforce` and
  cannot be issued a `Bypass` bridge.
* **Tool refusals reach the agent.** When the tool itself refuses a call while preparing it
  (invalid arguments, an unknown delegation target) the host answers `Failed { message }` with
  the tool's own model-facing explanation, bounded like other reasons, and a tool the grant does
  not expose is named as unavailable. Each harness returns it as an ordinary error tool result,
  so the agent can correct the call; nothing was approved, claimed or run. An unknown delegation
  target is answered with the names that exist.
* **How a call that has no result ended.** The agent reads which of these it was, and only the last
  one may have had an effect:
  * *Refused:* `Failed { message }` begins with "refused, and nothing was started" and gives the
    reason that Bcode's own agent would read for the same call: the rule or setting, that a person
    declined, or that [nobody is there to answer](permissions.md#agents-that-nobody-attends).
    `Rejected` is a call that Bcode could not check, such as one with a stale scope. It says no more
    than that, and that nothing was started.
  * *Cancelled:* the turn or the session's access to the tools ended before the call began.
  * *Uncertain:* the call may have taken effect, so the agent has to look before it repeats it.
* **Delegated harness children.** When a parent session's tool call opens or continues its
  managed child (`harness.delegate`, `harness.continue`), the child's bridged tools are
  advertised and granted under the parent's *delegating authority*, a daemon-only caller
  derived from the admitted invocation and never decoded from a request. The grant does not
  carry the invocation, so the child keeps its tools after the parent's tool call returns.
  Every tool call re-admits it against the child's immutable canonical parent and the parent's
  workspace. A session's tool call addressing that same session is not delegation and gets no
  grant.
  * The child inherits the parent's mode, as a native delegated child does: bypass only when
    the parent's delegating turn (a managed parent's tool grant, or a Bcode parent's current
    turn) was admitted in bypass, has not been stepped out, and the parent session is in bypass;
    enforce otherwise. It is linked to the parent, so stepping the parent out of bypass steps
    the child out too.
  * Approvals for the child's bridged tools surface in the parent's view (the grant carries the
    parent's interaction route, used when the child has no Bcode turn of its own).
  * A client that attaches to the child and submits replaces the grant with its own.
* **Codex keeps a thread's tool list.** Codex accepts `dynamicTools` only on `thread/start` and
  stores them with the thread, so a resumed thread keeps the bridged tools it was created with.
  `[harness.tools]` or plugin changes reach a Codex conversation's tool list only in a new
  thread; the host still authorizes each call against current policy.
* **Harness-aware `<bcode-agent>` instructions.** When composing the `<bcode-agent>` block for
  a managed conversation, Bcode passes the authoritative list of bridged canonical tools to the
  agent-profile service so guidance for Bcode-only tools (`ocr.extract`, `harness.delegate`) is
  included only when those tools are actually available, and appends a `[BCODE BRIDGED TOOLS]`
  table mapping each canonical name to the exact exposed wire name (including any
  `bridge_tool_prefix`) whenever bridged tools are active.

## Interactions and cancellation

Questions, approvals and requests for assistance have different authority semantics.
Responses bind the exact pending interaction, admitted caller, native binding and
ownership generation. Stale, mismatched or already-consumed responses fail closed.
A native request is not itself permission to execute a Bcode operation. Parent
assistance requires separately admitted authority rather than inherited parentage.

### Delegated control from a parent session

The only parent-relative control is *delegated control*: the active, host-registered tool
invocation of a child's immutable canonical parent session may address that existing managed
child. Naming a parent in a request is still not authority; the authenticated invocation's own
session must be the child's recorded parent, the child must already be a managed session in the
same canonical workspace, and every operation still passes tool permission policy and canonical
ownership, generation and retained-target admission. Creation remains limited to the calling
session as parent. Clients keep their own admission routes.

A parent approves what its child's native agent asks for only when it could do the same now without
asking anybody: its rules allow the call for certain, or its turn is in permission bypass. The other
limits of its turn count too, also in bypass: its list of tools, and that it may only read. Anything
else is refused as `managed_session_user_answers` and stays with the user, also a request that no rule
can judge, such as an approval of Codex. Declining widens nothing and is always possible.

It approves only a request that waits. While an answer of the user or a decision of the host is on
its way, or before the live view knows the request, the call is refused as `managed_session_conflict`.

A child's agent ends with the daemon that ran it. `harness.result` then calls the child `stopped` when
the last message that it was given has no end, and otherwise says how its last turn ended, so that
nobody does finished work again. `harness.continue` is refused, because only a client may bring a
native agent back. The parent can start another child, and a person can go on with this one with
`bcode send`. When another daemon that still runs has the child, the parent can read it and is told
so, but cannot reach its agent.

Two invocation-only reads of `managed-session/v1` support delegation
(`bcode_plugin_sdk::managed_session`): `delegated-binding` returns the child's exact retained instance and prepared/confirmed target (or none
when no session with that identity exists yet), and `delegated-history` drains at most one bounded native
observation page with the committed acknowledgement cursor before returning one bounded
canonical history page. Neither grants mutation, replay, resume or transport authority.

When the native harness withdraws an outstanding request (for example Claude Code cancels a
pending `can_use_tool` callback after an interrupt, or the native connection is lost or closed),
the plugin records an `InteractionWithdrawn { request_id }` observation. The canonical
interaction locator then names the withdrawal, so a late response is refused before dispatch,
and frontends close the prompt. A withdrawal is neither an answer nor a Bcode decision.

Cancellation retains its canonical intent and dispatch receipt. Native interruption
is an attempt whose acknowledgment is not authoritative settlement. Unconfirmed
effects remain visible as uncertain; completion requires authoritative
execution evidence, not merely a session identifier or a native result message.

An interrupt may name the submission whose turn the caller saw running
(`HarnessControlRequest::expected_submission_id`). A plugin that tracks its active submission
acknowledges without native effect when no turn or a different turn runs, so a late or repeated
interrupt never stops the next turn. The TUI names the running submission, and a repeat press
within two seconds names the same submission as the first press: pressing Esc twice on a stuck
turn stops that turn and leaves the follow-up that started immediately afterwards running.
Antigravity and OpenCode honor it; harnesses that do not track submissions interrupt whatever runs.

### Antigravity-native subagents

Antigravity runs the subagents its agent starts with `invoke_subagent` as separate native
cascades whose permission requests are never sent over ACP: a subagent that needs approval
waits indefinitely and the parent prompt never returns. While a turn has launched subagents,
the plugin polls the local language server that the same `agy` process serves on loopback
(port read from that process's `antigravity-cli/log/acp-server-*-<pid>.log`). It reports each
descendant subagent's role and state, and offers every step waiting for approval as an
ordinary approval interaction that carries the native tool name and input. The conversation's
agent policy (and permission bypass) decides it exactly like a parent approval; anything left
to the user is labelled with the subagent's role. The answer is delivered to that step, and the
interaction is withdrawn if the step stops waiting first or the turn ends. Antigravity's own
permission mode is unchanged.

The language server API is internal to `agy` and unversioned (verified against 1.5.15;
approval is verified end to end, denial uses the same call with `allow: false`). When the port
or API is unavailable, the session shows a one-time notice that subagent approvals cannot be
seen and the turn may wait until it is interrupted.

### Native correlation identity

Canonical storage treats a native correlation (a native turn or frame id) as one native turn
for the whole session: a result for a correlation already settled by another ownership
generation is refused. Plugins must therefore never reuse a correlation across generations.
Antigravity's ACP request ids restart with every `agy` process, so its frames are named
`acp-rpc-<generation>-<id>`.

If the daemon cannot record a managed conversation's native output, its observation watch logs
`managed observation watch page failed` (`bcode_server::harness`, on by default at warn) and
an attaching client shows the daemon's error code and pauses instead of reattaching repeatedly.
The watch keeps trying, with a growing delay, and carries on where it stopped as soon as a page
is recorded. This includes a page that conflicts with what the adapter or the store holds, since
the native agent runs on and waits for answers. Only a changed owner, or a request that the
adapter does not support or refuses as invalid, ends the watch. After three failed pages in a row,
or when a failure other than a changed owner ended the watch, the session's activity
(`bcode session activity`) reports the issue `the native agent's output is not being recorded`
until a page is recorded again.

## Authentication and billing

Provider-auth owns custody and namespace-level coordination. Supported custody modes
are native-managed, vault-managed and explicitly selected external custody. A native
account must not be represented by an empty vault profile. Secret access remains
plugin-scoped; account selection must not silently fall back to a different billing
route. [Going on with another sign-in](#going-on-with-another-sign-in) at a usage limit follows the user's
ordered list, can be turned off, and is told in the conversation.

Daemon-owned sensitive flows are ephemeral and bounded, shared only by the actual
credential namespace with independently cancellable waiters. Reconnect may recover
a still-live flow; restart requires fresh readiness inspection, not replay of a
callback or login mutation. Sensitive URLs, codes and input never enter ordinary
session history, model context or tool traces. Readiness status,
refresh and remote verification are distinct operations.

Plugins may explicitly declare the query service `harness-terminal-auth/v1`
(`terminal_auth_contract`, declared in `packages/harness/models/bpdl/harness.bpdl`). Its
`prepare_login` operation takes a `harness-login-request` (`schema_version`, `request_id`,
`instance`) and returns a `harness-login-reply` carrying the verified native login plan
(`harness-login-plan`); failures are the call's service error. The owning plugin interprets
configuration; the host validates correlation, namespace, executable, custody and current
admission before issuing the plan.

`ManagedSessionCommandHandle::terminal_auth_interface()` returns `Option<String>`
from the enabled service metadata for the canonically bound plugin only. Exactly one
matching declaration is required; duplicates fail closed and absent declarations return
`None`. Discovery grants neither readiness nor permission and does not launch native
programs. Callers must explicitly yield terminal ownership and obtain consent before
`ManagedSessionAuthFlow::terminal_handoff(interface_id)`. Reaping the exact child and
host reinspection remain mandatory; successful exit is not authentication readiness.
Discovery never derives or falls back to a vendor-specific interface.

Claude configuration selection consistently scopes status, login, execution and
resume through the same native configuration directory. Native login handoff belongs
on an explicitly connected client terminal, never daemon-inherited standard input.
Codex uses app-server and expected-turn steering. API-key delivery requires verified
ephemeral native credential storage; persistent fallback is not equivalent.

## Live ingestion

Interactive clients never poll for native output. An attached client issues one `watch`
request; the daemon then drives the attachment poll for that session, asking the adapter to
hold each page (`wait_millis`) until native output arrives. Each committed page reaches
clients through the ordinary session event subscription. There is one watch per session,
shared by every attached client. Requests may arrive on short-lived connections, so every
page is re-admitted as an interactive client attached to the session (falling back to the
requesting client while it is connected); the watch ends when no such client remains, the
owner generation changes or the daemon shuts down. Each page runs under the configuration
view pinned for its owner, exactly like admitted execute calls, never the daemon's startup
baseline (which may predate the instance's setup). Adapters that
ignore `wait_millis` remain correct: empty pages that were not held back off. A page that
carries live updates counts as progress, so streaming text asks for the next page immediately;
the adapter's own coalescing window bounds the page rate. The Claude Code plugin returns
the first text after an idle period at once and holds later live-only pages for its whole
coalescing window (`LIVE_COALESCE`, a few milliseconds from the first ready delta), returning
early only for durable evidence or when the live buffer reaches half of its bounds.

Long holds occupy a shared plugin invocation slot, so only a bounded number of sessions hold
at once; others use short pages with backoff. Explicit `observe` callers that pass their own
cursor are unaffected; a watch is attachment-scoped, not an always-on ingester.

A delegated child is the exception. When a parent session's tool call opens or continues a
managed child (`harness.delegate`, `harness.continue`) and the submission is accepted, the
daemon watches the child itself until its native work settles. Its native output, its approvals
and its bridged Bcode tool calls are processed while the parent does other work. What the host
decides about an approval, by the agent's policy or an inherited bypass, is delivered by the
daemon, as for every session without a client; the rest waits for the user. The idle native
process is kept so the parent can continue the child, and a client attaching to the child takes
over the watch.

## Presentation

SessionView owns renderer-neutral external-session semantics. Clients render
canonical observations even when the execution plugin is unavailable. Native text
is untrusted display content, not browser markup, terminal authority or tool calls.
Frontend response controls require current capabilities and exact interaction
correlation. Sensitive auth surfaces remain separate from the ordinary chat composer.
BMUX remains the terminal layout authority.

### Native-like transcript projection

Both SessionView reducers (`apply_event` and `apply_event_bounded`) project each canonical
external event into ordinary transcript items instead of one literal status message per event
(`bcode_session_view::external_projection`):

| Canonical evidence | SessionView item |
| --- | --- |
| `DeliveryClaimed` with a `Submit` request, or a legacy submission record | User message (`external-submission:{generation}:{submission}`) |
| `Text` | Assistant markdown labelled with the harness name; segmented text uses `harness_stream_identity(..).assistant_item_id()` so it replaces the live stream in place |
| `Reasoning` | Completed reasoning activity at `reasoning_item_id()`, honoring thinking visibility; opaque reasoning shows as withheld |
| `Tool` / `ToolResult` | Tool invocation `external:{generation}:{native_tool_id}` with the observing plugin as producer, input JSON as arguments, then finished/failed with literal output |
| `Usage` | Session usage (`runtime.latest_usage`, cost, cumulative tokens) keyed `external:{generation}:{observation}`, folded into the daemon usage projection with its page; `total_cost_micros` is the increment for that result (the Claude Code plugin converts Claude's running process total), so entries add. A reported cost is the vendor amount and is never repriced; an unreported cost (subscription) counts tokens with no estimate |
| `Result` | Nothing when it repeats the latest assistant text, otherwise an assistant message |
| `Interaction` | Compact notice plus `SessionViewSnapshot.pending_external_interactions` |
| `InteractionWithdrawn` | No item; removes the matching pending interaction |
| `Diagnostic`, failures, uncertain or not-applied reconciliation | Compact friendly notice |
| Execution, submission, binding, status, settlement, terminal, vendor, receipts, acknowledgements, preparation, process release, recovery | No item; execution lifecycle only |

`Diagnostic` is reserved for conditions a user should see. Routine operational telemetry, such as
the Claude Code plugin's closed-vocabulary host-tool bridge status (namespace
`claude_code.host_tools`) and uncorrelated settlement evidence (namespace
`claude_code.settlement`), is retained as `Vendor` evidence so canonical history keeps it without
adding transcript notices to every native turn. Process preparation, release and recovery are
likewise plumbing: a released conversation resumes transparently when reopened, so the
transcript reads like a native Bcode conversation.

The harness label is derived generically from the instance plugin id (`bcode.claude-code`
becomes `Claude Code`) and also labels live assistant stream items once known. Pending
interactions are removed by a successful `Respond` completion, a response record or an
`InteractionWithdrawn` observation, kept after a failed response, and cleared when a newer
ownership generation is observed. Observed native
tools never enter Bcode tool, permission or dispatch state, and terminal plugin visuals apply only
to tools owned by the declaring plugin. The bounded reducer journals every touched owner and
charges their exact before/after usage, restoring the view and ledger when the budget rejects
an event. The literal fallback (`canonical_external_text`, `external_history_page`,
`external_fallback_blocks`) is unchanged.

Live publishers must use `harness_stream_identity` for both streams. Reasoning live updates use
`ReasoningContentKind::Legacy` and `ReasoningContentRole::Unknown`, matching the durable
projection so display filtering is identical.

### Explicit Claude API-key custody

Claude Code's own sign-in remains the default (`billing.route = "native"`): its login, its settings
or the daemon's sign-in variables, in its own order. See the
[plugin's README](../plugins/claude-code-plugin/README.md). This section is about the separate,
explicit route for a key that Bcode keeps; it never imports native credentials or falls back to them.
To use a key only when the subscription is at its limit, see
[going on with another sign-in](#going-on-with-another-sign-in), which needs none of this.
The API route requires a `VaultManaged` instance and an exact plugin-owned `sshenv` auth profile.
No key belongs in plugin configuration, instance catalogs, or command arguments.

Example non-secret configuration (replace paths and verify the installed native version):

```toml
[auth.profiles.claude-api]
backend = "sshenv"
provider_id = "claude-code"
owner_plugin_id = "bcode.claude-code"
scheme = "api_key"

[auth.profiles.claude-api.map.api_key]
key = "ANTHROPIC_API_KEY"

[auth.profiles.claude-api.settings]
vault = "/absolute/path/to/auth-vault"
profile = "stored-api-account"

[plugins.config."bcode.claude-code".instances.api]
executable = "/absolute/path/to/claude"
config_directory = "/absolute/path/to/isolated-claude-config"
exact_version = "<exact installed --version output>"
setting_sources = []

[plugins.config."bcode.claude-code".instances.api.billing]
route = "api_key"
provider_id = "claude-code"
profile = "claude-api"
credential_namespace = '["/absolute/path/to/auth-vault","stored-api-account"]'
```

Enroll the API key through the existing provider-auth secret-field/vault enrollment surface owned
by `bcode.claude-code`; this example contains no secret and does not create a profile or grant.
The generic configured harness instance must use the same instance ID, executable and config
namespace, and this auth binding:

```json
{"provider_id":"claude-code","profile":"claude-api","credential_namespace":"[\"/absolute/path/to/auth-vault\",\"stored-api-account\"]","custody":"vault_managed"}
```

The credential namespace is the compact JSON array of the absolute vault path and actual vault
storage-profile name, not a display label. The profile's declared credential mapping must match
the owning plugin's registered API-key field. Current caller authorization and canonical
managed-session ownership are rechecked for every credential lookup. Matching configuration alone
never grants access. Missing, changed or revoked ownership, wrong custody/provider/profile/namespace,
unavailable material and cancellation fail closed. Sign-in variables of the daemon's environment do
not reach a process on this route, so they cannot select another account.

Local API readiness means that exact credential material is available for the selected launch;
it is not remote verification. API launch does not execute native-account `auth status` or login.
The key is injected only into the explicitly selected API process's cleared environment. Native
account status/login continues to use the native configuration namespace unchanged.

The plugin's manifest declares `credential_delivery = "invocation"`. It reads the selected
credential through the invocation's `invocation-credential/v1` service, whose request carries bounded
non-secret selection metadata and whose answer is `@secret`: it stays outside configuration, events
and diagnostics. The host refuses that read to every plugin without the declaration. Without the
service API execution is unavailable, never downgraded to native-account billing.

## Compatibility and verification

The independently evolving service interface is `harness/v1`; plugins that do not
provide it are not admitted. The envelope shape remains schema one.
The interface covers native-turn acceptance, consumed-prompt attribution, result
attribution, terminal disposition and background-work settlement. It
separates foreground outcomes, retained work, notifications, continuations and
tracking coverage; none substitutes for another. Operation
requests and responses validate correlation, operation family, instance, generation
and bounded payloads. Durable session-event changes follow the existing migration
and writer-epoch mechanisms rather than a parallel event database. Event schema
55 / writer epoch 20 fences the new closed observation variants and indexes;
existing epoch-19 data requires the explicit registered migration, preserving the
previous epoch-18 migration chain.

Deterministic protocol fixtures and isolated application tests supplement, but do
not replace, exact-version native acceptance. Native login behavior, background
continuation, interruption and process-loss reconciliation require explicit release
evidence. Unavailable executables, missing accounts and unapproved spending remain
reported acceptance blockers; fixture success does not establish live compatibility.

### Opt-in native CLI acceptance

With explicit authorization to use the existing native Claude subscription, run:

```sh
cargo test --locked -p bcode --features app,static-bundled-claude-code-plugin \
  --test harness_native_acceptance -- --ignored --nocapture
```

The tests verify the pinned Claude executable and wrapped executable hashes, use
native credential custody, and start a matching client/daemon in private Bcode
state without any model-provider credentials:

* `native_discovered_model_selected_before_two_turns` opens with a discovered model and runs two
  sequential submissions.
* `native_cli_two_turns_and_offline_canonical_history` checks two sequential submissions, exact
  result/attempt correlation, foreground completion and settled activity, then compares canonical
  history after daemon restart with the adapter disabled.
* `native_journey_approves_switches_model_and_resumes_after_restart` walks a selected-model open, a
  turn with a native approval, a mid-session model switch, a graceful daemon restart, recovery of
  the exact native conversation and resumed native context.

They do not establish native login handoff, recovery after a daemon that ended without releasing,
managed-tool execution, or background-continuation settlement. `BCODE_NATIVE_CLAUDE_CONFIG_DIR` may select an
existing native credential namespace; credentials must not be copied into test state.

For Codex (installed `codex` on `PATH`, existing native login in `BCODE_NATIVE_CODEX_HOME`,
`$CODEX_HOME` or `~/.codex`):

```sh
cargo test -p bcode --features app,static-bundled-codex-harness-plugin \
  --test harness_codex_acceptance -- --ignored --nocapture
```

It walks a selected-model open, a turn with a native approval, a later `NextTurn` after observed
completion, a mid-session model switch, a graceful daemon restart, recovery of the exact native
thread and resumed native context. Codex never reports authoritative settlement, so turns end at
the exact attempt's `SubmissionTerminal`. See `plugins/codex-harness-plugin/README.md`.

For Antigravity (installed `agy` on `PATH` or named by `BCODE_NATIVE_AGY_EXECUTABLE`, existing native Google OAuth login in `~/.gemini`):

```sh
cargo test -p bcode_antigravity_harness_plugin --test native_subscription -- --ignored --nocapture
```

Antigravity speaks ACP over stdio (`agy acp --stdio --disable-telemetry`), uses native Google OAuth
via `agy acp --login` (`harness-terminal-auth/v1`), discovers models via `agy models`, and
completes foreground turns at `SubmissionTerminal`. Losing the native process reports a
completeness gap without inventing a terminal outcome. See
`plugins/antigravity-harness-plugin/README.md`.

For OpenCode (installed `opencode` on `PATH` or named by `BCODE_NATIVE_OPENCODE_EXECUTABLE`; no login
and no paid model, because the test serves the model itself):

```sh
cargo test -p bcode_opencode_harness_plugin --test harness -- --ignored
```

Each conversation has a private `opencode serve` process on the loopback address.
`plugins/opencode-harness-plugin/README.md` has a table of what works.

Observation clients must use the exact returned `next_after`, including `None` on
an empty page, and adopt confirmed session bindings. Canonical history has a
separate cursor: an empty page with an unchanged cursor is its current tail, not
proof that future events cannot arrive. Diagnostics emitted on recurring bridge
operations have distinct observation identities; bridge identity is not an event ID.

## Native-parity daemon behavior

### Live text publication

An observation page may carry a transient `live` sidecar of contiguous appends to native
assistant text or reasoning segments. `ManagedHarnessRuntime::observe` strips it before the
canonical commit and, only after that commit succeeds, the canonical store republishes it as
`SessionLiveEventKind::AssistantTextStreamUpdated` / `AssistantReasoningTextStreamUpdated`
keyed by `harness_stream_identity(generation, segment_id)`. Stream revisions are byte
positions (`offset + 1 ..= offset + len`), so contiguous appends from successive pages have
contiguous revisions and any gap or overlap is detected by consumers instead of guessed.
Live updates for a segment that the same page finalizes durably are dropped, and a durable
`Text`/`Reasoning` observation with a segment identity retires the actor's live checkpoint for
that stream (with a tombstone), so late attachers never see finalized text twice. Streams that
never receive a durable segment (an interrupted or aborted block, or a lost connection) are
retired, with tombstones, for the whole generation once a committed page shows the foreground
native turn ended (`Result`, `NativeTurnTerminal`, `Settlement`), a gap or a disconnected status,
or the transport is gone (`Close` completion, `TransportReleased`, `RecoveryPrepared`). The
Claude Code plugin truncates oversized assistant text instead of dropping the message, so its
segment still finalizes.

### Mid-session configuration

The `managed-session/v1` `configure` operation (CLI: `bcode harness configure --request`) is an
interactive client control. Tool invocations are refused before admission. The
daemon admits the current client and owner, requires the selected backend's declared
`model_switch` or `permission_mode` capability (`Supported` or `Constrained`), retains a
`DeliveryClaimed` record, delivers once and records `DeliveryCompleted`, exactly like
interruption. An identical retry returns retained evidence; an ambiguous delivery remains
uncertain and is never replayed. Configuration neither issues nor revokes managed tool grants.

### Restart and crash recovery

Recovery is published behind the native-parity storage fence (schema 58, writer epoch 26).
A clean daemon stop closes each owned transport and, when the selected plugin proves the
exact physical reap, appends `TransportReleased`. The canonical validator requires the same
owner's acknowledged `Close` of the current confirmed binding; afterwards that owner can write
nothing further. `harness recover` on a new daemon appends `RecoveryPrepared` only when the
canonical tail is that release (exact sequence and evidence), the generation advances by one,
the daemon differs, the old execution lifetime is released, the caller is an interactive
client, the session is not workflow-owned, the workspace, instance and capabilities are
unchanged, the plugin is enabled and its exact resume preflight passes. The retained resume
`Open` is then the only native creation the new generation may claim. Prior input is never
replayed.

A termination or hangup signal (for example system shutdown or logout) is handled like an
explicit stop, so the release above is recorded.

A native process that ends while its daemon keeps running (it crashed, or its transport was
stopped) is recovered the same way without a restart. The interactive client sees the session's
native connection end for its attached generation and requests recovery; the daemon closes the
ended transport, records `TransportReleased` once the plugin proves the reap, and admits
`RecoveryPrepared` from that release. A release recorded by the recovering daemon itself is
first-hand evidence, so the daemon need not differ and no released execution lifetime is
required; an *abandoned* transport (no release) is still recoverable only by a different daemon.
The plugin replaces its closed process record when the next generation opens the resume.

A daemon that ends without releasing (killed, crashed, power loss) leaves no
`TransportReleased`. Its native children are stdio processes that end with it. Recovery is then
admitted as an *abandoned* transport: `RecoveryPrepared` carries `abandoned = true` and
reconstructed end evidence (the dead daemon's execution lifetime, with
`ABANDONED_TRANSPORT_EVIDENCE` markers in place of a Close and reap identity). The recovering
daemon must find the previous daemon's published execution lifetime released for the same state
location (by instance identity; identities are never reused) and no live or unverifiable
session-owner lease for it; the canonical validator requires that no release exists for the
previous generation and that the recovery follows the exact canonical tail written by that
owner. Everything else is as above. Deliveries that were claimed but never completed remain
uncertain and are never replayed; the resumed native conversation keeps its own history.

Only observation pages move the current page locator and only binding deliveries move the
current binding locator, so a recovered generation that is released again before it commits a
page leaves those locators owned by an older generation. Any earlier generation of the same
session whose locator row precedes the current `RecoveryPrepared` transfer is released history:
the recovered generation starts with no retained predecessor, and consecutive recoveries remain
usable.

### Answering a question after a clean stop

An interactive client can recover a released conversation with `harness recover`. After the
new generation opens the same thread, `interaction list --json` shows unanswered questions
under fresh exchange IDs with schema `bcode.harness.follow-up` version 1. To answer from the
session workspace, use `interaction respond <new-id> --payload answer.json` with a file such as
`{"next_turn":"For the installation directory, I choose /opt."}`. Include enough context in the
answer for the agent to understand it. Only the user's text goes to the agent. The question
and option labels are untrusted and are never copied into the message automatically.
A blank or whitespace-only answer leaves the reminder available. The reminder is optional.
It stays listed while the conversation is open, including after an ordinary message, without
keeping the session active or asking a delegating parent for input.
`interaction cancel <new-id>` dismisses the reminder.

This starts a **new turn** in the recovered conversation. Codex resumes a thread without
the old process's JSON-RPC requests. The interrupted turn and any claimed tool effects keep
their previous evidence. No tool result, approval, callback, prior input or grant is replayed.
The new message goes through ordinary client admission, including current workspace, tool
and permission checks. One client can consume the reminder. A lost acknowledgement or
uncertain delivery consumes it too. Inspect the conversation before sending anything else.

The verified release can carry up to 32 prompts totalling 64 KiB. Eligible prompts are
currently waiting native questions and blocking bridged exchanges whose producer supplies
a string in `follow_up_question_v1` opting into retention and suspension. The producer must
be safe to drop while waiting. The question plugin supplies the questions and option labels.
An unanswered reminder can pass through another clean release. Only prompts already visible
at shutdown qualify. Later questions within a native callback batch, partial answers, approvals,
assistance requests, oversized prompts and abandoned transports have no such recovery.
An old-generation exchange ID cannot answer a follow-up.

### Native frames the adapter does not understand

A native session is never ended because of what it sends. Frame types newer than the adapter
(progress, keep-alive, summaries) are relayed as notices; malformed frames, unusable lifecycle
or correlation shapes, unparseable and oversized lines are skipped with a fixed-reason notice
that the conversation reports once per kind; control requests the adapter cannot serve are
refused so the native agent never waits on them; and frames that cannot be correlated with a
live submission (with their tools' task frames) are skipped so they are never credited to a
later one. Only a native session identity mismatch, or a consumer that stops draining a
byte-bounded event queue, ends the transport, and the reason is recorded in the conversation.
An observation that contradicts recorded evidence is refused by canonical storage on every
retry, so it is replaced by a `native_update_skipped` notice marked as a gap, the adapter's page
is acknowledged as offered, and later output (including approvals) is recorded normally. The
notice settles nothing: work the refused observation would have ended stays unsettled.
Lost observation bookkeeping is reported once as a gap on the next committed page and cleared
when that page is committed. An idle poll that carries nothing new and reports an unchanged
status is not written to history.

### Idle shutdown

The idle-only stop and idle timer are blocked while any managed session's committed evidence
shows live native work: a submission without an end of its own, a running native turn, unsettled
authoritative settlement, or nonterminal background work or continuations. Idle managed
sessions may still stop; they remain recoverable.

The end of another turn ends no submission: an agent can finish a turn that it began by itself
while a message still waits for one.

Where the native side says that it is idle (`idle` of Claude Code, whether or not its settlement is
verified), no turn runs and none is due. Settlement is then no longer awaited, and a continuation
that got no turn, such as one for a background command that ended within the running turn, is no
longer live. Its canonical record stays unresolved: no end is made up for it. Background work and
submissions go on until they end themselves. The exception is a submission whose end may never be
seen, because it is uncertain that the agent got it, or because evidence was lost since: it counts
as live only until the native side says that it is idle.

A background task that ends while the native side is idle usually makes the agent begin a turn at
once, but nothing says so when it does not. The session therefore counts as working for ten more
seconds, unless the native side says before that that it runs or is idle. The daemon announces the
end of that wait to whoever watches the session.

## Selecting a backend from an open conversation

`/model` opens the execution picker from ordinary and managed conversations. It lists
provider and configured native models with their backend/account identity. The picker's
setup/sign-in action uses the same native installation and login journey as startup;
it remains reachable while discovery is pending or fails. Discovery never sends a test prompt.

Selection uses the central execution resolver. Provider model changes retain ordinary
sessions; native model changes on the exact attached instance use native configuration.
Crossing backends creates a new conversation in the current workspace without copying
history or changing the startup default. The previous conversation remains in Sessions.
Selection is unavailable until the current turn and pending native interactions finish.

A model change is always requested in the open conversation. Leaving a conversation releases its idle
native process, so a choice made in a picker outside the conversation (after Setup) opens it again,
which resumes the process, and requests the change there. A native tool may only remember a model that
it has answered with. The terminal therefore requests an acknowledged change again after a resume if
no answer came from that model yet. If the process cannot be resumed, the choice is dropped. If the
instance is configured differently than the conversation is bound to, the choice opens a new one.
Messages wait until the outcome of the change is known; unless it is acknowledged, they return to the
composer. A refusal names the model that stays in use. Claude Code also takes
full model IDs that it does not list, and checks such an ID itself with a request of one token.
Cancellation returns to the originating conversation without provider fallback.

The new conversation opens at once and its agent starts behind it, exactly once. What is sent
meanwhile waits in the client, because the daemon admits input only for a confirmed session, and
goes out in order when the agent is ready. In every conversation, also with an agent that runs already
and while a message is tried again, the next message goes out only on the receipt for the one before;
that its delivery was recorded is not enough. `/native retry` and skills count as messages here; while
something is being sent, they and `/native composer` are refused and stay in the composer, unless
something else was typed there: then the status names the command. A message
does not steer past one that had to be queued, unless the user queued that one on purpose in this view;
after a reconnect that is no longer known, and nothing steers past it. Nothing steers either while
the daemon's queue was not read yet, or while a queued message is just being delivered. An answer only
changes the conversation that it was sent from, also if another one is shown or being opened. If the conversation is paused
because its output cannot be recorded, waiting messages return to the composer. If the agent refuses one, it and all later ones
return to the composer, before what was written since. If a delivery is uncertain, only the later ones
return. Until the agent is ready the text is stored as the draft of the directory, so that closing
Bcode does not lose it. It is stored only after the draft of the directory was read, because that read
would otherwise bring the waiting messages back as an old draft. If the conversation ends
before that, the stored draft stays, and what was written is added to it.

A start that fails, or a session that cannot be opened, leaves the text in a conversation that has no
agent. It sends nothing until a model is chosen, also after the picker or Setup was closed without a
choice; the text never goes to Bcode's own agent instead. After an uncertain start, look in Sessions
before choosing again. Opening another conversation or closing Bcode wins over an agent that becomes
ready at the same time. A start is not undone by leaving its conversation: the session that it created
is in Sessions.

### Models that an agent listed last

After an instance answered, the daemon keeps the names of its models in
`<state directory>/agent-models-v1/`, one private file per plugin, instance and account namespace.
The file records the version that the agent told and the state of its program (path, size, times).
It is not used when the program or the account differs, and it is removed when the account is signed
out. The files hold no credential and prove no access; they can be deleted at any time.

## Declarative configuration and local native registrations

Native installations can be declared in `bcode.toml` or added interactively through
Setup. Interactive setup never rewrites declarative configuration, including Nix-managed
symlinks. Its version-one registration document lives at
`<state-root>/plugins/bcode.harness/native-registrations.json`, independently of daemon
artifact caches. Credentials and login sessions remain owned by the native agent.

The generic harness plugin resolves declarations and local registrations together. A declared
instance ID wins as a whole, including disabled declarations; adapter settings are not merged
field-by-field across different installations. Differing local registrations are reported as
shadowed. Explicit plugin disables cannot be overridden by local registrations. A local entry
may be promoted into declarative configuration using the same ID without creating duplicate
execution choices. Adding an installation does not change the startup model default.
The harness plugin's own tools (`harness.delegate` and its description of the available agents)
use the same merge, so an agent added through Setup is a delegation target too; the host still
refuses a child whose adapter plugin is not loaded.

Choosing an installation in Setup registers it; there is no second question. The daemon prepares
the candidate again and registers it only if it is still exactly what Setup prepared, under an
optimistic state revision. Atomic replacement under a filesystem lock prevents lost updates; unsupported or
corrupt documents are preserved and fail closed within native discovery/setup. Normal provider
operation does not depend on native registration health. Source verification can retain exact
loader-selected symlink targets for reading without granting authority to edit those targets;
a changed target requires a new launch/review. Active native sessions retain their exact admitted
configuration rather than switching account or executable after a configuration change.

Setup reuses a matching effective installation. Existing native login is inspected rather than
persisted as readiness; sign-in uses the agent's own authentication flow. Leaving
Setup without choosing an installation writes nothing. Cancelling login after registration leaves a registered
installation whose authentication can be completed later. F2 remains available while model
discovery is pending or fails; discovered unregistered tools are identified in picker status.

## TUI managed chat parity

The TUI presents a managed conversation in the same root UI as a native Bcode chat. The
policy lives in `packages/tui/src/managed_controls.rs`; transitions in
`packages/tui/src/managed_flow.rs`.

* **Native dialogs.** Pending interactions come from
  `SessionViewSnapshot::pending_external_interactions` for the attached generation only.
  Approvals use the existing permission dialog (approve/deny, never remember or batch) with
  the native `tool_name` and `input_preview` as untrusted display arguments. Questions and
  assistance requests use the question-plugin inline surface opened without canonical
  tool-exchange semantics (single radio question whose option values are native choice ids,
  free text allowed; assistance is free text only). A decision emits
  `TuiEffect::RespondManagedInteraction`, executed only through the sealed
  `ManagedSessionCommandHandle::managed_session_respond`. One response identity is minted
  per decision and reused while an outcome is uncertain. Nothing is re-sent automatically but an
  answer whose sending the end of a view broke off: the next view of the same generation gives it
  again under the same identity, which the daemon takes once.
  Dismissing a question sends no response; `/permissions` presents held requests again and
  `/native respond <generation> <request> <response> approve|deny|answer <choice> [text]|assist <text>|<JSON>`
  remains the text fallback.
* **Host operations.** Purely local presentation state (theme, profile, streaming policy,
  configuration reload) runs without any client. Allow-listed host operations (session
  picker/catalog, search and indexing, rename/delete, monitor/children, timeline,
  X-ray, command palette loading, plugin status notes) use a lazily constructed host-only
  client. Submission, interruption, responses, configuration and model execution never use
  it. Opening another session or starting a new one ends the managed root and continues in
  the ordinary route, which reroutes managed sessions back to managed reattachment.
* **Native settings.** `/model` and `/models` open the shared execution picker. Choosing
  another advertised model on the exact attached instance switches through
  `managed_session_configure` with `HarnessSessionSetting::Model` (the native selector);
  choosing another backend opens a new conversation. `/plan` selects
  `PermissionMode::Plan`, `/build` selects `Default`, `/agent plan|build|accept-edits`
  selects explicitly, and the agent-cycle key cycles Default → AcceptEdits → Plan. Each
  change uses a fresh mutation identity; at most one is in flight and ambiguous outcomes
  are reported, never replayed. Acknowledged settings appear in the status indicator.
* **Native slash passthrough.** Only `MANAGED_NATIVE_PASSTHROUGH_COMMANDS` (currently
  `/compact`) is submitted to the native agent as ordinary managed input. Other unknown
  slash commands are never forwarded; `/clear` is intentionally excluded. Slash
  completions in a managed chat are derived from the same allow-list.
* **Seamless reopen.** When the attachment watch reports `managed_session_stale_owner`
  (for example after a daemon restart), the root stops and the journey calls
  `ManagedSessionCommandHandle::recover` with a fresh recovery identity, then reattaches
  at the returned generation with a status message. Other continuity loss reattaches the
  same owner. Automatic continuation is bounded (three attempts per minute); on failure the
  TUI shows an actionable message naming `bcode tui <id> --managed-instance <instance>
  --managed-generation <generation>`. No Start or native process is replayed.
* **From one view to the next** (`between_views`). What was written goes along in the client, because
  the daemon may be gone. Messages that wait stay separate messages, in order. The composer goes
  along, and is stored, only if this view changed it, so that an idle client does not overwrite what
  another one wrote. A message that was given to the daemon without an answer holds back later ones
  until it is known what became of it. If it is queued or recorded, it stays there. On the same
  generation it is asked for again with exactly the same identities, which the daemon answers from
  its record or takes once. On a new generation the client reads the queue and then the conversation:
  a delivery is recorded before the message leaves the queue and before the agent gets it, so a
  message in neither never arrived and goes out again before the later ones. If that cannot be
  proven, for example because the part of the conversation was not read, it returns to the composer
  with the later ones, and the status says that it is not certain. If no view follows, because of an
  error or because the user closes Bcode, the screen tells the text that could not be stored.
* **Routing.** An ordinary open (`bcode tui <id>`, the session picker, search navigation)
  first reads the managed binding; a managed session is handed to the managed reattach
  route instead of an ordinary model attachment.
