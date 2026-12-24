# Machines

`bcode machine` runs Bcode on remote machines. It is the same for every service: a plugin that
serves `machine-provider/v1` adds its machines here. Bundled are
[boat.dev](../boat-plugin/README.md), [GitHub Actions](../github-machines-plugin/README.md) and
[computers you reach over SSH](../ssh-plugin/README.md). Each plugin can be disabled, and nothing
else depends on them.

```text
bcode machine create work            # create, wait, set up
bcode machine open work bcode        # Bcode on the machine, in this terminal
bcode machine sessions               # what runs where, on every running machine
bcode machine open work --session ID # continue one of them
bcode machine run work -- cargo test # one command; its input and output pass through
bcode machine shell work
bcode machine list
bcode machine extend work --hours 4
bcode machine stop work              # keeps the disk
bcode machine start work
bcode machine delete work

bcode machine create work --profile web   # a kind of machine you described; see below
bcode machine apply work --with api  # add a layer to it

bcode machine add user@host          # a computer you already have, over SSH
```

Any number of machines can run at once. What an agent does there, including how it uses Git, is
decided by its instructions and that machine's Bcode permissions. This plugin prescribes nothing.

A machine that comes without Bcode gets it in `create` and `setup`: the published release of
your version, checked against its checksum, or the newest release when yours is not published. To use
your own build instead, set `bcode` below to a Linux program or release archive.

## Computers you already have

`add` takes whatever `ssh` does, such as a name from `~/.ssh/config`. Bcode is installed there when it
is missing and nothing else is changed: your files, Git name, setup script and broker stay out of it,
and Claude Code keeps its sign-in unless you pass `--claude`. `open`, `run`, `shell` and `sessions`
then work as on any machine. `delete` only forgets the computer.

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
run = """
[ -d web ] || git clone https://github.com/me/web
cd web
npm ci
npm run build
"""

[plugins.config."bcode.machines".layers.api]
needs = ["node"]
script = "~/machines/api.sh"  # a local file instead

[plugins.config."bcode.machines".profiles.web]
layers = ["web"]
size = "large"                # also provider, copy_of and hours

[plugins.config."bcode.machines".profiles.bare]
```

* `create` runs a profile's layers last, so they have your files and sign-ins. `--with LAYER` adds
  one for this machine.
* `apply` adds layers to any running machine, including a computer you `add`ed, which gets none
  otherwise.
* A layer runs in the home directory with `sh -e`, or with the interpreter its `#!` line names.
* A machine notes the layers it has finished and skips them, until the layer or one it needs
  changes. One that failed runs again from its beginning, so let it cope with what is already there.

## Prepared machines

Where a provider can copy machines, layers need to run only once. Put them on a machine, stop it,
and copy it:

```text
bcode machine create base --plain --no-setup --hours 4
bcode machine apply base --profile web
bcode machine stop base
```

With `copy_of = "base"` in the profile, its new machines have those layers from the start and run
only the others. Keep one such machine for each profile that is worth it, so that none carries the
builds of another. A layer that follows a branch does not run again when the branch moves; delete
the machine and prepare it anew.

Do not sign in on a machine you copy: whatever is on its disk is copied too.

## Configuration

Everything is optional, and comes from your own configuration only: a repository's `bcode.toml` could
otherwise run things where you are signed in. `files` is how a machine's agents get your instructions, skills and Bcode
permissions. Leave out anything that holds a credential.

```toml
[plugins.config."bcode.machines"]
provider = "boat"     # for `create`; needed only when several are ready
copy_of = "base"      # default for `create`; skipped with `--plain`, once it is gone, or for another provider
size = "default"      # the provider's name
hours = 2             # until a machine stops by itself
bcode = "/home/me/bcode-linux"   # for machines without Bcode, instead of the release
files = [".config/bcode/bcode.toml", ".claude/CLAUDE.md"]   # copied from your home directory
git_author = true     # commits there carry your Git name and email
claude = "subscription"   # or "broker" or "none"; see below
setup = "/home/me/machine-setup.sh"   # local script, run on each new machine

[plugins.config."bcode.machines".broker]
url = "https://broker.example"
owner_device = "/home/me/.config/bcode/auth-broker-owner.json"
claude = "anthropic"  # broker credential for Claude Code
codex = "chatgpt"     # broker credential for Codex
github = "github"     # broker credential for Git on github.com
daily_tokens = 5000000  # each machine's limit per UTC day, without cached input
```

With a [broker](../auth-broker-plugin/README.md), `create` gives each machine its own identity and
connects Claude Code, Codex and Git to it, so there is nothing to sign in to. The machine holds no
lasting credential. The broker lists it under its provider's identifier, as in
`list --json`. `delete` ends its access first. `setup` repeats all of this with a new identity, for
example after a failure.

## Claude Code on your subscription

A Claude subscription cannot go through the broker. Save a token for it once instead:

```text
bcode machine claude-token
```

This runs `claude setup-token`, which signs in with your browser, and saves the token it prints for
you in `claude-token` in Bcode's configuration directory. From then on `create` and `setup` put it
in Claude Code's settings on each machine, and Claude Code is signed in there, in Bcode and outside
it. The token lasts a year and any number of machines can use it at once.

* Without a choice, a saved token comes before the broker's `claude` credential. Codex and Git still
  use the broker. `claude` in the configuration, or `--claude` for one machine, decides otherwise.
* The machine holds the token itself, so every agent and program there can read it and use your
  plan. Deleting the machine does not end the token.
* `claude-token --forget` deletes the saved copy only. Repeat `setup` with `--claude none` to take
  it off a machine.

## Adding a service

Serve `machine-provider/v1` (`packages/machines/models/bpdl/machine-provider.bpdl`) from a plugin.
Naming, waiting, setup and the commands stay here. Only show machines created through the provider,
and create them without the account's own secrets. A provider of computers that already exist sets
`existing`; it is used by `add` instead of `create`.
