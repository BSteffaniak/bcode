# Machine layers for Bcode and BMUX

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
