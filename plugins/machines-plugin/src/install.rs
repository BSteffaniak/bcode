//! Putting Bcode on machines that come without it.
use crate::{
    providers::Provider,
    setup::{login, quote, remote},
};
use bcode_machine_models::Machine;
use std::path::Path;

/// Where releases are published. Each is tagged `v` and its version.
const RELEASES: &str = "https://github.com/BSteffaniak/bcode/releases";
/// Separates an answer from what a login shell prints first.
const MARK: &str = "--- bcode ---";

/// Install Bcode unless the machine has it: the `local` build when there is one, else the
/// published release of this version, else the newest release.
pub async fn ensure(
    provider: &Provider<'_>,
    machine: &Machine,
    local: Option<&Path>,
) -> Result<(), String> {
    if runs(provider, machine).await? {
        return Ok(());
    }
    let (source, input) = match local {
        Some(path) => {
            let path = crate::config::local_path(path)?;
            let build = std::fs::read(&path)
                .map_err(|error| format!("could not read {}: {error}", path.display()))?;
            eprintln!("{}: copying {}", machine.name, path.display());
            (RECEIVE.to_owned(), build)
        }
        None => (download(RELEASES), Vec::new()),
    };
    let script = format!("sh -c {}", quote(&install_script(&source)));
    remote(provider, machine, &login(&script), &input)
        .await
        .map_err(|_| format!("Bcode could not be installed on {}", machine.name))?;
    if runs(provider, machine).await? {
        Ok(())
    } else {
        Err(format!(
            "Bcode was installed on {} but does not start there",
            machine.name
        ))
    }
}

async fn runs(provider: &Provider<'_>, machine: &Machine) -> Result<bool, String> {
    let command = format!("echo '{MARK}'; if bcode --version >/dev/null 2>&1; then echo yes; fi");
    let output = remote(provider, machine, &login(&command), &[]).await?;
    let (_, answer) = output
        .rsplit_once(MARK)
        .ok_or("unexpected output from the machine")?;
    Ok(answer.trim() == "yes")
}

/// Take `$new/archive` as a release or as the program itself, and put it in place only once it
/// has run. A release keeps its other files beside the program.
fn install_script(source: &str) -> String {
    format!(
        r#"set -eu
umask 022
mkdir -p "$HOME/.local/bin" "$HOME/.local/lib"
new=$(mktemp -d "$HOME/.local/lib/bcode.XXXXXX")
trap 'rm -rf "$new"' EXIT
{source}
mkdir "$new/bcode"
if tar -xf "$new/archive" -C "$new/bcode" 2>/dev/null; then
    rm "$new/archive"
else
    mv "$new/archive" "$new/bcode/bcode"
fi
chmod 755 "$new/bcode" "$new/bcode/bcode"
if ! version=$("$new/bcode/bcode" --version); then
    echo "this Bcode does not run on $(uname -s) $(uname -m) here" >&2
    exit 1
fi
rm -rf "$HOME/.local/lib/bcode"
mv "$new/bcode" "$HOME/.local/lib/bcode"
ln -sf ../lib/bcode/bcode "$HOME/.local/bin/bcode"
echo "installed $version" >&2
"#
    )
}

const RECEIVE: &str = r#"cat >"$new/archive""#;

/// Download a release and check it against its published checksum.
fn download(releases: &str) -> String {
    format!(
        r#"wanted=v{version}
case "$(uname -s) $(uname -m)" in
"Linux x86_64") file=x86_64-unknown-linux-gnu.tar.gz ;;
"Linux aarch64" | "Linux arm64") file=aarch64-unknown-linux-gnu.tar.gz ;;
"Darwin x86_64") file=x86_64-apple-darwin.zip ;;
"Darwin arm64") file=aarch64-apple-darwin.zip ;;
*)
    echo "no Bcode is published for $(uname -s) $(uname -m)" >&2
    exit 1
    ;;
esac
command -v curl >/dev/null || {{ echo "installing Bcode needs curl" >&2; exit 1; }}
releases={releases}
tag=$wanted
if ! curl -fsL -o "$new/checksum" "$releases/download/$tag/bcode-$tag-$file.sha256"; then
    latest=$(curl -fsSL -o /dev/null -w '%{{url_effective}}' "$releases/latest")
    tag=${{latest##*/tag/}}
    case "$tag" in
    */* | "")
        echo "no release of Bcode is published; set bcode in the machine settings to a Linux build" >&2
        exit 1
        ;;
    esac
    echo "Bcode $wanted is not published, so this is the newest release, $tag" >&2
    curl -fsSL -o "$new/checksum" "$releases/download/$tag/bcode-$tag-$file.sha256"
fi
curl -fsSL --retry 2 -o "$new/archive" "$releases/download/$tag/bcode-$tag-$file"
read -r expected _ <"$new/checksum"
actual=$(sha256sum "$new/archive" 2>/dev/null || shasum -a 256 "$new/archive")
if [ "$expected" != "${{actual%% *}}" ]; then
    echo "the download of Bcode $tag does not match its checksum" >&2
    exit 1
fi"#,
        version = env!("CARGO_PKG_VERSION"),
        releases = quote(releases),
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        io::Write as _,
        process::{Command, Output, Stdio},
    };

    const TAG: &str = concat!("v", env!("CARGO_PKG_VERSION"));

    fn program(directory: &Path, text: &str) -> Vec<u8> {
        let program = format!("#!/bin/sh\n{text}\n");
        std::fs::write(directory.join("bcode"), &program).expect("program");
        program.into_bytes()
    }

    fn pack(directory: &Path, archive: &Path) -> Vec<u8> {
        let packed = Command::new("tar")
            .arg("-czf")
            .arg(archive)
            .arg("-C")
            .arg(directory)
            .arg(".")
            .status()
            .expect("tar");
        assert!(packed.success());
        std::fs::read(archive).expect("archive")
    }

    /// Run an install as a Linux machine would, whatever this one is.
    fn install(home: &Path, source: &str, input: &[u8]) -> Output {
        let script = format!(
            "uname() {{ case $1 in -s) echo Linux ;; -m) echo x86_64 ;; esac; }}\n\
             {}",
            install_script(source)
        );
        let mut child = Command::new("sh")
            .args(["-c", &script])
            .env("HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("shell");
        // A script that stops early does not read its input.
        let _ = child.stdin.take().expect("input").write_all(input);
        child.wait_with_output().expect("wait")
    }

    fn installed(home: &Path) -> String {
        let output = Command::new(home.join(".local/bin/bcode"))
            .env("HOME", home)
            .output()
            .expect("installed program");
        // Nothing of the install itself is left behind.
        let left = std::fs::read_dir(home.join(".local/lib")).expect("lib");
        assert_eq!(left.count(), 1);
        String::from_utf8(output.stdout).expect("text")
    }

    #[test]
    fn a_working_build_replaces_the_one_before_and_a_broken_one_does_not() {
        let home = tempfile::tempdir().expect("home");
        let build = tempfile::tempdir().expect("build");
        let archive = home.path().join("release");
        let works = |input: &[u8]| install(home.path(), RECEIVE, input).status.success();

        assert!(works(&program(build.path(), "echo one")));
        assert_eq!(installed(home.path()), "one\n");

        program(build.path(), "exit 1");
        assert!(!works(&pack(build.path(), &archive)));
        assert_eq!(installed(home.path()), "one\n");

        program(
            build.path(),
            "cat \"$HOME/.local/lib/bcode/beside\" || echo new",
        );
        std::fs::write(build.path().join("beside"), "two\n").expect("file");
        assert!(works(&pack(build.path(), &archive)));
        assert_eq!(installed(home.path()), "two\n");
    }

    #[test]
    fn a_release_is_installed_only_when_it_matches_its_checksum() {
        let published = tempfile::tempdir().expect("releases");
        let release = published.path().join("download").join(TAG);
        std::fs::create_dir_all(&release).expect("release");
        let build = tempfile::tempdir().expect("build");
        program(build.path(), "echo released");
        let name = format!("bcode-{TAG}-x86_64-unknown-linux-gnu.tar.gz");
        pack(build.path(), &release.join(&name));
        let releases = download(&format!("file://{}", published.path().display()));

        let checksum = release.join(format!("{name}.sha256"));
        std::fs::write(&checksum, format!("{}  {name}\n", "0".repeat(64))).expect("checksum");
        let home = tempfile::tempdir().expect("home");
        let output = install(home.path(), &releases, &[]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("does not match its checksum"));
        assert!(!home.path().join(".local/bin/bcode").exists());

        let sum = Command::new("sh")
            .args(["-c", "sha256sum \"$0\" 2>/dev/null || shasum -a 256 \"$0\""])
            .arg(release.join(&name))
            .output()
            .expect("sum");
        std::fs::write(&checksum, sum.stdout).expect("checksum");
        assert!(install(home.path(), &releases, &[]).status.success());
        assert_eq!(installed(home.path()), "released\n");
    }
}
