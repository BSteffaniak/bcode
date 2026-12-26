#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Bcode models catalog website.

use std::path::PathBuf;
use std::sync::LazyLock;

use bcode_model_catalog::{
    OutputFormat, default_source_dir, load_catalog, load_live_snapshots, merge_live_snapshots,
};
use bcode_model_catalog_models::CatalogDocument;
use hyperchad::app::{App, AppBuilder, renderer::DefaultRenderer};
use hyperchad::color::Color;
use hyperchad::router::Router;

static BACKGROUND_COLOR: LazyLock<Color> = LazyLock::new(|| Color::from_hex("#0d1117"));

/// Default viewport meta tag content for responsive design.
pub static VIEWPORT: LazyLock<String> =
    LazyLock::new(|| "width=device-width, initial-scale=1".to_string());

/// Application router, serving the catalog home page at `/` and `/home`.
///
/// The page shows the curated catalog, read from `packages/model-catalog/catalog` under the working
/// directory if present, otherwise from the build checkout, merged with the live snapshots in
/// [`live_dir_from_env`]. If loading fails, the page shows an empty catalog.
pub static ROUTER: LazyLock<Router> = LazyLock::new(|| {
    Router::new().with_static_route(&["/", "/home"], |_| async {
        let catalog = page_catalog(live_dir_from_env().as_deref())
            .unwrap_or_else(|_| CatalogDocument::empty("unknown", "1970-01-01T00:00:00Z"));
        bcode_models_site_ui::pages::home::home(&catalog)
    })
});

fn page_catalog(
    live_dir: Option<&std::path::Path>,
) -> bcode_model_catalog::Result<CatalogDocument> {
    let mut catalog = load_catalog(&default_source_dir())?;
    if let Some(live_dir) = live_dir {
        merge_live_snapshots(&mut catalog, &load_live_snapshots(live_dir)?);
    }
    Ok(catalog)
}

/// Directory of live snapshots named by `BCODE_MODEL_CATALOG_LIVE_DIR`, if it is set and not empty.
#[must_use]
pub fn live_dir_from_env() -> Option<PathBuf> {
    std::env::var_os("BCODE_MODEL_CATALOG_LIVE_DIR")
        .filter(|value| !value.is_empty())
        .map(Into::into)
}

/// Initialize the application builder with default configuration.
///
/// [`VIEWPORT`] is not applied; pass it to the builder separately.
#[must_use]
pub fn init() -> AppBuilder {
    AppBuilder::new()
        .with_router(ROUTER.clone())
        .with_background(*BACKGROUND_COLOR)
        .with_title("models.bmux.dev".to_string())
        .with_description("Model catalog for Bcode and BMUX".to_string())
        .with_size(1100.0, 700.0)
}

/// Build the application from the provided builder.
///
/// # Errors
///
/// Returns an error if the application fails to build.
pub fn build_app(builder: AppBuilder) -> Result<App<DefaultRenderer>, hyperchad::app::Error> {
    Ok(builder.build_default()?)
}

/// Generate a fresh v1 tree from this checkout, independent of the caller's
/// working directory, live snapshots, remote caches and site runtime.
///
/// # Errors
///
/// Returns an error if `v1` already exists or if input validation or output fails.
/// A failure can leave an empty or partial `v1`; remove it before retrying.
pub fn build_offline_catalog(output_dir: &std::path::Path) -> bcode_model_catalog::Result<()> {
    let source = std::path::Path::new(bcode_model_catalog::CHECKOUT_SOURCE_DIR);
    let target = output_dir.join("v1");
    std::fs::create_dir_all(output_dir)?;
    // Never mix a curated export with stale provider files or live snapshots.
    std::fs::create_dir(&target)?;
    bcode_model_catalog::build_artifacts(source, &target, OutputFormat::PrettyJson)
}

/// Build catalog API artifacts next to the HyperChad-generated static site.
///
/// Artifacts are written to `v1` under `output_dir`, overwriting files of the same name. Sources
/// are read from `packages/model-catalog/catalog` under the working directory if present,
/// otherwise from the build checkout. Live snapshots are merged from the JSON files in `live_dir`;
/// `None` or a nonexistent directory adds none.
///
/// `HyperChad` clears `output_dir` when it generates the site, so call this afterwards.
///
/// The `HyperChad` runner owns the process CLI and rejects unknown flags, so the
/// `bcode-models-site` binary takes `live_dir` from the `BCODE_MODEL_CATALOG_LIVE_DIR` environment
/// variable ([`live_dir_from_env`]) rather than a `--live` argument. This function does not read that
/// variable.
///
/// # Errors
///
/// Returns an error if the source catalog cannot be loaded or validated, a live snapshot cannot
/// be read or parsed, or serialization or file output fails.
pub fn build_catalog_artifacts(
    output_dir: &std::path::Path,
    live_dir: Option<&std::path::Path>,
) -> bcode_model_catalog::Result<()> {
    bcode_model_catalog::build_artifacts_with_live(
        &default_source_dir(),
        live_dir,
        &output_dir.join("v1"),
        OutputFormat::PrettyJson,
    )
}
