# Sign-ins of agents on machines

What is signed in on this computer works on every machine, with no further login. This is the design; how
to use it is in the [README of machines](../plugins/machines-plugin/README.md).

## Who knows what

| Part | Knows | Does not know |
| --- | --- | --- |
| The plugin of an agent or provider | its sign-ins, where they are, what each way risks, how its program is installed | machines |
| The plugin of a machine provider | whether its machines are private, and whether they are kept | sign-ins |
| The machines plugin | the rules, which machine has what, how to reach it | any agent, provider or service by name |

## The contract: `agent-sign-in/v1`

A new interface beside `machine-credential/v1`, which stays as it is: that one makes, checks and ends a
credential, this one finds, places and removes what an agent signs in with.

* `describe` tells the agents of the plugin: name, title, harness, and shell lines that tell whether the
  program is there and that install it.
* `find` tells the sign-ins on this computer without showing or changing them: whose, whether it works as
  far as that is known here, when it ends, the one command that repairs it, and the **ways** it can be used
  elsewhere. Each way tells its risk in a sentence, and whether it is `exclusive`: used in two places, the
  copies log each other out.
* `pack` writes what one way needs into an empty private directory, and answers with shell scripts that
  place it, check it and remove it on a machine. A secret is only ever in that directory. It is in no
  answer, argument or log.
* `settings` packs the settings of an agent in the same way, only those known to hold no secret.

Where a sign-in can only be made on a machine, `find` also tells the command for that. A second interface,
`agent-sign-in-check/v1`, tells for such a sign-in how a machine finds out whether somebody is signed in: a command
that exits with 0, or with 1 when nobody is. It is apart because a new field would change the identity of
`agent-sign-in/v1`, which locks out plugins that were built before.

* A plugin without it goes on to work. Nobody can tell then, so the command is only named, and not offered.
* The answer of the machine is all that counts. Bcode notes no such sign-in, as it is the user's.
* `create`, `task`, `open` and `setup` offer it in a terminal, once the machine is up to date and before an agent gets a
  task. The program there has the terminal, and nothing reads what it shows. That is why Bcode does not open the
  printed address in a browser either: it would have to stand between the two.

A third interface, `agent-sign-in-share/v1`, is for those of these sign-ins that work in several places at once. It tells
the file that the agent has on a machine, how large that may be, and the risk, which the user reads. A plugin whose
agent can have its sign-in elsewhere too, as in a password store, also serves `agent-sign-in-use/v1`, whose script tells
on the machine whether that file is what the agent uses. Otherwise an old file would be taken for it.

* It is off until the user says yes, for a sign-in on a machine that nobody else can get at. That is asked once, after
  it was made. `bcode machine sign-in NAME AGENT --share` asks again.
* This computer then keeps the text beside the credentials of machines (`credentials/shared-NAME.json`, only for its
  user). From then on the sign-in has the way `copy`, and everything below holds for it as for any other, with one
  exception: only a `copy_to` of its own name sends it to machines that are not private, and not one for `"*"`.
* What a machine sends is not trusted. Only an ordinary file of the user is read, no link, and not more than the plugin
  says. `pack` has to know it as what the agent writes before it is kept, and again before it is placed. It is only
  ever copied, and nothing in it is run.
* Where somebody signed in, the machine keeps that, and gets no copy. The same while its check cannot tell. A file of
  somebody's own is never replaced without a question. `PlacedFile` lists it in `$SIGN_IN_DIRECTORY/kept`; a script of
  another kind that places nothing for that reason has to do so too.
* A plugin must not serve it for a sign-in whose copies end each other, such as that of ChatGPT.

| Way | What the machine has | Ended by |
| --- | --- | --- |
| `relay` | its own access to the user's broker, and no secret of the service | removing the machine at the broker, which also happens when it uses nothing of it any more |
| `token` | a credential made for machines | its service, through `machine-credential/v1` |
| `copy` | the same secret as this computer, or as the machine where it was made | signing out here, or `bcode accounts forget` |

## Kinds of machines: `machine-kind/v1`

A machine provider declares `private` (only the user can get at its machines) and `kept` (a disk outlives
a stop). One that declares nothing counts as neither, so it gets no copy. Where a provider cannot know, it says
that they are not private, and the user names the private ones with `private = ["desk"]` in `providers.NAME`. A name
counts for the identifier that it had when it was first used. A computer that the user already had inherits nothing;
one that they call private gets the usual sign-ins by the general rules, and nothing else.

It can also tell what speaks against credentials there (`against_credentials`). Copies and tokens then stay
here, whatever the rules say, unless `providers.NAME` names them. The next allowed way is used, so the broker
still works. What a machine has already is taken back. When the provider cannot be asked, copies and tokens stay
here too, but a machine that has some keeps them.

## Rules

One table, `sign_ins`, in the settings of machines. It is layered like the others: general, provider,
profile, one machine, and the flag `--sign-in NAME=WAY`.

```toml
[plugins.config."bcode.machines".sign_ins."*"]    # every sign-in; this is the default
ways = ["relay", "token", "copy"]                 # the first that works without the user
copy_to = ["private"]                             # kinds of machines that may get a copy

[plugins.config."bcode.machines".sign_ins.codex]  # one of them
ways = ["relay"]
```

`ways = []` gives none, and what is on a machine is taken back whatever is known of the sign-in here. A named entry goes over `"*"`, and a later level over an earlier one. The older
settings `github`, `claude`, `inherit` and `broker` stay valid and are read as such rules.

The choice is the first allowed way that is ready. An `exclusive` copy is never chosen by itself, only by
a rule or flag that names the sign-in. Before the first copy, Bcode shows what goes where; one key allows
it for good. That answer is state, not configuration. Without a terminal nothing is copied, and the
command that allows it is told.

## The agents

| Agent | Ways | Why |
| --- | --- | --- |
| Claude Code | `relay` with an API key (`api-credit`), `token` (`subscription`) | as before; both together for [API credit at the limit](../plugins/machines-plugin/README.md#api-credit-at-the-limit) |
| GitHub | `relay`, `token`, `copy` of an ordinary `gh` sign-in | as before |
| Codex, ChatGPT | `relay`, exclusive `copy` | OpenAI: "[Do not share the same file across concurrent jobs or multiple machines](https://learn.chatgpt.com/docs/auth/ci-cd-auth.md)". Access tokens exist for [Enterprise workspaces](https://learn.chatgpt.com/docs/auth.md) that allow them |
| Codex, API key | `relay`, `copy` | a key does not rotate |
| OpenCode | `copy` of keys, also of OpenCode Go; exclusive `copy` of OAuth | OpenCode [refreshes OAuth tokens](https://opencode.ai/v2/docs/cli/providers) where they are |
| Antigravity | none of this computer; one login on each machine, or `copy` of one that was made on a private machine | Google [documents](https://antigravity.google/docs/cli/install) the keyring, a key and ADC, and does not say whether a sign-in may be moved, so the user decides. Without an open keyring it is in a file, which works on several machines at once, and each renews it by itself. Its [terms](https://antigravity.google/terms) forbid using the token outside its own program, which nothing here does |
| Providers of Bcode | `copy` of keys, with the remembered choice of a model that uses the key, unless one was made on the machine | a key does not rotate. Their ChatGPT sign-in does, and stays where it is |

## `bcode accounts`

One list of every sign-in, here and on machines: whether it works, whose it is, what is left, what is
missing and the one command that repairs it. `--json` prints the versioned type that the panel reads too.
It asks no service unless `--check` is given.

## Compatibility

* No published interface changes. A plugin that only serves `machine-credential/v1` goes on to work.
* Files on machines stay where they are, so that older versions of Bcode can still replace and remove them.
  For that, the plugins of GitHub and Claude Code serve their sign-ins and ways through the contract, and the
  rules hold for them, but the machines plugin still places, replaces and ends these two itself. It knows
  these two by name, and no other.
* What a machine may have is noted before it is sent, so that a failure or an interruption hides nothing.
* A machine that is used again or takes over work is brought up to date first. When something may still be
  there that it should not have, the work does not go there.
* An older Bcode ignores the new records. A newer one takes over what an older one placed.
