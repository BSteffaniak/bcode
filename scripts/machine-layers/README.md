# Machine layers for Bcode and BMUX

[Refresh Boat base](../../.github/workflows/machine-base.yml) checks both master revisions every
six hours. The `machine-base` GitHub environment must be restricted to the `master` branch.
Set `BOAT_BASE_ID` and `BOAT_API_KEY` (only the managed `base` sandbox; `sandbox.read`,
`sandbox.resume`, `sandbox.stop`, `ssh`). Run `python3 scripts/machine-layers/setup-r2.py` on the
maintainer's Mac with `gh`, `aws` and the existing R2 store configured. It checks `layers/v2/catalog.json` and
sets `MACHINE_STORE_URL`, `MACHINE_STORE_ACCESS_KEY_ID` and `MACHINE_STORE_SECRET_ACCESS_KEY`.
Use a dedicated object read/write key for that private bucket. No personal agent sign-ins are needed.

## Refreshing layers

Scheduled and manual runs publish incremental layers. Without storage credentials a scheduled
check verifies Boat access only. Use `check_only` to record a plan and report whether preparation
is needed without starting the machine. The job summary shows layer progress, reused and published
bytes, and final verification. To try the result with the local config below and the same store,
run `bcode machine create trial --profile dev --plain`.

The first plan conditionally creates `machine-base/plans/<run-id>.json` in R2 with the triggering
Bcode commit, BMUX master commit and exact `rustc` release from Rust's stable channel manifest.
Full and failed-job retries use the same pins. CI passes
Rust's version as `build_input`; the Rust layer saves the version under `.cargo` so both builds use
it even with a floating `rust-toolchain.toml`. Leave that field unset locally to accept published
versions and install stable when building from scratch. Use the same scripts and archive rules;
the CI template adds pins and verification without rewriting the scripts.

The GitHub run number is the generation, not the attempt. An unchanged graph skips the build
and preparation jobs. A BMUX-only change can reuse Rust and Bcode; replacing Rust invalidates
both dependents. `force` requests all layers for a new generation. A retry can reuse work already
published in that generation. CI checks the three `layers/v2/receipts/<generation>/<name>.json`
objects against `layers/v2/catalog.json`, including dependency IDs, platform, pins and byte counts.
Partial progress survives failure; a newer Boat generation blocks stale retries even with `force`.
Never run another preparation against the same builder during a refresh.

The builder disk is mutable. Cleanup failures do not roll back publication. Only future machines
receive the refresh. Run `bash scripts/machine-layers/test-refresh.sh` from the repository root
for offline tests (Bash, Python 3.11+, jq and sha256sum); all external services are mocked.
`bash scripts/machine-layers/test-bcode-tools.sh` checks the installed check tools offline
(downloads and Cargo are mocked; Bash, GNU tar and gzip are used).

## Tools for checks

The `bcode` layer installs the tools that this repository's own checks require. They are not in
`rust.sh`, so machines for other Rust repositories do not get them. Each is installed at
`~/.local/bin/<tool>` unless that exact path already reports the pinned version; the paths in
the `keeps` list below carry them into packed machines.

- `clippier` `0.5.0` runs `clippier fmt`. No prebuilt binary is published, so it is built once
  from crates.io with `--locked --no-default-features --features format`; Cargo checks the crate
  checksum.
- `cargo-nextest` `0.9.155` is the prebuilt `x86_64-unknown-linux-gnu` or
  `aarch64-unknown-linux-gnu` archive from its GitHub release, checked against the SHA-256 that
  release publishes in its `.sha256` file.
- `taplo` `0.10.0` is the prebuilt Linux archive from its GitHub release. That release publishes
  no checksum, so the script pins the archive's SHA-256.

To raise a version, change its `*_version` variable at the top of `bcode.sh` and update the
matching archive SHA-256 in the architecture selection below it (`taplo`'s constant also needs
the new archive's `sha256sum`). For `clippier`, adjust the feature list only if a check uses
another command; the formatting command needs `format`. If a tool moves out of `~/.local/bin`,
update `keeps` here and in `ci.toml.in` as well.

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
keeps = [
    ".local/bin/bcode",
    ".local/bin/clippier",
    ".local/bin/cargo-nextest",
    ".local/bin/taplo",
    ".local/state/machine-base-bcode",
]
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
