# Choosing where work runs

> **Status: a design that is being built**, in the [order below](#order-of-work), which says what is there.
> [Machines](../plugins/machines-plugin/README.md) and [Providers of machines](machine-providers.md) describe that.

You say what is to be done, and Bcode finds the machine for it. It goes by rules that you can configure, and an
agent may use its judgment inside them. You can name a place everywhere, and never have to.

* **Code enforces limits. An agent only chooses among what is still allowed**, and cannot widen that.
* **The chooser knows no provider.** All it knows comes from the contract and your configuration.
* **What nobody told is "not known", never zero.** A rule that needs it says so and does not pass.
* **What works today keeps working.** Bcode chooses where you had to name something before, or got an error.

It is a module of the machines plugin, `src/placement/`. Ranking and rules are pure functions of recorded
inputs, so that tests can repeat a decision.

## How it is used

```sh
bcode machine task "The tabs jump when a file is closed. Fix it."   # all of it: choose, set up, begin
bcode machine open                   # Bcode on a machine for the project you are in
bcode machine create                 # a new machine, with a name of its own
bcode machine task --on sprites "Watch the nightly run and report."   # naming a place
```

```text
web-3 on plan (boat, default): the free runners are full; about 0.07 USD, paid by the plan
web-2 (boat, default) again: idle, everything pushed, 3 hours left
```

One such line says what was chosen and why. It goes to standard error, so that scripts read what they read today.

These are the present commands with fewer words required:

| Command | Today | New |
| --- | --- | --- |
| `task NAME "PROMPT"`, `task NAME --file F` | a new session on that machine | the same |
| `task "PROMPT"`, `task --file F` | an error | reuses or creates a machine, sets it up, gives the task |
| `open NAME` | opens that machine | the same; a name that does not exist stays an error |
| `open` | an error | reuses or creates a machine and opens it |
| `create NAME` | creates it; an error when several providers are ready and none is configured | always a new one, chosen |
| `create` | an error | the same, named after the project, such as `web-3` |

`task "PROMPT"` and `open` take the flags of `create` that describe a machine, such as `--profile` and `--hours`.
`open` waits in the terminal while all is full, and ctrl+c gives its place up.

**The project** is the repository of the checkout that you are in. Today a new machine only has it when a layer or
the provider brings it. `task "PROMPT"` and `open` clone it otherwise, and the agent begins there, on your branch as
its remote has it, else on the usual branch. Commits and changes that are only here are not sent, and you are told
so. Outside of a checkout there is no project: nothing is cloned or reused.

### A prompt or a name

The number of words that your shell passes decides, never what they say or which machines exist:

* Two are a machine and a prompt, as today. When there is no such machine, the error reminds of the quotes.
* One is a prompt, or a machine when `--file` gives the prompt.
* A prompt without any space is refused, because `task web` is more likely a forgotten prompt than a task. `--file -`
  takes any text.

### `--on NAME`

It names an existing machine, a target, a group or a provider, for `task`, `open`, `create` and `place`.

* `boat/web` is always a machine, as elsewhere.
* A name that means one thing is that.
* A target with the name of its own provider is the target, which is the narrower one.
* Any other name that means several is an error. It changes nothing and lists the exact ways to say each:
  `--on boat/web` for the machine, `--target web`, `--provider web`.
* A target or provider is taken without asking services. Only machines that this computer remembers are compared
  with it. When it is neither, every provider is asked for a machine of that name.
* `create --on` an existing machine is an error, and so is `--on` beside a machine that is already named.

**What a person typed for this start wins.** For a machine, a target or a provider that a flag names, whatever a rule or
limit says against it is a warning, and Bcode goes on. Only what cannot be done fails, such as a provider that is not
signed in. A group still leaves something to choose, so its limits hold.

**What is configured obeys.** A `provider` or `target` in the settings or a profile says where work goes, today as
before, but no further than the limits allow. So does what an agent types: see [Judgment](#4-judgment).

### An idle machine again

`task "PROMPT"` and `open` may take a machine that is there already. `create` never does. **Your order comes first:**
Bcode goes through the ranked targets, and in each one takes an idle machine, else a sleeping one, else a new one. So
a sprite that sleeps is not woken, and paid for, while a free runner can be had. With `--on`,
`--target` or `--provider` it looks only there. A target that the judge took comes first. A machine is used only when
a fresh look shows all of this, and what is not known counts as no:

* A start without a name made it, from this computer, for the same project and profile; or you marked it with
  `bcode machine reuse NAME`. One that you named, or `add`ed, is never taken otherwise.
* No agent works, asks or waits there, no message is queued, and no session is open.
* Nobody uses it in another way: no program there has a terminal, and no command of `shell` or `run` is active. These
  leave a mark on the machine that goes with them. Today's look sees Bcode's own sessions only.
* No program runs there but the system's and Bcode's. A machine that is new and set up writes down what runs on it,
  which is the system's. An agent that Bcode started stays after its turn and does not count, but what it started does.
  What the system starts later counts too, since nobody can tell it apart. Without that list, the machine is left.
* The task before was given no instructions of its own, and no other agent, since these stay with the machine.
* No checkout, nor any worktree of one wherever it is, has uncommitted files, stashes, or commits that no remote has.
* It has what the work needs, and enough time left. It is extended where its provider can and the limits allow it.

**One that sleeps is woken for it**, when no awake one of that target will do: its place and cost are reserved first,
then it is looked at afresh. When it cannot be used, it sleeps again and the next is tried, at most three for one
start. This keeps sprites, which never end, from piling up. Machines that are off are left alone.

It is claimed under the lock, so that two tasks do not take the same one. The checkout then goes to the same commit as
on a new machine. Builds and other files that Git ignores stay, which is what makes this fast.

One that grew for an earlier task (see [the size](#the-size)) gets the size that the target would take now, before the
new task begins, when that costs no more and nothing is lost by a stop.

When one is left out because of unpushed work, the line names it, so that `open NAME` goes there. `--new` skips all of
this once, and `reuse = false` in the settings or a profile always.

### Without any rules

Every provider that is signed in and can create machines is a target, with [the size that the work
needs](#the-size), in this order:

1. free for this repository
2. paid by the plan for the whole time
3. what costs money, by the estimate
4. what does not tell its price

**Without a [store](../plugins/s3-store-plugin/README.md), machines that keep nothing come after all that keep their
disk**, as what is not pushed would be gone at their end. The line says so: "not the free runner, which keeps nothing
without a store". When only such machines are left, it says that instead. Rules that you wrote stay as they are.

**Computers that you already have are not among them**, though they cost nothing, whether they are reached over SSH or
through BMUX. Both have one rule: such a computer has a rank only where you gave it one. It is used when you name it, as
with `--on desk` or `task desk`, and never because it is free, idle or fast, as other things run there or it is somebody
else's. That holds between the two as well: neither comes before the other.

There are no limits then, and the line says what it costs or that this is not known. No model is asked. A machine that
does not start within ten minutes makes way for the next target. A configured `provider` is used as today, and so is
the only one that is ready.

### The same choice everywhere

The commands, the [control panel](#in-the-control-panel), `/machines` and the tool for sessions' agents call the same
function. The request to allow an agent's tool shows the line before anything is made. An agent that names a place
does not pass a limit; see [Judgment](#4-judgment).

### In the control panel

One form asks for the prompt and shows where it will run. It is the create form of #108
(`packages/machines-ui/src/app/forms.rs`), with its fields in another order.

```text
╭ Start work ──────────────────────────────────────────────────────────────╮
│ What is to be done?                                                      │
│ ┌──────────────────────────────────────────────────────────────────────┐ │
│ │ The tabs jump when a file is closed. Fix it.                         │ │
│ └──────────────────────────────────────────────────────────────────────┘ │
│ Where                                        2 HOURS     FREE            │
│ › Automatic                                                              │
│     plan (boat, default)                     0.07 USD    57.5 h of plan  │
│     the free runners are full                                            │
│   Your targets                                                           │
│     runners                                  free        none, 5 for CI  │
│     sprites                                  ≈0.33 USD   4.75 USD left   │
│   Providers                                                              │
│     boat.dev · large, 8 processors, 16 GB    0.14 USD    57.5 h of plan  │
│   Running machines                                                       │
│     web-2 · boat.dev, idle                   0.04 USD/h  3 h left        │
│                                                                          │
│ More: name, profile, hours, disk, harness, model                         │
│  Start   Leave                                                           │
╰──────────────────────────────────────────────────────────────────────────╯
⏎ start · tab where · shift+⏎ new line · esc leave
```

* **The prompt has the keyboard first**, so that writing and Enter is all it takes. Enter starts from every field.
* **"Automatic" is chosen beforehand** and shows what `place` says now: the choice, the reason and the cost. It is
  asked for in the background and again when a field changes, and never holds up typing or Enter. The judge is not
  asked for it; where it will be, the line says that an agent decides at the start. When all is full, it tells the
  place in the queue.
* **Then come** your targets and groups, every provider with its sizes, and running machines, idle ones first. Each row
  has the price for the hours in the form and what is free. What is not known says so.
* **A row against a rule** can be chosen and shows the warning. One that cannot work, such as a provider that is not
  signed in, shows why and cannot be chosen.
* **More** is folded. It has the other fields of today's form, each as configured. An empty name gets one, such as
  `web-3`.
* **A narrow terminal** puts price and room under the name instead of cutting them off.

`c` opens it on "Automatic". `t` opens the same form on the selected machine and replaces the task form for one machine.
With several marked ones, `t` stays as it is.

**What was shown is what you agree to.** The choice is made again at the start, because others start work too. When it
would cost more than the form showed, also because the judge took a larger size, nothing is made: the form shows the
new choice and waits for another Enter.

**Enter leads into the session.** The form closes, the new machine is selected, and its details show how far it is.
The session opens there when the agent has the task. If you went elsewhere meanwhile, nothing takes the screen from you:
a message says that it is ready, and `o` opens it. Without a prompt, Enter leads to Bcode on the machine, as `open`
does. Inside Bcode without tmux, the panel shows the conversation in its details, as it does for every session.

The form asks its host for the rows. They are plain data without terminal types, so that a web view can show the same.
What the present code lacks is a field for one of a list with columns (its choices lie side by side), and a result of
`Create` and `Task` that names the session instead of only a message.

## Configuration

It is in your own `[plugins.config."bcode.machines"]`. A repository's `bcode.toml` still sets nothing about
machines: it could spend your money.

A **target** is a provider, with bounds if you like, and says what it is good for. A **group** ranks targets
or other groups. Their names share one namespace. The user's case in full:

```toml
[plugins.config."bcode.machines"]
target = "usual"              # a target or group. Also in a profile, or `--on NAME`
reuse = true                  # `task` and `open` may take an idle machine of the project

[plugins.config."bcode.machines".placement]
when_full = "queue"           # or "ask" or "fail"
judge = { model = "haiku", seconds = 20 }   # asked because targets below have `fits`; `on = false` stops that

# First free runners, then what the plan includes, then Sprites up to an amount.
[plugins.config."bcode.machines".placement.groups.usual]
way = "order"                 # or "cheapest" or "shares"
of = ["runners", "plan", "sprites"]

[plugins.config."bcode.machines".placement.targets.runners]
provider = "github"
size = "ubuntu-24.04"
fits = "Any work on its own repository. It may have to wait, and moves on after six hours."
repositories = ["github.com/me/*"]
places = 20                   # GitHub does not tell how many jobs may run at once
keep_free = 5                 # for CI
start_within = 10             # minutes; then the next target is tried

[plugins.config."bcode.machines".placement.targets.plan]
provider = "boat"
size = ["default", "large"]   # these only; without it, any size that boat has
fits = "Compiling and other heavy work."
within_plan = true            # only what the plan still pays for

[plugins.config."bcode.machines".placement.targets.sprites]
provider = "sprites"
fits = "Long work that compiles little and mostly waits."
limits = [
  { most = 20, unit = "USD", per = "month", urgent = 5 },   # the last 5 only for urgent work
  { most = 4, unit = "machines" },                          # at once
]

# What work needs, where no flag says it. A profile can have a `need` too.
[plugins.config."bcode.machines".placement.projects."github.com/me/web"]
need = { processors = 4, memory_gb = 8, disk_gb = 20 }
```

A mixed share, which can itself stand in another group:

```toml
[plugins.config."bcode.machines".placement.groups.heavy]
way = "shares"
of = ["plan", "large"]
shares = { plan = 3, large = 1 }
counted_in = "hours"          # or a unit of money, such as "USD"
over_days = 30
```

| Setting | Of | Meaning, and what holds without it |
| --- | --- | --- |
| `provider` | target | Required. Its short name, as `bcode machine providers` shows it. |
| `size` | target | One size, or a list to choose from. All that the provider has; see [The size](#the-size). |
| `project` | target | As for `create`. The provider's usual one. |
| `fits` | target | What it is good for, in your words. Two such texts let the [judge](#4-judgment) decide. No rule. |
| `judge` | `placement` | `on = false` never asks it. `model` and `seconds`: the usual model, 20. |
| `repositories` | target | Work on others is refused, and work whose repository is not known. All. |
| `within_plan` | target | Only while the plan pays for the whole time. `false`. |
| `places`, `keep_free` | target | Machines and other jobs at once in its [pool](#room), and how many stay free. What the provider tells; 0. |
| `start_within` | target | Minutes to wait for a machine that does not start. As today: 20, and no end where machines keep nothing. |
| `price` | target | Such as `{ hour = 0.05, at_most = 0.1, asleep = 0, unit = "USD" }` for an hour, for a provider that does not tell, or not all. |
| `limits` | target, group, `placement` | `most` of a `unit` (`machines`, `hours`, or money), `per` `day`, `week` or `month`. None. |
| `need`, `target` | project | As in a profile. |

A period follows the calendar in UTC. Money of different units is never added or converted; a limit in one
unit refuses a price in another.

`--on`, `--target` and `--provider` come before `target` and `provider` in a profile, and those before the general
ones. `--copy-of`, `--snapshot` and `copy_of` leave only the provider that has the source. `target` and `provider` on
the same level are an error.

## The stages

### 1. Need

`processors`, `memory_gb`, `disk_gb`, `system`, `architecture`, `hours` (the time limit, as today),
`expected_hours`, `busy` (share of the processors), `awake` (share of the time), `keeps_disk`, `interactive`
and `repository`. Each value has its source, and the first of these that tells it counts:

1. flags, then the profile, the project and `placement.need`
2. what the project's last tasks used
3. the estimate of a session's agent that asks for a machine

A layer with an `architecture` is as firm as a flag: the machine has to be known to have such processors, and one
that contradicts a flag or the profile is an error.

The first are firm. The others are wishes: they are dropped, and said to be, when no target would be left.
A size that you name is firm too.

What a task used is read during the looks that Bcode makes anyway. The script there also reads the counters
of the system since it started, so one late look covers the whole time.

#### The size

A target with one `size` always means that one. Without `size`, or with a list, it stands for several, and the need
decides:

* **The usual size when it fits the need, otherwise the cheapest one that does.** In a list without the provider's
  usual size, the first is the usual one.
* The cheapest is meant for the expected time, by the estimate. Sizes without a known price come after the others, in
  the order of the provider.
* Another size than the usual one must be known to fit. A provider that tells nothing about its sizes takes part with
  the usual one.
* **A smaller size** than the usual one needs a reason: the judge, or what earlier tasks used, by a clear margin. That
  is when at least three of the project's last tasks with this profile are known, and none used more than half of the
  processors, memory or disk that the smaller size has. It must fit the firm need, and be cheaper.
* When one of those tasks used over nine tenths of its memory, twice that memory is wished for.
* **A machine that got a larger size** because it ran out of memory did well with that, so just that much is wished for,
  until more than three later tasks there used no more than half of it.

A limit never leads to a smaller size by itself. The target is removed, with that reason, as the work might not fit.

### 2. Hard rules

A target is removed, with a sentence that says why, when

* its provider is disabled, not ready, or cannot create machines
* none of its sizes is large enough and of the right system, or that is not known where the need is firm
* it ends sooner than the work, or its service may end it early, unless
  [work moves on](../plugins/machines-plugin/README.md#machines-that-run-out-of-time) from it
* the repository is not among its own, or its provider binds it to another one
* a limit of it, of a group on the way to it, or of all would be passed, or `within_plan` or `keep_free` would not hold

**What can pass by itself is told apart from what cannot.** A place, a period and a plan that is filled up again pass.
All else does not. Neither does a cost above what the limit has for that start when nothing else runs: with `most = 20`
and `urgent = 5`, a start of 17 USD fails at once and names `--urgent`.

#### Every machine has an end

A limit counts the most that a machine can cost until its end: all processors busy, never asleep. So every machine needs
one, and `ends` of [`machine-sizes`](#new-interfaces) tells who sees to it:

* `stops`: the service stops or removes it, also while your computer is off. boat and GitHub do.
* `sleeps`: the service has no end, but the machine falls asleep when nothing keeps it awake. Then **Bcode ends it on
  the machine**: it writes the time to `$HOME/.local/state/bcode/ends` there, before an agent begins. That path is the
  same where `XDG_STATE_HOME` is set, as both sides must agree on it. What keeps the machine awake obeys that file: a
  Sprites lease never reaches past it, and none is taken after it. Bcode's own connections (`open`, `shell`, `run`)
  say so ten minutes before, offer to go on, and close at the end. The machine falls asleep, with its disk, and its
  programs go on when it wakes. The file is written with the machine's own clock. Without it, no task is given. When
  an agent was not done, a message and `status` say so and name `extend`.
* Nothing, or an unknown word: the background process stops the machine at its time while this computer is on. For
  these **a limit is an estimate, and every line about it says "estimated"**.

**Going on reserves again, whatever goes on.** This is a rule for everything that reaches a machine past its end, and
no list of commands: the one place that hands out a connection does it, so that new commands cannot forget it.

* What can start or go on with an agent (such as `open`, `task`, `send`, `answer`, `continue`, `extend`) reserves the
  time that the flags or the settings say, and writes the new end before anything else runs there.
* All else (such as `run`, `shell`, `sync`, `apply`, `setup` and both ends of `copy`) reserves ten minutes, and again
  when they are over and it still runs.
* When a limit forbids it, a person who typed the command gets a warning, and an agent is refused.

This is no protection from an agent that keeps its sprite awake on purpose.

#### The formula

For a limit `most` in one unit and period, on some targets:

```text
counted   what Bcode's machines on these targets used in the period up to now
still     for each of Bcode's machines and reservations on these targets, the most that it can still cost
          from now to its end or the period's end, whichever is first,
          and its kept disk from its end to the period's end
passes    when  counted + still + the most of the new start  <=  most - what is kept for urgent work
```

* **What a service charges** can take the place of `counted` once a provider tells it. It then counts only when the
  limit covers all targets of that provider and the same period, and nothing else is in it: a server for 300 USD on the
  same bill must not use up a limit of 20 for machines. As services are late, `still` then begins at the time up to
  which they counted.
* **What a plan pays for** is no money and counts in hours. When it is used up midway, the rest is money: with 3 hours
  left and 8 needed, 5 count at the usual rates. `within_plan` refuses such a start.
* **Disks count in full**, by `disk_bytes`, as an agent can fill them. Where that size is not known, a
  limit in money refuses the target.
* **A kept disk whose price is not known** does so too, unless the machine keeps nothing. `price = { asleep = 0.01 }`
  of the target then tells it, or 0 where it is free.
* **A machine that runs past the period's end** is split there. Each part must pass in its own period, so the next one
  begins with what is already promised in it.
* **Other computers** are not in `counted`. A limit holds for what this computer starts, and the lines say so.

In numbers, with 20 USD a month on Sprites of which 5 are for urgent work, on the 21st, with ten days (240 hours) left.
A `default` sprite can fill a disk of 100 GB, whatever the work needs. So it costs at most 4 × 0.0385 + 8 × 0.021875 +
100 × 0.000683 = 0.3973 USD an hour awake, and 100 × 0.0000274 = 0.00274 asleep. The example leaves out what the plugin
adds to `at_most` for writing to the disk, 0.10 USD an hour:

| | USD |
| --- | --- |
| `counted`: what Bcode's machines used up to now, 10:00 | 8.00 |
| `still`: `web-1` ends at 14:00, 4 h × 0.3973 | 1.59 |
| `still`: its disk after that, until the month ends | 0.66 |
| the new start: 8 h × 0.3973, then its disk | 3.84 |
| together, rounded at the end, at most 15.00: it passes | **14.08** |
| the same start once more, so only with `--urgent` | 17.92 |

Taking the higher of what was used and what is reserved would have allowed both. A start of 8 hours at 22:00
on the last day costs 2 × 0.3973 = 0.79 this month and 6 × 0.3973 = 2.38 in the next, plus its disk there.

**`within_plan`** goes by what is left, which falls while machines run, so only what is still to come is subtracted, and
only until the plan is filled up again:

```text
left  -  own machines and reservations, until their end or `renews_at`
      -  others: (used_per_hour - that of own machines) x the hours of the new start, an estimate
      >=  what the new start takes until its end or `renews_at`
```

57.5 hours are left, `web-1` runs for 4 more, and another computer has one machine: 57.5 - 4 - 1 × 8 = 45.5, and 8 are
needed. What runs past `renews_at` is checked again then, as nobody tells how much the plan will hold.

#### What counts at once

`machines` counts those that start, run or are awake. One that sleeps, is off or is gone takes no place. It also gives
back what was reserved for its processors, and keeps only its disk in `still`. Waking it reserves both again. Bcode
learns of sleep when it looks, or from the background process, and until then the machine counts.

A disk that is kept into the next period counts there from its start. That can pass a limit by a little, as nothing is
deleted for it.

### 3. Policy

A group makes one ranked list, in which the list of each member stays together.

* `order`: as written.
* `cheapest`: by the estimated cost of each member's first target. Unknown costs come last. What is not known of
  the use counts as the most.
* `shares`: every start credits its cost to the members that were available then, by their shares, and charges it
  to the chosen one. The member with the most credit left comes first. A full member gets no credit, so its share
  passes on and is not made up for later. Starts older than `over_days` do not count.

Equals keep the order of the configuration.

### 4. Judgment

**Writing `fits` is the switch.** An agent decides when at least two of the targets that are left have such a text. Then
**the start of the task goes to that model**, which costs a little and leaves a session with it. `judge.on = false`
prevents it. Without the texts it is never asked, and neither is it when you named a target, a provider or a machine.

It is one tool-free structured generation that [names its model](plugins.md#one-structured-answer-from-a-model).

* **It gets** the need, the start of the task (8 KB, marked as data), and each remaining target with `fits`, its rank,
  what is left, the expected wait, and the sizes that are possible: what each has, its price and estimated cost, and
  which one stage 1 took. A size is possible when it is among the target's own, fits the firm need and passes stage 2.
* **It returns** the name of a target, one of its sizes, and a reason of at most 200 characters. So it can take a
  larger machine for a large build, and a smaller one for a small text.
* **Code** accepts only a target and a size from that list, and checks stage 2 again. Anything else, or no answer
  within `seconds`, means the rank of stage 3 and the size of stage 1, and the record says so.

A session's agent gets a tool in step 6. It may name a target and a size, or estimate a need, and is refused what
stage 2 removed. An agent can also run `bcode machine` in a shell. Bcode's shell tool sets `BCODE_SESSION_ID`. With it
nothing that is typed passes a limit, and `--urgent` neither opens what is kept back nor goes first in the queue. That
prevents mistakes and is no protection: an agent can clear the variable, and the shell of another harness may not have
it. Permissions for commands are what stops that.

### 5. Reserve, create, fall back

Information is fetched first. Then, under one lock, the limits are checked against what is reserved by now and
the reservation is written. No service is asked while the lock is held.

| State on disk | When its process is gone |
| --- | --- |
| `chosen`: reserved, provider not asked | Released. |
| `asked`: written before the provider is asked | Find out with the attempt's name; reserved until then. |
| `made`: the machine is known | The background process finishes the setup and gives the task. |
| `giving`: written before the task is sent | The task is not sent again; you are told to look. |
| `cancelling`: `queue cancel` came after the provider was asked | Cleared up as `asked`; a machine that is found is deleted. |
| `done`, `refused`, `cancelled` | Final. |

From `made` on, the machine counts as [above](#what-counts-at-once) until it is deleted, also when its start is `done`.

* **Whose it is:** the process that works on a start holds a lock on `ID.lock`, which the system releases when it dies.
  Others leave a start alone while that is held, however long the provider takes.
* **An attempt is asked for once**, with a time after which nobody may create it, five minutes from then. After a lost
  answer or a crash Bcode only looks for it. So a machine that was made and deleted is not made again.
* **Nothing is left half done.** Every start keeps what `create` was asked for, with the task, until the task was given.
  Setting up can be repeated, so whoever finds `made` without a process goes on there. When it fails twice, or needs a
  terminal, a message and `status` say what is missing and that the machine costs money until its end.
* **"Not found" is certain after that time**, also when the provider never heard of the attempt. Until then the provider
  says when to ask again. How long it allows for what its service shows late is its own choice.
* **Bcode does not trust that alone.** It waits that margin by a clock that never jumps too, as the time of the computer
  may be set meanwhile. And it looks for refused attempts for a day more: a machine that a failing service shows late
  is deleted, and a message says so.
* **The next target is tried only when it is certain that no machine was made.** A lost answer is not a refusal.
  Without `machine-attempts/v1` every failure is unclear: Bcode stops, names the provider, and creates nothing else for
  this task until its name is free, as below. Then a start from the queue, which nobody is there to repeat, is tried
  **once** more, as a new start: the first one goes on to count for limits. After that the user decides with `queue
  start` or `queue cancel`. A start whose command told the user of the failure is not repeated.
* **`bcode machine queue release NAME`** gives up a start that stays unclear. It shows the provider's machines, says
  that one may have been made, and frees what was reserved. Without an unclear one, it stops counting the machine of
  that name, for one that was deleted where its provider cannot tell. It refuses while the provider lists that machine.
* **A name that was given is reserved too.** Nothing else is made of it while another start with it is open. Without
  `machine-attempts/v1` that ends after ten minutes, when the provider's whole list has no such machine: work that moves
  on would wait for a person otherwise. What it reserved stays. Where the rules choose, all providers are asked whether
  they have a machine of that name.
* A machine that does not start within `start_within` is deleted first. The next one is tried when it is gone.
* A machine that runs is never stopped because of a limit, only at the end that it was given.

#### When work moves on

Today the old machine is deleted before the new one is asked for. Now **the choice comes first**, fifteen minutes before
the end, while the agent works on:

1. Bcode chooses with the old need and the hours of the start, and reserves. Moving work goes before all that waits.
2. The new machine is made and set up. Then the agents are paused, the work saved and restored, and the old one deleted.
3. When only the place of the old machine itself is missing, the new start takes that over. Then the order is today's.
4. **When the new one is not ready in the last four minutes**, or nothing is free, the work is saved and the old machine
   ends, as today. It goes on when the new one is ready, or waits at the head of the queue. A message says so and for
   what.
5. **When it cannot be made, or nobody knows whether it was,** the old machine is not deleted. It is used until its
   provider ends it, and the saved work goes on once there is another one.

**The name belongs to Bcode's own record**, as two machines exist for a while and a provider takes each name once. The
new one is made under a free name such as `web-m2`, and the record says that it is to be `web`.

* `web` means the old machine until the new one has taken over the work, and the new one from then on. That is one
  change of the record. `boat/web` goes by the same.
* Until then `list` shows the new one as "web, being prepared", and no command takes it for `web`. Later it is
  listed as `web`, with the provider's name in its details. Other computers and the service show `web-m2`.
* `create web` is refused while the record has a `web`, under whatever name its machine runs.
* The new one has the name and the work before the old one is deleted. Should that fail, the old one is `web-before`.
* A move that is repeated deletes or goes on with only the machine that its own record names. Today it goes by the name.

**Only the record of the old machine tells how far a move is**, and one place reads it. Whatever ended in the middle,
the next look goes on from there:

| State | What is recorded | Who may end what | What you see | What ends the state |
| --- | --- | --- | --- | --- |
| It stays | Neither of the two below | You, the old one. Bcode, a new one that nobody used | What is short, or why a move was given up | The machine is to end while its agents work, or a larger size is only to be had elsewhere |
| It prepares | It is to move on, and the ledger has the new machine | The same. Both run, and the old one is like any other | That a new machine gets ready, and what fails | The new one is ready and up to date; or it failed ten times, and the work stays |
| It leaves | Which agents were interrupted, and all work is saved | The same | That it moves, and what fails | The new one has the work; or it failed, and the agents go on where they were or the work waits for `continue` |
| It left | Where the work is now | Bcode, the old one, at once. Nobody but you, the new one | Why the old one is still there | The old one is gone and the new one saved its work; or after a day, and what the old one saved is kept |

**The work arrives in one moment:** the record of the new machine names the old one. Then the old record loses all that
could make another machine, so that nothing leads back, also when you delete the new one a moment later. The old one ends
first, as both cost. What agents still have to hear is noted at the machine where they are, apart from the move. Each
message has a name there, so that an agent hears it once though its answer was lost.

**Several processes may see to one move**, as when an update replaces the background while its commands go on. Whoever
moves the work of a machine claims that machine for it, and any other waits. So does a new name: while the work moves,
which may take minutes, the machine keeps its name, and `rename` says so. You can delete a machine at any time. Right
before the work arrives, Bcode looks again whether the old one is still recorded and still moves, while nobody can
change that. Otherwise the new one is given up. When the name that you gave to `delete` means the new one by then,
nothing is deleted, and you are asked to try again.

A new machine that does not answer when it is to be deleted may have been used by somebody. It stays, and Bcode says how
to delete it. Where its provider sets no end, **it costs money until you do that**.

**What a person typed with `--on`, `--target` or `--provider` binds the successor too**, such as `--on runners`: it
waits for that target and goes nowhere else. Nobody types anything at that time, so it obeys the limits. Without these
the rules decide again, also from free to paid, within the limits. The message says it: "web moves on from github
(free) to sprites, at most 1.45 USD".

## New interfaces

Three, all optional and beside the published ones. `machine-allowances/v1` already tells what a plan has left and
when it renews, and `machine-sleep/v1` which machines sleep. Both stay as they are.

A published interface cannot gain even an optional field. So words that may grow are text with a stated meaning, and
a client treats one that it does not know as the careful case.

Their contract is
[`machine-provider.bpdl`](../packages/machines/models/bpdl/machine-provider.bpdl), which says what each field means:

| Interface | Asked for | Tells |
| --- | --- | --- |
| `machine-sizes` | a project or what is worked on | Each size with what it has, its price, and whether the service may end it early. Who ends machines, where they would be made, and for which repositories that place is. |
| `machine-room` | a size, and the same place | The pools that a machine takes from: how much there is, is taken, and waits. |
| `machine-attempts` | one named attempt | `create-once` makes a machine at most once. `find-attempt` says what became of it: made, refused, or not certain until a time. |

What an account is **charged** gets an interface of its own, `machine-spending`, with the first provider that serves
it. Services differ in the period that they count, in how late they are, and in what else is on the bill, so it is
written when a real one can prove it.

**The place is chosen once.** `sizes` tells the `project` where a machine would be made. Bcode keeps it with the start
and passes it on to `room`, `create-once` and `find-attempt`, so that all are about the same place, also when you take
it off the provider's list meanwhile.

How a provider recognises an attempt is its own matter, but by the attempt's own name, never by the machine's name and
the time: two computers may start the same name at once. The contract tests lose an answer on purpose, crash before
asking, ask while another process still waits, and delete the machine, and expect one machine or none.

Providers are asked beside each other, for at most 5 seconds. Sizes are kept for an hour or until their price ends, room
for 20 seconds, the allowance for a minute. When a provider is slow or fails, its last answer counts for ten
more minutes and is shown with its age. After that it is not known.

### Prices and limits

The estimate takes the rates, or `at_most` where they are not known, and rounds the time up to `step_seconds` and
`least_seconds`. A limit in money needs **the most**. That is `at_most`, else the rates with everything busy. It is not
known, and the target is removed, when

* a rate has an unknown word or something is `not_included`, and there is no `at_most`
* `holds_until` is before the end of the machine, and there is no `at_most`

With both `not_included` and `at_most`, the lines name what is not included, as heavy use of it can still pass the
limit. `price` of a target fills in what its provider leaves out.

### Room

Every pool must have room: `used`, plus what Bcode asked for since that was told, plus `takes`, is at most `most`. So
"two large or eight small" follows from the processors and memory of a cluster. A pool that only tells `free` is
compared with that, and one that tells nothing is no obstacle: the service then refuses, or `start_within` ends the
wait.

`places` and `keep_free` are set for the first pool of a target, which is the narrowest: the macOS jobs for a macOS
runner, all jobs for any other. **They then hold for every start that takes from that pool.** With `keep_free = 5` on
`runners`, a macOS runner must leave five of all jobs free too. When several targets set them for one pool, the
smallest `places` and the largest `keep_free` count. When `used` is not complete, it is taken as the least there is,
and the line says "at least 15 of 20". A wrong guess there costs waiting and no money.

### Checked on paper

| | boat | github | sprites | a cloud with spot prices |
| --- | --- | --- | --- | --- |
| `ends` | `stops` | `stops` | `sleeps`; its watcher obeys `ends` | `stops`, by a timer that is set as it starts |
| price | as boat tells it, fixed; the plan by the hour; sizes that the plan lacks are left out | free where the repository is public, else not known | processor, memory, disk; `asleep` disk; `not_included` write requests; `at_most` | `time`, `holds_until`, `step_seconds`; `at_most` is the highest price that is offered; `may_end_early` |
| pools | machines, where boat tells the most | all jobs of the owner, before that the macOS ones for a macOS size; not complete, `most` not known | none told | processors of the account |
| attempt found by | a label | the run's name | not at all, so the interface is not served | a tag |
| a lost answer | certain 5 minutes after `create_before` | the same, as a run may appear late | never certain: `create` looks for its sprite by name and age | the same |

* **boat:** a money limit holds: the price is fixed and boat ends the machine. Machines of other computers lower
  `left`. Limits for a time count Bcode's own records, which do not have other computers.
* **github:** in a public repository it is free and passes. In a private one the price is not known, so a limit in money
  removes the target until you give it a `price`. The run's name gets a new input `attempt` of `machine.yml`.
  Workflows that you have already are yours and lack it: `create-once` answers `unsupported` and names the command that
  shows the new one, and Bcode uses `create`, where a failure is unclear.
* **sprites:** 20 USD a month hold for eight hours that become thirty: at the end the watcher takes no lease, the
  sprite sleeps, and going on reserves again. Write requests (0.005 USD for a thousand) have no bound, so `at_most`
  has a margin for them, and the lines name them. Bcode's own records count, which do not have other computers. Neither
  `external_group_id` nor a label of its own can name the attempt: the service refuses both from the limited token that
  signing in saves. So `machine-attempts` is not served, a failed `create` is unclear, and no other place is tried then.
* **spot:** the price of the next hour is unknown, and `at_most` makes a limit hold. The machine can go at any time,
  so a target there needs a store. What was saved last, up to ten minutes ago, is what moves on.
* ssh, bmux: none of the three, as they make no machine.

A provider with only `machine-provider/v1` can be a target too. Give it a `price`, and `need` nothing firm that
it cannot tell. Its limits are estimates, as nobody tells how its machines end.

#### When a machine gets another size

A machine that is short of memory or disk stops and starts with a larger size (see the README of the machines plugin).
**What that costs is reserved first**, before its agents are told: the limits of its target judge the new size like a
start, and in the background nobody passes them. One amount per hour holds for all hours of a machine, so that of the
dearer size counts for those before too. When the machine keeps its size after all, the reservation is as before.

The user agreed to one size at one place for one price. That is compared again before anything is reserved, and before
the machine stops. When it is dearer or elsewhere, nothing is done and they are asked again.

Where its provider cannot do that, its work moves on as above, with the size named, long before the old machine ends. The
new one is made only at the target, or else the provider, of the old one, and the start waits when the chosen size costs
more than was agreed to. Nothing is taken from the old one until the new one is ready and up to date. When it cannot be
made, or cannot be reached or brought up to date ten times in a row, the work stays and says why, so that nobody pays for
two without an end. The same holds when the old one does not answer. The new one is deleted then, unless somebody used
it. Agents that cannot be told on the new one are told later, for an hour, and then you are. When the old one ends first,
its work moves on without the wish for that size.

## What is stored

In `machines/placement/` of Bcode's state directory, readable only by you:

| File | Holds |
| --- | --- |
| `ID.json` | One start: need with sources, the configuration that counted, what providers told and when, each removal, the rank, the judge's answer, what is reserved, attempts, state. A waiting one also has what `create` was asked for, with the task. |
| `told.json` | The last answers of providers. It can be deleted. |
| `ID.lock` | Held by the process that works on that start. |
| `lock` | Held for every change. |

One file is the queue entry, the reservation and the record, so these cannot disagree. Files are replaced as a
whole and have a version. One of a newer version is left alone. While there is one, what it reserved is not known,
so targets with limits are removed with that reason, which names the way out: `queue release ID` takes it out of the
count, after showing what it is. The task's text goes when the task was given. The rest is
deleted after 90 days, or after the longest period of a limit or share.

What a machine used comes from the provider's `usage`, else from its hours, else it is the most it could cost.

## The queue

With `when_full = "queue"`, `create` and `task` print the place in the queue and exit with 4, so that
`create web && open web` does not go on. `--wait` waits instead. With `ask`, you choose between waiting, a target
past its limit, and nothing; without a terminal it is queued.

**Only what can pass by itself is waited for:** a place, a new period, or a plan that is filled up again. When every
target is removed for something else, such as 64 processors that no size has, or a cost above what an empty limit has
for this start, the command fails at once and lists the reasons.

* **Order:** work that moves on, what the user moved to the front, then urgent work (`--urgent`), then as they came.
  An entry that cannot start now does not hold up others.
* **Held back:** when an entry has waited an hour for a place, later ones do not get the next one in that pool, so
  that a large one is not passed for ever. For an entry that waits for a period or a plan nothing is held back.
* **Who starts it:** the background process that already moves work on, `bcode machine watch`. Bcode and every
  `bcode machine` command start it, and only one runs. **While this computer is off, or after it started and
  before Bcode was used, nothing starts.** The command and the list say so.
* **When it looks:** when a machine of its own ends, a period or plan renews, or the configuration changed. It
  asks a provider about room only when an entry waits for that, after 1 minute and then up to every 15.
* **Exactly once:** the entry is claimed under the lock, and goes through the states above.
* **Not for ever:** after a day, or `wait_hours`, an entry stays but nothing starts it any more, also one that waits for
  a period or has work that moves on. The next command says so once, and `queue` and `list` always do. `queue start`
  begins it or lets it wait for as long again.
* **Limits bind in the background**, also for a place that was typed. Only `queue start` goes past them.
* **Sign-ins:** the process has no terminal and not the variables of yours. When a credential cannot be read there,
  the entry stays, says so, and `queue start` in a terminal starts it.

```sh
bcode machine queue                  # what waits, for what, and when that is expected
bcode machine queue move web --first
bcode machine queue start web        # now, past a limit, with a warning
bcode machine queue cancel web
bcode machine queue release web      # give up a start of which nobody knows whether a machine was made
```

## To see and to try

`place` takes the flags of `create` and creates nothing. It says when a judge would be asked and between which
targets, and asks it only with `--judge`, as that costs money. Why a machine is where it is stands in `status`, from its
record.

```text
$ bcode machine place --why --hours 8
plan (boat, default): the free runners are full; about 0.29 USD, paid by the plan

RANK  TARGET   SIZE     ABOUT     AT MOST   LEFT
1     plan     default  0.29 USD  0.29 USD  57.5 hours of the plan
2     sprites  default  1.30 USD  3.84 USD  4.75 USD this month, 5 more for urgent work

judge: would be asked at the start, between plan and sprites; now with --judge
size: the usual one of boat fits the need; "large" is possible too

runners: removed, at least 15 of 20 places are taken and 5 stay free for CI

no machine of this project is idle: web-1 has 2 uncommitted files

need: 4 processors, 8 GB, 20 GB disk (project); 8 hours (flag); 40% busy, 4 GB in use (last 6 tasks)
```

`create`, `task` and `open` print the first of these lines, and `delete` and `status` what it came to. `status` also
shows limits, use and the queue, and `status --json` gets them as new optional fields. The control panel reads the
same.

The estimate is time × rates: fixed ones for every hour, others for what is expected to be in use, and those for
sleep in the rest. Here Sprites cost 8 × (1.6 × 0.0385 + 4 × 0.021875 + 20 × 0.000683) = 1.30 USD, against
8 × 0.036 = 0.29 USD.

## Order of work

1. This document. *Done.*
2. The three interfaces in boat and github, why ssh has none, and the contract tests. Sprites
   tell their sizes only. *Done.*
3. `task "PROMPT"`, `open` and `create` without a name, `--on`, and the order without any rules. Targets, need from
   flags and configuration, the size by that need, ends and hard rules, `order`, reservations, records, `place`, and
   their use in `extend`, `start` and when work moves on, with the choice before the pause. When all is full, `ask`
   and `fail`. *Done.*
4. An idle or sleeping machine again, `cheapest`, `shares`, nested groups, and what earlier tasks used, also for the
   size. *Done.*
5. The queue, which is the default from then on. *Done.*
6. The judge, with the sizes that it may take, and the tool for sessions' agents.
7. The control panel: "Automatic", targets, prices and what is free in the form; limits, use and the queue.

**The form without "Automatic" can come before all of this**, as soon as #108 is on master. The prompt first, providers
with sizes, running machines, "More" and the way into the session need no step above. Until step 7, the configured
provider is chosen beforehand, or none when there are several. Rows show what providers tell today, which is a
description of each size and what is left of a plan, but no price. The project is not cloned before step 3.

**Left out at first**, as nothing depends on it: repeating an old decision on demand, moving an entry before another
one, and turns between projects in the queue.

Each step adds its behavior tests with simulated providers and a simulated clock. The provider of the contract tests'
example, which the chooser has never heard of, takes part from step 3.
