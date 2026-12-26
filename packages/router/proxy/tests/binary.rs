#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Tests of the `brouter-proxy` binary.

use std::path::Path;
use std::process::Command;

/// There is no Cargo in the `PATH`, so a build would fail with another error.
#[test]
fn up_refuses_a_missing_config_before_it_builds() {
    // Without any `PATH`, the system would still search its usual directories.
    let no_programs = Path::new(env!("CARGO_TARGET_TMPDIR")).join("no-programs");
    std::fs::create_dir_all(&no_programs).expect("the directory should be created");
    let up = |arguments: &[&str], variable: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_brouter-proxy"))
            .env_clear()
            .env("PATH", &no_programs)
            .env("BROUTER_CONFIG", variable)
            .arg("up")
            .args(arguments)
            .output()
            .expect("brouter-proxy should run");
        assert!(!output.status.success());
        String::from_utf8_lossy(&output.stderr).into_owned()
    };

    for (error, named_by) in [
        (up(&["--config", "typo.toml"], ""), "--config"),
        (up(&[], "typo.toml"), "BROUTER_CONFIG"),
    ] {
        assert!(
            error.contains("typo.toml") && error.contains(named_by),
            "{error}"
        );
    }
    let built = up(&["--config", "Cargo.toml"], "typo.toml");
    assert!(!built.contains("toml"), "{built}");
}
