# Providers of machines

[`bcode machine`](../plugins/machines-plugin/README.md) and other clients know no service by name. A
plugin serves the interfaces below and declares what it can do; everything shown and offered comes from
that. This page is for authors of such a plugin, in this repository or outside of it, and lists what the
bundled ones do.

## The contract

`packages/machines/models/bpdl/machine-provider.bpdl` has all of it, with what each operation must do.
`bcode_machine_models` holds the types and traits.

| Interface | What for |
| --- | --- |
| `machine-provider/v1` | Required. Describe, list, get, create, extend, start, stop, delete, and how to run a command there. |
| `machine-offers/v1` | What can be done, with limits and reasons; sizes and places to choose from; actions of its own. |
| `machine-account/v1` | Check that everything works, sign in and out. |
| `machine-sign-in/v1` | Whether a sign-in is all that is missing. |
| `machine-allowances/v1` | What is left to use, and how fast it goes. |
| `machine-sleep/v1` | Which machines sleep: they are kept, cost little, and wake when they are used. |
| `machine-care/v1` | Rename, bring back, usage, logs, and how long stopped machines are kept. |
| `machine-snapshots/v1` | Copies of disks that are kept apart from their machines. |
| `machine-actions/v1` | Runs the actions that it declared. |
| `machine-sizes/v1` | What sizes have and cost, and what happens to a machine at its end. |
| `machine-room/v1` | Whether another machine can run now, and what else takes the places. |
| `machine-attempts/v1` | Create a machine at most once, and say for certain when none was made. |
| `machine-kind/v1` | Whether machines are private and kept, and what speaks against credentials there. |
| `machine-notices/v1` | What to know before a machine is made, such as which secrets of the account it gets. |
| `machine-looks/v1` | Whether a machine may be looked at when nobody asked for it. |
| `machine-identity/v1` | Which computer a machine is, where its identifier is made of a name that another one may get. |
| `machine-sign-in-page/v1` | The page that a sign-in leads to, so that its address is there where no browser opens. |
| `machine-projects/v1` | The projects that the service itself puts on a machine, with their directories, so that nobody clones them again. |
| `machine-spending-limit/v1` | A limit at the service itself, which stops what would cost money: a question that leads the user to it, and a look whether it is set. |
| `machine-start/v1` | Start a machine of which the user may have to know something first, such as that it might cost money. |
| `machine-resize/v1` | The sizes that one machine can be started with instead of its own, and a start with one of them. Its disk stays. |
| `machine-reclaim/v1` | The service may take back machines that do too little. |
| `machine-entries/v1` | Several providers in one plugin. |

`machine-sizes/v1`, `machine-room/v1` and `machine-attempts/v1` are for
[choosing where a machine runs](machine-placement.md).

Beside these, `machine-credential/v1` in `machine-credentials.bpdl` is for the plugin that owns a service
whose [credentials](machine-credentials.md) machines get. It describes the kind, says how one is made,
checks one, and ends one: confirmed, only accepted, or by the user on a page. It is given a secret as the
path of a private file, and must not show it, log it or pass it as an argument. What a machine does with
the credential is up to `bcode machine`, which places `github` and `claude`.

A plugin names those that it serves in its manifest. A plugin with only the first works: `create`,
`start`, `stop`, `extend` and copies are then as the flags of `describe` say, and nothing else is offered.

### Declaring

`declare` returns, for each ability by name:

* `missing`: why it cannot be done, as a sentence for the user, such as "the time is set when the machine is
  created". Leave it out when it can be done.
* `limit`: what to know about it, such as "a stopped machine is kept for at least 14 days".
* `longest_seconds`: the longest time that it can set. More is refused before the plugin is asked.
* `loses`: what it may lose for good. The user is then asked first, with `--yes` to skip it. That holds for
  every ability that changes something. What only tells something (`check`, `usage`, `logs`, `kept`) loses
  nothing, so it must not have one.

A provider of computers that the user already has says `existing` in `describe` and can start its declarations with
`existing_offers`. Bcode keeps a record on such a computer of what it puts there, which `bcode machine clear` undoes. The
plugin does nothing for that. Two abilities are only told when they are missing, so a plugin that leaves them out has them:

* `add`: computers are added and taken off the list here. Where the list is somebody else's, say so in `missing`:
  `create` and `delete` of a computer that is there are refused then, and `bcode machine add` does not offer the provider.
* `terminal`: a command there gets a terminal when `reach` is asked for one. `open` and `shell` need that, and are
  refused with the reason before anything is done.

`declare` is asked with every command, so it must not ask the service. An interface may serve abilities that
are `missing`: refuse those with an error.

When `declare` fails, it is asked again. Until it answers, no ability is used, because nobody knows what
would be lost. Listing and reaching machines goes on. So does ending them, as they cost money: deleting
always asks, and stopping then asks too and says that the losses are not known.

Some things are told by serving their interface alone and have no ability: `machine-allowances/v1`,
`machine-sign-in/v1`, `machine-sleep/v1`, `machine-sizes/v1`, `machine-room/v1`, `machine-attempts/v1`,
`machine-notices/v1`, `machine-looks/v1`, `machine-identity/v1`, `machine-projects/v1`, `machine-sign-in-page/v1`,
`machine-spending-limit/v1`, `machine-start/v1`, `machine-resize/v1` and `machine-reclaim/v1`.
Where the service does not tell something, leave it out rather than guess: what is absent is not known.

`loses` holds for every machine and is declared without asking the service. A provider that only finds out at a start
that the user has to know something serves `machine-start/v1`: it answers with `ask` and starts nothing. `bcode machine`
then asks in a terminal, with no as the default, and otherwise names `bcode machine start NAME --yes`. After that it asks
again with `agreed`. `start` of `machine-provider/v1` is for older versions of Bcode, and has to refuse such a start.

A provider whose service may take a machine back because it does too little serves `machine-reclaim/v1`, and says so
in the `limit` of `create` too. `bcode machine` then saves the work of its machines by itself, when there is a store.
`may_end_early` of a size is for places that go at any time, such as spot capacity: a machine is not made there when
its work could not move on.

A provider that reaches its machines over SSH can use the crate `bcode_machine_ssh` for the command of `reach`, a key
that is only for its machines, and host keys that are known before the first connection.

A provider that can `sign-in` should serve `machine-sign-in/v1`. When `describe` has a problem and `state`
then says `missing`, a command that needs the provider signs in first, where there is a terminal, and goes
on. Say it only for a problem that `sign-in` solves, not for a missing program or an unreachable service.

What only this service has is an **action**: an identifier, a title, its parameters, whether it is done to
one machine, and what it `loses` if anything. Clients show it, check the parameters, ask where something is
lost, and pass it on without knowing what it is. An action that turns a machine on returns only when `get`
no longer says `stopped`, and fails when that takes too long. Clients look once afterwards, to give the
machine its time limit and what else `start` gives one.

Clients use `Offered` of `bcode_machine_models`, which joins the description and the declarations:
`missing(ability)` is the reason to show, and `check(ability, seconds)` applies the limits.

### Kind

`machine-kind/v1` tells what the user's rules for credentials go by, since clients know no provider by name:

* `private`: nobody but the user can get at what is on the machines, apart from the service itself. Say `false` when
  others can run code there or share the access.
  Say `false` as well when you cannot know. The user then names the private ones in `private` of the provider's settings.
* `kept`: what is on them outlives a stop.
* `against_credentials`: the terms or the nature of the service speak against any credential there, also one that was
  made for machines alone. `why` is one sentence for the user, and `link` the page that says so. The user's
  credentials then stay away, unless a rule names this place. Leave it out when nothing is known to speak against
  them: a mere advice to be careful is no reason.

`kind` is asked of a provider. A plugin that is several providers answers for the one that the question is for, so
one place can have a concern and another none. It must not ask the service. When it fails, no credential goes there. A
provider that does not serve it counts as neither private nor kept.

### Versions

An interface never changes once it is published, not even by an optional field: each call carries the
identity of the whole interface, and a plugin built with another one refuses it. What comes later gets a new
interface, or a new version beside the old one. So a plugin that was built earlier goes on working and
offers less. Names of abilities that a client does not know are ignored.

### Several providers in one plugin

A plugin for a protocol that several services speak serves `machine-entries/v1`. `entries` names them with the
interfaces of each, and `ask` passes one question on to one of them, with the bytes as they would arrive without it.
Clients show each entry as a provider: `describe` gives its name, and nothing else differs. The plugin's manifest names
`machine-entries/v1`, and `machine-provider/v1` only when the plugin itself is a provider for clients that
do not know entries. A client without them shows nothing of the plugin. An error of `ask` must keep the code of the
operation, such as `machine_not_found`.

### Attempts

After a lost answer nobody knows whether there is a machine that costs money. `create-once` gives each request
a name that the service keeps with the machine, such as a label, and `find-attempt` looks for that. It has at most
32 small letters and digits, as labels and names of many services take no more.

* Refuse only what is certain. When the service says no, no machine was made. When the connection breaks, the
  service fails, or the answer is not understood, return an error: Bcode then looks for the machine.
* Ask the service once, and stop asking at `create_before`.
* "Not found" is certain only after `create_before` and a margin, because a request may still be on its way, and
  another process may be about to send it. `AttemptResult::not_found` has that rule with five minutes. A service
  that shows new machines later needs a longer margin.
* Look where the machine was made. When you need the `project` for that and it is missing, refuse in `create-once`
  and return an error in `find-attempt`, never `none`.
* A machine that exists is `made`, even when it could not get its name.
* A machine that was deleted is `none`, and never made again.

### Rules

* Only show and change machines that were created through the plugin, never others of the account.
* Create machines without the account's own secrets. Where the service gives them all the same, name them in
  `before-create` of `machine-notices/v1`: Bcode shows its lines before each machine, and goes on.
* Bcode looks at machines that run every few minutes, to stop those that nobody uses. Where a connection counts
  as use and that may cost what you cannot answer for, say so in `may-look` of `machine-looks/v1`. The machine is
  then left alone until the user names it, and is not stopped for being unused either.
* Where the service can stop costs by itself, serve `machine-spending-limit/v1`. Bcode puts its question after
  `login` and before a `create` in a terminal, with yes as the usual answer. It never blocks either, and
  `providers --check` shows what `state` tells. After the user did what the steps say, `check` looks whether it is set,
  and says what is wrong when it is not. Where the service does not tell, say `unknown`: the user is asked then. Do
  not call set what only they said, remember each answer, and never change a limit that exists.
* A page that the user has to open may be needed on another computer. Tell the page of a sign-in in
  `machine-sign-in-page/v1`. Bcode always prints the address on a line of its own, and opens a browser only where the
  user sees one. `show_web_page` of `bcode_desktop_open` does both, for any command.
* Serve `machine-resize/v1` only where the service gives a machine that is off another size and keeps its disk. Tell
  smaller sizes only where it makes a machine smaller too, and in `why` what limits it, such as a disk that only
  grows. The names are those of `machine-sizes/v1`, which tells what they have and cost. Bcode decides when and
  whether; where the interface is not served, it moves the work to a new machine.
* Return promptly. A machine may be `starting`; it is asked for with `get` until it is ready.
* A service that puts a project on its machines tells that in `machine-projects/v1`. Bcode links to it from the home
  directory, where layers, tasks and saved work look for projects. When nothing is there after all, it is cloned.
  List only checkouts that are finished, and no address with a password or token in it.
* `stopped` means that `start` works. While that is not so yet, the machine is `stopping`, for which Bcode waits. Where
  the service cannot tell the two apart, `start` waits itself.
* A machine that sleeps is `stopped` in `machine-provider/v1`, and `asleep` of `machine-sleep/v1` names it. No
  operation that reads may wake it. Clients reach it only for a command that names it.
* An identifier is for good: work, access and settings are noted under it. Make it of what stays when the machine gets
  another name, and no part of it for people to read. A name is only what is shown and typed. It may hold `/`, as
  only the first one parts the provider from the name: `bmux/desk/web` is `desk/web` at `bmux`. So a provider can later
  name a machine that is reached through another one, and nothing that is stored changes. Clients never conclude from a
  name or an identifier how a machine is reached; that is up to `reach`.
* `get` fails with `machine_not_found` for one that is gone. Deleting what is gone succeeds.
  Where another key of the account could have made the machine without this one seeing it, nobody knows whether it is
  gone: then deleting fails with `machine_not_found` too, and says what is known. Its tests set `may_be_hidden`.
* A provider that cannot end a machine at a time leaves `stops_at` out, and says so in the `limit` of
  `create`, with what ends the costs instead. `bcode machine create` shows that text for such a machine.
* Put no secret in the arguments that `reach` returns: every user of the computer can see them while the
  command runs. Have the program read it from a file or from its environment.
* Leave secrets to the service's own program: `sign-in` names a local program that has the user's terminal,
  or reads a token from its standard input.

## A small example

[`tests/example.rs`](../packages/machines/contract-tests/tests/example.rs) is a whole plugin with its
[manifest](../packages/machines/contract-tests/tests/example/bcode-plugin.toml). Its declarations are:

```rust
impl offers::v1::MachineOffers for Shelf {
    async fn declare(&self, _cx: &Call) -> Result<Offers> {
        // …
        let create = MachineAbility {
            limit: Some("a machine goes back on the shelf after a day".to_owned()),
            longest_seconds: Some(24 * 3600),
            ..able.clone()
        };
        let extend = MachineAbility {
            missing: Some("the time is set when the machine is taken".to_owned()),
            ..able
        };
        // …
    }
}
```

`bcode machine providers shelf` then shows both, and `create --hours 30` is refused with the first.

Test a plugin with `bcode_machine_contract_tests::check`, as the example does and as all bundled ones do. It
needs a stand-in for the service, goes through what the plugin declares, and fails when something that is
offered does not work or something that is not offered does.

With `machine-attempts/v1`, also call `check_lost`, once with a stand-in that makes the machine and loses the
answer, and once with one that never gets the request. With `machine-entries/v1`, call `check_entries` for the
plugin and `check` for each entry.

## What the bundled providers do

"No" means that `bcode machine` says why, in the words of the provider. The names are those of the
abilities, or of the commands of `bcode machine`.

| What a user needs | Before | boat | codespaces | github | ssh | bmux | sprites | oracle | minitap, e2b |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Sign in: `login` | with the service's tool | added | added | added | No: `ssh` uses your keys | No: `bmux connect --pair` adds a computer | added, with a token that makes a narrower one | added, in the browser, or by allowing the sign-in that `oci` has | added, with a key |
| Sign out: `logout` | with the service's tool | added | No: other work uses the sign-in of `gh` too | No: other work uses the sign-in of `gh` too | No: there is none | No: `bmux remote forget` forgets one | added | No: it is the sign-in of `oci` | added |
| Whether it works: `providers --check` | – | added | added | added, with each repository's workflow | added, asks every computer | added, asks every computer | added | added, with whether it is known what is free | added |
| Create, with a size | present | present, sizes now listed | added, with what GitHub offers for the repository | present, sizes now listed | `add` instead | No: the list is that of bmux | present, sizes listed | added, sizes listed | present, a size is a template |
| Another size, with the same disk: `size` | an action of boat | present, up and down | added, with what GitHub offers for the codespace. No for one of its blank template | No: a runner is made anew | No: the computer is what it is | No: it is not Bcode's | added, up and down. Its programs end | added, up and down on ARM | No: processors and memory belong to the template |
| Create in a place: `--place` | as `--project` | No: the service has one | as `--project`, else the repository of the checkout, else GitHub's blank template | present, repositories now listed | – | – | No: the service has one | No: the home region, where it is free | No: the service has one |
| State, and why it stopped | the state | the reason added | added | present | present | present, with why one cannot be used | present, with lost memory | present | present, the reason at minitap |
| Name: `rename` | – | added | added | No: set when it is created | added | added, for paired ones | No: the service takes a name once | added | added; e2b: No, only when it is created |
| Time left: `list`, `status` | present | present | No: it is counted from the last use. The state says how. | present | no limit | no limit | No: looking would wake it | no limit | present |
| Hours or money left, and the rate: `status` | present | present | added, as core-hours | No: GitHub does not tell | no limit | no limit | No: Fly.io does not tell | No: `providers` tells what is free | the credits of minitap; e2b does not tell |
| Used by one machine: `usage` | – | added | No: counted for the account | No: counted for the account | No: nobody counts | No: nobody counts | added, with an estimate of the money | No: Oracle tells it late | added; e2b: No, it does not tell |
| A limit at the service: `limit`, `login`, `create`, `providers --check` | – | No | added, as a question and an action. What only you can see is told as what you said | No | No | No | No | No: a budget there only sends mails. Oracle charges no account that was never upgraded to a paid one, and Bcode does not look at that | No: you set it at the service. Minitap is prepaid and has a monthly maximum for buying credits, 50 EUR at first; E2B can have a monthly limit for each project |
| Extend | present | present, 30 days at once | No: set when it is created, 4 hours without use at most | No: set when it is created, 6 hours at most | – | – | present: for how long agents keep it awake | No: there is no time limit | present, and by itself while an agent works when `renew_hours` is set; e2b: 1 hour at once without its Pro plan |
| Stop and start | present | present | added, and GitHub stops it when it is not used | No: a runner keeps nothing | No: it is yours | No: it is not Bcode's | stops when asked, starts by itself | present | present, pauses with the memory |
| Asleep, apart from off: `list`, `status` | – | No: a machine is on or off | No: a machine is on or off | No | No | No | added | No: a machine is on or off | No: a machine is on or paused |
| Bring back: `recover` | – | added | No: stop it and start it | No: create another | No: it is yours | No: it is not Bcode's | No: nothing to bring back | added | e2b: added, from the disk alone; minitap: No, create another |
| How long a disk is kept: `list`, `status` | – | added, 14 days at least | added, 7 days unless `keep_days` says otherwise | No: a runner keeps nothing | for ever | for ever | for ever | until you delete it, unless Oracle takes it back | minitap: added, 30 days; e2b: for ever |
| Keep it longer | – | `start` it, or `snapshot save` | `start` it | `continue` its work | – | – | – | – | `start` it |
| Copy a machine: `create --copy-of` | present | present | No | No | No | No | added, in the size of its source | No: a copy needs more disk than is free | No: make a template |
| Snapshots: `snapshot`, `create --snapshot` | – | added | No | No | No | No | No: a copy does it | No: few are free | No: make a template |
| Commands, a shell: `run`, `shell`, `open` | present | present | added | present | present | present; `shell` and `open` with a bmux that gives commands a terminal, here and there | present | present | present, through the service |
| Copy files: `copy` | – | added | added | added | added | added | added | added | added |
| Logs: `logs` | – | added, commands of 24 hours | added, how it was made | added, the run's steps and log | No: `run` shows its own | No: `run` shows its own | No: `run` shows its own | No: Oracle keeps none | No: the service keeps none |
| Delete | present | present | added | present | takes it off the list | No: the list is that of bmux | present | present | present |

For the choice of a place:

| Interface | boat | codespaces | github | ssh | sprites | oracle | minitap, e2b |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `machine-sizes/v1` | Processors, memory, disk and price of the sizes that the plan has. The price is boat's own answer. A machine stops at its end. | Processors, memory and disk as GitHub tells them for the repository, and its list prices of December 2026. Nothing about its end, as GitHub ends none at a time. Only for that repository, as GitHub's terms say. | The usual runners, which are larger in a public repository, and free there. Elsewhere the price is not known. A machine stops at its end. | No | Processors, memory, disk, and the list prices of processors, memory and disk. The most for an hour has a guess for writing to the disk. A machine sleeps at its end. | Processors, memory and disk, on ARM. Free, or with `paid` the list price where nothing free is left. Nothing happens at its end. | Processors, memory and disk of the templates that the settings know. Prices from the list of minitap; those of e2b are in the plugin. A machine stops at its end; with `renew_hours`, where it may go on, no end is promised. |
| `machine-room/v1` | Running machines of the account and the most there can be, complete | Running codespaces of the account, complete, without the most there can be, as GitHub tells none. The free core-hours of the month, unless `allow_paid` is set: each machine takes what it can use until GitHub stops it after 12 hours. | Jobs of the owner in the repositories in use, and those on macOS apart. GitHub tells no limit and no jobs of other repositories. | No | No: Fly.io does not tell | What is always free: processors, memory, disk, and the hours of this month, with everything the account uses. The hours are not complete, as the bill comes up to two days late. Where a pool cannot be read, nothing is made. | Running machines of the account; at minitap not complete, as a key may see only its own. The most depends on the plan, which neither tells; `most_running` sets it. |
| `machine-attempts/v1` | By a label. A copy that boat does not rename keeps its first name | By a mark in the name. Bcode shortens a name that is too long | By the name of the run, with a workflow that has the input `attempt` | No | No: the limited token may put no mark on a sprite | By a tag, and a retry token for each part of the region | By a label, and with an `Idempotency-Key` |

**Why `ssh` and `bmux` have none of them.** They are about a machine that is made: which size to take, whether there is a
place, what it costs, and whether it was made. Here `create` only adds a computer that exists. It has no sizes,
nobody charges for it, and adding it again finds it on the list. `bmux` does not even add any.

**What `oracle` tells besides.** It serves `machine-start/v1`, for when Oracle does not tell what the account
uses. It serves `machine-reclaim/v1`, as Oracle takes back free machines that are idle for a week. Work there is saved by itself when there is a store.

**What `sprites` lacks for it.** Without `machine-attempts/v1`, nobody can tell for certain that a failed `create` made
no sprite. So Bcode stops there, and tries no other place.

### Commands of boat's tool

| Command | Here |
| --- | --- |
| `login`, `logout`, `status` | `login`, `logout`, `providers --check` |
| `new`, `fork`, `list`, `info`, `rename`, `extend`, `stop`, `resume`, `recover`, `delete` | `create`, `create --copy-of`, `list`, `status`, `rename`, `extend`, `stop`, `start`, `recover`, `delete` |
| `resume` with another size | `size`, up and down. A smaller one is refused by boat when the disk is too full for it. |
| `ssh`, `exec`, `run`, `ps` | `shell`, `run` |
| `scp`, `files`, `push` | `copy` |
| `history` | `logs` |
| `limits`, `usage` | `status`, `usage` |
| `snapshots`, `snapshot` | `snapshot list`, `save`, `delete`. Left out: looking into one, and sharing it outside the account. Create a machine from it instead. |
| `host` | `action publish-port` |
| `desktop` | `action desktop` |
| `browser` | Left out: programs on the machine use it, as with `run` |
| `prompt`, `steer`, `interrupt`, `events`, `conversations`, `share` | Left out: they are about boat's own agents. Bcode's are `task`, `send`, `open`, `status` and `wait`. |
| `forward` | Left out: it lasts as long as the command and each service does it differently. `action publish-port` covers most of it. |
| `billing`, `wallet`, `org`, `key`, `api-key`, `data-retention`, `telemetry` | Left out: they administer the account, not a machine. Its web page does that. |
| `env`, `ai` | Left out: machines get your secrets from Bcode, and never those of the account |
| `ci`, `webhook`, `network` | Left out: nothing here needs them |

### GitHub's runners

| What GitHub offers | Here |
| --- | --- |
| Start, list, cancel a run | `create`, `list`, `delete` |
| Its steps and log | `logs`; the reason of a failure is also in `list` |
| Add the workflow to a repository, stop its use | `action add-repository`, `action forget-repository` |
| Runner labels | `providers` lists the usual ones; `--size` takes any |
| Run it again | Left out: a new machine is the same, and `continue` brings the work along |
| Artifacts and caches | Left out: `copy` and [packs](../plugins/machines-plugin/README.md#packed) do that for every provider |
| Self-hosted and larger runners, secrets, billing | Left out: they are set up at GitHub. Their labels work as `--size`. |

### GitHub Codespaces

| What `gh codespace` and GitHub offer | Here |
| --- | --- |
| `create`, `list`, `view`, `stop`, `delete` | `create`, `list`, `status`, `stop`, `delete` |
| `edit --display-name` | `rename` |
| `ssh`, `cp` | `shell`, `run`, `open`, `copy` |
| `logs` | `logs` |
| Idle timeout, retention period | `--hours`, and `keep_days` in the configuration |
| `edit --machine` | `size` |
| `rebuild` | Left out: it deletes the home directory, where the work is |
| `ports` | Left out: `gh codespace ports` works with the name that `status` shows |
| `code`, `jupyter` | Left out: they are editors |
| Budgets | `limit` leads to the page. With `--for`, it makes one for an organization that has none, and looks whether it is set |
| Prebuilds, secrets, dotfiles | Left out: they are set up at GitHub |

### BMUX

| What `bmux` offers | Here |
| --- | --- |
| `remote hosts`, with `--check` | `list`, `providers --check` |
| `remote exec`, `remote result` | `run`, `copy`, and all that Bcode does there |
| `remote rename` | `rename` |
| `connect HOST` | Left out: it opens BMUX there and starts no command. `open` and `shell` need a terminal for a command, which `remote exec` does not have |
| `connect --pair`, `remote forget`, `remote role` | Left out: who may reach which computer is BMUX's own, and is told where it is needed |

### Plain SSH

| What `ssh` and its tools do | Here |
| --- | --- |
| `ssh HOST`, `ssh HOST COMMAND` | `shell`, `run` |
| `scp`, `sftp`, `rsync` | `copy`, which always sends everything |
| Keys, host keys, jump hosts | Left out: `~/.ssh/config` and the agent do it, also for Bcode |
| Port forwarding | Left out: `ssh -L` works with the same name |
| Turning the computer on and off | Left out: no way fits every computer |

### Fly.io Sprites

| What the service offers | Here |
| --- | --- |
| Create, list, start, suspend, delete a sprite | `create`, `list`, `start`, `stop`, `delete` |
| Stop a sprite | Only for another `size`, as it ends all programs. `stop` suspends. |
| SSH | `shell`, `run`, `open`, `copy`, with a key and a certificate of Bcode's own |
| `fly sprites exec` | Left out: SSH does the same, and everybody has it |
| Fork | `create --copy-of`, from a new checkpoint |
| Usage | `usage` |
| Tokens | `login` makes one that only reaches Bcode's machines, and that one makes those for SSH |
| Restore a checkpoint | Left out: it replaces the disk of a machine in use. Copy the machine first instead. |
| Services, keeping awake | Left out: the provider keeps a sprite awake while an agent works, until its time limit |
| URLs, network policy, spend limits, billing | Left out: set them up at Fly.io. A reached limit is shown. |

### Services with E2B's API

| What the service offers | Here |
| --- | --- |
| Create, list, look at, pause, connect, delete a sandbox; its timeout | `create`, `list`, `status`, `stop`, `start`, `delete`, `extend` |
| Metadata, `Idempotency-Key` | The marks of Bcode's machines, and attempts |
| Processes: start, input, signals, terminals | `run`, `shell`, `open`, `copy`, by [`bcode e2b reach`](../plugins/e2b-plugin/README.md) |
| Files over HTTP | Left out: `copy` goes through a process, as at every other provider |
| Network rules | `network` and `allow` in the settings, for new machines |
| Limits for money | Left out: set them on [Minitap's](https://www.minitap.ai/docs/machines/account/billing) or [E2B's](https://e2b.dev/docs/billing) page. A reached one is shown |
| Templates | `create --size`. For a machine that exists, `size` moves its work to a new one. Left out: building them, which the service's own tools do |
| Snapshots and forks | Left out: a template does it, and E2B's snapshots are not in all services |
| Addresses of ports, volumes, webhooks, metrics | Left out: nothing here needs them |
