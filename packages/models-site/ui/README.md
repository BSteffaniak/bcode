# bcode-models-site-ui

HyperChad UI components for the Bcode models catalog site.

`bcode_models_site_ui::pages::home::home` renders the landing page from a
`bcode_model_catalog_models::CatalogDocument`. This crate has no binary; the
[`bcode_models_site`](../README.md) package builds the site from it. To generate the
page, run from the repository root:

```sh
cargo run --release -p bcode_models_site -- gen --output dist
```
