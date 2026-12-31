# BMUX machines

Every computer that your [BMUX](https://github.com/BSteffaniak/bmux) is connected to is one of your
[`bcode machine`](../machines-plugin/README.md) machines. There is nothing to set up.

```text
bmux connect --pair                    # once for each computer, as for BMUX itself
bcode machine list                     # they are there
bcode machine run desk uname -a
bcode machine task desk "Fix the tabs."
bcode machine open desk                # Bcode there, on this terminal
bcode machine shell desk               # a shell there
bcode machine                          # the panel, with what agents there do and say
```

It needs a `bmux` in your `PATH` that knows `bmux remote exec`, here and there. `bcode machine providers` says in one line
when it is missing, too old, or connected to nothing. No other command mentions that. The one here also has to know
`--key`, or no paired computer can be used, which `list` says of each. For `open` and `shell` both have to know
`--terminal`.

* **What you see:** a computer that is off, lets this device run no commands, has an older BMUX, or has Windows is in the
  list with that reason. Only one that does not answer is `stopped`.
* **Nobody waits for it:** `list` and the like wait a second at most for `bmux`. A computer that may be off is asked
  meanwhile, and shown as `not known yet` until it answered or 8 seconds have passed. For ten minutes its answer is shown
  and renewed in the same way. A command that names a computer asks it first, and `--all` asks those that seem off. It
  leaves out only what is off then, and says so. When `bmux` is broken or hangs, `list` says so in one line, and
  everything else goes on without it.
* **When `bmux` cannot tell all**, because it does not run, is slow, or one of its plugins does not answer, `list` says that
  computers may be missing, and shows those of before while it is slow, also right after a restart. A computer that is missing then is not taken for
  gone. Whatever connects to one waits up to 10 seconds for a new list, as its name may be that of another computer by now.
* **Commands** get exactly their arguments, input, output and exit code. When the connection is lost, the computer is
  asked what became of the command, by an identifier that BMUX runs only once. Nothing is started a second time. If
  the command had succeeded, it still counts as failed, because the end of its output may be missing. When that stays
  unknown for a minute and a half, the message says so and how to ask later.
* **Cancelling** a command, or killing Bcode, ends it there. As with BMUX, a second Ctrl-C kills it. Agents are not part
  of a command: they work on without the connection, and without this computer.
* **`open` and `shell`**, also from the panel, give the program there your terminal, by `bmux remote exec --terminal`: its
  size follows yours, and Ctrl-C is for the program there. Such a terminal ends with its connection. You are told so, and
  what had it is ended there within a minute, while agents work on: `open` shows them again. When the BMUX there gives
  commands no terminal, or lets this device run none, one sentence says that and what helps. `bmux connect desk` works
  all the same, and its terminals outlive the connection.
* **Only the computer that you mean** gets anything. Whatever is sent names a paired computer by its host key too, which
  BMUX checks before it sends. So another one that has the name meanwhile hears nothing. One that a plugin of BMUX adds,
  such as over SSH, has no key in BMUX and is known by its name alone.
* **They are not Bcode's.** Nothing here stops, resizes or deletes one, sets a time limit, or chooses one by itself.
  See [Computers you already have](../machines-plugin/README.md#computers-you-already-have), also for what is
  put there, how `bcode machine clear` takes it away again, for sign-ins, and for a computer that you reach over SSH as well.
* **Names** are those of BMUX. `rename` changes the name there. Bcode knows a paired computer by its host key, so that
  another name or another way to it changes nothing. After `bmux remote reset` there it is a new one.

`bcode bmux-machines reach` is what `bcode machine` runs for each command, and nothing for you to type.

* **The same everywhere:** whichever terminal Bcode was started in, also a pane of another BMUX or of Bterm, it asks your
  usual BMUX. One server of Bcode answers all of your terminals, so the pane that happened to start it does not matter. That
  BMUX need not be as new as the program: `bmux` does itself what an older server does not know.

To use another BMUX:

```toml
[plugins.config."bcode.bmux-machines"]
program = "bmux"     # a name in your PATH, or an absolute path
server = "auto"      # your usual one; "inherit" for that of the pane which started Bcode's server, or the
                     # absolute path of a runtime directory
```

These settings count in your own configuration only, not in that of a repository, as they name a program to run.

To do without:

```toml
[plugins]
disabled = ["bcode.bmux-machines"]
```

This is not part of the plugin [`bcode.bmux`](../bmux-plugin/README.md), which tells BMUX what the Bcode in a pane is
doing. Either is of use without the other.
