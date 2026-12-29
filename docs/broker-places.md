# Where a broker runs

[`bcode broker`](../plugins/broker-plugin/README.md) keeps the user's auth broker running in a place of
their choice. This is what a place has to do, and what each kind of place means for the sign-ins.

## Threat model

The same holds everywhere:

* The broker's plugin stores no provider credential. Keys and sign-ins are kept by the broker's own
  Bcode, apart from the user's: keys in files that only its user can read, sign-ins in Bcode's vault.
  Whoever is that user or the administrator there can read both. They are not encrypted against them.
* A machine holds a signing key of its own and gets tokens for 15 minutes. It can use what it was
  granted and never sees the credential. How much of it is not limited, unless the settings for the
  broker or for `bcode machine` have a limit. The exception is a service
  that takes only its own tokens, such as GitHub: the machine gets one for an hour.
* `bcode machine delete`, or another `setup`, ends the access of a machine at once. When the broker does
  not answer, the machine is deleted all the same, and its access ends once the broker does answer:
  this computer keeps it on a list and says so. `bcode broker status` shows what is still to be ended. `sign-out` ends a
  credential for all of them within seconds.
* The key that administers the broker is on the computer that ran `up`. Whoever has it can admit
  machines. `down` and a new `up` replace it; a stolen one is of no use after that.
* Ending the broker does not end keys and sign-ins at their services, and a service may keep snapshots
  of the disk for a while. Where a place is lost or was taken over, end them at their services.
* No secret is an argument of a program, in a log, or in a description that is given to a place. A
  key goes from the terminal through a pipe to where the broker runs, and so do settings of the user's
  own, as they could have one in them. The names that the user gives to several keys for one service are
  no secrets: they are arguments, and in what `bcode broker status` tells. In a move, keys are piped from
  the old place to the new one through this computer, and are not written here.

| | This computer | A machine of yours | Fly.io |
| --- | --- | --- | --- |
| Can read the sign-ins | You and its administrator | Its administrator, whoever hosts it, and every agent that runs there as the same user | Fly.io, and everybody in the organization |
| Can reach the broker | Local users, and the users of each machine that has access | The same, and the users of that machine | Anybody. Only a registered key gets an answer |
| On the way | The connection of `bcode machine`, such as SSH | The same, twice | TLS to Fly.io, which can read requests and answers |
| When it is taken over | Your own sign-ins are there already | End its sign-ins at their services, then `bcode broker down` | The same |
| It ends with | Sleep, shutdown | Shutdown, or the end of the machine | The account |

Do not run agents on the machine that has the broker, unless they may have its sign-ins.

A port without a public address is plain HTTP on `127.0.0.1`. Another user of the machine who takes that
port while the connection is not there could pretend to be the broker. They would get prompts, and a
statement that the machine signed. It holds no credential, but somebody who passes it on to the broker
within about a minute, from another machine or this one, gets a token from it once, and so 15 minutes of
what this machine may use. Do not share machines with people whom you do not trust.

## How it works

The Bcode of the user describes the broker in one file without secrets: its address, who administers
it, and what it can offer. The user's own settings follow through a pipe; the broker tries them, and
goes on without them if it cannot start. The Bcode in the place makes the settings from it and serves the broker
with a daemon of its own. Everything after that goes through `bcode broker at …`, run where the broker
is: this computer runs it directly, a machine through `reach` of `machine-provider/v1`, and a service
through `reach` of `broker-place/v1`. These commands are not for users.

One command changes the broker at a time; another waits, or says that it has to be repeated. An
access is written down on this computer before the broker is asked for it, so that none is forgotten
when an answer is lost.

`bcode broker keep-links` runs on the user's computer for every broker. Each minute it tries again to end
what could not be ended when that was asked for. Without a public address, for each machine it also runs
`bcode broker at attach` there, and many connections share its input and output as HTTP/2 streams. A
process on the machine holds the port, so that requests wait while the connection is away.

It is a service of the system, and must not start the daemon that the user's sessions run in: on macOS
that would be a program of its own, without the user's permissions for folders, and projects on an
external drive would hang in it. So it asks the plugins of machines through a daemon that runs, and
otherwise through one `bcode plugin invoke` for each question, which loads only that plugin and ends with
its answer. The connections come up after a restart of the computer all the same.

## A place of your own

Any computer that a `machine-provider` plugin reaches is a place already. A service that runs programs
rather than machines gets a plugin that serves `broker-place/v1`, declared in
[`broker.bpdl`](../packages/broker/models/bpdl/broker.bpdl). It never learns what a broker is:

| Operation | What it has to do |
| --- | --- |
| `describe` | Names itself, says what is missing before it can be used, how it stays up and who can read what is kept there |
| `plan` | A new name, the HTTPS address, where to listen, the cost where it is known, and the account, if there can be several. It makes nothing |
| `apply` | Keeps one POSIX command line running, with the given files in `$FILES` and a lasting, private `$HOME`. It replaces the one before and never runs two. Without `may_make` it makes nothing that would cost something: if there is none, it fails with `place_missing`, and the user is asked again. The same goes for `may_change_cost` and `place_cost_changed` when it is there and would cost another amount |
| `state` | Whether it runs. `missing` only when that is certain; `unknown` when this account cannot see it |
| `reach` | A local program that runs another command line there, as the same user with the same `$HOME` |
| `log` | The latest lines that the command wrote |
| `remove` | Deletes everything, and says what the service still keeps. Repeating it succeeds. When it cannot tell whether there is anything, it fails with `place_unknown` |

The command installs Bcode's release into `$HOME` and serves the broker, so the place needs a Linux that
Bcode's releases run on, with `sh`, `curl`, `tar` and certificates. It has to end HTTPS for the address
and lead plain HTTP to the address that the command listens on.

`bcode_broker_contract_tests::check` tests all of this with a stand-in for the service. The
[Fly.io plugin](../plugins/fly-broker-plugin) shows how.
