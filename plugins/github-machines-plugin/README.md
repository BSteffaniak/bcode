# GitHub Actions machines

Lends [GitHub Actions](https://docs.github.com/actions) runners to
[`bcode machine`](../machines-plugin/README.md). It uses the installed `gh` command and its sign-in.
This computer needs Linux or macOS on x86-64 or ARM64, with `ssh`, `ssh-keygen`, `curl` and `tar`.

```text
bcode github-machines init OWNER/REPOSITORY   # once: adds .github/workflows/machine.yml
bcode machine create work --provider github --hours 3
bcode machine open work REPOSITORY            # the checkout is in the home directory
bcode machine delete work
bcode github-machines list                    # the repositories in use
bcode github-machines forget OWNER/REPOSITORY # its workflow and machines stay
```

* **Without `gh` and `init`.** `bcode machine login github` signs in, `bcode machine action add-repository`
  does what `init` does, and `forget-repository` what `forget` does. `bcode machine providers github --check`
  tells whether the sign-in and every repository's workflow work, and `bcode machine logs NAME` shows a run's
  steps and the end of its log.
* **Several repositories.** Run `init` for each one you work on. A new machine uses the runners of the
  one that `--project OWNER/REPOSITORY` or a `project` setting names, else of the one whose
  checkout you are in, else of the one chosen last. `bcode machine list` shows the
  machines of all of them.
* **Several accounts.** `init OWNER/REPOSITORY --account LOGIN` uses that sign-in of `gh` for the
  repository, whichever one is active.
* **The workflow is yours.** `init` commits it to the default branch unless there is one already, and
  never changes yours. To add it, the sign-in of `gh` needs the `workflow` scope, which
  `gh auth refresh --scopes workflow` gives the active account. Edit it to install tools or to change
  `permissions`, which decide what Git may do
  there: `contents: write` lets the machine push to that repository. They do not limit the
  [GitHub sign-in](../machines-plugin/README.md#github) that a machine may get from this computer as well.
  `bcode github-machines workflow` prints the original.
* **A workflow of before** has no input `attempt`. Machines work as they did. Only when GitHub's answer is lost
  is it not known whether one was started, because the run's name does not tell which request it is of. To
  change that, copy the lines with `attempt` from the original: the input and the `run-name`. They change no name
  of a machine.
* **Limits.** A machine lasts at most 6 hours, set when it is created (2 unless `--hours` or an `hours`
  setting says otherwise), and keeps nothing afterwards. Work
  in progress [moves on to a new one](../machines-plugin/README.md#machines-that-run-out-of-time) when you
  have a store for it. A machine cannot be stopped, started, extended or copied. Machines count towards
  the Actions minutes of the repository's owner, whichever account starts them, and the owner's limit of
  jobs at once; when that is reached, a new one waits.
* **Size** is a runner label, such as `ubuntu-24.04`, `ubuntu-24.04-arm` or `macos-15`. Choose it with
  `--size` or a `size` setting; the workflow's default is `ubuntu-24.04`. Put `size` and `project` settings
  in `[plugins.config."bcode.machines".providers.github]`: with `--provider github`, those for every
  machine count only if the `provider` setting there is `github` too.
* **Connection.** Runners take no incoming connections. The workflow starts an SSH server that accepts
  only this computer's key, and [dumbpipe](https://github.com/n0-computer/dumbpipe) carries the
  encrypted SSH connection, directly or through the public relays of its makers. Both ends run the
  same pinned build, checked against its checksum.
* **Public repositories.** Everyone can read a run's log and files. They hold the machine's name, its
  address and its public keys, none of which let anyone in.
* GitHub's terms allow Actions only for work on the software of the repository it runs in. Choose a
  repository that you work on with these machines.

A repository that cannot be asked, and a saved line that is not a repository, are reported and hide no
other repository's machines. Such a line stays in the file `repositories` until you change it.

For the [choice of a place](../../docs/machine-placement.md) it counts the jobs that run and wait in the
repositories in use that have the same owner, without those on your own runners. That takes two requests for
each repository, and one for each run, of up to 24 runs in a repository. It is the least there is: GitHub does
not tell an owner's jobs elsewhere, nor their limit.

GitHub allows an account a few thousand requests an hour. Listing the machines takes one for each
repository, and one more for every hundred machines that were started there in the last 30 hours. Every
listed machine that is being prepared takes one more each time, and one that runs takes a few, once. A
command for a machine that was created on this computer asks about that one alone.

The key, the chosen repositories and dumbpipe are in `~/.local/share/github-machines` (in
`$XDG_DATA_HOME/github-machines` when that is set), which `bmux machine` shares.
