# Machines of services with E2B's API

Offers [Minitap Machines](https://www.minitap.ai/docs/machines), [E2B](https://e2b.dev/docs), and other
services with E2B's sandbox API to [`bcode machine`](../machines-plugin/README.md). Each service is a place of
its own there: `minitap` and `e2b` are known without any settings. No program of theirs is needed.

```sh
bcode machine login minitap                # asks for the key, tries it, saves it, and tells the costs
bcode machine login minitap <key-file      # the same from a file
bcode machine create work --provider minitap
```

* The key is saved in `e2b-minitap-key` in Bcode's configuration directory, which only you can read. It comes
  from the terminal or the standard input, never from an argument. `MINITAP_MACHINES_API_KEY` and `E2B_API_KEY`
  come before the saved one. It is sent to the service's own address and nowhere else.
* Machines carry the label `machine=managed`, which `bmux machine` uses too. Other sandboxes of the account are
  neither shown nor changed.
* **A machine is paused at its end, never deleted.** These services delete it by default, Minitap after five
  minutes; Bcode always asks for a pause instead, which keeps the disk and the memory. One case is left: when a
  Minitap account has as many paused machines as it may (10 without a card, 100 at the first level), the service
  deletes the next one at its end. `bcode machine delete` those that you no longer need.
* **Nothing runs past the end that you chose, unless you want that.** When an agent still works in the last 15 minutes,
  `bcode machine status` says so, and so does a command that you ran in a terminal, once it ends. After the pause, `start`
  lets the agent go on where it was. To have machines go on by themselves, set `renew_hours`, such as to 12: a machine
  where an agent works then gets another hour at a time, for at most so many hours after its end. The connection that
  Bcode has to the machine does this, so it ends when your computer is off. When the service does not answer, it is asked
  again a minute later. On E2B's free plan a machine runs for one hour at once whatever is set. With renewal, a
  [money limit](../../docs/machine-placement.md) counts these machines as estimated.
* **Paused machines:** Minitap deletes them after 30 days. `bcode machine list` and `status` show how long is left,
  at least: Minitap does not tell when a machine was paused, so Bcode counts from its start and the time that it ran.
  E2B keeps them until you delete them.
* `run`, `shell`, `open` and `copy` go through the service's own interface for programs, as it has no SSH. The local
  program for that is `bcode e2b reach`. A lost connection is told apart from a failed command: it ends with status 255
  and a line that begins with `bcode:`. A paused machine is not woken by it.
* A size is a template. Name one that you made at the service: `create --size my-template`.
* **A Minitap key sees only the machines that were made with it**, unless it is an owner's. After a change of the key,
  those of the earlier one go on and cost money, but Bcode shows none of them: delete them first, or on Minitap's page.
  When a machine to delete is not found, Bcode says that it may be one of another key. For the same reason the count of
  running machines is "at least".
* `rename` works at Minitap; E2B takes a name only when a machine is created. `recover` works at E2B, where it starts
  a machine from its disk alone, also one whose programs no longer answer. Neither keeps what machines print, and a
  machine cannot be copied: make a template.
* When an answer is lost, the machine is found by its label `attempt=NAME`, and Minitap also gets the
  `Idempotency-Key`. No second one is made.

## What it costs

Bcode buys nothing: no plan, no credit, no card. `login` tells the price before the first machine, and
`bcode machine place --why` compares places.

| | Minitap | E2B |
| --- | --- | --- |
| The usual machine | `base`: 2 processors, 2 GB of memory, 20 GB of disk | `base`: 2 processors, 0.5 GB of memory, 10 GB of disk |
| While it runs | 1.25 credits an hour, 0.0125 EUR | 0.1089 USD an hour |
| While it is paused | 3 credits a month for each GB | nothing |
| Told by the service | prices, what a machine used, the credits left | nothing: the prices are from [its page](https://e2b.dev/pricing), as of December 2026 |
| Longest time at once | 24 hours | 1 hour, or 24 with the Pro plan: then set `at_once_hours = 24` |
| Needs | a payment card, and that you are a business or professional: see the terms below | an account |

**E2B's disk is small: 10 GB, or 20 GB with the Pro plan. Large builds, such as Bcode's own, do not fit.** Its usual
machine also has little memory. Make a [template](https://e2b.dev/docs/template/quickstart) with more for real work.

How many machines may run at once depends on the account, which neither service tells a program: at
[Minitap](https://www.minitap.ai/docs/machines/account/quotas-and-limits) 20 with a card, 100 after the first payment and
500 at the next level; at [E2B](https://e2b.dev/docs/billing) 10, or 100 and more with the Pro plan. Set `most_running` to
yours, and Bcode takes no place that is full.

Both can stop at an amount of money, which you set on their pages. Minitap is prepaid: at 0 credits its machines are paused,
and a [monthly maximum](https://www.minitap.ai/docs/machines/account/billing) of 50 EUR at first limits what can be
bought. E2B has a [monthly limit](https://e2b.dev/docs/billing) for each project, once you set one.

## What a machine may reach

Minitap closes the network to the outside, except for what the template allows. Bcode opens what an agent needs, with
Minitap's [names for it](https://www.minitap.ai/docs/machines/guides/egress): `crates`, `github`, `llm-apis`, `npm`,
`pypi`, `ubuntu`. At E2B every address is open. `bcode machine providers minitap` says what applies.

```toml
[plugins.config."bcode.e2b".entries.minitap]
network = "listed"                                 # or "open", or "closed"
allow = ["github", "llm-apis", "example.com"]      # replaces the names above
```

At Minitap, `open` works only after an owner of the account has allowed it in the console, under General, Internet
access. Without that, the service refuses to make the machine. With `closed`, not even an agent's model can be reached.
A machine keeps what it was made with.

## Terms

Read them yourself; this is no legal advice.

* **Minitap**, [Terms of Use](https://www.minitap.ai/terms), section 10, of October 5, 2026: the customer will not
  "Upload production credentials, payment card data, protected health information, children's data, or other regulated
  sensitive data unless Minitap has agreed to process that data in writing." These terms are for Minitap's platform. The
  [terms of Machines](https://machines.minitap.ai/docs/legal/terms) do not have that sentence; Bcode takes the
  stricter ones. The terms of Machines are **for businesses and professionals**: "The Service is for businesses and
  professionals only. It is not offered to consumers."
* **E2B**, [Terms of Service](https://e2b.dev/terms), of December 4, 2024, forbid to "Develop any third-party
  applications that interact with the Website or Services without our prior written consent." and to "Distribute, sell,
  resell, license, rent, lease or other provide access to the Services". Ask E2B whether your use needs its consent.

**Your credentials do not go to Minitap by default**, because of the sentence above: neither Claude Code's token, nor the
GitHub sign-in, nor other [credentials](../machines-plugin/README.md#where-credentials-stay-here). `login` says so, and
`create` names what stayed here. If you may send one, such as after an agreement with Minitap, name it for this place:

```toml
[plugins.config."bcode.machines".providers.minitap]
claude = "subscription"
github = "machine"
```

The terms of E2B forbid no credentials, and its machines are private: only your account reaches them. So they get what your
settings for machines name. To send none, set `claude` and `github` to `"none"` in `providers.e2b`.

Another service that you add counts as private only when you set `private = true` for it. When its terms speak against
credentials, set `against_credentials`.

Files that you name yourself in `config` and `instructions` go to every machine, also at Minitap. Keep secrets out of them.

## Settings

All are optional, and only your own configuration files count. A repository cannot set them, as they decide where a
key is sent.

```toml
[plugins.config."bcode.e2b".entries.e2b]
at_once_hours = 24                       # with the Pro plan
template = "my-template"                 # the usual size
sizes.my-template = { processors = 8, memory_gib = 8, disk_gib = 20 }   # for its price

[plugins.config."bcode.e2b".entries.minitap]
enabled = false                          # not shown

[plugins.config."bcode.e2b".entries.work]    # another service, or another account
name = "Work"
api = "https://api.sandboxes.example.com"
domain = "sandboxes.example.com"         # where its machines are, as https://49983-ID.DOMAIN
template = "base"
longest_hours = 24
at_once_hours = 24
```

| Setting | Meaning |
| --- | --- |
| `name`, `api`, `domain` | What it is called and where it is |
| `machines` | How a machine is reached, when it is not `https://49983-{id}.{domain}` |
| `key_env`, `key_page` | The variable with the key, and the page where one is made |
| `template`, `sizes` | The usual template, and what is known of templates |
| `longest_hours`, `at_once_hours` | The longest time to ask for, and that a machine runs without a pause |
| `renew_hours` | How long it goes on after its end while an agent works; not at all without it |
| `network`, `allow`, `network_lists`, `open_needs` | What it may reach, whether the service has names for lists of addresses, and what `open` needs |
| `keys_apart` | Whether a key may see only the machines that were made with it |
| `kept_days` | When a paused machine is deleted |
| `private` | Whether nobody but you can get at what is on its machines, apart from the service. Not without this, also when you change `api` of a known service |
| `against_credentials` | `{ why = "...", link = "https://..." }`: why your credentials stay here |
| `price`, `price_list`, `note` | What it costs, and what else to know |
| `most_running` | How many machines the plan lets run at once |
| `wakes` | Whether a paused machine starts again when anything asks for it, as at Minitap. In the last 90 seconds before a pause, Bcode then does not look at it by itself |
| `renames`, `idle_pause`, `reboots`, `tells_usage`, `tells_balance` | What the service can do beside E2B's API |

When you change `api` of a known service, its `key_env` no longer counts, so that a key does not go to a stranger.

## Try it with a real account

It was built and tested with a simulated service. These commands go through all of it; one machine for less than an
hour costs about a cent.

```sh
bcode machine login minitap                              # tells the price
bcode machine providers minitap --check                  # the account, what works, and the limits
bcode machine create try --provider minitap --hours 1
bcode machine run try -- 'echo out; echo err >&2; exit 3'; echo $?     # 3
bcode machine run try -- 'curl -sI https://github.com | head -1; curl -sI https://example.com | head -1'
head -c 200M /dev/urandom >big && bcode machine copy big try: && bcode machine copy try:big back && cmp big back
bcode machine shell try                                  # change the window's size; Ctrl-C; exit
bcode machine run try -- 'sleep 60'                      # switch the network off meanwhile: 255, not 0
bcode machine stop try; bcode machine list               # stopped, with the days that it is kept
bcode machine start try
bcode machine rename try tried; bcode machine usage tried
bcode machine task tried "Count to ten, one line a minute." # shortly before its end: `status` says so
                                                         # again with `renew_hours = 2`: it goes on
bcode machine delete tried
bcode machine logout minitap
```

The same with `e2b` in place of `minitap`; there `rename` and `usage` say why they cannot be done.
