# brouter_catalog

Curated fallback model catalog for brouter. For configured models, this catalog is only used when provider APIs/cache, the model's own settings, and user overrides do not provide metadata. An `input_cost_per_million` or `output_cost_per_million` of `0` in a model's own settings means free; leave a price out so that the catalog can supply it.

It also adds its entries for a configured provider as routeable models, named `<provider id>/<upstream model>`, unless that provider already has the upstream model configured or discovered. Setting `allow_fallback_catalog = false` under `[router.metadata]` stops these additions, but configured models still get fallback metadata.

Entries match on exact provider kind, provider family, and upstream model name. The family is `anthropic` for `anthropic` providers, `openai` for `openai-codex` providers and for `open-ai-compatible` providers whose `base_url` contains `openai.com`, and the provider ID for other `open-ai-compatible` providers.

The entries are in [`data/`](data/) and are embedded at compile time. In Rust, load them with `FallbackCatalog::embedded()` and look one up with `find`. See the [configuration reference](../docs/config.md) for metadata overrides.
