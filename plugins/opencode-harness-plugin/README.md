# OpenCode managed harness plugin

Runs [OpenCode](https://opencode.ai) sessions in Bcode through the shared `harness/v1` contract.
OpenCode keeps its own models, accounts and tools; this plugin is not a model provider.
Checked against OpenCode `2.6.7`, which is also the oldest version it works with. Versions of the
1.x line have another API.

## What works

| | OpenCode in Bcode |
|---|---|
| Find the program and its version | Yes. A missing program is not offered; an old version is listed as unsupported and never started |
| Start and resume | Yes. A resumed conversation needs the same project and the same or a newer OpenCode version |
| Send | Yes, once: OpenCode takes each message ID only once, also after a crash |
| Steer a running turn | Yes. The model reads the message at its next call |
| Interrupt | Yes, with the subagents that run. Messages that the model did not get yet are withdrawn, and the session says so |
| Model | At the start and from the next model call on, as `provider/model` or `provider/model#variant` |
| Agent | OpenCode's default, or `agent` in the settings below. Plan mode switches to OpenCode's `plan` agent |
| Permission mode | Default, accept edits, plan |
| Text and reasoning | Live |
| Tools and their results | Yes |
| Usage limits | The session [goes on after the reset](../../docs/managed-external-sessions.md#usage-limits): limits of OpenCode's free models and Go plan, of ChatGPT subscriptions, and others whose provider says when they end. A budget or used-up credit only ends the turn |
| Usage and cost | For each model call, subagents included. The cost is left out where OpenCode does not know the price |
| Permission questions | In Bcode, for one call at a time, also those of subagents. No answer means no |
| A project's own OpenCode configuration | Not loaded unless you allow it, see [below](#a-projects-own-configuration) |
| Questions of the agent | Text and choices, one field after another. Forms with other fields are cancelled, and the session says so |
| Bcode's own tools | Yes, those that OpenCode has no equal for |
| Subagents and the turns that OpenCode starts for their results | Shown while the server runs |
| Sign-in | `opencode auth login` in your terminal. The sign-in of your own OpenCode works too, unless Bcode has [its own database](#the-shared-database). Some models work without an account |
| Verified sign-in, proof that everything has settled | Unsupported: OpenCode does not tell |
| Help from a parent agent | Unsupported |
| Import of old OpenCode conversations | Not part of this plugin |

## The private server

* Each conversation has its own `opencode serve` process on a loopback port that the system picks,
  with a random password. It ends with the conversation, and also when Bcode dies, because it ends
  as soon as its standard input closes. A server that you started, or that OpenCode shares between
  its programs, is never contacted.
* The process gets a fixed list of environment variables (locale, user directories, proxies). API keys
  are not on it. Accounts stay in OpenCode's data directory; Bcode never reads or copies them.
* Model lists and the sign-in state come from a server that is started for the question and ended
  after it.
* Your OpenCode automations do not run in these servers. OpenCode shares the work on due automations
  between all its processes, though. If one of Bcode's servers gets to a due one first, it puts it off
  by an hour, and your own OpenCode runs it then.
* Opening a conversation, and each step of a sign-in, has 25 seconds in all, because the host waits
  30 seconds.

## The shared database

By default, Bcode's conversations are in the same database as those of your own OpenCode, so that a
sign-in you already have keeps working. **This has a risk.** OpenCode marks a running turn in that
database, and its background service, which your own `opencode` starts, goes on with every marked turn
that no longer runs. It would do so outside of Bcode: you see nothing of it in Bcode, and your own
OpenCode's permission rules apply, without Bcode's questions.

* When a conversation is closed or Bcode ends normally, the plugin stops the turn and its subagents
  first and waits up to 1.5 seconds for that. Then nothing is left marked. What does not stop in that
  time stays marked, as after a crash.
* After a crash of Bcode, of OpenCode or of the machine, the mark stays until the conversation is
  opened in Bcode again. If your own OpenCode's service starts before that, it goes on with the turn.
* When Bcode opens the conversation again, it ends the marked turns. OpenCode has no call for that, so
  the plugin starts a server that can use no model and wakes the turn there, which fails at once. The
  conversation then says that the server ended. If OpenCode's service was faster, the plugin leaves
  the turn alone and says so, also when the turn is already done.
* The policies of your own configuration win over the plugin's. If they allow a model provider, and
  `enabled_providers` counts as that, the second server could go on with the turn. The plugin then wakes
  nothing: the mark stays, and the session says so.
* A subagent that ran in the background during a crash cannot be taken back: OpenCode has no way to do
  it. Its service may still go on with that subagent and with the turn that its result starts. The
  session says so.

To rule this out, give Bcode a database of its own with `own_database = true`. It is in a data directory of
its own, `bcode/opencode` inside your OpenCode's data directory, and your own OpenCode does not open it.
It has its own accounts, so you sign in once more through Bcode. OpenCode takes over an old `auth.json`
only from the directory that a new database is in, so yours is not taken over.

**Before you change this setting, resume and close the conversations that you still need.** That ends
what a crash left marked. A conversation cannot be resumed from the other database; it then says which
setting it needs.

## Permissions

OpenCode allows by default what no rule forbids. In Bcode, its tools that read, search or change files,
run commands or reach out ask first, also where a rule of OpenCode allows it, such as `git status*`.
Bcode's [agent rules](../../docs/permissions.md) then decide, or you. What runs without a question is
what only reaches something that asks by itself: skills, subagents, scripts of tool calls, questions and
to-do lists. Not covered is what OpenCode does outside of its tools, such as the plugins, MCP servers and
formatters of your global configuration.

* **Every "deny" stays**, those of a subagent's own rules included. OpenCode's `explore` cannot edit,
  whatever the mode is.
* **The permission mode holds for all subagents at once**, also for those that already run. "Accept
  edits" allows an edit only if the rules of the agent that asks allow it and Bcode's rules do not deny
  any of its files. "Plan" refuses what OpenCode's `plan` agent may not do.
* **OpenCode asks for edits and for whole new files in the same way.** Bcode's `write` and `edit` rules
  both count for them: only what both allow runs without a question, and what either denies is refused.
  `"filesystem.edit" = false` stops them as `"filesystem.write" = false` does. When one edit changes
  several files, the rules have to allow each of them.
* **`grep` and `glob` are refused in a directory below which a `read` rule can deny something**, because
  Bcode does not see the single files. With `"**/.env*" = "deny"` that is every directory. The agent then
  gets Bcode's `filesystem.grep` and `filesystem.find`, which leave out what is denied, and the refusal
  [names them](../../docs/permissions.md#deny-rules-and-the-settings-of-native-agents). Where a rule can
  only ask about something below the directory, the search asks. OpenCode learns which tools of Bcode it
  has when the conversation opens, so close and open it after a change of agent or rules.
* **OpenCode's experimental `cd` tool does not run.** It would move the directory that relative paths start
  from, and Bcode would judge them by another place.
* **A rule that you saved with "always" in OpenCode does not count in Bcode.** It is asked again.

The plugin does this with OpenCode's policies (`experimental.tool.auto` and
`experimental.permission.save`). If your own OpenCode configuration has a policy for one of these, yours
wins: what it allows runs without a question, and Bcode's rules do not see it. The session then shows a
warning that names the policy.

OpenCode 2.6.7 asks for the programs in a command line. It finds none in `cd . > FILE` and would run it
without a question, though it empties the file. Bcode's servers therefore load a small OpenCode plugin
that puts the empty command `:` in front of every command line. Every call then asks, also those from a
script, and Bcode shows and judges the line as the agent wrote it.

* If your OpenCode rules deny all of `shell` and allow only some commands, allow `:` too. Otherwise
  OpenCode refuses every command in Bcode.
* If OpenCode does not run this plugin, for example because a `plugin.use` policy of yours forbids it, no
  conversation starts, and an open one takes no further message. The session names the plugin and the
  policy.
* On Windows, where a shell may not know `:`, the agent has no `shell` tool.

Commands run with your own `XDG_DATA_HOME`, not with the one that Bcode gives to its server. Commands in
the background end with the server, also when Bcode or OpenCode crashes: OpenCode's process daemon, which
runs them, stops as soon as its server is gone. A program that a command detaches from itself, as `setsid`
does, can go on.

## A project's own configuration

A project can bring its own `opencode.json` and `.opencode` directory. OpenCode loads plugins from there
as soon as the project is opened, and starts the MCP servers and formatters that it names, all without a
question. Bcode therefore does not load a project's configuration. This also leaves out the project's
agents, skills, commands and permission rules, and your personal additions for the project in
OpenCode's configuration directory. Your global configuration and the project's `AGENTS.md` or
`CLAUDE.md` are still used.

Set `project_config = true` for an instance if you trust all projects that you open with it. A policy in
a project's configuration can then also lift Bcode's questions.

## When something breaks

* If the server ends or its events stop, the session is disconnected, its state is unknown, and the
  output has a gap. A running turn gets no end, because nobody knows it.
* If the answer to a message is lost, the plugin looks whether OpenCode has the message. If that
  cannot be told, the message is reported as uncertain, the server is ended so that it cannot start
  later, and the message is not sent again.
* A lost answer to a permission question is handled the same way.
* A message that steers a turn too late is not lost: OpenCode gives it to the model in a turn of its own,
  and that turn's end is its end.
* Messages that a crash left undelivered are withdrawn at the next resume. OpenCode would otherwise add
  them to the next message.

## Configuration

Add an instance through the setup action in the TUI's `/model` picker, which looks for `opencode` on
`PATH`. Or declare it in `bcode.toml` (see
[declarative configuration](../../docs/managed-external-sessions.md#declarative-configuration-and-local-native-registrations)),
with OpenCode's data directory as both namespaces:

```toml
[plugins.config."bcode.harness"]
enabled = true

[plugins.config."bcode.harness".instances.opencode]
enabled = true

[plugins.config."bcode.harness".instances.opencode.instance]
instance_id = "opencode"
plugin_id = "bcode.opencode-harness"
executable = "/home/me/.local/bin/opencode"
config_namespace = "/home/me/.local/share/opencode"
auth = { provider_id = "bcode.opencode", profile = "native", credential_namespace = "/home/me/.local/share/opencode", custody = "native_managed" }
```

Settings of the plugin itself are optional. `agent` names the OpenCode agent of new and resumed
conversations; the other two are explained above:

```toml
[plugins.config."bcode.opencode-harness".instances.opencode]
executable     = "/home/me/.local/bin/opencode"
data_dir       = "/home/me/.local/share/opencode"
agent          = "build"
own_database   = false  # a database and a sign-in of Bcode's own; see above before you change it
project_config = false  # load the project's own OpenCode configuration
```

The data directory must be called `opencode`, because OpenCode only takes the directory above it
(`XDG_DATA_HOME`). Another data directory is another set of accounts and conversations.

To turn the plugin off, add `bcode.opencode-harness` to `[plugins] disabled`.

## Tests

* `cargo nextest run -p bcode_opencode_harness_plugin` runs against `tests/fixtures/opencode_server.py`,
  a stand-in that speaks the public API.
* `tests/harness/native.rs` (ignored by default) runs the installed OpenCode with a model provider
  that the test serves on the loopback address. It needs no account and costs nothing:

  ```sh
  cargo test -p bcode_opencode_harness_plugin --test harness -- --ignored
  ```

  It uses the `opencode` on `PATH`, or the one that `BCODE_NATIVE_OPENCODE_EXECUTABLE` names.
