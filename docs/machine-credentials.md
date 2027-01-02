# Credentials of machines

`bcode machine` can make two credentials that all your machines share. This page tells where they are and
how to replace or end one, first of all one that somebody else may have seen.

## When one was exposed

```text
bcode machine credentials
bcode machine credentials revoke github
```

The first shows what there is and which machines have it. The second ends one at its service at once, and
then deletes it here and on every machine that can be reached. It asks first and says what stops working;
`--yes` skips the question. Name the fingerprint instead of the kind when there are several.

A token that you piped in also ends wherever else you use it: `gh auth token | bcode machine github-login`
gave machines the sign-in of `gh` on this computer, and a CI may have the same token.

It can be stopped. To go on, name the fingerprint, as `bcode machine credentials` shows it, and not the kind:
if you made another sign-in meanwhile, `revoke github` would end that one. If the service has ended the
credential by then, this only deletes what is left of it here and on machines. If only you said that it has
ended, it is checked once more where a copy is left.

For Claude, end the token yourself on [claude.ai](https://claude.ai/settings/claude-code), or under
Settings > Account, "Where you're logged in": Anthropic documents no way for a program to do it. Bcode
shows the page and asks whether you did. Without a terminal, say it afterwards with
`bcode machine credentials revoke claude --done`.

Machines get no other sign-in by themselves then, also not the one of `gh` on this computer. There are two
ways to give them one for GitHub:

* `bcode machine github-login` makes another one for machines.
* `github = "host"` in the [settings](../plugins/machines-plugin/README.md#github) gives them this computer's own.

For Claude, `bcode machine claude-token` makes another one. `bcode machine sync --all` then gives it to your
machines, which have none any more.

## Changing to another one

```text
bcode machine claude-token
```

This saves another one, as when the account of the first has used up its week. It is tested, and you are told
whose it is, where the service tells that, and whether it can be used now or from when on. A token of
`claude setup-token` tells nobody whose it is: compare the fingerprint in the list. Then the machines that have
an older one are named, and you are asked whether they get the new one.

* `--yes` gives it to them without a question, unless it cannot be used now.
* Without a terminal, as when the token is piped in, nothing is asked. The command that gives it is shown.
* `github-login` does the same for GitHub.

`bcode machine credentials give claude` gives the one that is in use at any time later. It says of each machine
whether it has it now, could not be reached, or is stopped and gets it when it starts. When some did not get
it, the same command goes on. Sign-ins that did not come from here stay as they are. Agents that run use the new
one a few seconds later, without a restart. Nothing is ended by this: `replace` and `revoke` do that.

Where [something speaks against credentials](../plugins/machines-plugin/README.md#where-credentials-stay-here), a machine
with an older one loses it and gets no new one, unless the settings of its provider name that credential.

A token that was used by somebody else may have made more access for them. Look at the security log and
the keys of the account too.

When a [broker](../plugins/auth-broker-plugin/README.md) has API credit, machines can
[go on with that](../plugins/machines-plugin/README.md#api-credit-at-the-limit) while the subscription is at its limit.

## Which there are

| Kind | Made by | What it can do | Ends by itself | How it is ended |
| --- | --- | --- | --- | --- |
| `github` | `bcode machine github-login` | your repositories and their workflows, or what the token that you piped in can do | not, unless GitHub says when | by Bcode, through GitHub's endpoint for that. GitHub sends the owner a mail |
| `claude` | `bcode machine claude-token` | Claude Code on your subscription | after a year | by you, on the page above |

Newer versions of `gh` make a sign-in that ends after some hours and is renewed on the computer it is on.
Machines cannot do that, so Bcode asks for one that lasts. GitHub may still set an end. It is then shown
when the sign-in is made and in the list, and `open` and `start` tell of a credential that ends within
two weeks.

Other credentials do not come from here and are not listed. `bcode accounts` shows all
[sign-ins](../plugins/machines-plugin/README.md#sign-ins), these two included, and which machines have them.
Beside those there are this computer's own `gh` sign-in, which private
machines may get as long as you saved none for them and none was ended, what the [settings](../plugins/machines-plugin/README.md#other-credentials)
name, and the access that a broker gives.

## Where they are

| Where | What |
| --- | --- |
| `github-machines-token.json` and `claude-token` in Bcode's configuration directory | the ones that machines get |
| `machines/credentials` in Bcode's state directory | what is known of each, by its fingerprint, without the secret. Under `secrets`, those that were replaced and are still valid, so that they can be ended |
| `~/.config/bcode/machine/credentials/github` on a machine, and the settings of `gh` | its copy for Git and `gh` |
| `env` in Claude Code's `settings.json` on a machine | its copy for Claude Code |
| `~/.config/bcode/machine/sign-ins` on a machine | what it got of other sign-ins, and how each is taken back |
| `machines/credentials/copies.json` in Bcode's state directory | the names of the sign-ins that you allowed to be copied |

Only you can read these files. On a machine, every program that you run there can. A snapshot, and a copy
of a machine that was not [prepared](../plugins/machines-plugin/README.md) for that, has the credentials that the machine had: they stay in
there until they are ended at their service.

## The list

```text
$ bcode machine credentials
github  5d1f09ab  GitHub sign-in  of me, made 2026-12-27                    in use                on web, api
github  a1b2c3d4  GitHub sign-in  of me, made 2026-03-02, ended 2026-12-27  revoked               on old (stopped)
```

The fingerprint is the beginning of a hash. It tells two credentials apart and says nothing about them. The
running machines are asked what they have. For the others, what they got last is remembered, and
"may have it" stands where nobody noted that, as for machines that were set up by an earlier version.
When not everything about one is known, such as when no enabled plugin can end it, its state says why.
`--json` prints the credentials for programs.

`--check` also asks the services whether each can be used now, such as `used up until 2026-12-29 15:00 UTC`.
Claude Code tells that only by answering a question, which uses a little of your plan.

| State | |
| --- | --- |
| in use | new machines get it |
| new, not in use yet | `replace` was interrupted, and the same command goes on. Or `github-login` or `claude-token` could not check or save it: run it again, and end this one with `revoke` |
| replaced, still valid | a newer one is in use, and this one was not ended |
| still valid, not known whether in use | the file with the one that is in use cannot be read |
| forgotten here, still valid | `--forget` deleted the copy here |
| expired | the time it was made for is over |
| revoked | its service refuses it |
| revocation accepted, not confirmed | its service agreed, but was not seen to refuse it yet. `revoke` looks again |
| ended by you on its page | you said so, and nothing here could check it |

## Replacing one

```text
bcode machine credentials replace github
```

1. It says which machines get the new one and what stops working, and asks.
2. You sign in once more. The new credential is checked, and is then the one that machines get.
3. Every running machine that had the old one gets the new one, and it is tried there.
4. Only then the old one is ended.

Machines that are stopped or asleep get the new one when they are next started or opened from here. They
do not hold up the end of the old one.

It can be stopped anywhere. The same command goes on from there, without another sign-in. When a machine
cannot be reached, or the new one does not work there, the old one stays valid and the command says which
machines still need it. One that is used up does not take the place of the old one either. An agent that works
meanwhile goes on with the new one, so the question names those. Claude Code (tested with 2.1.358) reads it
again while it runs, also within an answer, but needs up to two seconds for that. What it asks for in that time
still uses the old one, and fails if that is ended by then. Send the message again in that case.

## Forgetting one

`bcode machine github-login --forget` and `bcode machine claude-token --forget` delete only the copy on this
computer. The credential stays valid, and machines keep it.

The [control panel](../plugins/machines-plugin/README.md#the-control-panel) shows the same list and does the
same with `T`.
