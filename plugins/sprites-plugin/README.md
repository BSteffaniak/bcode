# Fly.io Sprites machines

Offers [Fly.io Sprites](https://docs.fly.io/sprites/sprites-2/overview) to
[`bcode machine`](../machines-plugin/README.md). A sprite sleeps when nothing works on it, with its disk
and, where Fly.io can save their memory, its running programs. It wakes in a second or two when you use it.

```sh
bcode machine create web --provider sprites      # signs in first
bcode machine create web --provider sprites --size large --hours 8
```

You need OpenSSH's `ssh`, and no key of your own at Fly.io. With
[`flyctl`](https://fly.io/docs/flyctl/install/), signing in needs nothing from you.

## Signing in

The first command that names this provider signs in, and so does `bcode machine login sprites`:

* `flyctl` makes a token, “Bcode sign-in”. When nobody is signed in to `flyctl`, that comes first, in your
  browser.
* You choose the organization when you have several. `FLY_ORG=NAME` says it before.
* Without `flyctl`, or when it makes no token, `login` says why, and where you create one to paste. It must have
  no expiry and no other limits, because Fly.io lets only such a token make another.
* An agent's command never begins a sign-in by itself, and neither does one without a terminal. There, only an
  explicit `login` signs in: with a token from standard input, or with `flyctl` when
  nothing comes from there: `bcode machine login sprites </dev/null`.

With that token, Bcode has Fly.io make two of its own. Only these are saved, in `~/.config/bcode`, where only you can
read them:

* **“Bcode machines”** (`sprites-token`) only reaches sprites whose names begin with `bcode-` and that have the label
  `machine=managed`.
* **“Bcode usage”** (`sprites-usage-token`) is for `bcode machine usage`, because Fly.io lets no token that is limited to
  some sprites read what they used. It reads the usage of the whole organization, and nothing else.

**Keep the token that made them**, “Bcode sign-in” or your own: Fly.io's documentation does not say clearly whether they
end with it. It has rights to the whole organization and no end, and Bcode does not save it. Only after a sign-in that
failed, Bcode ends “Bcode sign-in” itself. When you interrupt `login`, one may stay that nobody needs.

`login` names the organization that the token is for. Bcode shows and reaches the machines of one organization
at a time, so it asks before a sign-in to another one replaces the first; without a terminal it refuses, and
you use `logout` before.

To end Bcode's access, revoke “Bcode machines”, “Bcode usage” and “Bcode sign-in”, or the one that you made instead,
among the tokens of the organization's Sprites at [Fly.io](https://fly.io/dashboard). `logout` only forgets the first two
here. Each `login` makes others, and those before are valid until you revoke them.

Commands reach a machine with `ssh`, a key that Bcode makes for this only, and a certificate with another token. That one
works only over SSH and with this key, only runs commands and writes files on Bcode's sprites, and ends after 30
days; Bcode makes the next one in time. All of it is in `~/.config/bcode/sprites-ssh`. Your own keys and
`~/.ssh/config` are not used.

No token ever gets to a machine, into an argument or into a message. `logout` deletes these files. A token in `SPRITE_TOKEN`, where the daemon and your
terminal both have it, is used instead of the saved one, as it is.

## Sleeping

* A sprite sleeps half a minute after its last connection ended.
* While an agent works, or waits for a usage limit after which it goes on by itself, the sprite stays awake,
  also when your computer is off. It sleeps within about a minute after the last one is done. An agent that waits for
  your answer does not keep it awake; it is still there when you answer. One that another agent began counts too.
* While your computer is on, a sprite where every agent waits for a usage limit
  [sleeps until the reset](../machines-plugin/README.md#usage-limits), and is started again then for its usual hours.
  When you use it before, it stays awake until its time is up.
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
* `bcode machine size` gives a sprite another size, larger or smaller. Fly.io applies that when the sprite starts
  from its disk, so what was running on it ends. The disk keeps its size.
* When Bcode [chooses the place](../machines-plugin/README.md#where-machines-run), it goes by the list prices of
  December 2026. A limit in money counts the most that a sprite can cost: everything busy, a full disk, and 20000
  requests an hour that write to the disk. Fly.io has no bound for these, so heavier writing can pass the limit.
* When a sprite cannot be made, Bcode tries no other place, as it cannot be certain that there is none.
* `usage` shows processor and memory hours, and an estimate of the money from the list prices of December
  2026. Fly.io counts some minutes late, and `usage` says when something is missing. It does not tell what is left of a plan.
* Names are stored in small letters, have at most 58 of them, and no two dashes in a row.
* A copy has the size of its source. It is made from a checkpoint, for which the source wakes and which
  stays with it. Fly.io keeps the last 100 of each sprite. The copy wakes once, to get its own time limit.
* A new sprite gets `zstd`, which [packs](../machines-plugin/README.md#packed) need and Fly.io's image lacks.
* Other sprites of the organization are neither shown nor changed. Neither is one of Bcode that lost its label.
* All sprites run in Virginia, in the United States.
