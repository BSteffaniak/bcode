# Open work and when a turn ends

A model that answers without calling a tool has nothing more to do *right now*. That does not mean
the user's problem is solved: a build may still run, delegated children may still work, or recorded
outcomes may be unfinished. The host therefore decides when a turn ends. The turn ends when the
model stopped **and** nothing is open. The same rule applies to every session and every tool; it
does not look at what kind of task the session does, and it never writes a message in the user's
name.

## What happens when the model stops

| Open | What happens |
| --- | --- |
| New input arrived for this turn | It is activated and the model is called. |
| Other input is queued behind the turn | The turn ends so that input runs. Live work belongs to the session, so the next turn waits for the same work. |
| Live work: active delegated children, dispatchable queued tasks, background jobs | The turn **sleeps**. No model call is made until something is reported. |
| An unanswered background question | The turn sleeps until the answer, however long it takes. If ledger items are open, the model is told once to go on with what does not depend on it. |
| Unfinished [outcome ledger](native-delegation.md#outcome-ledger) items, nothing live | The same turn continues with a request-local host note naming the items. |
| An item recorded as blocked | The ledger tool asks the model to verify a new or changed blocker before answering. Blocked items do not keep the turn open. |
| Nothing | The turn ends. |

A sleeping turn wakes for a steering message from the user, and for the notification that a child
settled or a job exited ([session notifications](orchestration-runtime.md#1-session-notifications)).
Both reach it as steering, so the model sees the new information itself. Cancelling the turn works
as at any other time. While the turn sleeps the TUI shows what it waits for.

The assistant's answer is shown as soon as it is written; sleeping delays only the end of the turn.

## Work meant to keep running

A development server never exits, so a turn must not wait for it. `shell.run` with
`background: true, leave_running: true`, or `shell.job` with action `leave_running` for a job that
already runs, takes the job out of the turn's live work. The job is still followed and its exit is
still reported. A tool plugin does the same by registering its job with `holds_turn: false`.

## Waiting tools

`harness.wait` and `shell.job` with action `wait` return early when the user or a coordinating agent
sends a message to the running turn, so the message is not held up by the wait. A `shell.job` wait
also returns for reports of other finished work. Both yield to queued input, including a refused
steer. The wait does not activate that input or change its account: the current turn still needs
to end before the queued turn starts. Prefer ending the reply unless an intermediate inspection
deadline is needed.

## Bounds

* Sleeping makes no model calls. When nothing is reported for 30 minutes the model is told once
  what still runs, so a hung job is noticed; the interval doubles each time.
* A turn that stops three times in a row without closing an item, starting work or receiving a
  report **pauses**: it ends with a visible system message naming the unfinished items. Rewording an
  item or moving it between open states is not progress.
* One turn continues at most 64 times on host notes.
* Turns whose result is consumed by a program (workflow steps, structured output, request-only
  context) cannot be steered and therefore never sleep or continue this way.

Host notes are request-local system guidance. They are not stored as conversation input.
