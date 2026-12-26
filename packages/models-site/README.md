# bcode-models-site

Static HyperChad site for browsing the Bcode model catalog.

## Offline catalog export

With dependencies cached, run from the checkout:

```sh
cargo run --offline --locked -p bcode_models_site -- catalog --output dist
```

`catalog` reads only the build checkout's `packages/model-catalog/catalog` sources. It skips
HyperChad startup, network discovery, remote caches and `BCODE_MODEL_CATALOG_LIVE_DIR`.
Use `gen --output dist` instead for the full site with optional live snapshots.
To include them, set `BCODE_MODEL_CATALOG_LIVE_DIR` to the directory holding the
snapshot `.json` files; `gen` has no `--live` flag. Snapshots are merged into the HTML page and
the `v1` JSON files, and copied to `v1/live/`. `gen` deletes everything in the output directory
first.

The canonical catalog writer emits `dist/v1/catalog.json` (the curated
`CatalogDocument` used by the worker for `/api/v1/catalog`), `providers.json`,
`providers/<id>.json` and `search-index.json` under the same `v1` directory.
No additional wrapper or schema is required. For static hosting without the
worker, map `/api/v1/catalog` to `/v1/catalog.json`.

Use a fresh output tree for each export: `catalog` refuses an existing `v1`
rather than mixing in stale files. Publish only after successful exit; discard
partial output on failure. For byte-identical exports keep sources, build
revision (`BCODE_BUILD_GIT_REVISION` at compile time, at least 8 hex digits or it is ignored,
or Git HEAD) and
`BCODE_MODEL_CATALOG_GENERATED_AT` (defaults to `1970-01-01T00:00:00Z`) fixed.
