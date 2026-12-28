//! Opens web addresses and files with the desktop's default programs.
//!
//! The desktop's opener takes anything: web addresses, files, programs and other applications'
//! addresses. So what is a web address and what is a file is said by the caller:
//!
//! * [`open_web_url`] opens `http` and `https` addresses only. Use it for every address that comes
//!   from outside, such as a provider, a plugin or a server.
//! * [`show_web_page`] does the same for a command in a terminal: it always prints the address, and
//!   opens a browser only where the user sees one. [`user_sees_a_browser`] tells that alone, for
//!   pages that another program opens.
//! * [`open_file`] opens a file the user chose or this program wrote ([`write_private_file`]).
//!
//! No command interpreter reads the target on any platform.

#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

use bcode_confined_fs::{Creation, Dir, OpenOptions};
use std::ffi::{OsStr, OsString};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use url::Url;

/// Characters of a refused address that an error shows.
const SHOWN_CHARACTERS: usize = 200;

/// Why a target was not opened. Targets are shown with control characters escaped.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// The address is not an `http` or `https` address.
    #[error("not a web address (http or https): {0}")]
    NotWeb(String),
    /// The opener could not be started or failed at once.
    #[error("cannot open {target}: {error}")]
    Opener {
        /// What was to be opened.
        target: String,
        /// The failure.
        #[source]
        error: io::Error,
    },
}

fn shown(target: &str) -> String {
    let mut characters = target.chars();
    let start: String = characters.by_ref().take(SHOWN_CHARACTERS).collect();
    let more = if characters.next().is_some() {
        "…"
    } else {
        ""
    };
    format!("{start:?}{more}")
}

/// The address `url` as it is given to the opener: parsed, and `http` or `https`.
fn web_url(url: &str) -> Result<Url, OpenError> {
    Url::parse(url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
        .ok_or_else(|| OpenError::NotWeb(shown(url)))
}

/// Open the web address `url` in the user's browser, without waiting for the browser.
///
/// # Errors
///
/// * [`OpenError::NotWeb`] when `url` is not an absolute `http` or `https` address.
/// * [`OpenError::Opener`] when the opener cannot start or fails at once.
pub fn open_web_url(url: &str) -> Result<(), OpenError> {
    let url = web_url(url)?;
    open::that_detached(url.as_str()).map_err(|error| OpenError::Opener {
        target: shown(url.as_str()),
        error,
    })
}

/// Whether a browser that this process opens appears where the user is.
///
/// It does not over SSH, unless `BROWSER` names a program, as editors do that forward addresses to
/// the user's own computer. A session that began at the desktop and was joined over SSH later, as
/// with `tmux`, cannot be told apart, so print the address in any case.
#[must_use]
pub fn user_sees_a_browser() -> bool {
    let desktop = cfg!(any(not(unix), target_os = "macos"));
    sees_a_browser(desktop, |variable| std::env::var_os(variable))
}

fn sees_a_browser(desktop: bool, variable: impl Fn(&str) -> Option<OsString>) -> bool {
    let any = |names: &[&str]| {
        names
            .iter()
            .any(|name| variable(name).is_some_and(|value| !value.is_empty()))
    };
    any(&["BROWSER"])
        || !any(&["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]) && (desktop || any(&DESKTOPS))
}

/// Say on `output` which page is to be read, with its full address alone on a line.
///
/// So it can be copied into a browser anywhere. `about` names the page, such as `the budgets of
/// your account`. `opens` says whether a browser is about to open it.
///
/// # Errors
///
/// * An error of the kind [`io::ErrorKind::InvalidInput`] when `url` is not an absolute `http` or
///   `https` address. Nothing is written then.
/// * The error of writing to `output`.
pub fn tell_web_page(
    output: &mut impl io::Write,
    url: &str,
    about: &str,
    opens: bool,
) -> io::Result<()> {
    let url = web_url(url).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let about = about.replace(char::is_control, " ");
    if opens {
        writeln!(
            output,
            "Your browser opens {about}. If it does not, copy this address into one:"
        )?;
    } else {
        writeln!(
            output,
            "Open {about} in a browser, on any computer, at this address:"
        )?;
    }
    writeln!(output, "{url}")?;
    output.flush()
}

/// Show a web page to the user of a terminal: [`tell_web_page`], and then open it where
/// [`user_sees_a_browser`]. A browser that does not open is no error, as the address is there.
///
/// # Errors
///
/// * Those of [`tell_web_page`].
pub fn show_web_page(output: &mut impl io::Write, url: &str, about: &str) -> io::Result<()> {
    let opens = user_sees_a_browser();
    tell_web_page(output, url, about, opens)?;
    if opens {
        let _ = open_web_url(url);
    }
    Ok(())
}

/// Open the file at `path` with its default program, without waiting for the program.
///
/// # Errors
///
/// * [`OpenError::Opener`] when the file does not exist, or the opener cannot start or fails at
///   once.
pub fn open_file(path: &Path) -> Result<(), OpenError> {
    // An absolute path is never read as an option or an address.
    std::path::absolute(path)
        .and_then(|path| {
            std::fs::symlink_metadata(&path)?;
            open::that_detached(path)
        })
        .map_err(|error| OpenError::Opener {
            target: shown(&path.to_string_lossy()),
            error,
        })
}

/// The program and arguments that open the file at `path` in this terminal, for a session without
/// a desktop: there [`open_file`] gives a default program such as a pager no terminal to run in.
///
/// `None` where a desktop opens files, which includes every macOS and Windows session.
#[must_use]
pub fn terminal_file_opener(path: &Path) -> Option<Vec<OsString>> {
    if cfg!(any(not(unix), target_os = "macos")) {
        return None;
    }
    terminal_opener_for(path, |variable| std::env::var_os(variable))
}

/// Each tells of a desktop where it is set. Under WSL, that is Windows.
const DESKTOPS: [&str; 3] = ["DISPLAY", "WAYLAND_DISPLAY", "WSL_DISTRO_NAME"];

fn terminal_opener_for(
    path: &Path,
    variable: impl Fn(&str) -> Option<OsString>,
) -> Option<Vec<OsString>> {
    let desktop = DESKTOPS
        .iter()
        .any(|name| variable(name).is_some_and(|value| !value.is_empty()));
    let path = std::path::absolute(path).ok()?;
    (!desktop).then(|| vec!["xdg-open".into(), path.into()])
}

/// The directory of [`write_private_file`], with its path.
static EXPORTS: Mutex<Option<(PathBuf, Dir)>> = Mutex::new(None);

/// Write `contents` to a new file `name` in a directory that only the user can access, below the
/// temporary directory.
///
/// The directory has a random name. This process makes it once and replaces a file of the same
/// name in it; nothing removes it.
///
/// Characters of `name` other than ASCII letters, digits, `-`, `_` and `.` become `-`.
///
/// # Errors
///
/// Returns an error when the directory or the file cannot be created or written.
pub fn write_private_file(name: &str, contents: &[u8]) -> io::Result<PathBuf> {
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut exports = EXPORTS.lock().unwrap_or_else(PoisonError::into_inner);
    // The directory may be gone, or on Windows the file in use: then a new directory serves.
    if let Some((path, directory)) = &*exports
        && replace_file(directory, name.as_ref(), contents).is_ok()
    {
        return Ok(path.join(name));
    }
    let mut builder = tempfile::Builder::new();
    builder.prefix("bcode-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let temporary = builder.tempdir()?;
    let directory = Dir::open(temporary.path())?;
    replace_file(&directory, name.as_ref(), contents)?;
    let path = temporary.keep();
    let file = path.join(name);
    *exports = Some((path, directory));
    drop(exports);
    Ok(file)
}

/// Write `contents` to a new file `name` in `directory`, in place of one that is there.
fn replace_file(directory: &Dir, name: &OsStr, contents: &[u8]) -> io::Result<()> {
    if let Err(error) = directory.remove_file(name)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    directory
        .open_file(name, OpenOptions::new().write(true).creation(Creation::New))?
        .write_all(contents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_addresses_are_opened() {
        for url in [
            r"\\host\share\x.exe",
            "//host/share/x.exe",
            "file:///Applications/x.app",
            "FILE:///x",
            "C:\\Windows\\x.exe",
            "/usr/bin/x",
            "x.exe",
            "-a",
            "javascript:x",
            "ms-settings:x",
            "vscode://file/x",
            "data:text/html,x",
            "http:",
            "https://",
            "",
        ] {
            assert!(
                matches!(open_web_url(url), Err(OpenError::NotWeb(_))),
                "{url:?}"
            );
        }
        for (url, opened) in [
            (
                "https://example.test/a?b=1&c=2",
                "https://example.test/a?b=1&c=2",
            ),
            ("HTTP://Example.test", "http://example.test/"),
            ("http://127.0.0.1:80/p", "http://127.0.0.1/p"),
        ] {
            assert_eq!(web_url(url).expect("web address").as_str(), opened);
        }
    }

    #[test]
    fn errors_show_the_refused_address_escaped_and_bounded() {
        let error = open_web_url("file:///a\u{1b}[2J\u{202e}\nb").expect_err("refused");
        let text = error.to_string();
        assert!(text.contains(r"file:///a\u{1b}[2J\u{202e}\nb"), "{text}");
        assert!(!text.chars().any(char::is_control), "{text}");
        let long = open_web_url(&"x".repeat(10_000)).expect_err("refused");
        assert!(long.to_string().len() < 300);
    }

    #[test]
    fn private_files_are_new_and_only_for_the_user() {
        let first = write_private_file("../a b.html", b"one").expect("file");
        assert_eq!(first.file_name(), Some("..-a-b.html".as_ref()));
        assert_eq!(std::fs::read(&first).expect("read"), b"one");
        let directory = first.parent().expect("directory").to_path_buf();
        assert_eq!(directory.parent(), Some(std::env::temp_dir().as_path()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt as _, symlink};
            for (path, expected) in [(&directory, 0o700), (&first, 0o600)] {
                let mode = std::fs::metadata(path)
                    .expect("metadata")
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, expected);
            }
            // A link in the file's place is replaced, not followed.
            let kept = directory.join("kept");
            std::fs::rename(&first, &kept).expect("rename");
            symlink(&kept, &first).expect("link");
        }
        // The same name again replaces the file, and other names join it.
        assert_eq!(
            write_private_file("../a b.html", b"two").expect("file"),
            first
        );
        assert_eq!(std::fs::read(&first).expect("read"), b"two");
        #[cfg(unix)]
        assert_eq!(std::fs::read(directory.join("kept")).expect("read"), b"one");
        let other = write_private_file("b.html", b"three").expect("file");
        assert_eq!(other.parent(), Some(directory.as_path()));
        // A directory that was removed is replaced by one with another name.
        #[cfg(unix)]
        {
            std::fs::remove_dir_all(&directory).expect("remove");
            let new = write_private_file("b.html", b"four").expect("file");
            assert_ne!(new, other);
            std::fs::remove_dir_all(new.parent().expect("directory")).expect("remove");
        }
        #[cfg(not(unix))]
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn files_open_in_the_terminal_only_without_a_desktop() {
        let opener = |set: &'static [(&str, &str)]| {
            terminal_opener_for(Path::new("a;b c"), move |name| {
                set.iter()
                    .find(|(variable, _)| *variable == name)
                    .map(|(_, value)| OsString::from(value))
            })
        };
        let path = std::path::absolute("a;b c").expect("path");
        let expected = Some(vec![OsString::from("xdg-open"), path.into()]);
        assert_eq!(opener(&[]), expected);
        assert_eq!(opener(&[("DISPLAY", "")]), expected);
        for desktop in [
            &[("DISPLAY", ":0")],
            &[("WAYLAND_DISPLAY", "wayland-0")],
            &[("WSL_DISTRO_NAME", "Ubuntu")],
        ] {
            assert_eq!(opener(desktop), None);
        }
    }

    #[test]
    fn a_browser_is_seen_at_the_desktop_and_through_a_forwarder_but_not_over_ssh() {
        for (desktop, set, seen) in [
            (true, &[][..], true),
            (false, &[], false),
            (false, &["DISPLAY"], true),
            (false, &["WAYLAND_DISPLAY"], true),
            (true, &["SSH_CONNECTION"], false),
            (false, &["DISPLAY", "SSH_TTY"], false),
            (false, &["SSH_CONNECTION", "BROWSER"], true),
        ] {
            let variable = |name: &str| set.contains(&name).then(|| OsString::from("x"));
            assert_eq!(sees_a_browser(desktop, variable), seen, "{desktop} {set:?}");
            assert!(!sees_a_browser(false, |_| Some(OsString::new())));
        }
    }

    #[test]
    fn the_address_of_a_page_is_alone_on_its_line() {
        for opens in [true, false] {
            let mut output = Vec::new();
            let url = "https://example.test/a?b=1&c=2";
            tell_web_page(&mut output, url, "the\u{1b}page", opens).expect("told");
            let output = String::from_utf8(output).expect("text");
            assert_eq!(output.lines().nth(1), Some(url));
            assert!(output.contains("the page"), "{output}");
        }
        let mut output = Vec::new();
        let error = tell_web_page(&mut output, "file:///x", "it", true).expect_err("refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(output, [] as [u8; 0]);
    }

    /// The test runs itself in a child whose only opener records its arguments.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_opener_gets_the_target_as_one_argument() {
        use std::os::unix::fs::PermissionsExt as _;
        const URL: &str = "BCODE_TEST_OPEN_URL";
        const FILE: &str = "BCODE_TEST_OPEN_FILE";
        if let Ok(url) = std::env::var(URL) {
            open_web_url(&url).expect("opened");
            return;
        }
        if let Some(file) = std::env::var_os(FILE) {
            open_file(Path::new(&file)).expect("opened");
            return;
        }
        let directory = tempfile::tempdir().expect("directory");
        let opener = directory.path().join("xdg-open");
        std::fs::write(
            &opener,
            "#!/bin/sh\nprintf '%s\\n' \"$#\" \"$1\" > \"$0.out\"\n",
        )
        .expect("opener");
        std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let file = directory.path().join("a\\';echo x;#&$(x) `y`.txt");
        std::fs::write(&file, "").expect("file");
        let file = file.to_str().expect("text");
        for (variable, target) in [
            (URL, "https://example.test/pull/1"),
            (URL, "https://example.test/?a=1&b=2|c;d^e%20$(g)`h`"),
            (FILE, file),
        ] {
            let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "tests::the_opener_gets_the_target_as_one_argument",
                ])
                .env("PATH", directory.path())
                .env(variable, target)
                .status()
                .expect("child");
            assert!(status.success());
            assert_eq!(
                std::fs::read_to_string(directory.path().join("xdg-open.out")).expect("arguments"),
                format!("1\n{target}\n")
            );
        }
    }
}
