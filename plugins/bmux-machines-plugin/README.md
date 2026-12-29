# BMUX machines

Every computer that your [BMUX](https://github.com/BSteffaniak/bmux) is connected to is one of your
[`bcode machine`](../machines-plugin/README.md) machines. There is nothing to set up.

```text
bmux connect --pair                    # once for each computer, as for BMUX itself
bcode machine list                     # they are there
bcode machine run desk uname -a
bcode machine task desk "Fix the tabs."
bcode machine                          # the panel, with what agents there do and say
```

It needs a `bmux` in your `PATH` that knows `bmux remote exec`, here and there. `bcode machine providers` says in one line
when it is missing, too old, or connected to nothing. No other command mentions that.

* **What you see:** a computer that is off, lets this device run no commands, has an older BMUX, or has Windows is in the
  list with that reason.
* **Nobody waits for it:** `list` and the like wait a second at most for `bmux`. A computer that may be off is asked
  meanwhile, and shown as `not known yet` until it answered or 8 seconds have passed. For ten minutes its answer is shown
  and renewed in the same way. A command that names a computer asks it first, and `--all` asks those that seem off. It
  leaves out only what is off then, and says so. When `bmux` is broken or hangs, `list` says so in one line, and
  everything else goes on without it.
* **When `bmux` cannot tell all**, because it does not run, is slow, or one of its plugins does not answer, `list` says that
  computers may be missing, and shows those of before while it is slow. A computer that is missing then is not taken for
  gone. Whatever connects to one waits up to 10 seconds for a new list, as its name may be that of another computer by now.
* **Commands** get exactly their arguments, input, output and exit code. When the connection is lost, the computer is
  asked what became of the command, by an identifier that BMUX runs only once. Nothing is started a second time. If
  the command had succeeded, it still counts as failed, because the end of its output may be missing. When that stays
  unknown for a minute and a half, the message says so and how to ask later.
* **Cancelling** a command, or killing Bcode, ends it there. As with BMUX, a second Ctrl-C kills it. Agents are not part
  of a command: they work on without the connection, and without this computer.
* **`open` and `shell` do not work yet**, because BMUX gives commands no terminal. The panel shows and answers agents, and
  `bmux connect desk` opens a terminal there.
* **They are not Bcode's.** Nothing here stops, resizes or deletes one, sets a time limit, or chooses one by itself.
  See [Computers you already have](../machines-plugin/README.md#computers-you-already-have), also for what is
  put there, for sign-ins, and for a computer that you reach over SSH as well.
* **Names** are those of BMUX. `rename` changes the name there. Bcode knows a paired computer by its host key, so that
  another name or another way to it changes nothing. After `bmux remote reset` there it is a new one.

`bcode bmux-machines reach` is what `bcode machine` runs for each command, and nothing for you to type.

To do without:

```toml
[plugins]
disabled = ["bcode.bmux-machines"]
```

This is not part of the plugin [`bcode.bmux`](../bmux-plugin/README.md), which tells BMUX what the Bcode in a pane is
doing. Either is of use without the other.
