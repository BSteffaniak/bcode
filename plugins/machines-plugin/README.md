# Machines

`bcode machine` runs Bcode on remote machines. It is the same for every service: a plugin that
serves `machine-provider/v1` adds its machines here. [boat.dev](../boat-plugin/README.md) is
bundled. Both plugins can be disabled, and nothing else depends on them.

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
```

Any number of machines can run at once. What an agent does there, including how it uses Git, is
decided by its instructions and that machine's Bcode permissions. This plugin prescribes nothing.

## Prepared machines

A provider's plain system has no Bcode. Prepare one machine, stop it, and copy it:

```text
bcode machine create base --plain --no-setup --hours 4
bcode machine run base 'bash -s' < scripts/machine-base.sh
bcode machine stop base
bcode machine create work --copy-of base
```

[`scripts/machine-base.sh`](../../scripts/machine-base.sh) is the one used to work on Bcode and BMUX
themselves: it installs the tools, builds both once so that later builds are incremental, and keeps
their build settings within a small machine's memory and disk.

Do not sign in on a machine you copy: whatever is on its disk is copied too.

## Configuration

Everything is optional. `files` is how a machine's agents get your instructions, skills and Bcode
permissions. Leave out anything that holds a credential.

```toml
[plugins.config."bcode.machines"]
provider = "boat"     # needed only when several are ready
copy_of = "base"      # default for `create`; `--plain` skips it
size = "default"      # the provider's name
hours = 2             # until a machine stops by itself
files = [".config/bcode/bcode.toml", ".claude/CLAUDE.md"]   # copied from your home directory
git_author = true     # commits there carry your Git name and email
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
lasting credential. The broker lists it under its provider's identifier, as in `list --json`. `delete` ends its access first. `setup` repeats all of this with a new
identity, for example after a failure.

## Adding a service

Serve `machine-provider/v1` (`packages/machines/models/bpdl/machine-provider.bpdl`) from a plugin.
Naming, waiting, setup and the commands stay here. Only show machines created through the provider,
and create them without the account's own secrets.
