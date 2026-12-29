//! Putting Bcode on machines that come without it.
use crate::{
    cli::printable,
    providers::Provider,
    put::Put,
    setup::{login, quote, remote},
};
use bcode_machine_models::Machine;
use std::path::Path;

/// Where releases are published. Each is tagged `v` and its version.
const RELEASES: &str = "https://github.com/BSteffaniak/bcode/releases";
/// Separates an answer from what a login shell prints first.
const MARK: &str = "--- bcode ---";

/// What a machine's Bcode says when it is too old to be given a task, before its version.
const TOO_OLD: &str = "--- too old for tasks ---";

/// A command that only runs where Bcode can be given a task. Asking for help does nothing else, and
/// fails for a command that is not known.
pub fn for_tasks(command: &str) -> String {
    format!(
        "if bcode session start --help </dev/null >/dev/null 2>&1; then {command}; else \
         echo '{TOO_OLD}'; \
         if [ \"$(command -v bcode)\" -ef \"$HOME/.local/lib/bcode/bcode\" ]; then echo ours; \
         else echo other; fi; bcode --version </dev/null 2>/dev/null || :; fi"
    )
}

/// The Bcode of a machine that cannot be given a task.
#[derive(Debug, Eq, PartialEq)]
pub struct TooOld {
    /// Empty when none starts there.
    version: String,
    /// Whether this plugin put it there.
    is_ours: bool,
}

impl TooOld {
    /// What the command of [`for_tasks`] said, unless Bcode there is new enough.
    pub fn told(output: &str) -> Option<Self> {
        let (_, told) = output.rsplit_once(TOO_OLD)?;
        let mut lines = told.trim().lines();
        let is_ours = lines.next() == Some("ours");
        let version = lines.next().unwrap_or_default();
        let version = version.trim_start_matches("bcode ").trim();
        Some(Self {
            version: printable(version),
            is_ours,
        })
    }

    /// Whether installing it again brings another one: a build of the user's, or the release of
    /// this version.
    fn can_change(&self, has_build: bool) -> bool {
        let release = self.version.trim_start_matches('v');
        let release = release.split("-dev").next();
        self.is_ours && (has_build || release != Some(env!("CARGO_PKG_VERSION")))
    }

    /// What is wrong with the Bcode on a machine, and how to change it.
    pub fn advice(&self, name: &str, has_build: bool) -> String {
        let version = &self.version;
        if version.is_empty() {
            return format!("no Bcode starts there. Install it with `bcode machine setup {name}`");
        }
        let how = if self.can_change(has_build) {
            format!("Update it with `bcode machine setup {name}`")
        } else if self.is_ours {
            format!(
                "This computer would install the same release again. Set `bcode` in the settings of \
                 machines to a newer build for that system, then use `bcode machine setup {name}`"
            )
        } else {
            "It was not installed from here, so update it there".to_owned()
        };
        format!("its Bcode, {version}, is too old to be given one. {how}")
    }
}

/// Install Bcode unless the machine has it: the `local` build when there is one, else the
/// published release of this version, else the newest release. One that was installed so and is too
/// old for tasks is replaced.
pub async fn ensure(
    provider: &Provider<'_>,
    machine: &Machine,
    local: Option<&Path>,
) -> Result<(), String> {
    let put = Put::on(provider, machine)?;
    let noted = async |what: &str| match &put {
        Some(put) => {
            let command = login(&format!("{}{what}", put.begins()));
            remote(provider, machine, &command, &[]).await.map(drop)
        }
        None => Ok(()),
    };
    let old = match there(provider, machine).await? {
        // Another computer may have put it there, and take it away again.
        There::Current => return noted("use_program").await,
        There::Old(old) if !old.can_change(local.is_some()) => {
            return noted("use_program").await;
        }
        There::Old(old) => Some(old),
        There::Nothing => None,
    };
    if let Some(old) = &old {
        eprintln!("{}: updating Bcode, {}", machine.name, old.version);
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
    noted("begin_program").await?;
    let script = put.as_ref().map_or_else(
        || install_script(&source, PLACE),
        |put| {
            let into = format!(
                "{}new=$(mktemp -d \"$lib.$me.XXXXXX\")\nscrap=$new\ntrap 'rm -rf \"$scrap\"' EXIT\n",
                put.library()
            );
            install_script(&source, PLACE_WITH_RECORD).replace(TEMPORARY, &into)
        },
    );
    let script = format!("sh -c {}", quote(&script));
    remote(provider, machine, &login(&script), &input)
        .await
        .map_err(|_| format!("Bcode could not be installed on {}", machine.name))?;
    match there(provider, machine).await? {
        There::Current => Ok(()),
        There::Old(new) => {
            if old.is_some() {
                eprintln!(
                    "{}: {} is too old for tasks as well",
                    machine.name, new.version
                );
            }
            Ok(())
        }
        There::Nothing => Err(format!(
            "Bcode was installed on {} but does not start there",
            machine.name
        )),
    }
}

/// The Bcode on a machine.
enum There {
    Current,
    Old(TooOld),
    Nothing,
}

async fn there(provider: &Provider<'_>, machine: &Machine) -> Result<There, String> {
    let command = format!("echo '{MARK}'; {}", for_tasks("echo yes"));
    let output = remote(provider, machine, &login(&command), &[]).await?;
    let (_, answer) = output
        .rsplit_once(MARK)
        .ok_or("unexpected output from the machine")?;
    Ok(match TooOld::told(answer) {
        Some(old) if old.version.is_empty() => There::Nothing,
        Some(old) => There::Old(old),
        None if answer.trim() == "yes" => There::Current,
        None => There::Nothing,
    })
}

/// Where it is until it has run.
const TEMPORARY: &str = r#"new=$(mktemp -d "$HOME/.local/lib/bcode.XXXXXX")
trap 'rm -rf "$new"' EXIT
"#;
/// Puts `$new/bcode` in place.
const PLACE: &str = r#"rm -rf "$HOME/.local/lib/bcode"
mv "$new/bcode" "$HOME/.local/lib/bcode"
ln -sf ../lib/bcode/bcode "$HOME/.local/bin/bcode"
"#;
/// The same on a computer that keeps a record, also of the Bcode that its owner had. What it is made of
/// is on its way here for long, and others need not wait for that.
const PLACE_WITH_RECORD: &str = "set +u\nopen_record\nplace_program \"$new/bcode\"\n";

/// Take `$new/archive` as a release or as the program itself, and have `place` put it in place only once
/// it has run. A release keeps its other files beside the program.
fn install_script(source: &str, place: &str) -> String {
    format!(
        r#"set -eu
umask 022
mkdir -p "$HOME/.local/bin" "$HOME/.local/lib"
{TEMPORARY}{source}
mkdir "$new/bcode"
if tar -xf "$new/archive" -C "$new/bcode" 2>/dev/null; then
    rm "$new/archive"
else
    # What looks like files within a program was unpacked before tar gave up.
    rm -rf "$new/bcode"
    mkdir "$new/bcode"
    mv "$new/archive" "$new/bcode/bcode"
fi
chmod 755 "$new/bcode" "$new/bcode/bcode"
if ! version=$("$new/bcode/bcode" --version); then
    echo "this Bcode does not run on $(uname -s) $(uname -m) here" >&2
    exit 1
fi
{place}echo "installed $version" >&2
"#
    )
}

/// A POSIX shell script that installs the published release of this version, else the newest one,
/// for the user who runs it.
#[must_use]
pub fn release_script() -> String {
    install_script(&download(RELEASES), PLACE)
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
        install_on("x86_64", home, source, input)
    }

    fn install_on(processor: &str, home: &Path, source: &str, input: &[u8]) -> Output {
        let script = format!(
            "uname() {{ case $1 in -s) echo Linux ;; -m) echo {processor} ;; esac; }}\n\
             {}",
            install_script(source, PLACE)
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
    fn nothing_within_a_program_is_unpacked_beside_it() {
        let home = tempfile::tempdir().expect("home");
        let build = tempfile::tempdir().expect("build");
        let packed = home.path().join("packed");
        std::fs::write(build.path().join("litter"), "").expect("file");
        let litter = Command::new("tar")
            .arg("-cf")
            .arg(&packed)
            .arg("-C")
            .args([build.path(), Path::new("litter")])
            .status();
        assert!(litter.expect("tar").success());
        // It has a whole archive in it, where tar looks for the next file.
        let mut input = program(build.path(), "echo one\nexit");
        input.resize(512, b'\n');
        input.extend(std::fs::read(&packed).expect("archive"));
        assert!(install(home.path(), RECEIVE, &input).status.success());
        assert_eq!(installed(home.path()), "one\n");
        let files = std::fs::read_dir(home.path().join(".local/lib/bcode")).expect("files");
        let files: Vec<_> = files.map(|file| file.expect("file").file_name()).collect();
        assert_eq!(files, ["bcode"]);
    }

    #[test]
    fn one_that_is_too_old_says_how_to_change_it() {
        let home = tempfile::tempdir().expect("home");
        let build = tempfile::tempdir().expect("build");
        let ask = || {
            let bin = home.path().join(".local/bin");
            let output = Command::new("/bin/sh")
                .args(["-c", &for_tasks("echo yes")])
                .env("HOME", home.path())
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .expect("shell");
            assert!(output.status.success());
            String::from_utf8(output.stdout).expect("text")
        };
        let put = |version: &str| {
            let old = format!("[ \"$1\" = --version ] || exit 2\necho bcode {version}");
            let input = program(build.path(), &old);
            assert!(install(home.path(), RECEIVE, &input).status.success());
            TooOld::told(&ask()).expect("old")
        };
        let same = put(TAG);
        assert!(!same.can_change(false) && same.can_change(true));
        let advice = same.advice("web", false);
        assert!(
            advice.contains(TAG) && advice.contains("Set `bcode`"),
            "{advice}"
        );
        let advice = put("v0.0.0").advice("web", false);
        assert!(
            advice.ends_with("Update it with `bcode machine setup web`"),
            "{advice}"
        );

        // One of the user's is theirs to update.
        let own = home.path().join(".local/bin/bcode");
        std::fs::remove_file(&own).expect("removed");
        std::fs::copy(home.path().join(".local/lib/bcode/bcode"), &own).expect("copied");
        let theirs = TooOld::told(&ask()).expect("old");
        assert!(!theirs.can_change(true));
        assert!(theirs.advice("web", true).ends_with("update it there"));

        std::fs::remove_file(&own).expect("removed");
        let none = TooOld::told(&ask()).expect("none");
        assert!(none.advice("web", false).contains("no Bcode starts"));
        assert!(
            install(home.path(), RECEIVE, &program(build.path(), ""))
                .status
                .success()
        );
        assert_eq!(ask(), "yes\n");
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

    #[test]
    fn an_arm_machine_gets_the_release_for_it() {
        let published = tempfile::tempdir().expect("releases");
        let release = published.path().join("download").join(TAG);
        std::fs::create_dir_all(&release).expect("release");
        for processor in ["x86_64", "aarch64"] {
            let build = tempfile::tempdir().expect("build");
            program(build.path(), &format!("echo {processor}"));
            let name = format!("bcode-{TAG}-{processor}-unknown-linux-gnu.tar.gz");
            pack(build.path(), &release.join(&name));
            let sum = Command::new("sh")
                .args(["-c", "sha256sum \"$0\" 2>/dev/null || shasum -a 256 \"$0\""])
                .arg(release.join(&name))
                .output()
                .expect("sum");
            std::fs::write(release.join(format!("{name}.sha256")), sum.stdout).expect("checksum");
        }
        let releases = download(&format!("file://{}", published.path().display()));
        for (processor, wanted) in [("aarch64", "aarch64\n"), ("arm64", "aarch64\n")] {
            let home = tempfile::tempdir().expect("home");
            let output = install_on(processor, home.path(), &releases, &[]);
            assert!(output.status.success(), "{output:?}");
            assert_eq!(installed(home.path()), wanted);
        }
        let home = tempfile::tempdir().expect("home");
        let output = install_on("riscv64", home.path(), &releases, &[]);
        assert!(String::from_utf8_lossy(&output.stderr).contains("no Bcode is published"));
    }
}
