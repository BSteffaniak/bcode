# bcode-model-discovery

Generated live model catalog discovery commands.

## Usage

From the repository root:

```sh
cargo run -p bcode_model_discovery -- bedrock --regions us-east-1,us-west-2 --output target/model-live/bedrock.json
cargo run -p bcode_model_discovery -- xai --output target/model-live/xai.json
```

`--output` is required for both commands.

To merge the snapshots into built catalog artifacts, pass their directory to `--live`:

```sh
cargo run -p bcode_model_catalog -- build --output target/model-catalog --live target/model-live
```

### `bedrock`

Uses the standard AWS SDK credential chain to call `ListFoundationModels`. Regions come from
`--regions` (comma-separated) or, if it is omitted, `BCODE_MODEL_DISCOVERY_BEDROCK_REGIONS`.

Pricing comes from the public AWS Price List. By default, a region whose price list cannot be
loaded does not fail the command, and no pricing is taken from that region. With
`--require-pricing`, the command fails without writing a snapshot if any region's price list
cannot be loaded or matches none of that region's models. Individual models may still be unpriced.

### `xai`

Takes the API key from `--api-key` or, if it is omitted, `XAI_API_KEY`. The snapshot does not
include pricing.

### Snapshot timestamp

The snapshot's generation time is read from `BCODE_MODEL_DISCOVERY_GENERATED_AT`, then
`BCODE_MODEL_CATALOG_GENERATED_AT`. If neither is set, it is `1970-01-01T00:00:00Z`.

Snapshots emitted by this crate are generated artifacts and should not be committed to source control.
