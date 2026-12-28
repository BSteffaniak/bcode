# Your auth broker on Fly.io

```sh
bcode broker up --on fly                 # or --choice ams, for a region near you
```

This needs [`flyctl`](https://fly.io/docs/flyctl/install/), signed in with `flyctl auth login`. The command
says what it costs, who pays and who can read the sign-ins there, and asks before it makes anything: an app of its own named `bcode-broker-…`, with
one small machine that is always on and one volume of 1 GB. At list price this is about 3.50 USD a
month. Everything else is the same as [in any other place](../broker-plugin/README.md).

`up` and `update` never make a second one by themselves: if the app is gone, they ask again. They also show the new cost and
ask before the machine gets another `size` or `memory`. `flyctl`
has to be signed in to the account that has the app. With another one, `bcode broker down` says so
instead of taking the app for deleted.

`bcode broker down` deletes the app with its volume. Volumes have snapshots, which Fly.io keeps for some
days by default; end the keys at their services if that matters to you.

These settings count only in your own configuration, not in that of a repository:

```toml
[plugins.config."bcode.fly-broker"]
organization = "personal"  # who pays; needed only with several
region = "ams"
size = "shared-cpu-1x"
memory = "512mb"
```

The machine runs an image of Ubuntu that is named by its content, so that it changes only with Bcode. Its
start script is the administrator there, because the volume belongs to that one; the broker runs as a
user without any such rights.

An organization of your own is best: everybody in it could read what the broker holds. The threat
model is in [Where a broker runs](../../docs/broker-places.md).
The [setup by hand](../../docs/auth-broker-fly.md) with an image of your own still works, beside this.
