//! `bcode update`: replace an installation that `scripts/install.sh` made.
//!
//! The script does the work, for the first installation and for updates alike. This decides
//! whether the running program belongs to such an installation, and refuses otherwise. Running
//! daemons are left alone: each runs from its own image of its build.

use std::path::{Path, PathBuf};

use crate::CliError;

/// The published installer, as of this version.
#[cfg(unix)]
const INSTALLER: &str = include_str!("../../../scripts/install.sh");

/// Arguments of `bcode update`.
#[derive(Debug, clap::Args)]
pub struct UpdateArgs {
    /// Follow these releases from now on; alpha is the newest of all.
    #[arg(long, value_enum)]
    channel: Option<Channel>,
    /// Only tell whether there is a newer version.
    #[arg(long)]
    check: bool,
    /// Go back to the version used before.
    #[arg(long, conflicts_with_all = ["check", "channel"])]
    rollback: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Channel {
    Stable,
    Alpha,
}

impl UpdateArgs {
    fn installer_arguments(&self) -> Vec<&'static str> {
        let mut arguments = vec!["--no-link"];
        match self.channel {
            Some(Channel::Stable) => arguments.extend(["--channel", "stable"]),
            Some(Channel::Alpha) => arguments.extend(["--channel", "alpha"]),
            None => {}
        }
        if self.check {
            arguments.push("--check");
        }
        if self.rollback {
            arguments.push("--rollback");
        }
        arguments
    }
}

/// Run the installer in place of this process, so this returns only when that is not possible.
pub fn run(arguments: &UpdateArgs) -> Result<(), CliError> {
    let executable = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .map_err(|error| CliError::Update(format!("the running program was not found: {error}")))?;
    let root = installation_root(&executable).map_err(CliError::Update)?;
    replace_process(&root, &arguments.installer_arguments())
}

#[cfg(unix)]
fn replace_process(root: &Path, arguments: &[&str]) -> Result<(), CliError> {
    use std::os::unix::process::CommandExt as _;
    let error = std::process::Command::new("sh")
        .args(["-c", INSTALLER, "bcode update"])
        .args(arguments)
        .env("BCODE_INSTALL_ROOT", root)
        .exec();
    Err(CliError::Update(format!("could not run sh: {error}")))
}

#[cfg(not(unix))]
fn replace_process(_root: &Path, _arguments: &[&str]) -> Result<(), CliError> {
    Err(CliError::Update(
        "this system has no installer yet; unpack a newer release instead".to_owned(),
    ))
}

/// The root of the script's installation that holds `executable`, a canonical path, or whose
/// task the update is instead.
fn installation_root(executable: &Path) -> Result<PathBuf, String> {
    let program = executable.display();
    if executable.starts_with("/nix/store") {
        return Err(format!(
            "{program} belongs to Nix; update it in your Nix configuration"
        ));
    }
    if executable
        .components()
        .any(|component| component.as_os_str() == "Cellar")
    {
        return Err(format!(
            "{program} belongs to Homebrew; update it with `brew upgrade`"
        ));
    }
    // <root>/versions/<version>/bcode, with the link <root>/bcode.
    executable
        .ancestors()
        .nth(2)
        .filter(|versions| versions.ends_with("versions"))
        .and_then(Path::parent)
        .filter(|root| root.join("bcode").is_symlink())
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            format!(
                "{program} is not from Bcode's install script; update it the way it was installed"
            )
        })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn only_an_installation_of_the_script_is_updated() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let program = root.join("versions/v1.0.0/bcode");
        // Files that only look like an installation are not one.
        assert!(installation_root(&program).is_err());
        std::os::unix::fs::symlink("versions/v1.0.0/bcode", root.join("bcode")).unwrap();
        assert_eq!(installation_root(&program).as_deref(), Ok(root));

        for (program, owner) in [
            ("/nix/store/abc-bcode/bin/bcode", "Nix"),
            ("/opt/homebrew/Cellar/bcode/1.0.0/libexec/bcode", "Homebrew"),
            ("/usr/bin/bcode", "the way it was installed"),
        ] {
            let refusal = installation_root(Path::new(program)).unwrap_err();
            assert!(refusal.contains(owner), "{refusal}");
        }
    }
}
