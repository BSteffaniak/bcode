# Machine layers for Bcode and BMUX

[Layers](../../plugins/machines-plugin/README.md#profiles-and-layers) for machines on which agents work
on these two projects. With a checkout in `~/bcode`:

```toml
[plugins.config."bcode.machines"]
profile = "dev"

[plugins.config."bcode.machines".layers.rust]
script = "~/bcode/scripts/machine-layers/rust.sh"

[plugins.config."bcode.machines".layers.bcode]
needs = ["rust"]
repository = "https://github.com/BSteffaniak/bcode"
script = "~/bcode/scripts/machine-layers/bcode.sh"

[plugins.config."bcode.machines".layers.bmux]
needs = ["rust"]
repository = "https://github.com/BSteffaniak/bmux"
script = "~/bcode/scripts/machine-layers/bmux.sh"

[plugins.config."bcode.machines".profiles.dev]
layers = ["bcode", "bmux"]
copy_of = "base"
```

```text
bcode machine prepare base           # once; takes about an hour
bcode machine create work            # as often as you like
bcode machine prepare base --again   # newer checkouts, builds and programs for later machines
```
