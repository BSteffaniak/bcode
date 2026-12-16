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
  "job_id": "job-3f9c01aa-1",
  "state": "running",
  "log_path": "<state>/session-artifacts/<session>/shell-jobs/job-3f9c01aa-1.log",
  "log_bytes": 412,
  "first_output": "   Compiling bcode_config v0.0.1 ...",
  "first_output_truncated": false
}
```

The command, working directory and environment are resolved exactly as for a foreground run
(direnv selection, removed variables, the `bcode` runtime variables), and permission policy
evaluates the same command facts: `background` does not change what is authorized, only how
the process runs. `timeout_ms` does not apply to a background command.

A job:

* runs in its own process group, with stdin closed and stdout and stderr written to its log;
* keeps at most `max_log_bytes` of output; later output is discarded after a truncation note;
* keeps running when the turn is cancelled or ends;
* is killed (its whole process group) by `shell.job` terminate, by deleting its session, and
  when the daemon stops;
* hangs up its process group when the command exits, as a closing terminal does, so `nohup`
  is needed for anything meant to outlive it.

A command that exits before `shell.run` returns reports `state: "exited"` and its exit code
directly.

## Exit notifications

When a job exits, its session receives an automatic message (a session notification, see the
[orchestration runtime](orchestration-runtime.md#1-session-notifications)) with the job, exit
status, run time, log path and the last kilobyte of output. It steers the session's active turn
at the next round boundary, or starts a follow-up turn when the session is idle. Each job is
reported at most once, and not at all when the session already saw the exit in a tool result:
the job exited while `shell.run` waited, or a `shell.job` call reported it.

## `shell.job`

| `action` | Result |
|---|---|
| `status` (default) | `state` (`running` or `exited`), `exit_code`, `signal`, `runtime_ms`, `log_path`, `log_bytes`, `log_truncated` |
| `output` | Status plus `output`: the last `tail_bytes` of the log (default 4 KiB), or `length` bytes from `offset`; at most 64 KiB |
| `wait` | Waits up to `timeout_ms` (default 30 s, at most 10 min) for the exit, then reports status, `timed_out` and the last 4 KiB of output. Cancelling the turn ends the wait, not the job |
| `terminate` | Sends `SIGTERM` to the process group, then `SIGKILL` after 2 s |

Output is read from the log with escape sequences and control characters removed; it is
untrusted command output. Reads need no permission; terminate is a mutating operation.

A handle reports `unknown` when it belongs to another session, after a daemon restart (jobs do
not survive one, and no exit notification is sent for them), or once a finished job is
forgotten: the plugin remembers the latest 64 finished jobs.

## Limits

```toml
[tools.shell.background]
max_jobs_per_session = 8        # running jobs per session
max_jobs = 32                   # running jobs across sessions in one daemon
max_log_bytes = 67108864        # bytes kept per job log (64 MiB)
```

Starting a job beyond a limit fails with an error naming the limit. The host also follows at
most 256 jobs per daemon. Background commands need a persistent session (for the log) and are
supported on Unix.

## Host contract

The host side is generic; the shell plugin is its only producer today.

* `bcode.background-job-host/v1` `register` (nested invocation service): the plugin registers a
  job during the invocation that starts it, before the process starts. The host binds the job
  to the invoking plugin and the invocation's session. A plugin never names a session.
* `bcode.background-job/v1` (plugin service): `status` answers `running`, `exited` with an
  optional notification, or `unknown`; `terminate` kills and forgets a job.

The host polls `status` every second while a job runs, delivers the notification with the
idempotency key `job:<job>:exit` under the plugin's producer identity, and stops following on
`exited` or `unknown`. Deleting a session terminates its followed jobs. Followed jobs keep the
daemon from stopping for idleness ([daemon dormancy](daemon-dormancy.md)). Registrations live
in the daemon only.
