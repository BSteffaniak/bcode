# SSH machines

Makes a computer you already reach with `ssh` one of your [`bcode machine`](../machines-plugin/README.md)
machines. It uses the installed `ssh` command with your own `~/.ssh/config`, keys and agent. This
computer also needs `sh` and `base64`, which Windows does not come with.

```text
bcode machine add me@studio.local       # called "studio.local"
bcode machine add build-box --name big  # a name from ~/.ssh/config works too
bcode machine open big code/project
bcode machine rename big studio         # only here, not on the computer
bcode machine providers ssh --check     # whether each of them answers
bcode machine delete big                # off the list; the computer keeps everything
```

* `add` installs Bcode there when it is missing, in `~/.local`, and changes nothing else. Your
  Bcode configuration, Git author and credentials, which new machines get, are left out unless
  [`providers.ssh`](../machines-plugin/README.md#computers-you-already-have) says otherwise.
  `--claude subscription` or `--claude broker` signs Claude Code in as well, which replaces the
  sign-in it has there.
* Linux and macOS computers work, with any login shell. They need `sh`, `base64` and, to install
  Bcode, `curl`, `tar` and `sha256sum` or `shasum`. Releases are for x86_64 and ARM64, those for
  Linux built against glibc.
* A computer that asks for a password or a host key confirmation works in commands that you run in a
  terminal. Keys with an agent are easier: several commands connect more than once.
* The list is in `~/.local/share/ssh-machines`, or in `$XDG_DATA_HOME/ssh-machines` when that is
  set, which `bmux machine` shares. A lock beside it keeps two commands from losing each other's changes.
* Bcode cannot create, copy, start or stop these computers, nor set when they stop.
