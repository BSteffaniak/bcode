# Bcode docs site UI

HyperChad UI components for the Bcode documentation site.

The `bcode_docs_site` package (`packages/docs-site`) builds the site from this crate.

Pages are registered in `DOC_PAGES` in `src/doc_pages.rs`, and sidebar sections in `DOC_SECTIONS`. Markdown page sources live in the repository's `docs/` directory. The CLI and configuration references are generated from `bcode_cli` and `bcode_config`; their examples and introductory text are in `src/pages/docs.rs`.

To test both crates and generate the static site, run from the repository root:

```sh
cargo test -p bcode_docs_site_ui -p bcode_docs_site
cargo run --release -p bcode_docs_site --bin bcode-docs-site -- gen --output dist
```
