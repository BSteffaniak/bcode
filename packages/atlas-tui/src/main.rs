#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! `bcode-atlas`: Bcode on a zoomable plane, attached to the installed Bcode's daemon.

use std::process::ExitCode;

use bcode_atlas_tui::{AtlasArgs, LaunchError};
use clap::Parser;

fn main() -> ExitCode {
    let args = AtlasArgs::parse();
    match bcode_atlas_tui::run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bcode-atlas: {error}");
            match error {
                LaunchError::Usage(_) => ExitCode::from(2),
                LaunchError::Daemon(_) | LaunchError::Session(_) | LaunchError::Io(_) => {
                    ExitCode::FAILURE
                }
            }
        }
    }
}
