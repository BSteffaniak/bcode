# GitHub agents

Runs many agents at once in GitHub workflows, one for each package of a repository, and opens one pull
request with what they changed. These jobs are bundled:

| Job | |
| --- | --- |
| `readme` | corrects READMEs that say something wrong |
| `rustdoc` | corrects Rust documentation that misleads, and changes nothing else |
| `security` | fixes security holes that the code proves, and reports those it cannot fix alone |
| `tests` | adds tests for behavior that matters and has none, and changes nothing else |

Two more answer to what happens in a repository, and fit one in any language:

| Job | |
| --- | --- |
| `review` | [reviews pull requests](#reviews-and-mentions), with comments at the lines |
| `mention` | answers those who write `/bcode …` in an issue or pull request, or does what they ask for |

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
`review` and `mention` start by themselves, so `init` asks before it adds them, unless `--jobs` names
them.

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
      packages: ${{ inputs.packages || '' }}
      all: ${{ inputs.all == true }}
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

Do that above all for `review` and `mention`. GitHub lets runs that a comment, an issue or
`pull_request_target` starts read caches but not save them, so most of these compile Bcode anew, unless a
run of another job has saved the same build before.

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

1. **Plan** selects the packages that changed since the job's last merged run (or saved no-edit
   checkpoint on the default branch) and those it did not finish, or all, also while no run has
   completed yet, or those you name, and spreads them over runners. The commits of a run—or its
   checkpoint under `refs/notes/agents-JOB` when a default-branch run needs no changes—say what it
   covered, so the next run skips unchanged packages and resumes anything left over.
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
| `max-packages` | packages to work on at most in one run; `0` takes 8 on a schedule and all when started by hand |
| `readers` | GitHub logins, separated by commas, who may read what a confidential job finds and does not fix; required for every scheduled run of a confidential job |
| `bcode` | Bcode to use: `latest`, which is the default, a release, or a branch, tag or full commit |
| `setup` | shell commands that install what the job's checks need |

## Running on a schedule

Without a choice nothing runs by itself. `bcode github-agents init` shows each job's schedule (in UTC)
and lets you add, change or remove one, or pass it on the command line:

```text
bcode github-agents init --schedule "readme=weekly"
bcode github-agents init --schedule "security=0 6 * * 1" --readers your-login
bcode github-agents init --schedule "readme=off"
```

`daily` (`0 6 * * *`), `weekly` (`0 6 * * 1`), `monthly` (`0 6 1 * *`) and any five-field cron
expression in UTC are accepted (weekdays use `0`–`6` or `SUN`–`SAT`, and GitHub Actions requires at
least 5 minutes between consecutive runs); `off`, `none` or `remove` takes the schedule out again.
You can also add or delete the `schedule:` block in `.github/workflows/agents-JOB.yml` by hand, or
disable the workflow on the Actions page.

What a scheduled run does differently:

* **Stops early when there is nothing to do.** If nothing changed since the last merged run (or the
  last no-edit run's saved checkpoint under `refs/notes/agents-JOB`), or if a pull request of the same
  job is still open, `plan` says why in the run's summary and starts no agents. If the repository has
  more than 1,000 open pull requests so the guard cannot establish that none belongs to the job, it
  stops without starting agents. If the default branch history is rewritten, the next default-branch
  run replaces the orphaned checkpoint automatically; a checkpoint ref can also be cleared manually
  with `git push origin :refs/notes/agents-JOB`.
* **Caps each run's packages.** By default a scheduled run works on at most 8 packages (`max-packages`
  changes the limit). Remaining changed packages are recorded as left for the next run (in the PR's
  commits, or in `refs/notes/agents-JOB` when a batch needs no edits or fails), untouched deferred
  packages run first, and attempted failures rotate behind untouched packages while staying eligible
  for retry. Explicit `packages` selections that exceed `max-packages` are rejected up front so no
  requested package is silently dropped.
* **Uses the usual defaults.** Dispatch inputs such as `packages`, `all`, `guidance` and `model` fall
  back to their defaults automatically.
* **Keeps `security` findings confidential.** Every scheduled run of `security` (or any job with
  `confidential = true`), on both public and private repositories, requires `readers` to name who may
  read what stays unfixed, encrypts unfixed findings for their SSH keys, and stops before any agent
  begins if none is named.

### What it can cost

* **Idle runs** (nothing changed or a pull request is still open) use only GitHub Actions runner
  minutes for `bcode` and `plan`, and spend nothing on Claude. With `bcode: master`, a run after a
  Bcode change compiles Bcode anew; switching to a release tag or `latest` once a release includes this
  plugin keeps idle runs to seconds.
* **Active runs** invoke Claude on each changed package up to `max-packages` (default 8), plus a second
  review pass unless `review = false`. With a Claude subscription this draws from the account's shared
  limits; with an Anthropic API key it is billed per package run (each pull request and run summary
  reports the estimated API cost). Lowering `max-packages` or running less often (for example weekly
  rather than daily) keeps usage and spend in bounds.

## Reviews and mentions

```text
bcode github-agents init                          # asks whether to add them
bcode github-agents init --jobs review,mention    # adds these two, without asking
```

**`review`** looks at a pull request when it is opened, becomes ready or gets new commits, and when
somebody writes `/bcode review` in it. A second agent checks each finding before it is posted. You get
one review with at most ten comments, which never approves or blocks, and one status comment that is
edited each time and says plainly when nothing was found. After new commits only those are looked at, and
earlier findings that they solve are marked.

**`mention`** answers a line that begins with `/bcode` in a new issue, a comment, a review or a comment at
a line. It says there that it began, and edits that comment until it is done. If files have to change, it
opens a draft pull request for an issue, or pushes to the pull request it was asked in. A second message
goes on where the first ended, because each run reads the whole thread. A pull request from a fork is only
answered, and comments at its lines are not, because GitHub gives that event no secrets.

Without being asked, only pull requests of people with write access are reviewed, and only they can ask
for anything. When a sign-in has no usage left, the comment says so and nothing is repeated by itself.

### Settings

`.github/agents/review.toml`; what you leave out stays as it is here:

```toml
extends = "review"
context = ["AGENTS.md"]              # every agent reads these first; none by default
model = "sonnet"                     # Claude model; its usual one by default
minutes = 30                         # for one agent; there are two
paths = ["**", "!docs/generated/**"] # what is reviewed; the last pattern that fits counts
drafts = false                       # drafts too?
authors = "write"                    # whose pull requests without being asked: "write" or "everyone"
who = "write"                        # who may ask: "triage", "write", "maintain" or "admin"
lines = 3000                         # changed lines; larger ones only when asked
comments = 10                        # at most, in one review
runs_per_day = 20                    # at most, over all pull requests
```

`.github/agents/mention.toml`:

```toml
extends = "mention"
minutes = 45                         # for one agent; a second one looks through changes
who = "write"
edits = ["src/**", "tests/**"]       # what may change; all but `.github` by default
check = "npm test"                   # with the changes, or a list; none by default
check_minutes = 30                   # for one of these commands
runs_per_day = 20                    # at most, over all threads
```

`context`, `model` and `prompt` are for both. A `prompt` of your own takes the place of the bundled one.
These files count as they are on the default branch, so a pull request cannot change its own review. With
`authors = "everyone"` strangers can use up your runs of the day.

`runs_per_day` counts the runs of the last 24 hours, once when a run begins and again right before its
agent does. Runs that begin at the same moment can still go a little beyond it.

The name is in the workflow, as `name: "/bcode"`, so that other comments start no runner. `init --name`
sets it. A name with `@` notifies whoever has it as a login, so one that is taken is refused; `@bcode`
is.

To switch a job off, disable its workflow on the Actions page or delete the file.

### Who it is on GitHub

By default it is `github-actions[bot]`, with the workflow's own token. That has limits:

* Its pushes start no `push` workflows. Workflows for a pull request that it opens or pushes to wait until
  somebody with write access approves them.
* It can open pull requests only if the repository allows that to workflows, which `init` offers.
  Otherwise the answer links to the branch.

To have neither, give the workflow a GitHub App of your own, with write access to contents, issues and
pull requests:

```yaml
    secrets:
      app-id: ${{ secrets.AGENTS_APP_ID }}
      app-private-key: ${{ secrets.AGENTS_APP_PRIVATE_KEY }}
```

or `github-token` with a token of another account. Workflows then start by themselves on what an agent
wrote, with the repository's secrets and before a person has read it. If yours use secrets that such code
must not reach, stay with the default.

### What it is safe against

Text and files of issues and pull requests come from strangers. Each stage of a run is a job with no more
rights than it needs: one decides, one has the agent and can only read, one posts and has no sign-in.

| Danger | What stops it |
| --- | --- |
| A stranger makes it work or push | GitHub's API says what somebody may do. If it does not answer, nothing happens. |
| Code of a fork runs beside secrets | Nothing of a pull request is run. Its files are written down without links, and read. |
| A text gives the agent orders | It can read files and, for `mention`, write some. It has no commands, no network and no token of GitHub. What it returns is checked like a stranger's text. |
| A text is changed after the request | It is left out, and the answer says so. |
| The agent gives away its sign-in | It cannot open files outside of its directory, and a result with the sign-in in it is refused. |
| A pull request changes the rules | Workflows, settings and `context` come from the default branch. |
| A text gets into a shell | Texts are passed as files and variables, never put into a script. |
| What is posted does harm | It notifies nobody, refers to no issue, hides nothing, loads no image and has a limited length. |
| Work gets where it should not | It goes to `agents/issue-…` or the pull request's own branch, never to the default branch, never over other commits, and never into `.github`. |

What remains: somebody may still talk an agent into a wrong review or a bad draft, so a person has to read
both. A sign-in that an agent writes in another form is not recognized.

`check` runs what an agent wrote, maybe misled by a stranger's text, and so there is none by default. Its
job has no secrets and no access to the repository's caches, and what it does to the run's files is
noticed before anything is posted.

## Security problems that stay unfixed

A run on a public repository can be read by everyone: its pull request, log and reports. What the job
`security` finds and does not fix is therefore not in them. The pull request says that there is
something, and the details are encrypted with [age](https://age-encryption.org) for the GitHub logins
named in `readers`, or for the one who started a manual run when `readers` is not set, with the ed25519
or RSA keys of their GitHub account. Every scheduled run of a confidential job—whether the repository
is public or private—requires `readers` and encrypts unfixed findings for those logins, stopping before
any agent begins without it. The pull request has the commands to read it, which work for seven days. A
run also stops before any agent begins if a reader has no such key. On a private repository, a manual
run without `readers` still reports everything in the pull request.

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
`edits = ["**"]` together with `root = true` also allows changes to `.github`.

When an agent changed something, a second one looks through its changes, corrects what is wrong in them
and undoes what the prompt gives no reason for. It sees them with fresh eyes, since the first one tends
to defend them. `review = false` leaves it out.

`tidy` is left out for a package that it would change before the agent begins. Packages are those of the
Cargo workspace; one in the repository's root directory counts only as part of the repository as a whole
(`root = true`). That part is named `repository`, and the `readme` job has it. It never counts as changed:
once a run completes, a later run takes it only with `all`, when `packages` names it, or when
the last run left it or failed at it.

`check` and `setup` run in the workflow job that has the sign-in, but without it in their environment;
`verify` runs in a job that is not given it. A check that runs tests runs what an agent wrote, on the
same machine as the sign-in, which is no protection against code that looks for it. Only let people you
trust start these workflows and change the files they read.
