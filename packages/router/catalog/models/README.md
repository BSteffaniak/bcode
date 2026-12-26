# brouter_catalog_models

Serde-compatible model metadata types for brouter:

- fallback catalog data: `CatalogFile`, `CatalogModelMetadata`
- override modes: `MetadataOverrideMode`
- resolved metadata and provenance: `ResolvedModelMetadata`, `MetadataProvenance`, `MetadataSource`

The catalog entries and the code that loads them are in [`brouter_catalog`](../README.md). To set overrides, see `metadata_overrides` in the [configuration reference](../../docs/config.md).
