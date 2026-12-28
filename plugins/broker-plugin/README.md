# Your auth broker, anywhere

Your machines can use your sign-ins without having them. An auth broker keeps a sign-in in one place,
and each machine asks it with an identity of its own, which you can end at any time. One command sets
the broker up:

```sh
bcode broker up                 # on this computer
bcode broker up --on ssh/server # on a machine that `bcode machine` reaches
bcode broker up --on fly        # at a service, here Fly.io
```

It asks which sign-ins machines may use. From then on, `bcode machine create` gives each new machine
its access without further configuration, and `bcode machine setup NAME` does so for one that you
have. A machine gets only what it uses.

| Command | What it does |
| --- | --- |
| `bcode broker up [--on PLACE]` | Sets the broker up, or repairs the one that you have |
| `bcode broker status` | Where it runs, what it can use, and which machines get to it |
| `bcode broker sign-in [NAME]` | Gives it a sign-in or a key |
| `bcode broker sign-out NAME` | Deletes one from it at once |
| `bcode broker move PLACE` | Moves it with its machines and keys |
| `bcode broker update` | Runs it with this version of Bcode and your present settings |
| `bcode broker down [--forget]` | Ends it and deletes everything of it, or only forgets one that is lost |
| `bcode broker places` | Lists where it can run |
| `bcode broker log` | What it wrote lately. It writes no key, prompt or answer |

What the broker itself does is described with the [`auth-broker` plugin](../auth-broker-plugin/README.md),
and the threat model of each place in [Where a broker runs](../../docs/broker-places.md).

## Where it runs

**This computer.** It costs nothing and needs no address. While this computer sleeps or is off,
machines cannot use the broker; see below.

**One of your machines.** Any that `bcode machine` reaches and that stays on: Linux with systemd, or
macOS. One that sleeps, stops by itself or is gone once it is off is refused. Machines still get to
the broker through this computer, unless you give it an address. The machine needs a Bcode of at
least this version.

**A service.** A plugin of its own knows it, such as [Fly.io](../fly-broker-plugin/README.md). The broker
gets a public HTTPS address, so that machines need nothing of this computer. You see what it costs
and agree before anything is made.

### Without a public address

Each machine has the broker at a port of its own, such as `127.0.0.1:23456`. A service on this computer
takes what arrives there to the broker, through the connection that `bcode machine` has to that
machine. Nothing is opened to the network, neither here nor there, but every user of the machine
can connect to that port. They still need the machine's identity.

While this computer sleeps:

* A new request waits on the machine, and goes on once this computer is awake, for as long as the
  tool that makes it waits. A token is waited for up to 10 minutes.
* A request in progress ends early. Claude Code and Codex repeat it by themselves a few times and
  then report an error; continue them when this computer is back.
* After three days the machine gives the port up, and requests fail at once. The connection comes
  back by itself with this computer.

A machine that sleeps by itself would be kept awake by such a connection. It gets none, and
`bcode machine` signs it in as it does without a broker. A broker with a public address serves it.

## It stays up

The broker and the connections run as services of yours: with systemd, or as a launchd agent. They
start with the computer (on macOS when you log in), start again whenever they end, and use a new
version of Bcode soon after it is installed. For a broker with a public address there are no
connections, but the service still ends each access that could not be ended at once. The broker renews
sign-ins ahead of time. If systemd does not let your services run while nobody is logged in, `up` says
how to change that.

## Moving it

`bcode broker move PLACE` takes the machine list, the use so far and the keys along, and deletes the old
broker once the new one works. If it does not, the old one goes on. Sign-ins that are renewed, such
as a ChatGPT plan, cannot be in two places, so you sign in again for the new one.

Between places without a public address, machines go on as they are. To or from a public address,
the broker's address changes; the command names the machines that need
`bcode machine setup NAME` before you agree.

The machine that has the broker cannot be deleted with `bcode machine delete` before that. When it is
renamed there, the broker is found under its new name.

## When its place is lost

If the machine or the service is gone for good, `bcode broker down` cannot end the broker there. It
says what may stay behind, and after a yes it forgets the broker; `--forget` does so without a
question. Then `bcode broker up` sets up a new one. End the keys and sign-ins at their services, as
nobody can delete them where the old one was. If the old place comes back, run
`bcode broker at remove` there; until then, no other broker can be set up in it.

A machine is deleted whether or not the broker answers. If it does not, the machine's access is ended
as soon as it does, while this computer is on. Where neither systemd nor launchd is there to see to
that, `bcode broker status` has to be run then. It also lists
what is still to be ended.

## Settings

Nothing has to be set. Everything is in your own configuration; a repository cannot change it.

```toml
[plugins.config."bcode.broker"]
place = "ssh/server"                  # where `up` sets it up
port = 23456                          # its port here and on machines; a free one otherwise
address = "https://broker.example"    # a proxy of yours leads this to the port, for a computer of yours
config = "~/.config/bcode/broker.toml"  # more settings for the Bcode that runs the broker
uses = { team = "claude" }            # the tool that uses a credential of your own
```

`config` offers machines more than Bcode's plugins do: other services, a GitHub App, limits. It
takes the settings of the [`auth-broker` plugin](../auth-broker-plugin/README.md), joined to those that
`bcode broker` makes. A credential that it offers without a `credential_grants` entry takes a key from
`bcode broker sign-in NAME`:

```toml
[[plugins.config."bcode.auth-broker".serve.relay.github_apps]]
name = "github"
client_id = "Iv23..."
installation_id = 12345678
```

These settings go to the broker through a pipe, not into the description of an app at a service. One
that the broker cannot start with is not kept.

`bcode broker update` applies changes. A broker that you run in another way, named in
`[plugins.config."bcode.machines".broker]`, comes before this one.

## For other plugins

* `broker-access/v1`, served here: whether there is a broker, what it can be used for now, and giving
  and ending a machine's access. Whether to use it is up to the caller.
* `broker-offers/v1`: a plugin tells which sign-ins or keys of its service a broker can use.
* `broker-place/v1`: a plugin tells how a broker runs at its service. See
  [Where a broker runs](../../docs/broker-places.md).
