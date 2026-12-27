#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use std::sync::Arc;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("catalog")) {
        let usage = "usage: bcode-models-site catalog --output <dir>";
        let flag = args.next().ok_or(usage)?;
        let output = args.next().filter(|arg| !arg.is_empty()).ok_or(usage)?;
        if (flag != "--output" && flag != "-o") || args.next().is_some() {
            return Err(usage.into());
        }
        bcode_models_site::build_offline_catalog(std::path::Path::new(&output))?;
        return Ok(());
    }

    let runtime = switchy::unsync::runtime::Builder::new().build()?;
    let runtime = Arc::new(runtime);
    let app = bcode_models_site::init()
        .with_viewport(bcode_models_site::VIEWPORT.clone())
        .with_router(bcode_models_site::ROUTER.clone())
        .with_runtime_handle(runtime.handle());

    bcode_models_site::build_app(app)?.run()?;

    // `gen` clears its output directory first, so the artifacts can only follow it.
    if let Some(output_dir) = static_output_dir_from_args() {
        bcode_models_site::build_catalog_artifacts(
            &output_dir,
            bcode_models_site::live_dir_from_env().as_deref(),
        )?;
    }

    Ok(())
}

/// Mirror `HyperChad`'s `gen --output <dir>` argument so catalog artifacts land beside the site.
///
/// Only flags `HyperChad` itself accepts may appear on the command line; its `clap` parser runs
/// before this and rejects anything else.
fn static_output_dir_from_args() -> Option<std::path::PathBuf> {
    let mut args = std::env::args().skip(1);
    if !std::env::args().skip(1).any(|arg| arg == "gen") {
        return None;
    }
    while let Some(arg) = args.next() {
        if arg == "--output" || arg == "-o" {
            return args.next().map(Into::into);
        }
        if let Some(value) = arg.strip_prefix("--output=") {
            return Some(value.into());
        }
    }
    None
}
