# Loading tools on demand

**Experimental and off by default.** Bcode sends the definition of every tool that an agent may use
with every request. That costs input tokens and context space, although most tasks need few of them.
With

```toml
[tools.loading]
mode = "on-demand" # the default is "eager"
```

the model gets only the definitions it needs in nearly every session, and searches for the others.
The mode `eager` sends what Bcode sent before this setting existed, byte for byte.

## What the model gets

* The tools in `tools.loading.always`. By default these are `filesystem.edit`, `filesystem.find`,
  `filesystem.grep`, `filesystem.list`, `filesystem.read`, `filesystem.write` and `shell.run`.
* The tools that ask the user, whatever `always` says: `question` and `question.manage`, and any
  other tool that declares the capability `ask_user`. A turn can always ask without a search. No
  other tool is needed to end a turn, because a turn ends when the model answers without a call.
* Tools whose definition is too large for a search result, because no search could show it.
* `tool.find`, which returns the name, description and input schema of the best matches, and the
  names of further ones. An empty query lists all names.
* `tool.call`, which calls a tool by its name: `{"name": "...", "arguments": {...}}`. The model can
  call a tool that a search returned, or that its instructions name.

`always` can only leave definitions in: a tool in it that the turn may not use is still not sent.

## What stays the same

`tool.call` is an envelope between Bcode and the model. Bcode takes it off while the response
arrives and puts it back on when the conversation is sent again. Everything else sees the real tool
and its real arguments: permission rules and prompts, skills, hooks, plugins, the terminal, the web
view, history, summaries and exports. Only a `tool.call` that names no tool, or has no arguments
object, stays in the history under that name, because nothing was called.

`tool.find` runs in the host, reads nothing but the definitions, and does not ask for permission.

External agents, such as Claude Code or Codex sessions, get their tools as before.

## What a turn can reach

A search and `tool.call` work on the tools that the turn may use, after the agent's tools, the tools
that you switched off, the plan agent's and other read-only restrictions, and a turn's own list of
tools. Any other name gets the answer that there is no such tool.

* A search leaves out what a strict skill does not allow. Tools of connected applications are the
  exception: they can be found. The rules of the skill are judged for every call in any case.
* Permission rules are judged when the tool is called, as in the mode `eager`. A tool that a rule
  denies can therefore be found, and the call is denied.
* Tools of plugins and applications that come or go during a session can be found from the next turn
  on, or no longer.
* When a plugin did not list its tools at the start of a turn, a call of an unknown name asks it once
  more, and runs the tool if it appears and the turn may use it. If the plugin still does not answer,
  the answer to the call says that a plugin is missing.

A wrong name gets similar names as its answer. Wrong arguments get the tool's own error and its input
schema.

## Prompt cache

The start of a request, which is the system prompt and the definitions, stays the same during a
session. A found definition is part of the conversation as the result of the search, and `tools` does
not grow. The description of `tool.find` names the groups of tools to find; these stay as they were in
the first turn of the agent, also when plugins come or go or another agent takes a turn in between. A
daemon that restarts names them again.

A search result is at most as long as `model.tool_output.context_chars` allows, and never over
48 KiB. A definition that does not fit beside the others is named, and a search for its exact name
returns it. One that does not even fit alone is sent from the start. The default of 16,000 characters
is enough for every bundled tool; a much lower limit sends more definitions. If a tool with such a
large definition comes or goes during a session, the start of the request changes.

## Changing the mode

The history has no envelopes, so the mode can change between two turns, and a session that was saved
in one mode goes on in the other. The first request after the change has another start, so the
provider's cache does not help it. Searches that the history already has stay in it.
As with every change of the configuration, a turn that waits for you while the daemon restarts does
not go on under the new one: its calls are not run, and Bcode says so.

## What it saves

Run

```sh
scripts/check-prompt-cache-eval.sh
```

It needs no account. `fixtures/evals/prompt-cache/tool-loading.toml` compares both modes over a loop
that reads twelve files, once with `filesystem.read` sent from the start and once with a search for
it. The fake provider counts words, so read the numbers as a comparison:

| Words of input | First 13 or 14 requests | Written to the cache | One more turn after a restart |
| --- | ---: | ---: | ---: |
| All definitions | 211,679 | 18,974 | 19,158 |
| On demand, tool sent from the start | 74,490 | 8,421 | 8,605 |
| On demand, tool found by a search | 79,523 | 8,617 | 8,801 |

In every request after the first, both modes read what the one before had sent from the cache. The
agent `build` had 94 tools with 141 kB of definitions; on demand it got 11 tools with 12 kB. These
numbers are from December 2026 and change with the bundled tools.

**Whether a strong model does its tasks as well as with all definitions has not been measured.** The
model in this measurement is a script that knows what to search for. The search compares words; it
does not find a tool whose description uses other words than the query.
