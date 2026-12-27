# GitHub agents

Runs many agents at once in GitHub workflows, one for each package of a repository, and opens one pull
request with what they changed. These jobs are bundled:

| Job | |
| --- | --- |
| `readme` | corrects READMEs that say something wrong |
| `rustdoc` | corrects Rust documentation that misleads, and changes nothing else |
| `security` | fixes security holes that the code proves, and reports those it cannot fix alone |
| `tests` | adds tests for behavior that matters and has none, and changes nothing else |

## Use it

In a checkout of the repository:

```text
bcode github-agents init            # adds the workflows and asks what to sign in with
gh workflow run agents-rustdoc.yml  # or start it on the Actions page
```

`init` needs the GitHub CLI (`gh`), signed in as an administrator of the repository and with the scope
`workflow` (`gh auth refresh --scopes workflow` adds it), and for a Claude subscription also Claude Code
(`claude`). It commits a workflow for each bundled job to the repository on GitHub, such as
`agents-rustdoc.yml`; `--jobs NAME,...` names other jobs. None of them runs until somebody starts it.

Several repositories can be named, as `init OWNER/ONE OWNER/TWO`. You paste a sign-in once then, and all
of them get it.

`init` shows what the agents can sign in with and lets you add, replace and remove it. Run it again at
any time: what is right already stays. `--sign-in` and `--sign-out` do the same without the list; both
take `anthropic-key` or `claude-subscription`. Signing out deletes the secret; revoke the key or token
itself where you made it.

To do it by hand, add a workflow to your repository, for example `.github/workflows/rustdoc.yml`:

```yaml
name: Rustdoc accuracy
on:
  workflow_dispatch:
    inputs:
      packages: { type: string }
      all: { type: boolean }
permissions:
  contents: write
  pull-requests: write
jobs:
  agents:
    uses: BSteffaniak/bcode/.github/workflows/agents.yml@master
    with:
      job: rustdoc
      bcode: master
      packages: ${{ inputs.packages }}
      all: ${{ inputs.all }}
    secrets:
      claude-code-oauth-token: ${{ secrets.CLAUDE_CODE_OAUTH_TOKEN }}
```

The agents sign in with one of two secrets:

* `claude-code-oauth-token`: a Claude subscription, by the token that `claude setup-token` prints. It
  lasts a year. The agents share the limits of that account with everything else that uses it.
* `anthropic-api-key`: an API key, billed by use. It comes first when both are set.

Allow workflows to open pull requests in the repository's settings, under Actions, or pass a
`github-token` that may, and that may push branches. Without either, the changes are on a branch and
the run links to it. Other workflows for a pull request that GitHub's own token opened wait until
somebody with write access approves them there; with a `github-token` of another account or app they
start by themselves.

### Which Bcode it uses

`bcode: master` builds Bcode from that branch; another branch, a tag or a full commit works too. The
first run takes some minutes longer for it. Later ones of the same repository use that build again until
Bcode's source changes. `init` writes this, because the latest release does not have this plugin yet.
Once one has it, `latest` or the tag of a release saves the build.

### What the checks need

The checks of `security` and `tests` compile the packages and run their tests. `rustdoc` builds the
documentation of the whole workspace, which compiles its dependencies. Name what that needs
beyond GitHub's Ubuntu runner in `setup`:

```yaml
      setup: sudo apt-get update -q && sudo apt-get install -y -q libasound2-dev
```

It has to install onto the runner: files that it adds to the checkout are not there for the checks after
each agent.

## What a run does

1. **Plan** selects the packages that changed since the job's last merged run and those it did not
   finish, or all, also while no run is merged yet, or those you name, and spreads them over runners.
   The commits of a run say what it covered. When nothing needed a change there are no commits, and
   the next run looks again.
2. **Work** runs several agents on each runner, each in a checkout of its own. They can read and edit
   files and nothing else: they run no commands and hold no right to change anything on GitHub.
   Changes outside of what the job allows are dropped. The job's checks follow. When one fails, the
   agent gets one chance to repair it.
3. **Check** runs the job's check of the whole repository once, with all changes. If it fails, it runs
   again without them, and the pull request says whether the changes are the reason and what failed.
4. **Finish** commits each package's changes and opens the pull request, which lists what each agent
   did, what failed and what is left. The run's page says the same, also when there are no changes and
   so no pull request.

The checks of a runner take turns in one checkout, so that each has the whole machine and uses what
those before it built. A check that fails is repeated without the agent's changes. If it fails then too,
the changes are kept, and the pull request says which check could not judge them. Only tests and compiler
errors that are new count against an agent. What was built is removed when the disk is nearly full.

When the sign-in's limit is reached, the agents that have finished keep their work and the other
packages are left for the next run.

| Input | |
| --- | --- |
| `job` | `readme`, `rustdoc`, `security`, `tests` or one of your own |
| `packages`, `all` | which packages, separated by commas, or all, instead of those that changed |
| `guidance` | what the agents should observe besides, for this run |
| `model` | Claude model |
| `runners`, `per-runner`, `at-once` | 10 runners at most, 8 packages for each, or more when the runners do not suffice, 4 agents at once |
| `bcode` | Bcode to use: `latest`, which is the default, a release, or a branch, tag or full commit |
| `setup` | shell commands that install what the job's checks need |

## Security problems that stay unfixed

A run on a public repository can be read by everyone: its pull request, log and reports. What the job
`security` finds and does not fix is therefore not in them. The pull request says that there is
something, and the details are encrypted with [age](https://age-encryption.org) for the one who started
the run, with the ed25519 or RSA keys of their GitHub account. The pull request has the commands to
read it, which work for seven days. A run stops before any agent begins if there is no such key. On a
private repository the pull request says everything.

A fix shows what was wrong as soon as its pull request is open, so merge and release it soon.

## Your own jobs

A job is a file `.github/agents/NAME.toml`. It can start from a bundled one and say what differs:

```toml
extends = "rustdoc"
context = ["AGENTS.md", "docs/style.md"]   # every agent reads these first
```

With the name of a bundled job, such as `rustdoc.toml`, it takes the place of that one. Or describe
everything:

```toml
title = "Changelog upkeep"                 # of the pull request
commit = "docs({package}): update the changelog"
needs = "CHANGELOG.md"                     # only packages with this file
root = true                                # the repository as a whole, too
edits = ["CHANGELOG.md"]                   # what may change, below the package's directory
model = "sonnet"                           # Claude model, unless the run names one
tidy = "npx prettier --write {path}/CHANGELOG.md"   # formats what an agent wrote
check = "npx markdownlint-cli {path}/CHANGELOG.md"   # after each agent; a list for several commands
check_minutes = 30                         # for one of these commands
verify = "cargo test --workspace"          # once, with all changes
minutes = 20                               # for one agent
review = false                             # do without the second agent
prompt = "Bring CHANGELOG.md of {package} in {path} up to date with the code."
```

`only_docs = true` accepts changes to Rust's `///` and `//!` comments alone, so that a run cannot
change what the code does. `only_tests = true` accepts changes below a package's `tests` directory, and
in other Rust files to what has `#[cfg(test)]`, with the files of modules that are declared so.
`confidential = true` treats what stays unfixed as described above.

When an agent changed something, a second one looks through its changes, corrects what is wrong in them
and undoes what the prompt gives no reason for. It sees them with fresh eyes, since the first one tends
to defend them. `review = false` leaves it out.

`tidy` is left out for a package that it would change before the agent begins. Packages are those of the
Cargo workspace; one in the repository's root directory counts only as part of the repository as a whole
(`root = true`). That part is named `repository`, and the `readme` job has it. It never counts as changed:
once a run's commits are merged, a later run takes it only with `all`, when `packages` names it, or when
the last merged run left it or failed at it.

`check` and `setup` run in the workflow job that has the sign-in, but without it in their environment;
`verify` runs in a job that is not given it. A check that runs tests runs what an agent wrote, on the
same machine as the sign-in, which is no protection against code that looks for it. Only let people you
trust start these workflows and change the files they read.
