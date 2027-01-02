# Machines

`bcode machine` runs Bcode on remote machines. It is the same for every service: a plugin that
serves `machine-provider/v1` adds its machines here. Bundled are
[boat.dev](../boat-plugin/README.md), [GitHub Actions](../github-machines-plugin/README.md),
[GitHub Codespaces](../codespaces-plugin/README.md), [Fly.io Sprites](../sprites-plugin/README.md),
[Oracle Cloud](../oracle-plugin/README.md),
[Minitap, E2B and services like them](../e2b-plugin/README.md),
[computers you reach over SSH](../ssh-plugin/README.md), and
[computers that your BMUX is connected to](../bmux-machines-plugin/README.md). Each plugin can be disabled, and nothing
else depends on them.

```text
bcode machine                        # a control panel for all of it; see below
bcode machine task "Fix the tabs."   # chooses a place, makes a machine, has an agent begin
bcode machine open                   # Bcode on a new machine for the project you are in
bcode machine create work            # create, wait, set up
bcode machine open work              # Bcode on the machine, in this terminal
bcode machine open work web          # the same, in the directory ~/web there
bcode machine status                 # what every machine and agent does; see below
bcode machine wait                   # until an agent finishes, fails or asks something
bcode machine send work "Go on."     # to an agent that has a session already
bcode machine answer                 # what agents ask; see below
bcode machine sessions               # what runs where, on every running machine
bcode machine open work --session ID # continue one of them
bcode machine run work -- cargo test # one command; its input and output pass through
bcode machine runs                   # the commands that this computer runs on machines; see below
bcode machine shell work
bcode machine list
bcode machine extend work --hours 4
bcode machine stop work              # keeps the disk
bcode machine start work
bcode machine size work large        # another size, its agents go on; see below
bcode machine stop 'bm*'             # several at once, by a pattern; see below
bcode machine delete work            # says what is lost and asks
bcode machine continue work          # go on with the work of one that ended

bcode machine providers              # what each service can do and what not, sizes and places
bcode machine login boat             # sign in to a service; see below
bcode machine sign-in work codex     # sign in with an agent on a machine itself; see below
bcode machine rename work web
bcode machine recover work           # bring back one that does not answer
bcode machine logs work              # what the service wrote down about it
bcode machine usage work             # hours and money it used
bcode machine snapshot save work clean     # keep its disk; see below
bcode machine copy notes.md work:docs/     # files, in every direction; see below

bcode machine create work --profile web   # a kind of machine you described; see below
bcode machine create work --instructions notes.md  # tell every agent there; see below
bcode machine create work --task "Fix the tabs"    # and have an agent begin; see below
bcode machine task work "Now the docs"             # another task, in a session of its own
bcode machine go-on --all            # let agents go on that a usage limit stopped; see below
bcode machine apply work --with api  # add a layer to it
bcode machine prepare base --profile web  # for others to start from
bcode machine sync work              # send your current settings and credentials again

bcode machine add user@host          # a computer you already have, over SSH
bcode machine task desk "Fix it."    # one that your BMUX is connected to, with nothing to set up
```

Any number of machines can run at once. What an agent does there, including how it uses Git, is
decided by its instructions and that machine's Bcode permissions. This plugin prescribes nothing.

A machine that comes without Bcode gets it in `create` and `setup`: the published release of
your version, checked against its checksum, or the newest release when yours is not published. To use
your own build instead, set `bcode` below to a Linux program or release archive.

This computer remembers which provider each machine that it set up belongs to. A command that names
such a machine asks only that provider. Any other name is looked for at all of them at once. A provider
that fails is reported and hides no other's machines; `list` and `sessions` then show what was found and
fail.

A command refuses a name that several machines have, or that may belong to a machine of a provider that
cannot be asked. `delete` refuses every name that is not remembered while a provider cannot be asked. Name
the provider too, as in `bcode machine delete github/web`, to say which one you mean. If a machine is gone
together with its provider, `bcode machine forget boat/web` drops what is remembered of it. That deletes no
machine and ends no access.

## The control panel

`bcode machine` without a command opens it in a terminal, and `/machines` inside Bcode. On the left is
every machine with its agents, those that need somebody first: [what matters now](#what-matters-now), for how
long, its branch, the time left, and its disk when that is nearly full. Agents that are history share the row
"older" until you go there. On the right is a stack of panels about
the selected one: its conversation as it grows, its work with checkouts that are only there, load, memory
and disk over time, what the machine is, and what it costs. What it asks is above the one in front. The
header tells how many machines are working, how many are on without work and how many are off, then who needs
somebody, and what is left at each provider. A click on a count shows only those machines.

The panel is there at once. When Bcode's daemon has to start first, which takes longer for a new version, it
says so until your machines come.

| Key | |
|---|---|
| `:` | every action with its key; type to find one |
| `?` | all keys, and what the symbols mean |
| `a`, `d`, `1`…`9` | allow or deny what an agent asks, or choose an answer |
| `v` | show a long request at the whole height |
| `c`, `t` | [start work](#start-work-in-the-panel) on a new machine, or on the selected one |
| `m`, `i` | write to the agent, interrupt it. A message is shown as being sent until the agent begins with it |
| `o`, `s` | open the whole session or a shell; ending it leads back here |
| `e`, `x`, `S` | extend a machine, stop or start it |
| `u`, `l`, `f` | send settings again, add layers, copy files to it or from it |
| `R`, `B`, `D` | rename it, bring back one that does not answer, delete it |
| `L` | what it used, and what its provider wrote down about it |
| `T` | see, replace or revoke the [credentials of machines](../../docs/machine-credentials.md) |
| `C`, `X` | keep a snapshot of its disk, delete a snapshot; `c` makes machines from one |
| `tab`, `]`, `[` | the next panel on the screen; the next and the previous one of the stack |
| `w` | keep this conversation in a panel of its own |
| `space`, `*` | mark machines, so that one action is for all of them |
| `/`, `b`, `n` | filter, group by state, provider, profile or repository, go to the next agent that needs somebody |
| `p` | back to where that search began |
| `K` | cancel what is being done with a machine |

The mouse works everywhere: click a row, a tab, a button or a count in the header, and use the wheel.
[Panels](#arrange-the-panels) are dragged by their titles and sides. The line at the bottom begins with what an action is for: the
selected machine, or how many marked ones, also those that a filter hides. A right click is about the
machine under it alone, unless that is marked.

A key or a click is for what was on the screen at that moment. When the request, the machine or the agent
has changed since, nothing is done and the panel says why. A new request takes answers after half a second.
Of a long one it tells how many lines are left, and the arrow keys and the wheel move it before anything
else. One of more than 20,000 characters is cut, says so, and is whole in its session. While you write,
nothing else gets your keys, whatever happens on the machines.

### The conversation

The conversation of an agent is its session, drawn as this Bcode draws your own: Markdown, coloured code,
diffs, tool cards with what plugins draw, and answers as they are written. What it asks looks as in a
session too. It begins with the newest part and reads older parts as you scroll up.

Click the conversation to use the keys of a session there, such as those that fold a tool card, or go
through the cards. The mouse folds cards, selects and copies as in a session. In a session's keys, those that
the panel has itself stay with the panel.

What a machine shows is not trusted. It cannot start a program, open a link by itself or answer for you. A
link to the web opens when you activate it. Links to files, sessions and pages of that machine do nothing
here, as they mean something only there. HTML pages run as in a session, but cannot send a message, open
anything or keep data. Images and drawn diagrams are left out, and a diagram shows its source.

The panel follows only conversations that somebody looks at, all of one machine over one connection, and
none of a machine that is asleep or left alone. When the Bcode of a machine is too old for this, the
conversation is plain text, and a line above it says why. Updating Bcode there is enough.

### Arrange the panels

Panels move, resize and stack as Bcode's others do. Drag a title beside another panel, or onto its title to
stack them; drag a side to resize. The buttons in a title minimize, maximize and close the panel. A right click on
one, or on its tab, lists everything that can be done with it. With the keyboard, press `ctrl+w` and then:

| Key | |
|---|---|
| `h` `j` `k` `l`, arrow keys, `w` | go to another panel |
| `H` `J` `K` `L` | move this one there; a tab comes out of its stack to that side |
| `<` `>` `-` `+`, `=` | resize it, back to its usual size |
| `z`, `m`, `c` | maximize, minimize or close it; `esc` restores a maximized one |
| `t`, `T` | the next and the previous one of the stack |
| `1`…`6` | go to the machines, conversation, work, load, machine or costs, also when that is closed |
| `R` | the panels as at first |

The panels are there again the next time, without what was maximized. This computer keeps them in
`machines/panels.toml` in its [state directory](../../docs/state-locations.md). A file of a newer Bcode is left as
it is, until `ctrl+w` and `R` replace it. The machines cannot be closed or put behind a tab, as everything begins there.

`w` keeps the conversation of an agent in a panel of its own, while the others go on with what you select. Four
can have one. What you write, answer or do is for the agent of the panel that you use, and the line at the
bottom names it. From the list, every key and click is about what is selected there. When another of them asks something, its panel says so; go there to answer. Only
conversations that are on the screen are read from their machines. A panel closes by itself at the next start when
its agent is gone.

A terminal without room for two panels shows one, with a tab for each of the others.

### Start work in the panel

`c` and `t` open the same form. Write what is to be done and press enter: that works from every field, and
shift and enter begin a new line. Only on the closed "More" enter unfolds it. "Where" lists every provider with
its sizes and then the machines that you have, idle ones first. The arrow keys choose there, and tab goes on. A
provider that is not ready says why and cannot be chosen. "More" holds the rest, such as name, profile, hours,
disk, harness and model, and tells while it is closed what is set there. Whatever you leave empty is as
configured, and a machine without a name is called after the repository that you are in, such as `web-3`.

`t` begins with the selected machine, and `c` with a new one at the provider of your settings, or at the only
one. When several could make it and your settings name none, you choose, and the form begins there from then on.
The title always names the chosen place, with what it costs, as far as its provider tells that, and when the
machine ends by itself. The open form follows what changes meanwhile, but never chooses another place for you.

The panel then selects the machine and shows how far it is, and opens the session as soon as the agent has the
task. When you went on to something else meanwhile, it only tells that it is ready, and `o` opens it. Without
a task, a new machine is made all the same and Bcode opens there. Inside Bcode without tmux the panel shows the
conversation instead.

A text that was not started is there again the next time, whether you left the form, cancelled or the start
failed. When its machine was already made, the form begins with that one and tells why it failed, so that you do
not pay for a second.

With several marked machines, `t` gives all of them the same task.

### Actions

Actions run beside each other and show on their row how far they are. Each is done with exactly the machine
that you saw, and fails when that was replaced. `K` cancels one: its program here ends with all that it
started, but what was already asked of the provider or the machine may still happen. Closing the panel
meanwhile asks first and names what is being done. "Finish in background" lets it go on, and tells the file
in which it writes what it does. An answer or a message that is on its way is waited for.

An open panel wakes no machine that is asleep and keeps none awake. It goes by what the provider and this
computer's records say, and connects only to machines that run. Where machines can fall asleep, it looks
again and again only at those on which an agent works. Any other it looks at once and then leaves alone,
with the time of that beside its name. `r` looks at all that run, and so does the panel for a minute at one
that you did something with. Work that somebody else begins there shows after `r`.
A provider can ask that a machine is left alone, such as when a connection could cost something. The panel then says
why, asks again every minute, and connects only for what you do.

The panel [asks before something is lost](#before-something-is-lost), as the commands do, and names each
machine with what it loses. It looks that up first, and nobody can agree before it is known. "Leave it" is
chosen until you change that, a double key press or click never agrees, and a key that you hold does not
close the question. What loses nothing is done without a question.

What can be done with a machine is what its provider [declares](#services), with its sizes, places,
limits and actions of its own, and the list of every action tells why something is not possible there.
That list also signs in to a provider and out, and checks whether everything works. A provider that only
lacks a sign-in can be chosen for a new machine: the panel signs in first, and the form waits as it is.

It looks like the rest of Bcode, in the theme you chose, and follows a change of it. Keys are bound as
[elsewhere](../../docs/tui-keybindings.md), in the scopes `machines.answer`, `machines.machine`,
`machines.list`, `machines.detail`, `machines.view`, `machines.panels`, `machines.global` and
`machines.form`:

```toml
[tui.keybindings.scopes."machines.global"]
"f5" = "bcode.machines.global.refresh"
```

Inside Bcode a session or a shell opens in a new window of tmux. Without tmux the panel tells the command
for it.

## What machines and their agents do

```text
$ bcode machine status
STATE                MACHINE  FOR    STOPS IN  DISK  MEMORY  LOAD   WHAT
waits for an answer  web      4m     2h10m     41%   38%     0.3/4  tabs +2 · codex gpt-5 · Run rm -r build
failed               api      12m    1h55m     93%!  40%     0.0/4  main ^1 #212 · claude-code opus · the stream broke
working              docs     5s     3h01m     40%   71%     3.9/4  docs · claude-code opus · Now the examples.
machines: 1 working, 2 on without work
boat: 81.5 hours left, 3.0 used in an hour now, which lasts 27h10m; filled up in 9d
```

One line for each agent that [matters now](#what-matters-now), with the machines that need somebody first. An
agent `waits for an answer`, has `failed`, is
`at a usage limit`, `waits for a usage limit` (it goes on by itself when that ends), is `silent` (it works,
but gave no sign for 15 minutes), `unknown` (it may be working, or the machine did not tell of all its
agents), `interrupted`, `finished`, `ended` (nobody can tell how), `working` or `idle`. `FOR` is the time
since it last did something. `WHAT` is the branch with uncommitted files (`+2`), commits that no remote has
(`^1`), a `?` when Git could not tell all of it, and its pull request, the harness and model, and what it
asks, why it failed or what it said last.

### What matters now

`status`, `list` and the control panel go by one rule. Of the agents of a machine, first comes one that waits for
an answer, however long already, then one that is silent, then one that works, and then the newest that ended.
The first of them is what the machine shows. The machines are sorted by the most urgent of those that count.

An agent that ended is history once another one began on the same machine after that, also when it failed. History
needs nobody: `status` leaves it out, and the panel has it under "older". One that ended while another worked
beside it still counts, so that a machine can be working and need somebody. An older Bcode there does not tell when
agents began: then what ended is history a day after it, if another agent did something later. An agent that others
began only counts when it asks something, or works while none that a person began does.

A machine is working when an agent works there, also a silent one. It is on without work when none does, also
when an agent waits for you or has failed. Of one that does not answer, or cannot tell what an agent does while no
other works, that is not known.

`list` asks only the services. What an agent did is from the last look of this computer, with its age, as in
`running, finished, seen 5m ago`; `status` looks again. `list --json` has the agent as `agent` and the time as
`seen_at_ms`.

Below the agents of a machine come the [commands](#commands-that-go-on) that this computer runs there or that wait for
it: `command`, `command waiting` or `command ending`, with the letters that name it in `bcode machine runs`. The panel has
them under "Work".

### Looking again, and machines that sleep

For `open`, `send`, `status` and `wait`, either `web/1a2b3c4d` or `web --session 1a2b3c4d`
selects one session. Status names running layers. During startup, `machine answer` can list
and answer requests as soon as the remote Bcode responds. Harness approvals also appear in
the text output of `bcode interaction list`. Scripts can read `bcode permission list --json`
for approvals and `bcode interaction list --json` for tool exchanges.

`--watch` keeps the list current. Every 15 seconds it looks at the machines again. Of the commands on them Bcode's server
tells as soon as something changed, and no machine is looked at for that. `--json` prints everything, also what has no column, as the versioned
type `MachinesStatus` of `packages/machines/models`. All machines are asked at once. One that does not
answer, or is off, is shown as it was last seen from this computer, with the age. Once most of them
answered, the last few get 5 seconds more than the slowest of those took, and none more than 30. What a
machine told until then is shown, its agents first. A service gets 20 seconds to list its machines; others'
are shown without it, and the command says what is missing. For 40 machines the command needs about 5
seconds, when the service takes 0.3 seconds for a question and a connection takes one.

A machine that is `asleep` is kept, costs little and wakes when it is used. That is up to its provider.
Commands that name it, such as `run web` and `open web`, wake it. `status`, `list`, `wait`, patterns and
`--all` never do; they show it as it was last seen or leave it alone. A look at a machine counts as use.
So `status --watch` and `wait` look only once an hour at one that may fall asleep and where nothing works.
After their first look, they also leave a machine alone while its provider asks for that, and say why.

The [session list](../../docs/sessions.md) has the sessions on machines too, as they were last seen from
this computer. It never connects to a machine. Only opening a session there does, which wakes the machine.

The Bcode on the machine tells all of this about its sessions; no file of a harness is read. One that is
older than `bcode session status` only tells which agents work and which stopped. Pull requests need `gh`
there and are looked up every ten minutes.

```sh
bcode machine wait                    # any agent on any machine
bcode machine wait 'bm*' --timeout 60 # minutes
bcode machine send web "Also update the docs."
bcode machine send web/1a2b3c4d --file more.md # to this session
bcode machine wait web/1a2b3c4d       # for this one alone
bcode machine send web --now "Stop, use the other API."
bcode machine answer                  # list what agents ask, and what is asked about machines, also of one that is off
bcode machine answer web ID           # all of one request
bcode machine answer web ID --approve # or --deny, or --payload answer.json for a question
bcode machine answer web size-up-3f9a21c0 --approve # a larger size, for which Bcode itself asks; see below
```

`wait` returns when an agent finishes, fails, ends at a usage limit, is interrupted or asks something, and
prints which, with what else happened within 3 seconds. What ended before is not told; what is asked already
is. It exits with 0 when something happened, 3 when no agent works there, 124 when the time is up, and 1 on
an error or when no agent is known to work and a machine did not tell six times in a row. A slow machine
holds up none of the others.

`wait --json` and `answer --json` print the versioned types `MachinesWaited` and `MachinesAsks`, which stand
beside `MachinesStatus`.

A session is named as `NAME/SESSION` in `send`, `open`, `wait` and `status`. The first eight letters of its identifier,
as `sessions` shows it, are enough, or more of them when two begin alike. `open` and `send` take it as `--session` too.

`send` goes to the machine's newest session, or to the one that is named. A busy agent gets the message
when it is done with its turn. `--now` ends the turn first, and nothing is sent when that fails. Each
session is told with its result.

`answer` uses `bcode permission` and `bcode interaction` on the machine, so it can answer what those can.

### Several machines

`extend`, `stop`, `start`, `run`, `sync`, `apply`, `send`, `go-on`, `status`, `wait` and `delete` take several names
and patterns, in quotes so that your shell leaves them alone. All but `delete` also take `--all`. In `run`,
commas separate several names.

```sh
bcode machine extend 'bm*' --hours 4
bcode machine run web,api -- git status --short
bcode machine run --all -- df -h /
bcode machine run --timeout 5 'bm*' -- make check # minutes
```

Up to 16 machines are worked on at the same time. Each gets a line with its result, and the command fails
when one of them failed. When a machine that you named does not exist, nothing is done to the others. Of
what `run` prints on a machine, the first megabyte is kept.

### A folder of this computer

```sh
cd ~/web
bcode machine run work --from-here -- cargo test
bcode machine run work --from-here --bring -- cargo fmt
```

The command runs in a copy of the folder as it is now: with changes that are not committed and files that Git does not know
yet, but without those that it ignores. It has to be in a Git checkout, and all of that is sent, only what changed since the
last time. What was built there stays, so the next `cargo test` goes on with it. Nothing in the folder or its repository
changes here meanwhile, and you can go on working in it. Commands of one folder on one machine run one after another.

Files that look like secrets, such as `.env`, are held back and named, unless Git knows them. `--also '.env.test'` sends
some all the same. Files that Git does not know and that have more than 200 MB together take `--large`. Your own rules for
what Git ignores go to the machine too, those of the checkout and those for all of your repositories, so that Git ignores the
same there.

When the machine cannot be reached, the command waits for it. It is given up when you end `bcode machine run` before it
began. Once it began, it goes on like any other; see [below](#when-the-connection-breaks). With `unreachable = "here"`, it runs
on this computer only when it certainly did not begin there, and only because the machine could not be reached: not when
its name leads nowhere, or somebody cancelled it.

`--bring` has the files here that the command changed. One that you changed meanwhile is never replaced: the machine's
version is put beside, and you are told where. Without `--bring`, the changed files are only named. Files with a backslash
in their names, and repositories that came to be within the folder, stay there.

```toml
[plugins.config."bcode.machines".run]
unreachable = "wait"   # or "fail" at once, or "here": it runs on this computer then
wait_minutes = 0       # how long to wait; 0 for as long as it takes
changed = "ask"        # only with `--bring`; "always" brings them, "never" does not look for them
also = []              # as `--also`
```

The copy is in `~/.local/state/bcode/folders` there, and the states that were sent are in the `machines/folders` directory of
Bcode's state here, a week each. Only your user can read either.

### Commands that go on

```sh
bcode machine runs                    # those that go on, and the last ten that ended
bcode machine runs web                # only those on this machine
bcode machine runs read 3f9a21c0      # what it printed so far; --follow goes on until its end
bcode machine runs wait 3f9a21c0      # until it ended, with its exit status
bcode machine runs end 3f9a21c0       # with all that it started there
bcode machine runs bring 3f9a21c0     # the files that it changed, when it began with --from-here
```

The list tells the state of each command, its machine, for how long that is so, whether you or a session of Bcode began
it, and why it waits. `--json` prints everything that is known. A command is named by the beginning of its identifier,
four letters or more, which may follow its machine as in `web/3f9a21c0`. `end` and `forget` want eight.

`read` only shows what there is: a command that waits for somebody since Bcode's server restarted does not begin for that,
as it does for `read --follow` and `wait`.

`wait` takes several and returns when all of them ended: with 0, or with 1 when one failed. With `--timeout MINUTES` it
exits with 124 when the time is up, and the commands go on. It exits with 255 when nobody can tell how one ended. It asks
no machine again and again: Bcode's server hears of the end and tells it. An agent need not wait at all when it runs
`bcode machine run` or `runs wait` in the background of its shell tool: it is told once when that ends, also when
Bcode's server restarted meanwhile.

`bring` exits with 1 when a file changed here too or could not be written. `forget` refuses while there are changed files
that nobody brought, unless with `--with-changes`.

`bcode machine run` forgets its command as soon as it passed on the end. So the list has mostly what goes on, what other
plugins began, and what ended while nobody followed it.

### When the connection breaks

`bcode machine run work -- cargo test` ends with the status of the command, or with 255 when Bcode fails. The command goes on
when the connection breaks, or this computer sleeps: Bcode reaches the machine again and shows what was printed
meanwhile. Bcode's server sees to that, and `bcode machine run` itself where the server cannot, as when you have to type
a password. Ctrl-C ends the command there, with all that it started. When only the terminal is closed, it goes on, and
its machine stays on for it; see [below](#machines-that-nobody-uses). Commands on several machines, or with
`--timeout`, end with their connection as far as their machine sees to that.

It is 255 as well, with a message that says why, when the end of what the command printed is missing: when its machine is
gone, stays off for ten minutes, or had no room for it. So `bcode machine run work -- cargo test | less` never takes a
part for all of it.

One thing ends it with the terminal, or when Bcode's server restarts: input that it got from here, even one line, unless
all of the input was there before. Nobody can tell how much of a part arrived, so Bcode ends the command and says so, with
255, unless the command takes no more input. With the server, the machine takes the end of the input for one only when it heard that all of it was sent, and tells
the next server whether it did. Where `bcode machine run` sees to the command itself, a command that ends within a moment
after its input broke off may take that for the end, and its status is passed on. None of this matters with a file, once it
was sent, nor as long as there was no input. Use `</dev/null` where something could be typed by accident.

A command that did not begin when Bcode's server restarted, as its machine was off, begins only while somebody still
waits for it, and is given up a minute after nobody does. When you use two versions of Bcode at once, each has a server.
A command stays with the one that began it. When that ends, the other one takes the command after a while. When nothing
can be written to Bcode's state here, a command is told not to have begun. One with `unattended` can still begin after a
restart then, if Bcode could not write that down before.

Until such a command has ended and you have seen its end, the machine keeps what it prints in
`~/.local/state/bcode/runs`, the last 64 MB or so. Only your user there can read that. The command line is only there until
it begins. All of it goes away right after the command ended. When nobody came back for it, or the machine restarted, it
goes once it is a week old and another command begins there. To remove it at once:

```sh
bcode machine shell work    # and there: rm -r ~/.local/state/bcode/runs
```

Other plugins run commands the same way, with `machine-runs/v1`, and send folders with `machine-folders/v1` (see
`packages/machines/models/bpdl/machine-runs.bpdl`).
Nobody has to ask whether one ended: `plugin-notification/v1` tells that once, also after a restart of the server.
Records of these commands, without any environment, are in the `machines/runs` directory of Bcode's state for a week.

What a command leaves running in the background gets one more second to print. A program that puts itself in a session of
its own and keeps the output open holds up the end for about ten seconds.

The machine needs `setsid` or `perl`. With neither `perl` nor an `env` that knows `--default-signal`, as on a plain Alpine,
commands ignore the signals INT and QUIT, so that `timeout -s INT` has no effect there. Ctrl-C here ends them all the same.

### Before something is lost

`delete`, `logout`, `snapshot delete`, `credentials replace`, `credentials revoke` and `--forget` always ask
first. `stop` asks where an agent still works, may work or goes on by itself after a usage limit, where work
was not pushed or Git could not tell, where a machine keeps nothing, or where its provider could not say what
it can do. `recover` asks where an agent works. Every other command that changes something at a service, and
an [action](#services), asks where the provider says that something is lost. `copy`, `sync`, `setup`, `add`
and `prepare` ask where they replace files that [exist](#files) or were [changed on the
machine](#what-a-machine-gets-from-you). The question tells what is lost on each machine:

```text
$ bcode machine stop 'bm*'
bm3 loses:
  session “Fix the tabs” is still working
  ~/web on tabs: 2 uncommitted files, 1 unpushed commit
Nothing is lost on bm1, bm2.
Stop all 3 machines? [y/N]
```

Of a machine that is off or asleep, `delete` tells what was not pushed when it was last seen from this
computer, or that nothing is known of it.

Only `y` or `yes` goes on. `--yes` skips the question. Without a terminal and without `--yes` the command
fails and changes nothing.

## Services

```text
$ bcode machine providers github --check
github (GitHub Actions)
  ready
  signed in: me
  everything works
  can sign in
  can create machines: GitHub ends every runner after six hours
  cannot stop machines: a GitHub runner keeps nothing once it is off; …
  size ubuntu-24.04: Linux, the usual one
  place me/web
  action add-repository repository=VALUE: …
```

You need no service's own commands, only their programs where a provider uses one. `providers` shows what
each can do, why it cannot do the rest, and the sizes and places for `create --size` and `--place` (also
called `--project`). `--check` asks the services whether everything works and fails when something does not. It also
tells what is known of a limit at the service, which stops what would cost money. Where there can be one, `login` and
`create` in a terminal ask once whether to set it, and `bcode machine limit PROVIDER` leads there again. Addresses of
pages are always printed, for a browser on another computer.
`--json` is for scripts. A command that a service cannot do says why, before anything is done.

```sh
bcode machine login boat                 # in this terminal
bcode machine login boat <token-file     # or with a token, which only the service's program reads
bcode machine logout boat                # asks first
bcode machine action                     # what only one service can do
bcode machine action publish-port web port=8080
```

You need no `login` first. When you name a provider, a target, or a machine that is there, and only the sign-in
is missing, the command says so, signs in and goes on: `bcode machine create work --provider boat` works from
nothing. A provider that you did not name is not signed in to. Without a terminal, as in a script, the command
fails at once and names the `login` to use.

`action` lists what providers declare as their own, with what it takes as `NAME=VALUE`. When an action
loses something, it asks first. A machine that an action turned on is treated as after `start`.

`recover` with a pattern or `--all` takes only machines that failed or do not answer. Name one to bring back
a machine that still answers.

### Copies of a disk

```sh
bcode machine snapshot save web clean    # the disk as it is now
bcode machine snapshot list
bcode machine create new --snapshot clean
bcode machine snapshot delete clean      # asks first
```

A snapshot stays when its machine is deleted. It holds everything on the disk, sign-ins too. Some
services delete a stopped machine after a time: `list` and `status` show how long it is still kept. To keep
it longer, `start` it or save a snapshot.

### Files

```sh
bcode machine copy notes.md web:docs/    # into ~/docs there
bcode machine copy web:site/dist .       # a directory, to here
bcode machine copy a:notes b:plan here/  # from several
bcode machine copy settings.json 'bm*:'  # to several
```

A path on a machine is written `NAME:PATH`, from the home directory. A directory that exists gets the copy
in it, and one that ends in `/` is created. Nothing that exists is replaced without a question: `copy` looks
at every target first and names the files. Files beside them stay. Write `./a:b` for a file here with a
colon in its name. `~/docs` on a machine is `docs`; another user's `~name` is refused. Both sides need `tar`.

A copy is called as you wrote it, never as the other computer says, so that a machine cannot choose which of
your files is replaced. What has no name of its own, as in `web:.`, comes into a directory with the machine's
name. Inside a directory that you copy, the names and links are those of the machine, and a link there is replaced,
never followed, by the next copy.

## What a machine gets from you

A new machine starts with your setup:

* **Bcode's configuration**: `bcode.toml`, with your permissions and model profiles, and
  `providers`, `skills`, `themes`, `workflows`, `auth-pools.toml` and `AGENTS.md` beside it. Paths in
  your home directory become paths in the machine's. Bcode's saved sign-ins, the settings of
  machines, plugin sources and a repository's `bcode.toml` stay here. A key written out in one of the
  files listed goes along.
* **Your instructions** for agents, when you configured some; see below.
* **Git's name and email**, from your global Git settings.
* **Sign-ins of agents**, their programs and settings; see [below](#sign-ins).
* **GitHub**, for `git` and `gh`; see below.
* **Claude Code's token**, when you saved one; see below.
* **Other credentials**, only those you list.

Change any of it for all machines, for a provider, for a profile, or for one machine. Each level
overrides the one before, and needs to name only what differs:

```toml
[plugins.config."bcode.machines"]                 # every machine
git = { email = "me@work.example" }

[plugins.config."bcode.machines".providers.boat]  # machines of one provider
config = ["~/machines/boat.toml"]                 # merged over your bcode.toml

[plugins.config."bcode.machines".profiles.review] # one kind of machine
config = ["~/machines/read-only.toml"]            # and this over both
github = "none"

[plugins.config."bcode.machines".profiles.untrusted]
inherit = false                                   # nothing of yours
config = ["~/machines/untrusted.toml"]            # except what is named here
```

With `inherit = false`, what earlier levels share does not count either. Only `config` and
`instructions` add up: the files of every level count, in this order.

`open` and `start` send what changed here since the last time. They never replace what was changed on the
machine. When that is a part of Bcode's configuration, such as its settings, instructions or a skill, none
of the configuration is sent; when it is a file that a credential is put in, no credential is. You are told
which files it is about, each time until you `sync`.

`sync` always sends everything and runs the commands of your credentials again. It asks before it replaces
what was changed there, and names those files; `--yes` skips the question. An edited `bcode.toml` is also
kept beside the new one, as `bcode.toml.replaced`; on a [computer you already had](#take-it-away-again), in its record.
`sync --all` does it for every running machine you set up
from this computer. Only `bcode machine setup NAME` copies the [`files`](#configuration) you list again and
repeats your `setup` script. It asks in the same way, as do `add` and `prepare`. A machine that got its files
from an older Bcode cannot tell which were changed, so that you may be asked once about files that only
differ from yours.

Settings that only the command which created a machine was given, as with `BCODE_CONFIG` or
`BCODE_CONFIG_TOML`, stay with that machine and with the one that goes on with its work, also when you change
your own. They are kept, with any keys written in them, in this computer's private record of the machine. `sync`
names them, without their values, and so do `open`, `start`, `setup` and `continue` when they send something. When there is nothing to send, `open`
and `start` only say how many there are.
To change or remove them, as after a key was replaced, use `sync --as-given`:
it replaces them by what only that command is given, and by nothing when that is nothing. It names the
settings that go away and asks first.

For a machine that an earlier version created, nobody noted them: there, `sync` names the settings that would
go away and asks once, and `open` sends none of the configuration until then.

New sessions there use what was sent. For that, Bcode on the machine is restarted when it has nothing
to do. While sessions there are not finished, it is left alone and you are told which: their agents use a new
sign-in within a few seconds, and new sessions have the new settings, except for environment variables.
If the set of plugins changed, they only start when the others are finished, without anything else to do. For
changed environment variables, repeat `sync` then.

### Instructions

Every agent on a machine can be told what you want of agents there, without you repeating it in each
session. Write it to files here, in your own words, and name them:

```toml
[plugins.config."bcode.machines"]
instructions = ["~/machines/instructions.md"]     # on every machine

[plugins.config."bcode.machines".profiles.docs]
instructions = ["~/machines/writing.md"]          # and this on these
```

```text
bcode machine create work --instructions today.md # and this on that one; may be repeated
echo "Work in German." | bcode machine create work --instructions -
```

* There are none by default, and Bcode adds nothing of its own.
* The texts follow your own `AGENTS.md`, when the machine inherits it, in the machine's
  `~/.config/bcode/AGENTS.md`. An `AGENTS.md` that a computer you `add`ed already has stays in front
  of them, and is as it was once there are none.
* Bcode's own agents read that file, and so do Claude Code, Codex and Antigravity when Bcode runs them:
  they get it as part of [Bcode's context](../../docs/managed-external-sessions.md#bcode-context-for-native-agents),
  which holds 16,000 characters unless you raise `max_chars`. An agent started outside of Bcode does
  not read it.
* A file that cannot be read stops `create` before there is a machine.
* `open` and `start` send changed files, and `sync` does so at once. What a setting no longer names is
  taken off the machine. Agents that already run keep what they were told when they began.
* What `--instructions` gave stays with the machine, and with the one that goes on with its work.

### Sign-ins

What is signed in here works on your machines too. You do nothing for it: `create`, `open` and `task`
bring what the agents there need. `--harness codex` also installs Codex on a machine that lacks it, now
or later, and brings its sign-in and its model. To prepare it without starting a task or changing
the default agent, run `bcode machine setup web --harness codex`. On Linux, setup checks whether
Codex can run a sandboxed command and reports missing bubblewrap or a blocked user namespace.
If setup stops during a transfer, the next refresh warns that a token may be stale and resends
the current settings under the usual rules for changed files and sign-ins.

```text
$ bcode accounts
codex  ChatGPT sign-in of Codex
  here      signed in, me@example.com
  missing   relay: no broker has it; copy: copies of it end each other
  run       bcode machine sign-in MACHINE codex
bcode-openrouter  OpenRouter key of Bcode
  here      signed in
  on        web (copy)
Not signed in
  bcode-xai  xAI in Bcode  bcode auth login xai
```

`bcode accounts` shows each sign-in: whose it is, which machines have it, what is missing and the one
command that changes that. It asks nobody. `--check` also asks the services and the machines that run.
`--json` is for scripts.

A machine can use a sign-in in three ways:

| Way | What the machine has |
| --- | --- |
| `relay` | access to your [broker](../auth-broker-plugin/README.md), which keeps the secret |
| `token` | a credential that was made for machines |
| `copy` | the same secret as this computer |

For Claude Code, say `api-credit` for `relay` and `subscription` for `token`. The older words work too.

It gets the first that works. A **copy goes only to private machines**, which are those that nobody but you can get
at: boats, sprites and codespaces. GitHub's runners get none. Of the computers that you already had, only those get
any that you [call private](#computers-you-already-have). Before the first copy you see what goes where, and choose
once, always or never. Without a terminal nothing is copied, and you are told what to run:

```sh
bcode accounts allow codex     # copy it without asking
bcode accounts forbid codex    # ask again; copies that are there stay
```

Your rules decide otherwise, for all sign-ins with `"*"` or for one:

```toml
[plugins.config."bcode.machines".sign_ins."*"]
ways = ["relay", "token", "copy"]   # in this order. This is the default
copy_to = ["private"]               # or also "shared"; "kept" and "temporary" work too

[plugins.config."bcode.machines".sign_ins.codex]
ways = ["relay"]                    # no copy of this one

[plugins.config."bcode.machines".profiles.review.sign_ins."*"]
ways = []                           # nothing on these
```

They can also be in `providers.NAME`. A later level goes over an earlier one, also when one says `github` or `claude`
and the other `sign_ins`: `none` and `ways = []` stay none unless a later level names the sign-in. For one
machine, say `--sign-in codex=copy` or `--sign-in codex=none`. What a rule no longer gives is taken off the machine with
the next `open`, `sync` or `setup`, also when nobody is signed in here any more. `--sign-in '*=none'` gives a machine
none, but for those that the same command names. It is for sign-ins: what `credentials` names is sent as before.

| Sign-in | On machines |
| --- | --- |
| Codex with ChatGPT | through the broker. Codex renews it with its use, so that copies can sign each other out, and OpenAI [advises against them](https://learn.chatgpt.com/docs/auth/ci-cd-auth). Without a broker, [sign in once on the machine](#signing-in-on-a-machine-itself), without a browser there. A copy is made only when a rule or `--sign-in` names `codex` |
| Codex with an API key | a copy |
| OpenCode | a copy of its keys, also of OpenCode Go. Other accounts are renewed where they are used and are copied only when you name `opencode-accounts` |
| Keys of Bcode's own providers | a copy in the vault there |
| Antigravity | [sign in on a machine](#signing-in-on-a-machine-itself), once on each, or once [for all of your private ones](#one-sign-in-for-all-private-machines) if you want that. The sign-in of this computer goes nowhere, and only Antigravity's own program uses any |
| Claude Code and GitHub | see below |

#### Signing in on a machine itself

A sign-in that this computer cannot bring to a machine is made there, once for each machine. `create`, `task`, `open`
and `setup` ask the machine whether somebody is signed in, and offer it where nobody is:

```text
$ bcode machine task web "Fix the tests" --harness antigravity
web: Google sign-in of Antigravity: it is made on a machine itself, as …
web: sign in there now? That is needed once for this machine, and runs `agy login --no-browser` there, in this terminal [Y/n]
```

The agent's own program then shows its address in this terminal and takes the code that you paste. Bcode does not
read either. The agent gets the task after that. When nobody is signed in then, no agent gets it, and you are told
how to go on. That is also so when you end the command at the question or while you sign in. After a no, the task goes to
the agent as it is, and that machine asks again only after `bcode machine setup`. Without a terminal, or when an
agent runs the command, nothing is asked, and the command for you is told. A start that waits in the queue does not
ask either, also not with `bcode machine queue start`: its task goes to the agent as it is, so sign in
there and give it again:

```sh
bcode machine sign-in web antigravity   # an agent, or a sign-in as `bcode accounts` shows it
```

Such a sign-in is yours: Bcode neither replaces it nor takes it back, and `bcode accounts` does not list that machine. It is on
the machine's disk, so it is also in snapshots and copies of that machine. `prepare` refuses to publish a layer if somebody is
signed in or if it cannot confirm the sign-out. Local-only accounts need no remote check.

#### One sign-in for all private machines

Some of these sign-ins also work on several machines at once, such as that of Antigravity. After you made one on a
private machine, you are asked once whether your other private machines may use it too:

```text
web: may your other private machines use this sign-in too? Whoever gets at one of them can then use it until it is ended. Google does not say whether it allows that. [y/N]
```

This is off until you say yes, and without a terminal nothing is asked or taken. After a yes, this computer keeps the
file of the agent, which only you can read, and copies it to private machines when they are used or get your settings
with `bcode machine sync`, also before that agent works there. A machine without its program gets it once the agent is to
work there, or with `bcode machine setup`. The rules for
[copies](#sign-ins) hold for it, such as `--sign-in antigravity=none` and `bcode accounts forbid antigravity`. A machine
that is not private only gets it when `sign_ins.antigravity.copy_to` says so; a `copy_to` for all sign-ins does not do.
A machine on which somebody signed in keeps its own. When that one has ended, you are asked whether the shared one takes
its place. The old file then stays beside it.

```sh
bcode machine sign-in web antigravity --share   # ask again, as after a no
bcode accounts                                  # which machines have it
bcode accounts forget antigravity               # keep it no longer, and take the copies back
```

`forget` takes the copies off the machines that run. The others lose theirs when they are used next. It fails and names
the machines that could not be asked, so that you can repeat it. Snapshots keep what the machine had. The sign-in stays
valid until you end it at its service, and also where you made it. When it no longer works on a machine, you are told, and
offered to sign in there again. If you want, the new one then takes the place of the old one everywhere.

If a password store is open on the machine, as on a desktop, the agent may keep the sign-in there and not in a file.
Then it cannot be used on other machines, and you are told so.

Of an agent's settings, machines only get what is known to hold no secret, such as its model. What is set on
the machine stays.

### GitHub

Sign in once for all machines:

```text
bcode machine github-login
```

This signs in with `gh` in your browser and saves a sign-in that machines share, apart from your
own. It can work on your repositories and their workflows. A token piped in is saved instead, for
example one limited to some repositories. Addresses such as `git@github.com:me/web` work there as
well.

`bcode machine credentials` shows which machines have it. After another `github-login` you are asked whether
they get the new one. `credentials replace github` gives them another one and ends the old one, and `credentials revoke github` ends it. `github-login --forget` only deletes the copy here: it stays
valid, and machines keep it until your settings are sent to them again. See
[Credentials of machines](../../docs/machine-credentials.md).

Without it, private machines get a copy of this computer's `gh` sign-in once you allowed that, but only when
it could do no more than work on code. Others, such as GitHub's runners, get none unless a
[rule](#sign-ins) allows it. One that can delete repositories or administer an organization stays here, and `create` says
so. Once a sign-in for machines was ended, they no longer get this computer's by themselves: sign in again with
`github-login`, or choose `github = "host"`. A broker that names a `github` credential comes before both sign-ins. `github` decides otherwise: `"machine"` requires the separate one, `"host"` sends this
computer's whatever it can do, `"broker"` uses the broker, and `"none"` sends nothing.

### Other credentials

Say where each one comes from and where it goes:

```toml
[plugins.config."bcode.machines".credentials.npm]
from = { command = "op read op://dev/npm/token" }   # or env = "NPM_TOKEN", or file = "~/.npm-token"
to = { env = "NPM_TOKEN" }

[plugins.config."bcode.machines".credentials.gitlab]
from = { env = "GITLAB_TOKEN" }
to = { git = "gitlab.com", username = "oauth2" }    # for Git over HTTPS

[plugins.config."bcode.machines".credentials.cargo]
from = { file = "~/.cargo/credentials.toml" }
to = { file = "~/.cargo/credentials.toml" }

[plugins.config."bcode.machines".profiles.review]
credentials.npm = { enabled = false }
```

A credential that cannot be read stops `create` before there is a machine. On the machine, only its
user can read them, in `~/.config/bcode/machine` and the files you name. They are not shown and never
part of a command line. Every agent and program on the machine can use them, and deleting the machine
does not end them. The [broker](../auth-broker-plugin/README.md) avoids both where it is set up.

### Where credentials stay here

The terms of some services, or how they work, speak against credentials on their machines. Claude Code's token, the
GitHub sign-in, other credentials, and copies and tokens that `sign_ins` would send then stay on this computer, and
`create`, `setup`, `open` and `sync` say which, why, and what to add to your settings to send them all the same:

```toml
[plugins.config."bcode.machines".providers.NAME]
claude = "subscription"
github = "machine"
credentials.npm.enabled = true
sign_ins.codex.ways = ["copy"]
```

Only the settings of that provider do this, not the general ones, a profile, `--claude` or `--sign-in`. A rule for
`"*"` there counts for all. A machine that got one earlier loses it. `"none"` stays none, and the broker works as
everywhere, since a machine only has access of its own to it. When a rule allows the broker after what has to stay,
the broker is used. When a provider cannot say whether credentials may go there, new machines get none, and others
keep what they have. A profile can turn off what is named there, and not send another one in its place: `github` is
then the one for machines, and a credential comes from where the settings of the provider, or else the general ones,
take it.

A new machine loses what came with a copied disk. So `create` refuses `--no-setup` with a copy or a snapshot there.

Three things are sent as they are, with any key written in them: Bcode's own settings with the files beside them, the
files in `config`, and those in `files`. `create` tells you when Bcode's settings or `config` hold what looks like a key.
Put it into an environment variable or a saved sign-in, or set `inherit = false` for that provider. Nothing looks into
`files`: leave out those that hold a key.

## Where machines run

You never have to say where a machine is made. `create`, `task "TASK"` and `open` without a machine's name choose
among the providers that are ready:

1. free for this repository
2. paid by your plan for the whole time
3. what costs money, the cheapest first
4. what does not tell its price

Without a [store](#machines-that-run-out-of-time), machines that keep nothing come after all others. One line on
standard error says what was chosen, why, and what it costs:

```text
$ bcode machine task "The tabs jump when a file is closed. Fix it."
web-3 on boat (default): not github, which keeps nothing without a store; about 0.07 USD, paid by the plan
```

```text
bcode machine place                  # where a machine would be made now, without making it
bcode machine place --why --hours 8  # and all that counted for it
bcode machine create --on boat       # a target, a group or a provider; also with `task`, `open` and `place`
bcode machine create --memory 16 --system linux   # what the work needs; the provider's size follows from it
```

* **`task "TASK"` and `open` bring the project** that you are in: they clone its remote, unless a layer or the
  service brought it, and go to your branch when the remote has it. Commits and changes that are only here are not
  sent, and you are told so.
  With a `directory` in the settings of the [agent](#tasks), the agent begins there instead and nothing is cloned.
* **One word or two:** `task web "Fix it."` gives the task to the machine `web`, `task "Fix it."` to a new one. A
  task of a single word is refused, as it is more likely a machine's name without a task.
* **When all is full**, the start [waits](#when-all-is-full) and begins by itself.
* **When a place refuses**, or a machine there does not start within ten minutes, the next one is tried. That
  happens only when it is certain that no machine is left there. After a lost answer Bcode looks for the machine first.
* **An idle machine of the project is used again** by `task "TASK"` and `open`, before a new one at the same place; see
  [below](#a-machine-again).
* A machine without a name is called after the project, such as `web-3`. **A name is used once** on all providers,
  unless you or your settings say where the machine goes.

### A machine again

```text
web-2 (boat, default) again: idle, everything pushed, 3 hours left
```

`task "TASK"` and `open` take a machine that is there already when all of this is certain. What cannot be told counts
as no:

* It was made from this computer for the same project and profile, and Bcode gave it its name. One that you named is
  only taken after `bcode machine reuse NAME`; `--never` keeps one from being taken. One that was given `--instructions`
  is not taken, nor one with a `--harness` or `--model` of its own unless the new task names the same, nor one with other `--claude` or
  `--sign-in` choices. When something may still be there that it should not have, it is not taken either.
* No agent works, asks or waits there, no session or terminal is open, and no `bcode machine run` goes on.
* No program runs there that an agent or you left running, such as a benchmark. A new machine remembers what runs on
  it, and anything else but Bcode and its agents counts. So does a program that the system started since.
* No checkout or worktree has uncommitted files, stashes, or commits that no remote has. When that is why one is left
  alone, you are told where that work is.
* It has what the work needs. When its time is too short, it gets more, if its provider can and the limits allow it.

Of several, one that is awake comes first. One that sleeps is woken when no other of that place will do, three at most
for a task. Machines that are off stay off. Two tasks never take the same one. The checkout goes to where the server
is; builds and other files that Git ignores stay.

One that got a [larger size](#more-memory-or-disk) for an earlier task gets the smaller one again first, when that is
what the place would now choose for the project, and costs no more. That takes a stop and a start.

`create` always makes a new machine, and so does `--new`. `reuse = false` in the settings or a profile turns this off.
`bcode machine place --why` tells why each machine would be taken or not.

### Rules

A **target** is a provider with bounds, and a **group** ranks targets or other groups:

```toml
[plugins.config."bcode.machines"]
target = "usual"              # a target or group, in place of `provider`; also in a profile

[plugins.config."bcode.machines".placement]
when_full = "queue"           # wait and begin by itself; or "ask", also about going past a limit, or "fail"
wait_hours = 24               # after that a start does not begin by itself any more

[plugins.config."bcode.machines".placement.groups.usual]
of = ["runners", "plan", "paid"]

[plugins.config."bcode.machines".placement.targets.runners]
provider = "github"
repositories = ["github.com/me/*"]   # work on others is refused
places = 20                   # for a provider that does not tell how many there are
keep_free = 5                 # for CI
start_within = 10             # minutes; then the next target is tried

[plugins.config."bcode.machines".placement.targets.plan]
provider = "boat"
size = ["default", "large"]   # these only; the usual one when it fits the need, else the cheapest
within_plan = true            # only while the plan pays for the whole time

[plugins.config."bcode.machines".placement.targets.paid]
provider = "boat"
limits = [
  { most = 20, unit = "USD", per = "month", urgent = 5 },   # the last 5 only with --urgent
  { most = 4, unit = "machines" },                          # at once
]

[plugins.config."bcode.machines".placement.projects."github.com/me/web"]
need = { processors = 4, memory_gb = 8 }
```

* **A group ranks its members by its `way`.** `"order"`, which holds without it, takes them as written. `"cheapest"`
  goes by what each would probably cost, and what does not tell its price comes last. `"shares"` gives each its part of
  the work over time:

  ```toml
  [plugins.config."bcode.machines".placement.groups.heavy]
  way = "shares"
  of = ["plan", "paid"]
  shares = { plan = 3, paid = 1 }   # three hours on plan for one on paid; as much for each without it
  counted_in = "hours"              # or money, such as "USD"
  over_days = 30                    # earlier starts do not count
  ```

  A member that is full passes its share on and does not catch up later. A group may stand in another one, of
  any `way`, and its members stay together there.

* **Limits** can also be of a group, and of everything as `placement.limits`. They are in `machines` at once, or in
  `hours` or money per `day`, `week` or `month`, in UTC. A limit counts the most that every machine can cost until
  its end, also what is only reserved. When that is not known, the target is left out. A `price` of the target, such as
  `{ hour = 0.05, at_most = 0.1, asleep = 0, unit = "USD" }`, tells it.
* **They hold for what this computer starts** and do not know other computers. Where a provider does not end its
  machines by itself, they are estimates, and `place --why` says so.
* **What you type wins:** a target or provider that you name for one start is used, and rules against it are warnings.
  With a group, the limits hold, and always when a start waited and begins in the background. They also hold for
  a `provider` or `target` in the settings, and for what an agent
  of Bcode types, as do `repositories` and `within_plan`. A plan of which nothing is known pays for nothing.
* **What a project's last tasks used helps to choose the size**, with the same profile. When at least three are known
  and none used more than half of the processors, memory and disk of a cheaper size, a new machine gets that one.
  When one of them ran short of memory, twice as much is wished for. What you ask for always holds, and a target
  with one `size` keeps it. `place --why` says when this changed something. Bcode learns it from the looks that it takes
  anyway, and only on this computer.
* **What providers tell is kept for a moment:** sizes and prices for an hour, what is left of a plan for a minute, and
  room for 20 seconds. When one is slow or fails, what it told last counts for ten more minutes, and the line says
  so. After that it is not known. Signing in and a change of your settings end that at once.
* **Going on counts too.** `extend`, `start`, and an agent that you `open` or give something to on a machine whose time
  is over, first reserve the new time. Other commands reserve ten minutes, and again while they run. When a limit
  forbids it, you get a warning and it goes on; an agent and the process in the background are refused.
* **Not yet:** `prepare` counts for limits but is never refused by them. It counts for the configured target too, when
  that is at the same provider.
* **When a command is interrupted** after it asked for a machine, the background goes on: it sets the machine up and
  gives the task, which is never sent twice. When that fails twice, the next command says what is missing, and `bcode
  machine queue start NAME` goes on in your terminal. `bcode machine queue cancel NAME` gives it up and deletes a machine
  that was made. What is reserved is given back once it is certain that no machine was made. Until then its name is
  taken, and the next start names it.
* **Some providers cannot tell whether a machine was made** when asking for one fails. Its name is then free again
  after ten minutes, when the provider lists no such machine. A start from the queue is tried once more at that time,
  and after that `bcode machine queue start NAME` tries it again, or `queue cancel NAME` drops its task. Limits count what
  may have been made until you looked and say `bcode machine queue release NAME`.
* **A machine that is deleted elsewhere** no longer counts once its provider lists all its machines without it, and
  counts again when it is listed again. Where a provider cannot list all, `queue release NAME` stops counting it
  in the same way.
* **Machines of another account** of a provider do not count while you are signed in to this one.
* **The control panel** keeps to these rules at every provider that the settings lead to. Another one that you choose
  there counts as typed.

### When all is full

A start waits when everything that it could use is full for now, and begins by itself later:

```text
$ bcode machine task "The tabs jump when a file is closed. Fix it."
runners: 15 of 20 places are taken (jobs of me), and 5 stay free
plan: the plan pays for 1.5 of 2 hours
web-3 waits, the first in the queue. It begins by itself. While this computer is off, or after it started and before
Bcode was used, nothing begins. See `bcode machine queue`, or give it up with `bcode machine queue cancel web-3`.
```

```text
bcode machine queue                  # what waits, for what, and when that is expected; also in `list`
bcode machine queue move web-3 --first
bcode machine queue start web-3      # now, also past a limit
bcode machine queue cancel web-3
```

* **Only what passes by itself is waited for:** a place, a new period of a limit, or a plan that is filled up again.
  Otherwise the command fails at once and says why.
* **`create` and `task` exit with 4 when they wait**, so that `create web && open web` does not go on. `--wait` waits
  in the terminal, as `open` always does, and ctrl+c gives the place in the queue up.
* **So `create --on a || create --on b` can make two machines:** the first one waits, which is no success, and still
  begins later. Use a [group](#rules) of both, or `when_full = "fail"`.
* **After a day, a start does not begin by itself any more**, whatever it waits for. `wait_hours` changes that. The next
  command, `queue` and `list` say so. `queue start` begins it or lets it wait for as long again, and `queue cancel` drops
  it.
* **Order:** work that [moves on](#machines-that-run-out-of-time), what you moved to the front, then `--urgent`, then
  as they came. One that cannot begin yet does not hold up the others. Once it has waited an hour for a place, though,
  it gets the next one there.
* **Bcode looks again** when one of your machines ends, a period or plan begins anew, or you change your settings.
  Providers are asked for a place only while something waits for one, after a minute and then less often, up to every
  15 minutes. `task` also takes a machine of the project that has become idle.
* **Each begins once**, also when this computer restarts or a process ends halfway.
* When a start needs something that the background does not have, such as a sign-in that only your terminal can read,
  it stays and says so. `queue start` goes on in your terminal.
* A command that is given settings of its own by `BCODE_CONFIG_TOML` does not wait in the background, which does
  not know them. It fails then, or waits with `--wait`.
* `queue --json` prints the versioned type `MachinesQueue`.

## Tasks

An agent can begin without you opening a terminal:

```text
bcode machine task "The tabs jump when a file is closed. Fix it."   # on a new machine; see above
bcode machine create fix-tabs --profile web --task "The tabs jump when a file is closed. Fix it."
bcode machine create fix-tabs --task-file task.md     # or - for standard input
bcode machine task fix-tabs "Now the same for panes"  # on a machine that runs, in a new session
                                                      # one that is starting is waited for
```

Both return once the agent has the task and print the command that shows it, such as
`bcode machine open fix-tabs --session ID`. The agent works on when this computer is off. When
Bcode's own agent cannot begin, for example because the machine has no model, the command fails with
the reason. It waits at most 15 seconds for that.

Say which agent that is for all machines, a provider or a profile, or with `--harness`, `--model` and
`--directory` for one machine or one task:

```toml
[plugins.config."bcode.machines".agent]
harness = "claude-code"   # an installed tool, or an instance set up in Bcode. "none" is Bcode's agent
model = "opus"            # as that agent names it, also claude-opus-5-6; its usual one otherwise
directory = "web"         # in the home directory, which is used otherwise

[plugins.config."bcode.machines".profiles.docs]
agent = { model = "sonnet" }
```

* Without a `harness`, Bcode's own agent works, with the model of the machine's Bcode configuration
  unless you name one. `provider` says which plugin has that model, where several do. A level that
  names another `harness` does not keep an earlier `model`.
* The tool is installed there and [signed in](#sign-ins) where that can be done without you; otherwise you are
  told the one command that is missing. On a new machine it may answer slowly at first, so
  Bcode tries for some minutes, but never gives a task twice. When a task cannot begin, the machine
  stays, and you are told how to give the task later, and whether an agent may have it already.
* The Bcode there must have `bcode session start`, which the release v0.0.1-alpha.1 has not. Without it
  nothing is sent, and you are told how to update it: `bcode machine setup NAME` replaces one that is too
  old, if it was installed from here and there is another to install, such as the build that `bcode` names
  in the [configuration](#configuration). The old server there goes on until `bcode server stop`.
* `bcode machine sessions` shows which sessions are `working`, which are at a usage limit and until when,
  and which `waits for you`. Open one to answer it.
* What the agent should do besides the task, such as how to hand in its work, belongs in your
  [instructions](#instructions).
* **What takes long?** `--timing` tells when each step began and ended, in seconds, such as `create 1.2–14.8`. It works
  with every command that makes or opens a machine. Steps that do not need each other overlap.

**Permissions.** An agent that may not do something without asking waits until you open the session.
Nothing is approved because nobody is there. The machine has the permissions of your `bcode.toml`, so
allow what is fine on such a machine in a file that only machines get, and have the rest refused
instead of asked:

```toml
# ~/machines/unattended.toml, named by `config` in a profile
[agent.build.permission]
refuse_instead_of_asking = true
external_directory = "allow"
command = { "*" = "allow", "git push *--force" = "deny", "git push *--force *" = "deny", "git push -f*" = "deny", "git push * -f*" = "deny" }
write = { "**" = "allow" }
edit = { "**" = "allow" }
```

This holds for Bcode's own agent and for the tools of a harness that Bcode knows; see
[permissions](../../docs/permissions.md). `refuse_instead_of_asking` allows nothing. It refuses at
once what would ask, such as a shell command that Bcode cannot analyze, and tells the agent why, so
it can write the command differently. The `plan` agent follows this setting of `build`. Questions of
the agent still wait for you. A harness also follows its own settings on the machine, and asks nothing
that they allow.

Two harnesses have limits here:

* **Codex:** the rules cannot read what it asks to approve, so all of that is refused, even what a rule
  allows.
* **Codex and Antigravity:** the agent learns the reason of a refusal only with its next message.

## Computers you already have

`add` takes whatever `ssh` does, such as a name from `~/.ssh/config`. Bcode is installed there when it
is missing and nothing else is changed: such a computer inherits nothing, and Claude Code keeps its
sign-in unless you pass `--claude`. An agent such as Codex is installed there only when you choose it for
that computer, with `--harness` or in `providers.ssh`. `open`, `run`, `shell` and `sessions` then work as on any machine.
`delete` only forgets the computer.

**Computers that your [BMUX](../bmux-machines-plugin/README.md) is connected to** are there without `add`, and the
same holds for them. The first `task` sets one up, and says so. Their list is that of BMUX, so `delete` refuses them.
`open` and `shell` need a BMUX that knows `bmux remote exec --terminal`, here and there. Where one is older, they say so.

Bcode never stops, resizes or deletes a computer that you already had, sets no time limit there, and uses it only
where you name it, also for tasks. It never counts as [idle](#machines-that-nobody-uses).

**What is put there** you find in these places, and `bcode machine clear` [takes it away](#take-it-away-again):

| Place | What |
| --- | --- |
| `~/.local/lib/bcode`, with a link in `~/.local/bin` | Bcode, unless the computer has one already |
| `~/.local/state/bcode` | the sessions of agents and what else that Bcode notes |
| `~/.config/bcode` | settings that you share with it. Under `machine`, the name for commits, credentials and sign-ins |
| `~/.gitconfig`, and the files of login shells such as `~/.profile` | one entry each that names a file in `~/.config/bcode/machine`, where something there is for them |
| `~/.claude/settings.json` and the like | sign-ins of other agents, where you share any |
| your home directory | the `files` and the targets of `credentials` that you set for it |

Such a computer inherits nothing, so it gets **no sign-ins** by itself. Only you know whether nobody else can get at it.
Say so, and it gets the [usual sign-ins](#sign-ins), by the rules that you have for all machines, and still nothing else
of yours:

```toml
[plugins.config."bcode.machines".providers.bmux]
private = ["desk"]
```

* The names are those in `bcode machine list`. When you rename a computer, change this too.
* A name stands for the computer that had it when Bcode first used it after you wrote this. When another one is called so
  later, such as a friend's that you paired as `desk`, you are asked whether that one is private too. Without a terminal,
  and until you say yes, it is not. BMUX knows a paired computer by its host key; one that a plugin of BMUX names
  without a key is known by its name alone. Over SSH a computer is known by where its name leads: the address, port,
  account and way there that `ssh -G` tells. So you are asked again when one of these changes,
  also by a `Match exec` in `~/.ssh/config`. Each that you say yes to stays private, so you are asked once for each.
* Before the first copy of each sign-in you are asked as usual. Claude Code keeps what it signs in with there by itself,
  unless you choose something for it, with `--claude` or in `providers.NAME`: a `/login`, also in the keychain of a Mac, or
  a token, an API key or an `apiKeyHelper` in its settings or the environment. When somebody signs in there later, what
  came from here goes with the next `setup` or `sync`.
* Once you take a name out, what came from here goes with the next `setup`, `sync` or task, and it gets no renewed
  credential.
* `inherit = false` or `claude = "none"` and the like hold here too. Computers that you `add` over SSH work in the same
  way, with `providers.ssh`.

If you reach **one computer both ways**, it is there twice, as `ssh/desk` and `bmux/desk`. Bcode refuses the bare name
then and tells both. It is still one computer: its sessions show under both, `--all` does things there twice, and each
way sends its own settings, of which the last ones count. Best use one of them. Computers that BMUX itself reaches over
SSH, which `bmux machine add` puts on the list that Bcode's SSH machines use, are only shown as SSH machines.

To share all of your setup with them after all, say so where it counts for them:

```toml
[plugins.config."bcode.machines".providers.ssh]
inherit = true
```

### Take it away again

```sh
bcode machine clear desk              # all that this computer put there, except sessions
bcode machine clear desk --sessions   # and the sessions that were started from here
```

The computer keeps a record in `~/.config/bcode/machine/put` of each thing that Bcode puts there: what, from which
computer, and what was there before. It is written before the thing itself and kept until that is gone, so whatever breaks
off can be cleared too. `clear` undoes that record and nothing else:

* **A file that was there before comes back**, also when you agreed to replace it. For that the record keeps a copy, which
  only you can read. A file that was the same as the one sent stays as it was. When you edited what Bcode put there
  and agreed to replace that with `sync`, your edited version comes back, with the one from before Bcode beside it.
* **What you changed there since stays.** The file from before is then put beside it, as `NAME.before-bcode`, or
  `NAME.before-bcode2` when there is one. From files such as `~/.gitconfig` and `~/.profile` only the lines of Bcode are
  taken.
* **A credential that is left is told.** When a file that you changed still has one from this computer in it, such as a
  `hosts.yml` of `gh` to which you added an account, `clear` names the file and does not say that all is gone. Take the
  credential out, or sign in with your own, and the same command looks again and closes the record.
* **Several computers** may use one. Each takes away only its own, and the last one Bcode itself. An agent has room for
  only one sign-in of a kind there, that of the computer that came last. When that one goes, the other puts its own there
  with its next `sync` or task.
* **It waits for nobody's work.** While any Bcode there is at work, or nobody can say whether it is, nothing is taken away.
* **When something fails**, such as an auth broker that does not answer, all else goes, and the credentials do so first. The
  record stays, and the same command goes on with the rest. It does so too when somebody put something there meanwhile.
* **Sessions stay** unless you pass `--sessions`, which asks first. It deletes those that a `task` from this computer started
  and those that their agents started. Do it before Bcode is gone from there: a later `clear` no longer knows them.
* **What stays in any case:** agents that were installed there, checkouts, sessions that you began in a terminal there,
  what else Bcode noted in `~/.local/state/bcode`, about 2 MB, and what your own `setup` scripts did. `clear`
  names the scripts and agents that it knows of.

**Set up by an earlier version?** There is no record of what it put there. `clear` says so, lists what probably came from
it, and asks for each whether to delete it. Your own `AGENTS.md`, of which earlier versions kept a copy, it offers to put
back. Without a terminal it changes none of that, nor with `--yes`.

`clear` refuses machines that Bcode made: `delete` ends those as a whole. For a computer that you added over SSH, `delete`
only takes it off the list, so `clear` it first.

## Profiles and layers

To start with more than Bcode, describe it. A *layer* is a script that leaves something useful on a
machine: tools, a checkout, a finished build. A *profile* is a kind of machine: its layers, and
options that differ from the general ones. What a layer does is up to you.

```toml
[plugins.config."bcode.machines"]
profile = "web"               # for `create` without --profile

[plugins.config."bcode.machines".layers.node]
run = "curl -fsSL https://example.com/install-node.sh | sh"

[plugins.config."bcode.machines".layers.web]
needs = ["node"]              # these come first
repository = "https://github.com/me/web"
run = "npm ci && npm run build"   # in the checkout, ~/web

[plugins.config."bcode.machines".layers.api]
needs = ["node"]
script = "~/machines/api.sh"  # a local file instead
architecture = "x86_64"       # only for a layer that works on no other processors, such as `aarch64` (or `arm64`)

[plugins.config."bcode.machines".profiles.web]
layers = ["web"]
size = "large"                # also provider, copy_of and hours

[plugins.config."bcode.machines".profiles.bare]
```

* `create` runs a profile's layers last, so they have your files and sign-ins. `--with LAYER` adds
  one for this machine.
* A layer with an `architecture` only gets machines with such processors. On any other it stops with a sentence that
  says so, before it does anything. Bcode itself is installed for the processors that a machine has.
* `apply` adds layers to any running machine, including a computer you `add`ed, which gets none
  otherwise.
* A layer with a `repository` clones it into the home directory, or updates the checkout there, and
  runs in it. Without `run` or `script` the checkout is all it adds. What it builds stays on the
  machine; private repositories need a GitHub sign-in or another credential.
* Any other layer runs in the home directory with `sh -e`, or with the interpreter its `#!` line names.
* Each layer is told as it begins, such as `layer web (2 of 3)`, and every two minutes while it runs.
* `rebuild_revision` selects a full Git commit SHA for a repository layer during `--again` or
  when `prepare` rebuilds it.
  Use it on a dedicated builder: it moves the clean tracking branch to that commit, refusing
  unpublished commits or pins outside the upstream history. It does not change the layer key
  or prevent a newly restored machine from fast-forwarding.
* `verify` runs with `sh -e` in the build directory after a layer runs, before marking it finished.
  It does not change the layer key. Ordinary skips omit it; `prepare` checks it
  before reusing a build on the builder.
* A machine notes the layers it has finished and skips them, until the layer or one it needs
  changes. On a new machine (`create`), a finished layer whose script or dependency key changed is
  kept without a foreground rebuild when its completion mark, kept paths, repository remote, and
  optional `verify` check confirm it is usable; its note stays outdated so `apply`, `apply --again`,
  and `prepare` still rebuild it. Repository checkouts with repository-local Git `include`/`includeIf`
  directives, worktree config, local `insteadOf` rewrites, multiple origins, or non-`origin` branch
  tracking are rejected conservatively without following local include paths (global `insteadOf`
  rewrites remain supported). Missing, broken, or unverified layers, or layers whose dependency
  was rebuilt, still run from the start. One that failed runs again from its beginning, so let it
  cope with what is already there.

## Prepared machines

With a file store, `prepare` publishes each layer independently. `create` automatically restores
compatible builds and runs the layers it still needs. For example, `create --profile web --with api`
can reuse `node` and `web` even if nobody has prepared `api`. A failed build of `api` does not
undo publication of `node`. When a script or dependency key changes before a new build is published,
`create` prefers exact-recipe builds and can otherwise restore a dependency- and ownership-compatible
earlier build for the same platform so new machines start immediately instead of rebuilding in the
foreground.

Bcode matches the system, processor, home directory and exact dependency builds, not just layer
names. It verifies each archive's SHA-256 checksum before unpacking it. If the store is unavailable
or an archive fails verification, the machine can run the affected layers itself. Restored checkouts
can fast-forward without rerunning finished layers.

### Publishing layers

Use a dedicated builder and a `file-store/v1` plugin that supports versioned reads and conditional
writes. The bundled [S3 store](../s3-store-plugin/README.md) works with services that provide strong
ETags and conditional `PUT`, such as Cloudflare R2:

```text
bcode s3-store login https://ACCOUNT.r2.cloudflarestorage.com/BUCKET
```

Say what each layer leaves. A layer with a `repository` keeps its checkout, with the builds in it,
without being told:

```toml
[plugins.config."bcode.machines".layers.node]
run = "curl -fsSL https://example.com/install-node.sh | sh"
keeps = [".node", "${NPM_CONFIG_CACHE:-$HOME/.npm}"]   # in the home directory, or absolute
later = [".npm/_cacache"]               # arrives when the machine is already in use
exclude = [".npm/_logs"]                # not worth keeping; may hold `*`
always = "command -v make >/dev/null || sudo apt-get install -y make"
```

* `always` is a short script for every machine, also one that has the layer already. Use it for what
  is outside the kept paths, such as system packages.
* `later` names directories within the kept ones that a machine can do without at first, such as
  caches and builds. Each of their entries appears as a whole, and never replaces one made there
  meanwhile. Until all are there, `~/.local/state/bcode/arriving` is locked: what needs them can
  wait with `flock -s`. Layers that have to run do so by themselves.
* Restoring a layer replaces what a new machine has at its kept paths. Nothing is restored on a
  computer you `add`ed. Machines get links that expire after two hours, not a key to the store.
* The machines need Linux with `bash`, `curl`, `flock`, `sha256sum`, `zstd` and GNU `tar`.
* To publish a layer and its dependencies, give each a `repository` or `keeps`. Give each path
  one owner: kept roots cannot overlap, and `later` directories must be disjoint and inside that
  layer's kept paths. Avoid symlinks in those paths. Pin each repository with `rebuild_revision`.
* For an external input such as a toolchain release, set `build_input` to a **non-secret** string.
  The script gets it as `BCODE_LAYER_INPUT`. Change it when the input changes; Bcode cannot
  tell that a download behind an unchanged URL has changed.

For the `web` example, use your own installer and repository, give `node` the `keeps` shown above
and set `rebuild_revision` in `layers.web` to the full SHA of a commit on its upstream branch.

```text
bcode machine prepare base --profile web --generation 41
bcode machine layers-report
bcode machine create trial --profile web
```

`prepare` creates `base` or starts it again, builds and publishes the layers, then stops it. A
machine that keeps nothing when stopped, such as a GitHub runner, is deleted instead. One that
sleeps when left alone needs neither a start nor a stop.

* Keep the builder between runs. Reuse needs a matching catalog entry **and** matching completion
  and build marks on disk. The builder runs `always` and checks `verify` on reuse. A miss runs
  the entire layer, even if an ordinary `apply` would skip it. `--again` does not disable reuse
  here. To refresh everything, use `--force-layers` with a new generation. A retry can reuse
  matching work already published in that same nonzero generation.
* Use increasing positive generation numbers for shared builds. Omitting `--generation` means
  zero for a local build, **not** a dry run: it still publishes to the selected store. A newer
  generation of the same layer on the same platform blocks an older numbered writer. On a
  concurrent update, inspect the report before retrying. Do not run two jobs on one builder.

**What is safe to publish.** Setup can send credentials for a build. Before each layer upload,
Bcode removes shared credentials and checks every sign-in that can be made on the machine.
An incomplete removal, failed check, unknown remote status or remaining sign-in stops publication.
Local-only accounts need no remote login check. Bcode does not send setup credentials during publication. This is not
a scan of file contents. Keep secrets out of checkouts, caches, logs and copied files, and never
put credentials in repository URLs. Some paths are refused outright; keeping `.cargo` requires
`exclude = [".cargo/credentials*"]`. After a build failure Bcode attempts sign-out and shutdown.
If either fails, check the builder at the provider and do not copy it until it is clean. A failed
command can still have published builds; inspect the catalog before deciding what to repeat.

**Rollback and retention.** To try the builds from before generation 42 on a new machine:

```text
bcode machine layers-report --before 42
bcode machine create previous --profile web --layers-before 42
```

Both cutoffs are exclusive and omit generation zero. The report is read-only JSON, not a restore
plan. It lists builds and potential retention candidates; it deletes nothing. `--before` filters
builds only. Retention always considers the whole catalog. It protects the latest three builds per layer
and platform and referenced dependencies, and lists only candidates older than seven days.

`--layers-before` skips machine copies and cannot be combined with `--copy-of`, `--snapshot`
or `--no-setup`. It limits the available builds, not the source code: current layer settings still
apply, missing layers can run and checkouts can fast-forward. It neither changes the catalog nor
rolls back existing machines.

### Boat setup and disk space

Boat advertises `setup-disk-probe` through `machine-offers/v1`. During a packed restore,
Bcode samples home filesystem usage every five seconds and reports the highest usage it
observed. Short spikes between samples can be missed. A deferred `later` download can continue while
the machine is in use. Bcode checks for available space and writes, flushes and reads
back a temporary file in `~/.local/state/bcode/runs` before handing off work.

Only probes repeat, up to eleven attempts with a ten-second timeout each and three minutes
of backoff per check. A server-managed command whose probe loses contact or finds disk
pressure during a deferred download follows its wait limit and can be cancelled. An
interactive sign-in can still help if the server cannot connect initially. Direct
commands, including sign-in fallback, patterns and `--all`, check each machine before
dispatch and report a failed check for that machine. With `--timeout`, the check counts
toward the command's time limit.

If the server's start reply is lost, the client looks for the original command ID on
the Boat before probing storage. It follows an existing command even when the disk
is full. If the client cannot verify the outcome, use the reported `runs read` or
`runs end` command before considering another start. A command last seen waiting
may have started since the server disconnected.

While the server might still start that ID, an interrupt, broken input or a closed
output reader asks both the server and machine to cancel. The machine keeps the
ID even if cancellation arrives first. The client retries a failed machine
cancellation once on a fresh connection, with a one-minute total limit. A second
interrupt stops waiting. If either answer is missing, check the ID before retrying.

A queued start interrupted before settings can resume automatically without restarting the download.

If the disk stays full after downloads finish, keep the machine. Inspect it with
`bcode machine shell NAME` and check `bcode machine queue` and `bcode machine sessions`.
Verify any interrupted sign-in before running `bcode machine setup NAME` for unfinished
settings. Use the reported `bcode machine apply NAME --with LAYER` for missing layers.
If setup succeeded and no queued start or session owns the task, retry the task by name
with `bcode machine task NAME "task"`. Older machines without a setup record still get
the disk probe.

### Copied

Where a provider can copy machines, `copy_of = "base"` in the profile starts new ones from a copy of
`base`. No store is needed, but some providers take minutes to copy a large disk. Keep one such
machine for each profile that is worth it, so that none carries the builds of another.

`create --copy-of NAME` gives the copy the profile of that machine, or none if it has none. Name another
with `--profile`. When this computer does not know it, as for a prepared machine, the usual profile counts.

## Machines that run out of time

Some machines are gone when their time is up, such as GitHub's runners. With a
[store](../s3-store-plugin/README.md), what is only on them is saved while they run: every ten minutes
when something changed, and twice shortly before the end.

* **Saved** are the Git checkouts in the home directory, up to three directories deep, with commits,
  branches and stashes that no remote has and with staged, changed and new files; and the sessions of
  Bcode, Claude Code and Codex. What Git ignores is not, nor is anything outside of checkouts.
  Checkouts in hidden, `target` or `node_modules` directories are not looked for, except for worktrees of those
  that are found. A worktree outside of the home directory is not saved, which is told when it has something.
  When the home
  directory is itself a checkout, new files in it are only saved once they are staged.
* **Work in progress moves on by itself.** When an agent is working or a session is open fifteen minutes
  before the end, Bcode chooses a place for the next machine and gets it ready, while the agent works
  on. Then the work moves there: agents are told to go on, and `open` shows the session there. A machine
  that nobody uses just ends.
* **The name moves with it.** `web` means the old machine until the new one has the work. Until then
  `list` shows the new one as “web, being prepared as web-m2”. Its provider goes on calling it `web-m2`.
* **Where it goes** is what you typed with `--on`, `--target`, `--provider`, `--size` and the like, else
  your rules decide again, also from free to paid. It always obeys your limits. When only the old
  machine is in the way at the best place, the new one takes over from it there.
* **When the new one is not ready** four minutes before the end, the work is saved and goes on later.
  It is before all else in the [queue](#when-all-is-full). When none can be made at all, or nobody knows whether
  one was, the old machine is used until its end, and its saved work waits. `bcode machine queue cancel web-m2` leaves the
  work where it is.
* **The new one is brought up to date first**, while the agents work on. When that fails, for example because a sign-in
  that it should not have cannot be taken back, nobody is interrupted before those four minutes. After ten failures,
  which take over an hour, the new machine is given up, and you are told why. When it cannot be deleted
  then, Bcode tries again, and `list` and the machine panel say that it is still there and why.
* **A new one that nobody needs is deleted**, unless you used it already: with a task, a session, an open terminal or
  work that is only there, it stays as a machine of its own. One that is off is started once to find that out. When
  that does not tell, it is off again and stays, and you are told how to delete it. When it is not needed but cannot be deleted, that is tried ten times, with a new look each time.
* **This computer moves it.** It has the sign-ins, so machines need no right to create others. A small
  process waits in the background for as long as there are such machines; Bcode and every
  `bcode machine` command start it when needed. When this computer was off at the end, it goes on as
  soon as Bcode runs again, within a day. The log is `machines/watch.log` in Bcode's state directory.
* **Otherwise** `bcode machine continue NAME` goes on whenever you like, on a new machine or, with
  `--as`, under another name. Saved work is kept for 30 days, or until `delete NAME`.

**What could not be saved** is told, as with files of another user that cannot be read. The rest of
such a checkout is saved. Bcode then does not delete the machine: agents work on until its time is up,
and the work moves on after that. `bcode machine list` names the checkouts, and so does the machine
that goes on.

Running programs do not move: an agent's turn is ended and it is asked to go on. A checkout whose
remote no longer has the commits it builds on cannot be put back; what was saved of it is then in
`~/unrestored`. The same goes for a home directory that is itself a checkout: it is never put back, as
that could overwrite files of the new machine.

The machine only gets links that store these two files and expire with it. The store holds your
unpublished work, so keep it private. `save_work = true` also saves the work of machines that keep
their disk, for `continue` to copy. Without it, that is done where a service may take back a machine that
does too little, such as Oracle's free ones, once there is a store. `save_work = false` turns all of this off, and
`auto_continue = false` leaves going on to you.

**Not every service ends its machines.**

* Where they fall asleep by themselves, the machine knows its end and falls asleep then, also when an agent still
  works. `open`, `shell` and `run` say so ten minutes before, in a terminal as a notification of that, and end with
  it. `bcode machine extend NAME --hours 2` goes on. An agent only begins once the machine knows its end.
* Where a service does not say that it ends them, the process in the background stops machines at their time, while
  this computer runs. One that would lose its work with that goes on, and you are told.

## Usage limits

When the usage limit of a subscription is reached, the agents that use it wait and [go on by
themselves](../../docs/managed-external-sessions.md#usage-limits) after the reset. A machine on which
nothing else happens does not have to run meanwhile:

* **It stops**, and is started again after the reset, for its usual number of hours. `bcode machine
  list` and `sessions` tell when. `bcode machine start NAME` starts it earlier, and one that you
  `stop` yourself stays off.
* **One that keeps nothing** when it is off runs on, unless you set `delete_for_limits = true`. Then
  its work is saved and it is deleted, if its work [moves on by
  itself](#machines-that-run-out-of-time). After the reset, a new machine under the same name goes
  on with it, or earlier with `bcode machine continue NAME`. What is not saved is lost: files that
  Git ignores, such as `.env`, and everything outside of checkouts.
* **Only when nobody uses it.** No agent there works or asks something, also none that another
  session began. No terminal is open there, not even a detached one of `tmux`, and no `bcode machine`
  command of this computer is connected. Anything else that runs there ends with the machine, such as
  a server or a long build.
* **Only when it is worth it.** The time of the reset is known for all sessions that wait, and the
  first is at least ten minutes away.
* **Only when nothing is lost by it.** A provider may say that stopping or starting loses something. Its
  machines run on, as nobody is there to be asked.
* **[Limits of a place](#rules)** do not count the time that it is off. As with `start`, they
  count it when it runs again, but never keep it from that, so more machines may run then than they allow.

When there is usage again before that, such as after another sign-in, do not wait:

```sh
bcode machine go-on --all                        # every agent that a limit stopped, on every machine
bcode machine go-on 'bm*' --text "Go on. The branch was renamed to web."
```

It tells for each machine how many agents go on, why others do not, and which of them went on without your
text. Agents that ended normally, and those whose wait somebody cancelled, are left alone. The agents of
one sign-in on a machine start 15 seconds apart. A machine that is off for the limit is started first, for
its usual number of hours, unless you stop it meanwhile. In the control panel it is `shift+u`, for the
selected machine or the marked ones. The machines need a Bcode that knows `bcode session go-on --all`; an
older one is reported. Going on before the reset can spend paid extra usage, if the account allows that.

`bcode machine status` shows until when such a machine is off, and `bcode machine wait` waits on.

The process in the background that moves work on does this too, so this computer has to run. It looks
at each running machine that it may stop every five minutes. When this computer was off at the
reset, the machine starts as soon as Bcode runs again, within a day. The computers you `add` are
never stopped. `stop_for_limits = false` leaves machines running.

## Machines that nobody uses

A machine that is on costs money, also when its agent finished long ago. One that nobody has used for 30
minutes stops, and its disk is kept. It starts again as soon as you use it: `open`, `run`, `copy`, `task`,
a task from the control panel and every other command that needs it on start it when you name it. `list`,
`status` and the control panel tell which machines are off for that. That takes seconds soon after it stopped, but a
provider may need minutes for one that was off for hours.

These count as use, and begin the 30 minutes again:

* an agent that works, waits for you or waits for a usage limit, and a session that changed
* an open terminal, also a detached one of `tmux`
* a command of this computer that is connected, such as `bcode machine copy`
* a command of `bcode machine run`, from any computer, for as long as it runs, also when its connection broke
* a program that keeps a quarter of a processor or more busy, such as a build
* anything that cannot be told, such as when Bcode there does not answer, or does not know what a session does

What only waits does not count, such as a server without requests, or an editor that is connected without
a terminal. For those, and for longer pauses:

```sh
bcode machine create web --stay-on               # this one stays on, until its hours are over
bcode machine extend web --hours 8 --stay-on     # one that runs; `--stay-on=false` takes it back
```

A command that never ends, such as a server that you began with `bcode machine run`, keeps its machine on until its
hours are over. `bcode machine status` shows that, and for how long. `command_minutes = 180` ends that after three hours:
the command goes on then, but does not count as use any more.

`idle_minutes = 60` in the [configuration](#configuration) or a profile changes the time, and `0` turns it
off. It works with every provider that can stop and start a machine without losing anything. Machines that
keep nothing when they are off, and those you `add`, are left alone, and those that sleep by themselves do
not need it. The process in the background does this too, so it happens only while this computer runs; without
it, a machine stops when its hours are over. Each time it starts on use, those begin again. Only the computer
that stopped a machine starts it on use, others say that it is stopped. One that you `stop` yourself stays
off until you `start` it. While it is still stopping, `start`, `run`, `open` and the others that name it wait and
then start it again, which can take some minutes. While another command here sets a machine up, `status` says so and
does not wait for it.

## More memory or disk

Begin with a small machine: a larger one costs more, and makes ordinary builds little faster. When memory or disk is
really the limit, Bcode notices, says so and offers a larger size:

```text
web	boat	running, working, seen 1m ago, 3 programs were killed for lack of memory, of which it has 8.2 GB;
`bcode machine answer boat/web size-up-3f9a21c0 --approve` gives it the size large, which costs at most 0.30 USD an hour
```

`list`, `status` and the control panel tell it, with the memory that the machine really has, which may be more than its
provider says. It counts as too little when

* programs were killed for lack of memory twice within the last day, some minutes apart; what was killed at one time,
  which may be one test that takes all there is, is only told
* over nine tenths of the memory were in use while everything there waited for memory for a tenth of the last five minutes
* less than 3 GB of the disk are free, and less than a tenth of it.

Files that Linux keeps in memory do not count, nor does memory that is only in use. The looks that are made anyway tell
this, every five minutes or when you ask for a `status`; nothing else runs on the machine for it.

The size is the cheapest with at least a fifth more than there really is of what is short, and no less of anything
else. **It costs nothing more without your word:**

| `size_up` | What happens |
| --- | --- |
| `"ask"`, without this setting | It gets the size by itself when that is known to cost no more. Otherwise you are asked. |
| `"automatic"` | Also by itself when it costs more, up to `size_up_memory_gb` and `size_up_hourly`, of which one has to be there. Beyond them, or when nobody knows the price, you are asked. |
| `"off"` | Nothing happens and nobody asks. It is still told what is short. |

You are also asked whenever the provider says that stopping or starting may lose something. The limits of the
[rules](#rules) hold for the new size too. The control panel shows the question at the machine. After a no, or when it
did not work, nobody asks again for a day.

**A yes is for what the question said:** this size, there, for that price. Each question has a name of its own, and an
answer to an older one does nothing. When the price or the place is another one before the change begins, nothing is done
and you are asked again. A yes for a machine that is off is kept, and it gets the size when it starts next.

By hand it is one command for every provider:

```sh
bcode machine size web               # the size, what it really has, and which others it can have at what cost
bcode machine size web large         # up or down; `--now` does not wait for its agents
bcode machine start web --size large # one that is off
bcode machine task web "Run all tests." --size large   # first the size, then the task; the same with `open`
```

Without a terminal, a size that may cost more or that moves the work needs `--yes`. What an agent on this computer types
asks you first then, also with `--yes`. It cannot approve that either.

This is what happens then:

1. Agents that work are told that the machine stops soon, and to bring what they do to a point from which it can go on.
   It stops once none works and nobody has it open, after 15 minutes at the latest. When all that work only wait for
   somebody's answer, it stops after two minutes, and they ask again afterwards. Right before that it is looked at
   again: one that somebody has open stays on, and you are asked, unless you agreed already. Then its terminals end too.
   Only your own word counts for that: what an agent types closes no terminal, also with `--now`.
2. Work is saved, where that is set up, and what the agents still run is written down.
3. The machine stops, and starts with the new size and its old disk, for the time that it had left.
4. The agents go on in the same sessions. One message tells each what changed and which of its commands were cut off.

Each step is written down before it is done, so that another process goes on from there when this computer was off.
**When a step fails, the machine starts with the size that it had**, and you and its agents are told why. When even
that fails, it is tried again for a day, and the disk is there. `list`, `status` and the panel say so until it runs or you
`stop` it, and its agents hear of it once you start it. Agents that cannot be told at once are told later.

Where the provider cannot change a machine, as with E2B, the work [moves on](#machines-that-run-out-of-time) to a new,
larger one with the same provider, which gets ready meanwhile. That needs a store, and what Git ignores does not move, so
you are always asked. Until the new one is ready the old one is like any other: it stops when nobody uses it, and its work is
saved before it ends. Its agents are told only once the new one is right for the work. When that fails, `list`, `status`
and the panel say why, and after ten times the new one is deleted. It stays when somebody used it, or when it does not
answer, so that nobody can tell: then you are told how to delete it, and where its provider sets no end, it costs money
until you do.
The old machine is deleted once the new one has everything. The computers you `add` keep their size.

## Configuration

Everything is optional, and comes from your own configuration only: a repository's `bcode.toml` could
otherwise run things where you are signed in.

```toml
[plugins.config."bcode.machines"]
provider = "boat"     # for new machines; otherwise one is chosen, see above
need = { processors = 4, memory_gb = 8 }   # what work needs, by which a size is chosen
copy_of = "base"      # default for `create`; skipped with `--plain`, once it is gone, or for another provider
size = "default"      # the provider's name
project = "me/work"   # the provider's name for what it is part of, such as a GitHub repository
hours = 2             # until a machine stops by itself
store = "s3"          # for prepared machines; needed only when several are ready. "none" uses none
bcode = "/home/me/bcode-linux"   # for machines without Bcode, instead of the release
inherit = true        # start with your setup; computers you `add` do not
config = ["~/machines/bcode.toml"]    # merged over your Bcode configuration
instructions = ["~/machines/instructions.md"]   # what every agent there is told; see above
agent = { harness = "claude-code", model = "opus", directory = "web" }   # works on tasks; see above
files = [".claude/CLAUDE.md"]    # more files, copied from your home directory
git = { name = "Me", email = "me@example.com" }   # instead of your own
git_author = true     # or `false` for none; `true` also requires both to be known
github = "machine"    # or "host", "broker" or "none"; see above
claude = "subscription"   # or "broker" or "none"; see below
sign_ins = { "*" = { ways = ["relay", "token", "copy"], copy_to = ["private"] } }   # see above
setup = "/home/me/machine-setup.sh"   # local script, run on each new machine
save_work = true      # or `false`; by default for machines that can go for good
reuse = true          # a task may use an idle machine of its project again; see above
auto_continue = true  # work in progress there moves on to a new machine by itself
stop_for_limits = true   # off while every agent there waits for a usage limit; see above
command_minutes = 0   # a command there counts as use for so long; 0 for as long as it runs; see above
idle_minutes = 30     # without use, then it stops until you use it again; 0 for never; see above
size_up = "ask"       # or "automatic" or "off": a larger size when memory or disk is short; see above
size_up_memory_gb = 32   # with "automatic": no more memory than this without a question
size_up_hourly = 0.5  # the same for what an hour costs, in the unit of the provider
run = { unreachable = "wait", changed = "ask" }   # for `run --from-here`; see above
delete_for_limits = false   # the same for machines that keep nothing: `true` saves and deletes them

[plugins.config."bcode.machines".broker]
url = "https://broker.example"
owner_device = "/home/me/.config/bcode/auth-broker-owner.json"
claude = "anthropic"  # broker credential for Claude Code
codex = "chatgpt"     # broker credential for Codex
github = "github"     # broker credential for Git on github.com
credentials = { other = "name" }   # for other sign-ins, by their names in `bcode accounts`
daily_tokens = 5000000  # each machine's limit per UTC day, without cached input
```

`private` belongs only into `providers.NAME` and lists the computers there that nobody but you can get at, which get your
sign-ins then; see [above](#computers-you-already-have).

All but `provider`, `target`, `placement` and `store` can also be set in `providers.NAME`, and all but
`placement` and `store` in `profiles.NAME`. The general `size` and `project` belong to the general `provider`: they do not count
when a profile or `--provider` names another one, or names one while there is no general one.
The `size` and `project` of a profile belong to its provider in the same way.

A setting that this Bcode does not know is refused, because it may be a typing mistake; a newer Bcode may
have it. Commands that use no settings, such as `list`, `status`, `stop` and `claude-token`, say so and go on.

The broker that [`bcode broker up`](../broker-plugin/README.md) sets up is used without any settings
here: `create` and `setup` let a machine use what the broker is signed in to and the machine uses.
The settings above are for a broker that you run in another way, and come before it. A computer
that you already had gets only what is set for it, as with everything else.

With a [broker](../auth-broker-plugin/README.md), `create` gives each machine its own identity and
connects Claude Code, Codex and Git to it, so there is nothing to sign in to. The machine holds no
lasting credential. The broker lists it under its provider's identifier, as in
`list --json`. `delete` ends its access first. `setup` repeats all of this with a new identity, for
example after a failure. A machine that uses nothing of the broker any more, as after
`setup NAME --sign-in '*=none'`, loses its access and its identity.

## Claude Code on your subscription

A Claude subscription cannot go through the broker. Save a token for it once instead:

```text
bcode machine claude-token
```

This runs `claude setup-token`, which signs in with your browser and prints a token. Paste it when
asked, and it is saved for you in `claude-token` in Bcode's configuration directory. A token piped in
is saved without running `claude`. From then on `create` and `setup` put it
in Claude Code's settings on each machine, and Claude Code is signed in there, in Bcode and outside
it. The token lasts a year and any number of machines can use it at once.

You are told whether the token can be used now, or until when its account is used up. When machines have an
older one, you are asked whether they get the new one; `--yes` gives it to them without a question.

* Without a choice, a saved token comes before the broker's `claude` credential. Codex and Git still
  use the broker. `claude` in the configuration, or `--claude` for one machine, decides otherwise.
* The machine holds the token itself, so every agent and program there can read it and use your
  plan. Deleting the machine does not end the token.
* `bcode machine credentials` shows which machines have it, and with `--check` whether it can be used now.
  `credentials give claude` gives the saved one to machines with an older one, `credentials replace claude`
  makes another one and ends the old one, and `credentials revoke claude` leads you through ending it. See
  [Credentials of machines](../../docs/machine-credentials.md).
* `claude-token --forget` deletes the saved copy only: the token stays valid, and machines keep it.
  Repeat `setup` with `--claude none` to take it off a machine.

### API credit at the limit

A machine with your subscription also gets access to the API credit of your
[broker](../auth-broker-plugin/README.md), when that has a `claude` credential. Agents there then
[go on with it](../../docs/managed-external-sessions.md#going-on-with-another-sign-in) when the subscription is at its
limit, and go back after the reset. The key stays with the broker. `bcode accounts` shows this access as
`claude-credit`, and `bcode machine status` which sign-in the agents use.

```sh
bcode machine setup NAME --sign-in claude=subscription             # only the subscription
bcode machine setup NAME --sign-in claude=api-credit               # only API credit
bcode machine setup NAME --sign-in claude=subscription,api-credit  # both, the subscription first
```

### Several subscriptions

Subscriptions that you [keep in Bcode](../../docs/managed-external-sessions.md#going-on-with-another-sign-in) beside
Claude Code's own are sign-ins like others: `bcode accounts` shows each as `bcode-NAME`, private machines on which
Claude Code works get a copy once you allowed it, and the [rules](#sign-ins) hold for them, such as
`--sign-in bcode-work=none`. Agents there use them in the order that `[harness.sign_ins]` in your settings gives. API
keys that you keep are never copied this way: use a broker for those.

### Changing it on a machine

To change it on a machine without setting it up again, run the command there, also with `--session ID`:

```sh
bcode machine run NAME -- bcode harness sign-ins --use api-credit   # "auto" takes it back
bcode machine run NAME -- bcode harness sign-ins --at-limit wait    # never go on with another one there
```

For all machines, put `at_limit = "wait"` below `[harness.sign_ins]` in your settings, or
`sign_ins.claude-credit.ways = []` below `[plugins.config."bcode.machines"]`, so that they get no access at all.

## Adding a service

Serve `machine-provider/v1` from a plugin, here or in a repository of your own, and beside it the optional
interfaces for what the service can do. Naming, waiting, setup and the commands stay here.
[Providers of machines](../../docs/machine-providers.md) explains the contract, with a small example and
tests to run against yours.

To keep prepared layers elsewhere, serve `file-store/v1` (`file-store.bpdl` beside it). It needs to
hand out links that work without its credentials.
