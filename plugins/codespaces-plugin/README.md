# GitHub Codespaces machines

Offers [GitHub Codespaces](https://docs.github.com/codespaces) to
[`bcode machine`](../machines-plugin/README.md). A codespace keeps its disk when it is off, and a personal account
has some hours free each month. This uses the installed [`gh`](https://cli.github.com) command and its sign-in, and
OpenSSH's `ssh` and `ssh-keygen`.

```sh
bcode machine login codespaces                          # once, unless gh has the rights already
bcode machine create web --provider codespaces          # 2 processors, 8 GB, for 2 hours without use
bcode machine create web --provider codespaces --size 4-core --hours 4
```

* **Rights.** `login` adds two to the sign-in of `gh`: `codespace`, and `user`, with which GitHub tells your plan
  and what you used of it. GitHub has no smaller right for that. Without `user`, set `allow_paid = true`; see
  [Money](#money). `bcode machine providers codespaces --check` tells whether all of it works.
* **Only Bcode's own.** Codespaces have no labels, so the mark is in their name: `web` is called `web [bcode]` at
  GitHub, with eight more characters where Bcode chose the place. Others are neither shown nor changed, and neither
  is one whose mark you removed there. A name has 31 characters at most.
* **Sizes** are `2-core`, `4-core`, `8-core`, `16-core` and `32-core`, as far as GitHub offers them to you for the
  repository. The smallest is the usual one.
* `bcode machine logs` shows how a machine was made, while it runs. A stop ends its programs and empties
  `/tmp`. Do not rebuild its container: GitHub then keeps only `/workspaces`, and Bcode works in the home directory.
* **Secrets.** Every machine has a token of GitHub's own for the repository that it was made for, and the
  [Codespaces secrets](https://github.com/settings/codespaces) that you allowed for that repository. GitHub does
  not let Bcode leave these out. Bcode names yours before it makes a machine, never their values. Secrets that the
  repository or its organization has come on top, and are not named. Your dotfiles are installed if you turned that
  on there.

## The repository and the image

GitHub makes no codespace without a repository. Bcode never creates one, and never writes to yours for this:

* **In a checkout from GitHub**, it is that repository.
* **Without a project**, it is [`github/codespaces-blank`](https://github.com/github/codespaces-blank), GitHub's own
  template for beginning with nothing.
* `--project OWNER/REPOSITORY` names another one.

Commands reach a codespace only when its image has an SSH server. A repository without a dev container gets GitHub's
usual image, [`mcr.microsoft.com/devcontainers/universal`](https://github.com/devcontainers/images/tree/main/src/universal),
which has one. A repository's own dev container counts when it names that image or the feature
`ghcr.io/devcontainers/features/sshd`. Otherwise the machine is made from the blank template, so that your
repository needs no special file. One that you named with `--project` is refused then, with the reason.

Commands and copies use OpenSSH through a connection of `gh codespace ssh`, with a key that Bcode makes for this
only, in `~/.local/share/codespaces-machines`. Your own keys and `~/.ssh/config` are not used. No token is in an
argument.

## When it stops

GitHub stops a codespace that was not used for a while, and every one
[12 hours after it started](https://docs.github.com/codespaces/about-codespaces/understanding-the-codespace-lifecycle#maximum-lifetime-of-a-codespace).
Nothing prevents the second. `bcode machine start` goes on with the same disk.

* **`--hours` is the time without use**, from 5 minutes to 4 hours, which is
  [the setting that GitHub has for this](https://docs.github.com/codespaces/setting-your-user-preferences/setting-your-timeout-period-for-github-codespaces).
  It is set when the machine is created and cannot be changed later. An organization can make it shorter.
* **An agent that works is not use** in GitHub's sense, unless it prints to a terminal. With your computer off, it has
  the chosen hours after the last connection.
* **While your computer is on**, each connection counts as use and begins the hours again: `open`, `shell`, `run`, and
  the look that Bcode takes at its machines every five minutes. `gh` tells GitHub of it, as it does for everybody. So
  an agent goes on until the 12 hours are over.
* Bcode [stops a machine that nobody uses](../machines-plugin/README.md) after 30 minutes, while your computer is on.
  With it off, a machine whose agent is done runs, and counts, until its hours without use are over.
* Bcode does nothing on the machine to look busy. For work of more than four hours with your computer off, choose
  another provider.

A machine that is off is kept for 7 days, or as many as `keep_days` says, 30 at most; an organization can allow fewer.
`bcode machine list` shows how long. Then GitHub deletes it, with what was not pushed. Each start begins the time
again. It is set when the machine is created.

## Money

Personal accounts have [free use each month](https://docs.github.com/billing/concepts/product-billing/github-codespaces):

| Plan | Core-hours | Hours of the usual size | Storage |
| --- | --- | --- | --- |
| Free | 120 | 60 | 15 GB for the month |
| Pro | 180 | 90 | 20 GB for the month |

After that, an hour costs $0.09 for each processor, and a GB $0.07 a month. These are the list prices of December 2026.

**Bcode refuses what could go beyond the free amount.** Each connection keeps a machine on for as long as it lasts, so
Bcode counts every machine until GitHub stops it, 12 hours after its start. What is left has to last for this one
and for all others of the account that run, before a machine is made, started or used. So a new one of the usual size
needs 24 free core-hours, and one with 8 processors 96. While Bcode checks that and GitHub makes the machine, other
commands of this computer wait.

A machine is also refused when GitHub does not tell what is left or who would pay, or when an organization would.
One that already runs can still be used when only the balance is not known, so that you can save your work. Bcode's
own look every five minutes leaves it alone then, so that GitHub stops it after its hours without use. Stopping and
deleting always work. To allow costs, put this in your own configuration; a repository cannot set it:

```toml
[plugins.config."bcode.codespaces"]
allow_paid = true   # may cost money, yours or an organization's
keep_days = 14      # how long one that is off is kept; 7 without it
```

**Storage** is also counted while machines are off. GitHub tells no size of a single one, only what all of them took on
a day. Bcode assumes that this goes on as yesterday until the last of those there are is deleted, or the month
ends, and refuses to make or start one when that is more than what is left. It cannot know how much a new machine
will store, nor see today what was made or deleted today. GitHub's usual image does not count, the one of your own
dev container does.

What this cannot see either:

* GitHub counts once an hour. Bcode allows for that with machines that run, but not with one that has just stopped.
* Two computers that make a machine in the same moment do not wait for each other.
* When GitHub's answer is lost, a machine may appear a little later, and a second one be allowed meanwhile.

**Without a payment method, GitHub stops at the free amount.** With one, set a
[budget](https://docs.github.com/billing/how-tos/set-up-budgets) for Codespaces, and select “Stop usage when budget
limit is reached”: without that, GitHub only sends a mail and goes on. A budget counts only what is used after it was
created, so in its first month you may pay more than it says.

`bcode machine status` shows the core-hours that are left, the present rate, and when the month begins again. What GitHub
does not tell, it leaves out. That is so for the hours of a single machine, and for how many codespaces may run at once.

## What GitHub's terms allow

As of December 2026, the
[terms for Codespaces](https://docs.github.com/site-policy/github-terms/github-terms-for-additional-products-and-features#codespaces)
say that they are for developing and testing “the software project associated with the repository where GitHub Codespaces
is initiated”. They forbid mining, attacks, offering Codespaces as a service of your own, hosting anything for
production, and a burden on GitHub's servers that is out of proportion to its use. They do not mention agents. GitHub may
watch the use, and end an account's access. In practice:

* An agent that develops a repository in a codespace of that repository does what they describe.
* **Work on another project does not.** So Bcode's own
  [choice of a place](../../docs/machine-placement.md) uses a codespace only for the repository that it is of. When you
  name this provider yourself, for a project that gets the blank template, Bcode warns and goes on. That is for you to
  judge.
* The blank template is for beginning something new. Use other providers for lasting work without a repository.
* The time without use is a setting that they offer, and connections of `gh` count by themselves. Bcode pretends no
  use beyond that.

## Try it for real

This plugin was built and tested with a simulated GitHub. These commands use a little of your free amount:

```sh
bcode machine login codespaces
bcode machine providers codespaces --check
cd ~/some-checkout-from-github
bcode machine create try --provider codespaces --hours 1  # which secrets it gets; how long it takes
bcode machine status                                    # core-hours that are left; compare github.com/settings/billing
bcode machine run try -- 'uname -a; id; echo "$HOME"'
bcode machine run try -- 'exit 3'; echo $?               # 3
bcode machine copy README.md try:                       # and back
bcode machine logs try
bcode machine rename try tried
bcode machine stop tried && bcode machine list          # until when it is kept
bcode machine start tried
bcode machine delete tried
cd / && bcode machine create blank --provider codespaces --hours 1  # from the blank template
bcode machine delete blank
bcode machine task "Add a line to the README." --on codespaces # in the checkout again; delete it afterwards
```

Look at these above all: whether the right `user` is enough to read the usage, whether GitHub makes a codespace of the
blank template over its API, whether a longer agent outlasts its hours while your computer is on, and that
[your codespaces](https://github.com/codespaces) has nothing left in the end.
