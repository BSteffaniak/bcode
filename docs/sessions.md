# Go on with a session

```sh
bcode --continue    # the last session of the project you are in; also -c
bcode sessions      # choose from all sessions
```

In Bcode, `/sessions` and `/resume` open the same list.

## The list

Every row tells the title, what the session does (`works`, `waits for you` or `idle`), when it was
last active, its agent, its model and its project. The sessions of the project you are in come first,
and the newest first. A project is a Git repository with all its worktrees, or else one directory.

Type to search. A session is found when each word is somewhere in its row, in its directory or in its
id, such as `codex waits` or `web claude`. `origin:APP` finds the sessions that an app made.

| Key | Action |
| --- | --- |
| `Enter` | Go on with the session |
| `Tab` | All projects, or only this one |
| `Alt+C` | Copy the session into a new one |
| `Alt+P` | Show older sessions, when there are more than the list has |
| `Ctrl+F` | Search in the conversations |
| `Ctrl+N` | Begin a new session |
| `Ctrl+R`, `Ctrl+D` | Rename or delete |

What you typed before the list was on the screen does not count there. The selection stays at its
session while more sessions arrive, so `Enter` opens what you saw.

The keys can be [changed](tui-keybindings.md#session-picker). The list has the newest 2,048 sessions,
and that many more each time you ask for older ones.

## What Enter does

* **A session of Bcode or of an agent that Bcode runs** opens with its history at once. An agent whose
  process ended is started again behind it. You can write meanwhile: what you send waits, and goes to
  the agent when it is ready. When another window starts the agent already, this one waits for it.
* **When the agent cannot go on**, the history stays, and a sentence says why. An agent that is only
  signed out goes on once you have signed in with its own program and open the session again. When the
  session has lost its agent for good, Bcode asks you for a model before your next message goes out. It
  never goes on with its own agent by itself, and your text stays in the input.
* **A session begun with an agent's own program** in this directory says `from Claude Code, opens as a
  copy`, or whichever program it is. Bcode [imports](session-import-plugins.md) it and goes on with your
  model of Bcode. The other program's own session stays as it was. Each time the list opens, it looks
  for new ones and reads only logs that changed since, at most 500 of each program, the newest first.
  When there are more, the next opening goes on with them.
  What an agent wrote for a session of Bcode is not listed twice, as long as the agent took the
  session's identity from Bcode, as Claude Code does. Other agents choose their own, so there the
  session can appear a second time.
* **A session on a [machine](../plugins/machines-plugin/README.md)** says `on NAME, seen 5 min ago`. It
  opens on that machine, in this terminal, and starts the machine when it sleeps. When you leave it, you
  are back where you were.

Showing the list never connects to a machine and never wakes one. It shows what Bcode saw there last.
`bcode machine status` looks again.

## For plugins

A plugin that knows of Bcode sessions in other places provides `elsewhere-sessions/v1`, declared in
`packages/session/elsewhere/bpdl/elsewhere-sessions.bpdl`. It answers from what it already knows, and must
not wait for a place. Each session comes with the arguments with which Bcode's program goes on with it.
The list asks once when it opens and shows its other rows without waiting for the answer.
