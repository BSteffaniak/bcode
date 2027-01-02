# Background commands

`shell.run` runs a command in a pseudo-terminal and waits for it, up to `timeout_ms` (30 s by
default). Long builds, test suites and servers should run in the background instead, so the
turn can keep working while they run. This is section 2 of the
[orchestration runtime](orchestration-runtime.md).

## Starting a job

`shell.run` with `background: true` starts the command as a job owned by the shell plugin and
returns after at most about a second:

```json
{
  "mode": "background",
  "job_id": "job-3f9c01aa5e7d42b1",
  "state": "running",
  "log_path": "<sessions>/session-artifacts/<session>/shell-jobs/job-3f9c01aa5e7d42b1.log",
  "log_bytes": 412,
  "first_output": "   Compiling bcode_config v0.0.1 ...",
  "first_output_truncated": false
}
```

The command, working directory and environment are resolved exactly as for a foreground run
(direnv selection, removed variables, the `bcode` runtime variables), and permission policy
evaluates the same command facts: `background` does not change what is authorized, only how
the process runs.

A turn hears nothing, not even a message from the user, while a foreground command runs. A
`shell.run` with a `timeout_ms` above 30000 (30 seconds) therefore starts as a background job with
that time limit, whether or not it asks for one, wherever the host supports jobs. This decision is
made before spawn: a live PTY is never detached or restarted. Commands that require a foreground
PTY should request at most 30 seconds. Use explicit background mode for potentially slow work.

`timeout_ms` is optional for a background command. When given, the job is terminated once it
has run that long (`SIGTERM` to its processes, then `SIGKILL` after 2 s; the Job Object is
terminated on Windows), and its status and exit notification say it timed out. Without it the
job runs until it exits. The deadline is recorded with the job, so it holds across daemon
restarts.

A job:

* runs under a small supervisor process (the Bcode executable serving the session, as a hidden
  subcommand) that is detached from the daemon, in its own process group (a Job Object on
  Windows), with stdin closed and stdout and stderr written to its log;
* keeps at most `max_log_bytes` of output; later output is discarded after a truncation note;
* keeps running when the turn is cancelled or ends, and when the daemon stops or restarts;
* is killed (its process group, and the processes it started in groups of their own) by
  `shell.job` terminate, by its `timeout_ms`, and by deleting its session;
* hangs up its process group when the command exits, as a closing terminal does, so `nohup`
  is needed for anything meant to outlive it (on Windows, what the command leaves in its Job
  Object is terminated).

A command that exits before `shell.run` returns reports `state: "exited"` and its exit code
directly.

### Launch and retry

The first wait is a yield point for a job. It does not change its deadline, session owner or
permissions. A short foreground PTY stays synchronous because moving it to a pipe after launch
would change the command's terminal and input semantics. An ordinary call that needs to yield
should choose background execution at launch.

If the supervisor disappears after creating the log but before confirming launch, the error
includes `job_id` and `launch_confirmed: false`. Even an empty log is consistent with a command
having made changes. The host keeps the record and checks for process or exit evidence. A job
without either counts as running during the two-minute startup grace period measured from
launch, then reads `lost`. A missing process identity prevents safe signalling. A lost job may
have left work running.

Recovery only reads existing evidence. It never launches the command again. If a response was
lost, use `shell.job list` and inspect the log and the intended effects before deciding whether
to run anything again. A fresh `shell.run` is a new launch, even with identical arguments.

## Jobs and the turn

A running job keeps the session's turn open: when the model ends its reply, the turn sleeps
without calling the model and wakes when the job ends (see [open work](open-work.md)). For a
command meant to keep running, such as a server, start it with `leave_running: true`, or use
`shell.job` with action `leave_running` later; its exit is still reported. Reserve `wait` for a
specific inspection deadline, not routine completion. It yields to steering, other completion
reports and queued follow-ups without consuming the message or changing its placement.

## Exit notifications

When a job ends, its session receives an automatic message (a session notification, see the
[orchestration runtime](orchestration-runtime.md#1-session-notifications)) with the job, exit
status (or that it timed out), run time, log path and the last kilobyte of output. It steers the
session's active turn at the next round boundary, or starts a follow-up turn when the session is
idle. Each job is reported at most once, also across daemon restarts, and not at all when the
session already saw the end in a tool result: the job exited while `shell.run` waited, or a
`shell.job` call reported it. While a `terminate` goes on, the end is not reported: its result tells
what came of it.

## Restarts

Jobs survive daemon restarts. The next daemon resumes following each job:

* a job still running (its supervisor or command is alive, matched by process id and start time
  so a reused process id does not count) is followed as before;
* a job that exited while no daemon ran is reported once, from the exit status its supervisor
  recorded;
* a job whose processes are gone without a recorded exit (the computer restarted, or the
  supervisor was killed) reports `state: "lost"`, once.

`shell.job` works on resumed jobs (status, output, wait and terminate), and running resumed jobs
count toward the limits below.

## `shell.job`

| `action` | Result |
|---|---|
| `status` (default) | `state` (`running`, `exited` or `lost`), `exit_code`, `signal`, `runtime_ms`, `log_path`, `log_bytes`, `log_truncated`; for a job with a timeout, `timeout_ms` and `timed_out` |
| `output` | Status plus `output`: the last `tail_bytes` of the log (default 4 KiB), or `length` bytes from `offset`; at most 64 KiB |
| `wait` | Waits up to `timeout_ms` (default 30 s, at most 1 h) for the exit, then reports status, `timed_out` (the wait) and the last 4 KiB of output; `job_timed_out` when the job's own timeout ended it. Cancelling the turn ends the wait, not the job |
| `list` | The session's jobs without a `job_id`: first those that run or of which processes still run, then the most recently ended, at most 20, each with the facts of `status`, and `more` when others were left out. Pass `next_offset` as `offset` for another page |
| `leave_running` | Lets the turn end while the job runs |
| `terminate` | Sends `SIGTERM` to the job's processes, then `SIGKILL` after 2 s to every one that is left (terminates the Job Object on Windows). When processes of an ended job still run, `status` names them in `still_running_pids`, `terminated` is `false`, and another `terminate` ends them |

Output is read from the log with escape sequences and control characters removed; it is
untrusted command output. Reads need no permission; terminate is a mutating operation.
A list does not count as having seen an exit, so the exit is still reported.
Each agent list reads a fresh window of up to 256 jobs. Offsets count jobs in that window.
Concurrent starts and exits can reorder pages, so compare handles or refresh from offset zero.
When `more` is true without a `next_offset`, the window or scan limit was reached. Older jobs
remain accessible by handle.

A handle reports `unknown` when it belongs to another session or its files are gone. A job's
files stay until its session is deleted.

## Seeing and stopping jobs yourself

You can see, follow and stop the same jobs while the agent goes on. Your reading does not consume
anything: the agent still gets the exit report and the output it asks for. This works for jobs
started before a daemon restart, and from any number of clients at once.

* **TUI**: `/jobs`, *Background Jobs* in the command palette, or a click on the status text of a
  turn that waits for background jobs. The view shows each job's state with its exit code or
  signal, run time and command, and follows the log of the selected job. `up`/`down` select a job,
  `pageup`/`pagedown` and the wheel read back, `end` follows again, `s` stops the job after a
  question, `l` lets the turn end while the job runs on, and `escape` closes the view. The keys are
  in the scope `jobs` of the [key bindings](tui-keybindings.md). The view keeps at most the last
  64 KiB of a log; while you read back in a full one, it waits.
* **CLI**: `bcode jobs list SESSION_ID`, `follow SESSION_ID JOB_ID [--from-start]`,
  `stop SESSION_ID JOB_ID` and `leave-running SESSION_ID JOB_ID`, each with `--json`. `follow`
  prints the last 4 KiB (or everything) and goes on until the job ends, also across a daemon
  restart; interrupting it does not stop the job. With `--json` it prints one object per line:
  `background_job_output` records and at last `background_job_ended`.
* **Web**: the session page lists the jobs and stops one after a question. It does not show logs.

When you stop a job, the request is recorded before the job is killed. The exit report then says
that the user stopped it, and `shell.job` reports `stopped_by: "user"`. If the request cannot be
recorded, nothing is killed and you get the reason. A stop goes on when the client that asked for it
disconnects.

A stop succeeds only when all processes of the job are gone, also those that ignore `SIGTERM` or
outlive the command. Otherwise the job reads `running`, or `stopped by user, 2 processes still run`,
to you and to the agent, and you can stop it again; `bcode jobs stop` then exits with a non-zero
code, also with `--json`. You can also stop what is left of a job that the agent ended; its end
stays the agent's. On Unix one kind of process cannot be found: one that started a session of its
own (`setsid`, as daemons do) and whose parent had exited before the stop. It is neither ended nor
counted.

A list has at most 64 jobs and says when others were left out; one read returns at most 64 KiB.

## Terminal support and input ownership

The jobs dialog uses BMUX's `ModalFrame`, `TextViewComponent`, `ScrollView`, action rows,
hit regions and keyboard events. Each observer keeps its own log position. Opening the dialog
grants no input rights. A refresh can show an exit even when the agent has already seen it
and no notification or model turn follows.

Background jobs have closed stdin. Neither a person nor an agent owns a writer. A foreground
PTY, an interactive background job and a persistent shell that retains a directory and
environment across commands have different lifetimes. The last two are outside the current
contract. Before adding input, a supervisor would need to enforce these rules.

* Launch authorization covers only the original command. Agent writes require a separate
  decision on the exact job, input and current ownership generation. Direct user typing
  requires an explicit takeover of that job and cannot authorize later agent writes.
* Show the current controller to both parties. Serialize handoff with writes, reject stale
  owners, and revoke control on disconnect or recovery. Require a fresh claim to resume.
* Report changes of controller and outcomes as bounded events. Keep keystrokes and secret
  prompts out of transcripts, notifications and diagnostics. Suppress sensitive echo before
  recording any output. Today, command arguments and logs are retained and excerpts can reach
  the model. Control-character stripping does not redact secrets.

### Supervision decision

At BMUX revision `58b085c34b33684f92866ed34933950f6eccace6`, the foreground shell uses
`bmux_pty::PtyCommand`. A `PtyProcess` offers capabilities, a writer, resize and a bounded
event queue ending in an exit event. A slow reader can block the process. Independent log
cursors and durable exit records would still require a continuously draining supervisor.

An isolated BMUX server could host panes across client disconnects. `ConfigPaths::new` takes
explicit config, runtime, data and state roots, and `BmuxServer::from_config_paths` supports
a separate endpoint. This would add a second server lifecycle and protocol negotiation.
Neither a pane attachment nor a PTY writer establishes the session's authority to replay
output, send input or stop a job. Before adopting that server we would need a headless job
contract with stable lookup, retained exit evidence, bounded independent byte reads and
exclusive, revocable writes across reconnects.

Keep the detached Bcode supervisor. It runs the serving executable and uses the owning
session's artifacts. Job management never looks up an installed BMUX binary, opens a BMUX
socket, or starts, adopts or shuts down a BMUX server. This applies even when the user's
BMUX version is incompatible. A command the user explicitly runs can itself invoke BMUX.

Any future managed BMUX instance would need a bundled, version-matched executable, private
roots and registry keyed by Bcode artifact identity and state location, and its own socket,
startup lock, coordination state and session namespace. Verify ownership and compatibility
before reconnecting or cleaning up. A collision must fail closed without touching the
existing instance.

## Limits

```toml
[tools.shell.background]
max_jobs_per_session = 8        # running jobs per session
max_jobs = 32                   # running jobs across sessions in one daemon
max_log_bytes = 67108864        # bytes kept per job log (64 MiB)
```

Starting a job beyond a limit fails with an error naming the limit. The host also follows at
most 256 jobs per daemon. Background commands need the session's artifact directory (for the
job's log and files) and the Bcode executable serving the session (to supervise the job); every
daemon-backed session has both, only sessions kept in memory (as in tests) lack an artifact
directory. They are supported on Unix and Windows.

## Durable state

A job's files live in `shell-jobs/` under the session's artifact directory, so they are removed
with the session:

* `<job>.json`: the job record, written before the supervisor starts (session, command, start
  time, `timeout_ms` and its deadline, log limit);
* `<job>.pid.json`: the supervisor's and the command's process id and start time (and the Job
  Object's name on Windows), written by the supervisor once the command runs;
* `<job>.exit.json`: exit code or signal, whether it timed out, end time and log size, written
  atomically by the supervisor when the command ends;
* `<job>.seen`: the session saw the end in a tool result;
* `<job>.stop.json`: a person asked to stop the job, when, and which of its processes were left;
* `<job>.left.json`: the processes left of a job that the agent ended;
* `<job>.log`: the output.

Every file is versioned; an unreadable file or one of an unknown version is treated as absent.
The supervisor checks that the job record still exists; when the record is gone (the session was
deleted, possibly by a daemon that did not know the job), it stops the job and removes the rest.

Job identifiers are random (`job-` and 16 hexadecimal digits) and checked against existing jobs
of the session, so they stay unique across restarts.

## Host contract

The host side is generic; the shell plugin is its only producer today. The contracts are
declared in `packages/plugin-sdk/bpdl/background-job.bpdl` (`bcode_plugin_sdk::background_job`).

* `background-job-host/v1` `register` (nested invocation service): the plugin registers a
  job during the invocation that starts it, before the process starts. The host binds the job
  to the invoking plugin and the invocation's session. A plugin never names a session.
* `background-job/v1` (plugin service): `status` answers `running`, `exited` with an
  optional notification, or `unknown`; `terminate` kills and forgets a job. Requests carry the
  owning session's artifact directory (`artifact_root`), where the plugin finds a job started by
  an earlier daemon.
* `background-job-view/v1` (plugin service, optional): `list`, `read` (from an offset, or the end)
  and `stop` for a person. Reads must not mark an exit as seen, and after a `stop` the exit
  notification must say that the user did it; a plugin that cannot ensure this stops nothing and
  answers why (`refused`). `remaining_processes` counts what still runs of a stopped job. Jobs of a
  plugin without this service are followed and reported, but not listed.

Clients use the portable operations of `BackgroundJobApplication` in `bcode_session_models`. The
host asks every plugin that serves the view, bounds and cleans the answers, and names plugins that
do not answer. It adds whether the turn waits for a job, which it alone knows; letting the turn end
beside a job changes the job's registration and does not involve the plugin.

A plugin that serves `plugin-notification/v1` for `background-job/v1` tells the host when a job
ends, by naming the job in a notice
([Plugin change notifications](plugins.md#plugin-change-notifications)). The host then asks for
`status` once when it begins to follow a job, once for each notice that names it, and once after the
notices were interrupted. It also asks every minute, in case a notice was lost. The shell plugin
does this: a thread of it waits for the job's processes, which the system tells of also when an
earlier daemon started them or the supervisor was killed. A plugin that does not, and one whose
notices are interrupted, is asked every second.

The host delivers the notification with the idempotency key `job:<job>:exit` under the plugin's
producer identity, and stops following on `exited` or `unknown`. A delivery that fails is retried with backoff. When delivery or `status`
keeps failing, the daemon releases the job, so another daemon can try, and takes it up again itself
after a pause that doubles from one minute to at most 30. After six failed rounds it stops for good:
it shows a message in the session and removes the registration. If even the message cannot be
recorded, it keeps the registration and keeps trying at the longest pause.

Deleting a session terminates its followed jobs, and those that `background-job-view/v1` lists as
running or with processes left: a job is no longer followed once its end was reported. Followed
jobs keep the daemon from stopping for idleness ([daemon dormancy](daemon-dormancy.md)), so exits
are delivered promptly.

Registrations are durable: one small file per job in `<sessions>/background-jobs/`, naming the
plugin, the job and the session. A daemon follows a job only while it holds the registration's
file lock, so one live daemon of a state location follows each job. At startup and then every
minute a daemon claims the registrations no live daemon holds and resumes following them, so it
also takes over the jobs of a daemon that ended. One sweep examines at most 1024 files, and the next
goes on after them. A registration whose session no longer exists (deleted while no daemon followed
the job) has its job terminated and its artifacts removed.
A registration is removed once the exit was delivered (or the plugin declined to report it, or no
longer knows the job).
