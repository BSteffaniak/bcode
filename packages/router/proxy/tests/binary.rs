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

/// A stand-in for Cargo names the binary that it built. Older ones are beside `brouter-proxy`
/// and on the `PATH`.
#[cfg(unix)]
#[test]
fn up_starts_the_binary_that_cargo_built() {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join("up-starts-the-built-binary");
    if directory.exists() {
        std::fs::remove_dir_all(&directory).expect("the old directory should be removed");
    }
    std::fs::create_dir_all(&directory).expect("the directory should be created");
    // A shell writes the scripts: a file that this process has open for writing could be
    // inherited by a process of another test, and could then not be run.
    let script = r#"
        mkdir built
        printf '%s\n' '#!/bin/sh' 'echo "built $*" > "$OUT/started"' > built/brouter
        printf '%s\n' '#!/bin/sh' 'echo "old $*" > "$OUT/started"' > brouter
        printf '%s\n' '#!/bin/sh' 'echo "$*" > "$OUT/cargo-arguments"' \
            'echo "{\"target\":{\"name\":\"brouter\"},\"executable\":\"$OUT/built/brouter\"}"' > cargo
        chmod +x built/brouter brouter cargo
    "#;
    let written = Command::new("/bin/sh")
        .args(["-ec", script])
        .current_dir(&directory)
        .status()
        .expect("the shell should run");
    assert!(written.success());
    let proxy = directory.join("brouter-proxy");
    std::fs::hard_link(env!("CARGO_BIN_EXE_brouter-proxy"), &proxy)
        .expect("the binary should be linked");

    let output = Command::new(&proxy)
        .env_clear()
        .env("PATH", &directory)
        .env("OUT", &directory)
        .args(["up", "--backend-port", "4321", "--proxy-port", "0"])
        .output()
        .expect("brouter-proxy should run");

    let read = |name: &str| std::fs::read_to_string(directory.join(name)).unwrap_or_default();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{error}");
    assert_eq!(read("started"), "built serve --port 4321\n", "{error}");
    assert!(read("cargo-arguments").starts_with("build "), "{error}");
}

/// Starts `serve` on a free port and returns the address it logs.
fn listening_address(arguments: &[&str], variable: Option<&str>) -> std::net::SocketAddr {
    use std::io::BufRead as _;
    let mut command = Command::new(env!("CARGO_BIN_EXE_brouter-proxy"));
    command
        .env_clear()
        .env("NO_COLOR", "1")
        .args(["serve", "--port", "0"])
        .args(arguments)
        .stdout(std::process::Stdio::piped());
    if let Some(host) = variable {
        command.env("PROXY_HOST", host);
    }
    let mut proxy = command.spawn().expect("brouter-proxy should run");
    let output = std::io::BufReader::new(proxy.stdout.take().expect("output"));
    let address = output
        .lines()
        .map_while(Result::ok)
        .find(|line| line.contains("brouter-proxy listening"))
        .and_then(|line| line.rsplit_once("addr=")?.1.trim().parse().ok());
    proxy.kill().expect("brouter-proxy should stop");
    proxy.wait().expect("brouter-proxy should stop");
    address.expect("the proxy should log its address")
}

#[test]
fn serve_listens_on_loopback_unless_configured() {
    for (arguments, variable, host) in [
        (&[][..], None, "127.0.0.1"),
        (&[], Some("0.0.0.0"), "0.0.0.0"),
        (&["--host", "0.0.0.0"], None, "0.0.0.0"),
        (&["--host", "127.0.0.1"], Some("0.0.0.0"), "127.0.0.1"),
    ] {
        let address = listening_address(arguments, variable);
        assert_eq!(address.ip().to_string(), host, "{arguments:?} {variable:?}");
    }
}

#[test]
fn an_address_that_does_not_parse_is_an_error() {
    let output = Command::new(env!("CARGO_BIN_EXE_brouter-proxy"))
        .env_clear()
        .env("PROXY_HOST", "localhost")
        .output()
        .expect("brouter-proxy should run");
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("PROXY_HOST"), "{error}");
}
