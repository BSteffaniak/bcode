# Fly.io Sprites machines

Offers [Fly.io Sprites](https://docs.fly.io/sprites/sprites-2/overview) to
[`bcode machine`](../machines-plugin/README.md). A sprite sleeps when nothing works on it, with its disk
and, where Fly.io can save their memory, its running programs. It wakes in a second or two when you use it.

```sh
bcode machine login sprites
bcode machine create web --provider sprites
bcode machine create web --provider sprites --size large --hours 8
```

You need OpenSSH's `ssh`, and neither `fly` nor a key of your own at Fly.io.

## Signing in

`login` asks for a token that you create at `https://fly.io/dashboard/ORGANIZATION/sprites/tokens`, without
an end or other limits. With it, Bcode has Fly.io make a token that only reaches sprites whose names begin
with `bcode-` and that have the label `machine=managed`, and that may read what was used. Only that one is saved, in
`~/.config/bcode/sprites-token`, which only you can read. Yours is not needed any more, and `login` offers to
revoke it.

`login` names the organization that the token is for. Bcode shows and reaches the machines of one organization
at a time, so it asks before a sign-in to another one replaces the first; with `--token-stdin` it refuses, and
you use `logout` before. Each `login` makes another “Bcode machines” token. The one before is valid until you
revoke it at Fly.io.

Commands reach a machine with `ssh`, a key that Bcode makes for this only, and a certificate with a second token. That one
works only over SSH and with this key, only runs commands and writes files on Bcode's sprites, and ends after 30
days; Bcode makes the next one in time. All of it is in `~/.config/bcode/sprites-ssh`. Your own keys and
`~/.ssh/config` are not used.

No token ever gets to a machine, into an argument or into a message. `logout` deletes these files; revoke
“Bcode machines” at Fly.io to end the token itself. A token in `SPRITE_TOKEN`, where the daemon and your
terminal both have it, is used instead of the saved one, as it is.

## Sleeping

* A sprite sleeps half a minute after its last connection ended.
* While an agent works, or waits for a usage limit after which it goes on by itself, the sprite stays awake,
  also when your computer is off. It sleeps within about a minute after the last one is done. An agent that waits for
  your answer does not keep it awake; it is still there when you answer. One that another agent began counts too.
* When the machine's Bcode cannot tell whether an agent works, because it is too slow or some of its sessions are damaged,
  the sprite stays awake as if one did, but not past the end, and for at most 12 hours after the last use.
* Bcode 0.0.1-alpha.1 cannot tell that an agent waits for a usage limit. With it, the sprite sleeps meanwhile.
* `--hours` says for how long agents may do so, 2 hours when you do not say it. After that the sprite sleeps although an agent
  works, with the work kept, and wakes when you use it. `bcode machine extend web --hours 4` lets the agent go
  on, also when the sprite sleeps already. Without it, the agent only goes on while you are connected.
* The service does not keep a sprite awake for programs in the background. So every command that reaches
  one starts a small [watcher](src/awake.sh) there, unless it runs. It asks the machine's Bcode four times a minute
  and takes a lease of up to five minutes with `sprite-env keep-awake`, which never reaches past the end. That is in
  `~/.local/state/bcode/ends` there, in UNIX seconds by the clock of the machine, and read at each look. A
  later time in it extends it. Without that file, the watcher stops 12 hours after the last use.
* Every command that reaches an awake sprite is a use, also the looks of `bcode machine status` and of the panel of
  machines. While you leave the panel open, those 12 hours begin again and again.
* Other programs that you leave in the background sleep with the sprite and go on when it wakes. To keep one going,
  run `sprite-env keep-awake --for 1h` there while no agent works. A sprite has only one lease, and the last one counts: as soon as
  an agent works, the watcher replaces yours with its own, and ends that when the agent is done.
* `list` and `status` wake none, so they cannot tell the time that is left. `stop` has one sleep at once.
* An open connection keeps a sprite awake and costs money, also when nothing happens on it, and without any end.
  Close a `shell` or `open` that you do not need. Fly.io also counts a command that still runs there after its connection broke. When
  one does not fall asleep, `bcode machine stop` helps.
* Fly.io cannot always save the memory of one that sleeps, and may lose it. Turning one off at Fly.io always does. Its disk stays,
  its programs have ended, and `stop`, `list` and `status` say so.

## Good to know

* Sizes are `small`, `default` and `large`; `bcode machine providers sprites` shows what they cost. Awake,
  you pay for the processors and memory in use, and about $0.07 an hour for a full disk of 100 GB. Asleep, you pay only for the disk, about $0.02 a month for each GB.
* `usage` shows processor and memory hours, and an estimate of the money from the list prices of December
  2026. Fly.io counts some minutes late, and `usage` says when something is missing. It does not tell what is left of a plan.
* Names are stored in small letters, have at most 58 of them, and no two dashes in a row.
* A copy has the size of its source. It is made from a checkpoint, for which the source wakes and which
  stays with it. Fly.io keeps the last 100 of each sprite. The copy wakes once, to get its own time limit.
* A new sprite gets `zstd`, which [packs](../machines-plugin/README.md#packed) need and Fly.io's image lacks.
* Other sprites of the organization are neither shown nor changed. Neither is one of Bcode that lost its label.
* All sprites run in Virginia, in the United States.
