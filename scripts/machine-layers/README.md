# Machine layers for Bcode and BMUX

[Refresh Boat base](../../.github/workflows/machine-base.yml) checks both master revisions every
six hours. The `machine-base` GitHub environment must be restricted to the `master` branch.
Set `BOAT_BASE_ID` and `BOAT_API_KEY` (only the managed `base` sandbox; `sandbox.read`,
`sandbox.resume`, `sandbox.stop`, `ssh`). Run `python3 scripts/machine-layers/setup-r2.py` on the
maintainer's Mac with `gh`, `aws` and the existing R2 store configured. It checks the bucket and
sets `MACHINE_STORE_URL`, `MACHINE_STORE_ACCESS_KEY_ID` and `MACHINE_STORE_SECRET_ACCESS_KEY`.
Use a dedicated object read/write key for that private bucket. No personal agent sign-ins are needed.

Manual dispatch supports `check_only` (no resume) and `force`. Without storage credentials a
scheduled check verifies Boat access only. The first refresh requires an existing Boat pack.
The layer builds, Clippy, exact revision checks and installed program smoke tests gate packing;
this does not depend on the general CI workflow. Bcode uses the triggering commit. The first
plan saves BMUX master and the starting pack ID in `machine-base/plans/<run-id>.json` in R2.
Full and failed-job retries use that same plan, even if either branch advances. A changed pack
or a newer publication makes a retry a no-op, even with `force`. Dispatch a new run for new
commits. Do not prepare the same pack manually during a refresh. Failure before publication
leaves the previous index entry usable; the builder disk itself is mutable. After publication,
cleanup failures do not roll back the pack. Only future machines receive the refresh.

[Layers](../../plugins/machines-plugin/README.md#profiles-and-layers) for machines on which agents work
on these two projects. With a checkout in `~/bcode`:

```toml
[plugins.config."bcode.machines"]
profile = "dev"

[plugins.config."bcode.machines".layers.rust]
script = "~/bcode/scripts/machine-layers/rust.sh"
always = "command -v cc pkg-config >/dev/null || { sudo apt-get update -q && sudo apt-get install -y -q build-essential libssl-dev pkg-config; }"
keeps = [
    ".cargo",
    "${RUSTUP_HOME:-$HOME/.rustup}",
    ".local/bin/rustc-slots",
    ".local/bin/settle-target",
    ".local/bin/trim-target",
]
exclude = [".cargo/credentials*", "share/doc", "target/.rustc_info.json"]

[plugins.config."bcode.machines".layers.bcode]
needs = ["rust"]
repository = "https://github.com/BSteffaniak/bcode"
script = "~/bcode/scripts/machine-layers/bcode.sh"
keeps = [".local/bin/bcode", ".local/state/machine-base-bcode"]
later = ["bcode/target"]                 # Cargo waits for it

[plugins.config."bcode.machines".layers.bmux]
needs = ["rust"]
repository = "https://github.com/BSteffaniak/bmux"
script = "~/bcode/scripts/machine-layers/bmux.sh"
keeps = [".local/bin/bmux", ".local/state/machine-base-bmux"]
later = ["bmux/target"]

[plugins.config."bcode.machines".profiles.dev]
layers = ["bcode", "bmux"]
copy_of = "base"
```

```text
bcode machine prepare base           # once; takes about an hour
bcode machine create work            # as often as you like
bcode machine prepare base --again   # newer checkouts, builds and programs for later machines
```
