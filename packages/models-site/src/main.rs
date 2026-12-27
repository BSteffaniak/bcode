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

    let output_dir = static_output_dir(&std::env::args().skip(1).collect::<Vec<_>>())?;

    let runtime = switchy::unsync::runtime::Builder::new().build()?;
    let runtime = Arc::new(runtime);
    let app = bcode_models_site::init()
        .with_viewport(bcode_models_site::VIEWPORT.clone())
        .with_router(bcode_models_site::ROUTER.clone())
        .with_runtime_handle(runtime.handle());

    bcode_models_site::build_app(app)?.run()?;

    // `gen` clears its output directory first, so the artifacts can only follow it.
    if let Some(output_dir) = output_dir {
        bcode_models_site::build_catalog_artifacts(
            &output_dir,
            bcode_models_site::live_dir_from_env().as_deref(),
        )?;
    }

    Ok(())
}

/// The directory that `HyperChad`'s `gen` writes to, so that catalog artifacts land beside the site.
/// `None` for other commands.
///
/// Only flags `HyperChad` itself accepts may appear on the command line; its `clap` parser runs
/// afterwards and rejects anything else.
///
/// # Errors
///
/// `gen` names no directory. `HyperChad` would write to one inside its own sources.
fn static_output_dir(args: &[String]) -> Result<Option<std::path::PathBuf>, &'static str> {
    let has = |wanted: &[&str]| args.iter().any(|arg| wanted.contains(&arg.as_str()));
    if !has(&["gen"]) || has(&["-h", "--help"]) {
        return Ok(None);
    }
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let value = if arg == "--output" || arg == "-o" {
            args.next().map(String::as_str)
        } else if let Some(value) = arg.strip_prefix("--output=") {
            Some(value)
        } else if let Some(value) = arg.strip_prefix("-o") {
            Some(value.strip_prefix('=').unwrap_or(value))
        } else {
            continue;
        };
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            return Ok(Some(value.into()));
        }
    }
    Err("usage: bcode-models-site gen --output <dir>")
}

#[cfg(test)]
mod tests {
    use super::static_output_dir;

    fn output(args: &[&str]) -> Result<Option<std::path::PathBuf>, &'static str> {
        let args: Vec<_> = args.iter().map(ToString::to_string).collect();
        static_output_dir(&args)
    }

    #[test]
    fn every_form_of_the_output_option_is_read() {
        for args in [
            &["gen", "--output", "dist"][..],
            &["gen", "--output=dist"],
            &["gen", "-o", "dist"],
            &["gen", "-odist"],
            &["gen", "-o=dist"],
        ] {
            assert_eq!(output(args), Ok(Some("dist".into())), "{args:?}");
        }
    }

    #[test]
    fn only_generating_needs_a_directory() {
        assert!(output(&["gen"]).is_err());
        assert!(output(&["gen", "--output"]).is_err());
        for args in [&["serve"][..], &["clean"], &[], &["gen", "--help"]] {
            assert_eq!(output(args), Ok(None), "{args:?}");
        }
    }
}
