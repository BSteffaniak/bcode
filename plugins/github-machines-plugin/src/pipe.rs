//! [dumbpipe](https://github.com/n0-computer/dumbpipe), which reaches computers that take no
//! incoming connections. It only carries SSH, which protects itself.
use crate::github::Failure;
use sha2::{Digest as _, Sha256};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

const VERSION: &str = "0.40.4";
/// The published builds with their checksums, as in `machine.yml`.
const BUILDS: [(&str, &str, &str); 4] = [
    (
        "linux",
        "x86_64",
        "579cca9f0a52fe5ffff4e5872afa70c5d7c35f9400e271d5fdfc2f2eb0799d46",
    ),
    (
        "linux",
        "aarch64",
        "71da64f13fec9f429626ea42df36d91fbed3b3b8e8dedd4038f41661d0eed9d7",
    ),
    (
        "macos",
        "aarch64",
        "5d445cc123d9d615ae12f0e2a8e98d256cbc0692ff43b44d7418df6abccb6a77",
    ),
    (
        "macos",
        "x86_64",
        "4152777ec2a53aa625db23eaeb0315d01f8c06074c7564f0970f079a5ca60c99",
    ),
];

/// The program in `home`, downloaded when it is not there yet.
pub fn ensure(home: &Path) -> Result<PathBuf, Failure> {
    let program = home.join(format!("dumbpipe-{VERSION}"));
    if program.exists() {
        return Ok(program);
    }
    let (system, machine) = (std::env::consts::OS, std::env::consts::ARCH);
    let sum = BUILDS
        .iter()
        .find(|(os, arch, _)| (*os, *arch) == (system, machine))
        .map(|(_, _, sum)| *sum)
        .ok_or_else(|| {
            Failure::new(
                "pipe_failed",
                format!("GitHub machines cannot be reached from {system} on {machine}"),
            )
        })?;
    let system = if system == "macos" { "darwin" } else { system };
    let address = format!(
        "https://github.com/n0-computer/dumbpipe/releases/download/v{VERSION}/dumbpipe-v{VERSION}-{system}-{machine}.tar.gz"
    );
    install(home, &program, &address, sum).map_err(|error| {
        Failure::new(
            "pipe_failed",
            format!("could not install dumbpipe: {error}"),
        )
    })?;
    Ok(program)
}

fn install(home: &Path, program: &Path, address: &str, sum: &str) -> Result<(), String> {
    let run = |command: &mut Command| {
        let output = command.output().map_err(|error| error.to_string())?;
        if output.status.success() {
            return Ok(());
        }
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    };
    // Its own directory, because another process may do the same.
    let new = home.join(format!("dumbpipe-new-{}", std::process::id()));
    bcode_confined_fs::create_private_dir_all(&new).map_err(|error| error.to_string())?;
    let archive = new.join("archive");
    let result = run(Command::new("curl")
        .args(["-fsSL", "--retry", "2", "-o"])
        .arg(&archive)
        .arg(address))
    .and_then(|()| std::fs::read(&archive).map_err(|error| error.to_string()))
    .and_then(|bytes| {
        if hex::encode(Sha256::digest(&bytes)) == sum {
            Ok(())
        } else {
            Err("the download does not match its checksum".to_owned())
        }
    })
    .and_then(|()| {
        run(Command::new("tar")
            .arg("-xzf")
            .arg(&archive)
            .arg("-C")
            .arg(&new))
    })
    .and_then(|()| {
        std::fs::rename(new.join("dumbpipe"), program).map_err(|error| error.to_string())
    });
    let _ = std::fs::remove_dir_all(&new);
    result
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn only_the_expected_download_is_installed() {
        let home = tempfile::tempdir().expect("home");
        let source = home.path().join("source");
        std::fs::create_dir(&source).expect("source");
        std::fs::write(source.join("dumbpipe"), "program").expect("program");
        let archive = home.path().join("archive.tar.gz");
        let packed = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(&source)
            .arg("./dumbpipe")
            .status();
        assert!(packed.expect("tar").success());
        let address = format!("file://{}", archive.display());
        let program = home.path().join("installed");
        let wrong = install(home.path(), &program, &address, &"0".repeat(64));
        assert!(wrong.expect_err("refused").contains("checksum"));
        assert!(!program.exists());
        let sum = hex::encode(Sha256::digest(std::fs::read(&archive).expect("archive")));
        install(home.path(), &program, &address, &sum).expect("installed");
        assert_eq!(std::fs::read(&program).expect("program"), b"program");
    }

    #[test]
    fn runners_and_this_computer_use_the_same_builds() {
        assert!(crate::github::WORKFLOW.contains(&format!("/v{VERSION}/dumbpipe-v{VERSION}-")));
        for (_, _, sum) in BUILDS {
            assert!(crate::github::WORKFLOW.contains(sum));
        }
    }
}
