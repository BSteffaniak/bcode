# Bcode docs site

HyperChad documentation site for Bcode.

Generate the static site from the repository root:

```sh
cargo run --release -p bcode_docs_site --bin bcode-docs-site -- gen --output dist
```

Pages are registered in [`ui/src/doc_pages.rs`](ui/src/doc_pages.rs). Their content comes from Markdown files in [`docs/`](../../docs), except the CLI and configuration references, which are generated from the Rust command tree and configuration schema.
