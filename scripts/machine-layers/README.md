# Machine layers for Bcode and BMUX

[Refresh Boat base](../../.github/workflows/machine-base.yml) checks both master revisions every
six hours. The `machine-base` GitHub environment must be restricted to the `master` branch.
Set `BOAT_BASE_ID` and `BOAT_API_KEY` (only the managed `base` sandbox; `sandbox.read`,
`sandbox.resume`, `sandbox.stop`, `ssh`). Run `python3 scripts/machine-layers/setup-r2.py` on the
maintainer's Mac with `gh`, `aws` and the existing R2 store configured. It checks the bucket and
sets `MACHINE_STORE_URL`, `MACHINE_STORE_ACCESS_KEY_ID` and `MACHINE_STORE_SECRET_ACCESS_KEY`.
Use a dedicated object read/write key for that private bucket. No personal agent sign-ins are needed.

## Publication and rollout

Schedules and manual dispatch default to **v1** (the existing combined Boat pack). The first v1
refresh requires an existing pack. Without storage credentials a scheduled check verifies Boat
access only. Select **v2** in `workflow_dispatch` to publish incremental layers independently
of the v1 index and revision marker. Start with `check_only`: this checks access, records a plan
and reports whether preparation is needed without starting the machine. Then dispatch a new v2
run without `check_only`. Inspect the job summary for layer progress, reused/published bytes and
final verification. Try `bcode machine create trial --profile dev --composable --plain` with the
local config below and the same store. Check which layers were restored: partial matches can
fall back to v1. To stay on v1, omit `--composable` and use the default publication choice.

The first plan conditionally creates `machine-base/plans/<run-id>.json` in R2 with the triggering
Bcode commit, BMUX master, the exact `rustc` release from Rust's stable channel manifest, publication
mode and (v1 only) the starting pack ID. Full and failed-job retries use the same pins. CI passes
Rust's version as `build_input`; the Rust layer saves the version under `.cargo` so both builds use
it even with a floating `rust-toolchain.toml`. Leave that field unset locally to accept published
versions and install stable when building from scratch. Use the same scripts and archive rules;
the CI template adds pins and verification without rewriting the scripts.

- **v1:** A changed pack or newer publication makes a retry a no-op, including with `force`.
- **v2:** The GitHub run number is the generation, not the attempt. Preparation checks the builder
  and catalog for each layer. A BMUX-only change can reuse Rust and Bcode; replacing Rust
  invalidates both dependents. `force` requests all layers for a new generation. A retry can
  reuse work already published in that generation. CI checks the three
  `layers/v2/receipts/<generation>/<name>.json` objects against `layers/v2/catalog.json`, including
  dependency IDs, platform, pins and byte counts. Partial progress survives failure; a newer Boat
  generation blocks stale retries. Never run another preparation against the same builder during
  a refresh. A v1 rebuild can invalidate v2 builder marks, so the next v2 run may rebuild more.

The builder disk is mutable. Cleanup failures do not roll back publication. Only future machines
receive the refresh. Run `bash scripts/machine-layers/test-refresh.sh` from the repository root
for offline tests (Bash, Python 3.11+, jq and sha256sum); all external services are mocked.

## Local config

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
