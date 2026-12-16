# Continuation gate

A coordinator session can end its turn while it knows requested work remains: it reports an
"honest scope assessment: not 100%", or hands back a plan instead of executing it. The
continuation gate catches those turns and starts the next one automatically, so the user does
not have to ask "why did you stop?". It is owned by the loop plugin (`bcode.loop`), on by
default for coordinator sessions, and fully disableable.

## What it does

After every settled turn the host notifies `bcode.settled-turn-observer/v1` observers. The gate:

1. **Filters on canonical facts.** Only a completed turn is considered. Cancelled or
   interrupted turns, failed turns, recovery executions, background turns and turns that carry
   an execution correlation (workflow-owned work) are ignored without further cost.
2. **Requests a bounded review.** The host gathers, from the model-visible context only (never
   a full history replay): up to 16 recent inputs with each one's origin, tool-call count, tool
   names and resolved skills; the last 8 KiB of the turn's final assistant text after its last
   tool call; whether the session has a parent; and whether newer input is already waiting.
3. **Checks scope.** With the default `scope = "coordinators"` a session qualifies when a recent
   turn used a coordinator tool (`harness.delegate`, `harness.continue`, `harness.wait`,
   `harness.result`) or resolved a coordinator skill (`orchestrate-lanes`). Ordinary chat and
   single-agent turns are skipped, as are child sessions that do not coordinate themselves, and
   turns started by another producer. Turns started by a session notification from a producer
   in `notification_producers` (by default the harness plugin's delegated-child updates and
   work-queue updates, see [native delegation](native-delegation.md#outcome-notifications) and
   [work queue](native-delegation.md#work-queue), and the shell plugin's
   background-command exits, see [background commands](background-commands.md)) are reviewed
   like user turns, since they continue the user's objective.
4. **Checks the chain.** The gate's own turns carry the origin producer `bcode.loop` and a
   correlation `continuation-gate:<n>:<digest>`. The trailing run of such turns is the current
   chain; a real user message or a notification turn ends it, so either resets the allowance. The gate stops,
   with a presentation note, when the chain reached `max_consecutive`, when the last automatic
   turn made no tool calls, or when the same outstanding items are reported twice in a row.
5. **Asks the configured judges in order** (`judges`, default `judgement`, `session_model`,
   `self_audit`) until one answers:
   * `judgement`: a dedicated judgement provider such as Jev, selected centrally.
   * `session_model`: the session's own conversational model, asked once for strict structured
     output through request-only auxiliary inference. Nothing is added to the conversation; the
     request's usage is recorded like other auxiliary requests.
   * `self_audit`: no model call (see step 7).

   A model judge receives the recent user objectives (newest last), the final response, and up
   to eight outstanding-work candidates taken from the response's lists (sections such as
   "Remaining" or "Next steps", unchecked boxes, items that say "still needed"). It chooses
   `complete`, `needs_user`, `blocked` or `continue`, and rates each candidate as a
   still-actionable requested outcome. The judge is told never to accept a completion without
   evidence and never to narrow the objective; partial completion or a handed-back plan means
   work remains. A judge that is unavailable, busy, failing or returns an invalid answer is
   skipped; the first valid answer decides, including `complete`.
6. **Continues only on a confident `continue`.** The verdict must reach probability 0.5 when at
   least one item was confirmed (item probability at least 0.6), or 0.7 without one. The gate
   then asks the host to admit a follow-up turn listing the confirmed items and quoting the
   user's latest request:

   ```text
   Continuation gate (automatic message from Bcode, not from the user): your last turn ended
   while requested work still appears actionable.
   The following requested outcomes remain actionable:
   - ...
   The user's latest request, verbatim:
   > ...
   Continue executing; do not end the turn until they are delivered with evidence, or until you
   can name a concrete external blocker or a decision only the user can make.
   (Automatic continuation 1 of at most 5.)
   ```

7. **Falls back to a self-audit.** When no model judge answered and `self_audit` is configured,
   the gate admits a follow-up that quotes the user's latest request and any unfinished items the
   final response listed, and asks the coordinator to check every requested outcome (including
   follow-on work such as "after that, continue with the rest") against delivered evidence. It
   continues anything still actionable; if everything is delivered or only a blocker or a user
   decision remains, it says so without calling tools, and that tool-free turn ends the chain.
   Self-audit continuations are exempt from the repeated-items stop. A genuinely finished
   coordinator therefore costs at most one short extra turn.

`complete`, `needs_user` and `blocked` leave the turn ended. Without `self_audit`, missing,
ambiguous, busy, failed or disabled judgement never continues.

## Authority and attribution

The gate holds no state and no authority of its own:

* The follow-up is admitted through ordinary prompt submission in the same session. Its turn
  origin names the observer plugin (set by the host from the dispatched observer, never from the
  plugin's response) with the label "Continuation gate", so history and frontends attribute it to
  the gate rather than the user. Permission mode is stamped at admission like any new turn; the
  turn reuses the agent profile, tool policy and model routing of the turn it follows, and that
  turn's accepted execution recipe when it has one.
* The host only follows a review of the turn it dispatched, in the session it dispatched.
* New input wins. A review is skipped when accepted input is waiting, is preempted when the user
  submits while it runs, and its follow-up is dropped if input or cancellation arrives before
  admission. Cancelling during the review cancels it.
* Every review is audited: the observer's durable runtime work records the decision summary
  (for example `continuation gate: complete (0.93); turn left ended`), and stops are recorded as
  presentation-only plugin notes, which are excluded from model context.

## Configuration

```toml
[plugins.config."bcode.loop".continuation]
enabled = true                 # master switch
scope = "coordinators"         # "coordinators" | "all" | "off"
max_consecutive = 5            # automatic continuations in a row; 0 disables
coordinator_tools = ["harness.delegate", "harness.continue", "harness.wait", "harness.result"]
coordinator_skills = ["orchestrate-lanes"]
judges = ["judgement", "session_model", "self_audit"]  # tried in order; [] never continues
notification_producers = ["bcode.harness", "bcode.shell"]  # notification turns reviewed like user turns
```

Use `judges = ["judgement"]` for the previous behavior (dedicated provider only), or
`judges = ["self_audit"]` to avoid any extra model request.

`scope = "all"` also reviews ordinary top-level sessions; children are still reviewed only when
they coordinate. Disabling the loop plugin also disables the gate. Unknown keys or invalid values
make the observer fail, which leaves every turn ended.

## Judgement route and privacy

The model judges use the host's optional judgement service under the `progress_monitoring`
feature, like `loop.judge`'s completion confirmation, so `[judgement] progress_monitoring = "off"`
(or `mode = "off"`) turns both model calls off. The `session_model` route is served only for
session-bound reviews; elsewhere it reports unavailable rather than substituting another
provider. `self_audit` sends nothing beyond the ordinary conversation, so it still runs when
judgement is off; set `enabled = false` or remove it from `judges` to stop the gate entirely. Credential selection,
verification, timeouts and backoff follow [automatic judgement](automatic-judgement.md). A review
has a 45-second overall deadline.

The judgement request contains the recent user messages and the tail of the final response, both
bounded, which may include sensitive task data. For `judgement` it goes to the dedicated
provider; for `session_model` it goes to the provider the session already uses. Turn the gate or
progress monitoring off when that transfer is not appropriate.

## Host contract

The review mechanism is generic: `bcode.settled-turn-observer/v1` observers may name the host
interface `bcode.settled-turn-host/v1` with `HostRequest::Review` in their
`ObserverResponse::Application`. The host then invokes the observer's `review` operation with a
`ReviewRequest` (facts plus `TurnReviewContext`) and a bridge that offers only optional
judgement, and authorizes the bounded `ReviewResponse`: an audit `summary`, a presentation `note`
and a `follow_up` turn. Types and bounds live in `bcode_plugin_sdk::settled_turn`.

## Limits

* Fake-provider tests prove the plumbing and the gate's decisions on scripted judgement answers,
  not that a live judgement model (or the session's own model) classifies real turns well.
* Child session status is not part of the review context; the judge sees only what the
  coordinator's final response says about its children.
* Context comes from the model-visible window: after compaction, objectives older than the
  compaction summary are not available.
