# BMUX integration

Tells the [BMUX](https://github.com/BSteffaniak/bmux) pane that Bcode runs in what its session is
doing. The plugin is bundled and enabled by default. It registers nothing without the
`BMUX_SHELL_MARKER` that BMUX gives its panes, and Bcode works the same with and without it.

| Bcode                                | BMUX shows                             |
| ------------------------------------ | -------------------------------------- |
| works on a turn                      | working                                |
| waits for an approval or an answer   | blocked, with what is asked            |
| is done                              | idle, and finished if it worked before |
| failed the last turn                 | idle, with `Failed:` and the reason    |
| has a session title                  | the title of the pane                  |

BMUX alerts for a pane that needs an answer or finished, by default only while you are not looking
at it. You choose how in BMUX, under
[`[plugins.settings."bmux.agents".notify]`](https://github.com/BSteffaniak/bmux/blob/master/plugins/agents-plugin/README.md#alerts).
Bcode's own [desktop notifications](../../docs/inbox.md#notifications) are separate; with both on,
one request can notify twice.

An approval is reported with the name of its tool, never with its arguments. A question is reported
with its text, which BMUX can show in a notification. A question that the agent does not wait for
counts only once the agent has stopped working, so it does not hide a later approval.
The title of a session that was never named is the first words of its prompt.

To turn the integration off:

```toml
[plugins]
disabled = ["bcode.bmux"]
```

BMUX still recognizes Bcode by its process and its screen then.

## Other computers

That Bcode's agents work on the computers that BMUX is connected to is the matter of
[another plugin](../bmux-machines-plugin/README.md), which can be disabled apart from this one.

## Restoring sessions

A BMUX session that is restored opens the same Bcode sessions. This plugin has no part in that:
Bcode itself speaks the host-independent
[protocol](https://github.com/BSteffaniak/bmux/blob/master/docs/application-resurrection.md) of
BMUX's application resurrection plugin, configured by `[tui.session_resurrection]`.

## How it reports

The plugin writes the report of BMUX's agents plugin to the terminal, between two frames and only
when the status changed:

```text
OSC 2 ; <title> BEL
OSC 633 ; bmux ; <$BMUX_SHELL_MARKER> ; agent ; <state> ; <base64 "bcode"> ; <base64 message> BEL
```

BMUX gives each pane its own `BMUX_SHELL_MARKER` and removes the sequence from the output. Bcode
opens no connection and expects no answer, so a BMUX that is slow or has no agents plugin does not
hold it up. On a normal exit, Bcode takes the report and the title back. If it is killed or ends
with an error, BMUX drops the report on its own, but the title stays until something else sets it.

## Known limits

* A terminal started from a BMUX pane, such as tmux or a new terminal window, inherits
  `BMUX_SHELL_MARKER`. Bcode then sets the title of that terminal, and the report does not reach the
  pane.
* Switching in one pane from a working session to an idle one looks to BMUX as if the work finished.
  BMUX alerts for it if you leave the tab right after that.

## The hook

The TUI side knows nothing of BMUX: a plugin with a terminal frontend registers a
`PluginTuiStatusReporter`, and declares `tui_frontend = true` if it has no other terminal
contribution.
