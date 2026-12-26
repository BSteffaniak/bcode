# GitHub agents

Runs many agents at once in GitHub workflows, one for each package of a repository, and opens one pull
request with what they changed. Bundled are jobs that keep READMEs (`readme`) and Rust documentation
(`rustdoc`) accurate.

## Use it

In a checkout of the repository:

```text
bcode github-agents init            # adds the workflows and asks what to sign in with
gh workflow run agents-rustdoc.yml  # or start it on the Actions page
```

`init` needs the GitHub CLI (`gh`), signed in with the right to change the repository, and for a Claude
subscription also Claude Code (`claude`). It commits the workflows `agents-readme.yml` and
`agents-rustdoc.yml` to the repository on GitHub; `--jobs NAME,...` names other jobs.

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
`github-token` that may. Without either, the changes are on a branch and the run links to it. GitHub
starts no other workflows for a pull request that its own token opened; with a `github-token` of
another account or app it does.

### Which Bcode it uses

`bcode: master` builds Bcode from that branch; another branch, a tag or a full commit works too. The
first run takes some minutes longer for it. Later ones of the same repository use that build again until
Bcode's source changes. `init` writes this, because the latest release does not have this plugin yet.
Once one has it, `latest` or the tag of a release saves the build.

## What a run does

1. **Plan** selects the packages that changed since the job's last merged run and those it did not
   finish, or all, or those you name, and spreads them over runners. The commits of a run say what it
   covered. When nothing needed a change there are no commits, and the next run looks again.
2. **Work** runs several agents on each runner, each in a checkout of its own. They can read and edit
   files and nothing else: they run no commands and hold no right to change anything on GitHub.
   Changes outside of what the job allows are dropped. When the job's check fails, the agent gets one
   chance to repair it.
3. **Check** runs the job's check of the whole repository once, with all changes.
4. **Finish** commits each package's changes and opens the pull request, which lists what each agent
   did, what failed and what is left.

When the sign-in's limit is reached, the agents that have finished keep their work and the other
packages are left for the next run.

| Input | |
| --- | --- |
| `job` | `readme`, `rustdoc` or one of your own |
| `packages`, `all` | which packages, instead of those that changed |
| `guidance` | what the agents should observe besides, for this run |
| `model` | Claude model |
| `runners`, `per-runner`, `at-once` | 10 runners at most, 8 packages for each, 4 agents at once |
| `bcode` | Bcode to use: `latest`, which is the default, a release, or a branch, tag or full commit |
| `setup` | shell commands that install what the check of the whole repository needs |

## Your own jobs

A job is a file `.github/agents/NAME.toml`. It can start from a bundled one and say what differs:

```toml
extends = "rustdoc"
context = ["AGENTS.md", "docs/style.md"]   # every agent reads these first
```

or describe everything:

```toml
title = "Changelog upkeep"                 # of the pull request
commit = "docs({package}): update the changelog"
needs = "CHANGELOG.md"                     # only packages with this file
root = true                                # the repository as a whole, too
edits = ["CHANGELOG.md"]                   # what may change, below the package's directory
model = "sonnet"                           # Claude model, unless the run names one
check = "npx markdownlint {path}/CHANGELOG.md"   # after each agent
verify = "cargo test --workspace"          # once, with all changes
minutes = 20                               # for one agent
prompt = "Bring CHANGELOG.md of {package} in {path} up to date with the code."
```

`only_docs = true` accepts changes to Rust's `///` and `//!` comments alone, so that a run cannot
change what the code does. Packages are those of the Cargo workspace; one in the repository's root
directory counts only as part of the repository as a whole (`root = true`).
That part is named `repository`, and the `readme` job has it. It never counts as changed: once a run's
commits are merged, a later run takes it only with `all`, when `packages` names it, or when the last
merged run left it or failed at it.

`check` runs in the workflow job that has the sign-in, but without it in its environment; `verify` runs
in a job that is not given it. Only let people you trust start these workflows and change the files they
read.