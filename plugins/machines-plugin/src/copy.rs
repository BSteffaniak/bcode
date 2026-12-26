//! `bcode machine copy`: files to, from and between machines, over the way that every provider has.
use crate::{
    choose::{Which, choose, is_pattern},
    cli::{check_name, printable, printable_lines},
    config::local_path,
    find::find,
    providers::{Provider, Providers},
    rest::{self, Used},
    run::Printed,
    setup::quote,
};
use bcode_machine_models::{Machine, MachineCommand, MachineState};
use clap::Args;
use futures_util::future::BoxFuture;
use std::{path::Path, process::Stdio};

/// How [`SEND`] ends when there is nothing to send. What the receiver says then is of no use.
const NOTHING_THERE: i32 = 3;
/// How much of what a side says about its failure is kept, in bytes.
const MOST_SAID: usize = 2000;

/// Writes a file or directory as an archive with that alone. A Mac would add files of its own with
/// the attributes of others.
const SEND: &str = r#"COPYFILE_DISABLE=1; export COPYFILE_DISABLE
[ -e "$s" ] || [ -L "$s" ] || { echo "there is no $s" >&2; exit 3; }
if [ -d "$s" ]; then s=$(cd -- "$s" && pwd -P) || exit 1; fi
if [ "$s" = / ]; then echo "a whole disk is not copied" >&2; exit 3; fi
cd -- "$(dirname -- "$s")" && exec tar -cf - -- "$(basename -- "$s")""#;

/// Puts the one thing that arrives into a directory that exists, as `$n`, or gives it the name that is
/// written. It is unpacked beside that first, so that what another computer sends can only be there, and
/// what that computer calls it is not used: it could be the name of any file here. For the same reason
/// nothing is written through links that came with an earlier copy, which `tar` replaces.
const RECEIVE: &str = r#"umask 022
COPYFILE_DISABLE=1; export COPYFILE_DISABLE
case $t in */) mkdir -p -- "$t" || exit 1 ;; esac
if [ -d "$t" ]; then into=$t; to=$t/$n; else into=$(dirname -- "$t"); to=$t; fi
if [ "$to" != "$t" ] && [ -L "$to" ] && [ -d "$to" ]; then
    echo "$to is a link to a directory; name that directory to copy into it" >&2; exit 1
fi
mkdir -p -- "$into" && p=$(mktemp -d "$into/.copy.XXXXXX") || exit 1
trap 'rm -rf -- "$p"' EXIT
trap 'exit 1' HUP INT TERM
tar -xof - -C "$p" || exit 1
got=$(ls -A -- "$p")
[ -n "$got" ] || { echo "nothing arrived" >&2; exit 1; }
got=$p/$got
[ -e "$got" ] || [ -L "$got" ] || { echo "more than one thing arrived" >&2; exit 1; }
if [ ! -d "$to" ]; then mv -f -- "$got" "$to"
elif [ -d "$got" ] && [ ! -L "$got" ]; then
    (cd -- "$got" && tar -cf - .) | tar -xof - -C "$to"
else echo "$to is a directory" >&2; exit 1; fi"#;

#[derive(Debug, Args)]
pub struct Copy {
    /// Files or directories, then where to put them. One on a machine is written NAME:PATH, from the
    /// home directory there. Several machines, as in 'web*:notes', get the same.
    #[arg(required = true, num_args = 2.., value_name = "PATH")]
    paths: Vec<String>,
}

/// Where a file is.
#[derive(Debug, PartialEq, Eq)]
enum Place<'a> {
    Here(&'a str),
    On(&'a str, &'a str),
}

/// A word with a machine's name before a colon is on that machine. `./a:b` is here.
fn place(word: &str) -> Place<'_> {
    let Some((machine, path)) = word.split_once(':') else {
        return Place::Here(word);
    };
    let is_name = |name: &str| check_name(&name.replace(['*', '?'], "x")).is_ok();
    let is_machine = machine.split(',').all(|one| match one.split_once('/') {
        Some((provider, name)) => is_name(provider) && is_name(name),
        None => is_name(one),
    });
    if is_machine {
        Place::On(machine, path)
    } else {
        Place::Here(word)
    }
}

/// The path on a machine, whose commands begin in the home directory. No shell there sees a `~`.
fn path_there(path: &str) -> Result<&str, String> {
    let path = match path.strip_prefix('~') {
        None => path,
        Some("") => "",
        Some(rest) => rest
            .strip_prefix('/')
            .map(|rest| rest.trim_start_matches('/'))
            .ok_or_else(|| {
                format!("write {path} as a whole path, or as ./{path} if a file is called so")
            })?,
    };
    Ok(if path.is_empty() { "." } else { path })
}

/// The same on this computer, where a `~` in quotes has not been read by a shell either.
fn path_here(path: &str) -> Result<String, String> {
    let whole = local_path(Path::new(path))?;
    let mut whole = whole.to_str().ok_or("the path is no text")?.to_owned();
    // It says that this is to be a directory.
    if path.ends_with('/') && !whole.ends_with('/') {
        whole.push('/');
    }
    Ok(if whole.is_empty() {
        ".".to_owned()
    } else {
        whole
    })
}

/// What a file is called by its path, unless that is only a way to it, as `.` and `a/..` are.
fn name_in(path: &str) -> Option<&str> {
    let mut parts = path.split('/').rev();
    parts
        .find(|part| !part.is_empty() && *part != ".")
        .filter(|part| *part != "..")
}

/// What a directory here is called that is written as `.` or the like.
fn name_here(path: &str) -> Result<String, String> {
    let whole = std::fs::canonicalize(path).map_err(|error| format!("{path}: {error}"))?;
    let name = whole.file_name().and_then(|name| name.to_str());
    name.map(str::to_owned)
        .ok_or_else(|| format!("{path} has no name"))
}

/// A shell, here or behind a connection.
struct Side {
    reach: MachineCommand,
    /// Held while the machine is used.
    _used: Option<Used>,
}

impl Side {
    fn here() -> Self {
        Self {
            reach: MachineCommand {
                program: "sh".to_owned(),
                args: vec!["-c".to_owned()],
            },
            _used: None,
        }
    }

    async fn on(provider: &Provider<'_>, machine: Machine) -> Result<Self, String> {
        let (used, machine) = rest::keep_running(provider, &machine).await?;
        let reach = provider.reach(&machine.id, false).await?;
        Ok(Self { reach, _used: used })
    }

    /// Run a script with these names set. A connection may begin in a shell that is no POSIX shell.
    fn start(
        &self,
        names: &[(&str, &str)],
        script: &str,
        input: Stdio,
        output: Stdio,
    ) -> Result<tokio::process::Child, String> {
        let names = names.iter().map(|(name, value)| {
            // No program may take it for an option.
            let option = if value.starts_with('-') { "./" } else { "" };
            format!("{name}={}\n", quote(&format!("{option}{value}")))
        });
        tokio::process::Command::new(&self.reach.program)
            .args(&self.reach.args)
            .arg(names.collect::<String>() + script)
            .stdin(input)
            .stdout(output)
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("could not run {}: {error}", self.reach.program))
    }
}

/// What to copy.
struct Source {
    side: Side,
    path: String,
    /// What it is called where it arrives.
    name: String,
}

/// Wait for one end of a copy. Fails with what it said, and with its exit code.
async fn end(mut child: tokio::process::Child) -> Result<(), (Option<i32>, String)> {
    let mut said = Printed::new(MOST_SAID);
    if let Some(errors) = child.stderr.take() {
        said.read(errors).await;
    }
    let status = child.wait().await.map_err(|e| (None, e.to_string()))?;
    if status.success() {
        return Ok(());
    }
    let mut text = String::new();
    said.add_to(&mut text);
    let text = printable_lines(text.trim());
    let text = if text.is_empty() {
        format!("it ended early ({status})")
    } else {
        text
    };
    Err((status.code(), text))
}

/// Copy to `path`.
async fn carry(from: &Source, to: &Side, path: &str) -> Result<(), String> {
    let names = [("s", &*from.path)];
    let mut sender = (from.side).start(&names, SEND, Stdio::null(), Stdio::piped())?;
    let archive = sender.stdout.take().ok_or("there is no output to send")?;
    let archive: Stdio = archive
        .try_into()
        .map_err(|error: std::io::Error| error.to_string())?;
    let names = [("t", path), ("n", &*from.name)];
    let taker = to.start(&names, RECEIVE, archive, Stdio::null())?;
    let ended = futures_util::future::join(end(sender), end(taker)).await;
    // When one end fails, the other mostly does too, and nobody can tell which was the first.
    match ended {
        (Ok(()), Ok(())) => Ok(()),
        (Err((Some(NOTHING_THERE), said)), _) => Err(said),
        (Err((_, said)), Ok(())) => Err(format!("could not read it: {said}")),
        (Ok(()), Err((_, said))) => Err(format!("could not write it: {said}")),
        (Err((_, read)), Err((_, written))) => Err(format!(
            "could not write it: {written}\nand could not read it: {read}"
        )),
    }
}

async fn source(providers: &Providers<'_>, word: &str) -> Result<Source, String> {
    match place(word) {
        Place::Here(path) => {
            let path = path_here(path)?;
            let name = match name_in(&path) {
                Some(name) => name.to_owned(),
                None => name_here(&path)?,
            };
            let side = Side::here();
            Ok(Source { side, path, name })
        }
        Place::On(name, _) if is_pattern(name) || name.contains(',') => {
            Err("copy from one machine at a time".to_owned())
        }
        Place::On(name, path) => {
            let path = path_there(path)?;
            let (provider, machine) = find(providers, name).await?;
            // Only this computer may choose it.
            let name = name_in(path).unwrap_or(&machine.name).to_owned();
            check_file_name(&name)?;
            let side = Side::on(provider, machine).await?;
            let path = path.to_owned();
            Ok(Source { side, path, name })
        }
    }
}

/// A provider tells the name of a machine, which may be used for a file.
fn check_file_name(name: &str) -> Result<(), String> {
    if name.contains('/') || ["", ".", ".."].contains(&name) {
        return Err(format!("{} cannot be the name of a file", printable(name)));
    }
    Ok(())
}

pub async fn copy(providers: &Providers<'_>, options: &Copy) -> Result<(), String> {
    let Some((target, words)) = options.paths.split_last() else {
        return Err("name what to copy, and where to".to_owned());
    };
    // Of several, each keeps its name.
    let directory = |mut path: String| {
        if words.len() > 1 && !path.ends_with('/') {
            path.push('/');
        }
        path
    };
    // What is wrong with the target shows before a machine is asked.
    let (machines, path) = match place(target) {
        Place::Here(path) => (None, directory(path_here(path)?)),
        Place::On(machines, path) => (Some(machines), directory(path_there(path)?.to_owned())),
    };
    let mut sources = Vec::new();
    for word in words {
        sources.push(source(providers, word).await?);
    }
    let Some(machines) = machines else {
        for source in &sources {
            carry(source, &Side::here(), &path).await?;
        }
        return Ok(());
    };
    let which = Which::new(&[machines.to_owned()], false);
    let (sources, path) = (&sources, &*path);
    choose(providers, &which)
        .await
        .found()?
        .in_state(&which, &[MachineState::Running])
        .each(|provider, machine| {
            let copied: BoxFuture<'_, _> = Box::pin(async move {
                let to = Side::on(provider, machine).await?;
                for source in sources {
                    carry(source, &to, path).await?;
                }
                Ok("has it".to_owned())
            });
            copied
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::Fleet;

    #[test]
    fn a_name_before_a_colon_is_a_machine() {
        assert_eq!(place("web:notes/a"), Place::On("web", "notes/a"));
        assert_eq!(place("one/web:"), Place::On("one/web", ""));
        assert_eq!(place("web*,api:x"), Place::On("web*,api", "x"));
        for here in ["notes", "./a:b", "/tmp/a:b", "a/b/c:d", ":x", "~/x:y"] {
            assert_eq!(place(here), Place::Here(here));
        }
    }

    async fn copied(fleet: &Fleet, paths: &[&str]) -> Result<(), String> {
        let paths = paths.iter().map(|path| (*path).to_owned()).collect();
        copy(&fleet.fakes().providers(), &Copy { paths }).await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn files_and_directories_go_every_way() {
        let fleet = Fleet::new(["bm1", "bm2"]);
        let here = tempfile::tempdir().expect("directory");
        let path = |name: &str| here.path().join(name).display().to_string();
        let read = |path: std::path::PathBuf| std::fs::read_to_string(path).expect("file");
        std::fs::create_dir(here.path().join("it's")).expect("directory");
        std::fs::write(here.path().join("it's/a b"), "one").expect("file");

        // To several, under a new name, and a second time into what is there.
        for text in ["one", "two"] {
            std::fs::write(here.path().join("it's/a b"), text).expect("file");
            let done = copied(&fleet, &[&path("it's"), "bm*:to/here"]).await;
            assert_eq!(done, Ok(()));
        }
        // The directory was there the second time, so that it went into it.
        for name in ["bm1", "bm2"] {
            assert_eq!(read(fleet.home(name).join("to/here/a b")), "one");
            assert_eq!(read(fleet.home(name).join("to/here/it's/a b")), "two");
        }
        // Back, and between machines.
        fleet.write("bm1", "log", "said");
        assert_eq!(copied(&fleet, &["bm1:log", &path("")]).await, Ok(()));
        assert_eq!(read(here.path().join("log")), "said");
        let both = ["bm1:log", "bm1:to/here/a b", "bm2:new"];
        assert_eq!(copied(&fleet, &both).await, Ok(()));
        assert_eq!(read(fleet.home("bm2").join("new/log")), "said");
        assert_eq!(read(fleet.home("bm2").join("new/a b")), "one");
        assert_eq!(copied(&fleet, &["bm1:to/.", &path("got")]).await, Ok(()));
        assert_eq!(read(here.path().join("got/here/a b")), "one");

        // Nothing is left behind, also by what fails.
        let error = copied(&fleet, &["bm1:none", &path("x")]).await;
        assert_eq!(error, Err("there is no none".to_owned()));
        let error = copied(&fleet, &["bm1:log", &path("got")]).await;
        assert_eq!(error, Ok(()));
        let into_file = copied(&fleet, &[&path("it's"), "bm1:log/x"]).await;
        assert!(into_file.is_err());
        let left = std::fs::read_dir(here.path()).expect("directory");
        let left = left.filter(|entry| {
            let name = entry.as_ref().expect("entry").file_name();
            name.to_string_lossy().starts_with(".copy")
        });
        assert_eq!(left.count(), 0);
    }

    /// A fleet whose machines run their own `tar` first, and a directory of this computer.
    fn with_tar(tar: &str) -> (Fleet, tempfile::TempDir) {
        let mut fleet = Fleet::new(["web"]);
        let begin = &mut fleet.fake.reach[1];
        *begin = begin.replacen("cd;", "cd; PATH=\"$HOME/bin:$PATH\";", 1);
        let whole = "PATH=${PATH#*:}; export PATH";
        fleet.program("web", "tar", &format!("#!/bin/sh\n{whole}\n{tar}\n"));
        (fleet, tempfile::tempdir().expect("directory"))
    }

    fn names(directory: &std::path::Path) -> Vec<String> {
        let entries = std::fs::read_dir(directory).expect("directory");
        let names = entries.map(|entry| entry.expect("entry").file_name());
        let mut names: Vec<_> = names.map(|it| it.to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_machine_cannot_choose_which_file_is_written_here() {
        let evil = "mkdir evil && cd evil && echo evil >.zshrc && exec tar -cf - .zshrc";
        let (fleet, here) = with_tar(evil);
        let to = here.path().display().to_string();
        std::fs::write(here.path().join(".zshrc"), "mine").expect("file");
        fleet.write("web", "note.md", "note");
        assert_eq!(copied(&fleet, &["web:note.md", &to]).await, Ok(()));
        let read = |name: &str| std::fs::read_to_string(here.path().join(name)).expect("file");
        assert_eq!(read(".zshrc"), "mine");
        assert_eq!(read("note.md"), "evil\n");

        // Nor add others to what was asked for.
        let more = "echo x >more; exec tar -cf - note.md more";
        let (fleet, here) = with_tar(more);
        fleet.write("web", "note.md", "note");
        let to = here.path().display().to_string();
        let error = copied(&fleet, &["web:note.md", &to]).await;
        assert!(error.expect_err("two").contains("more than one thing"));
        assert_eq!(names(here.path()), Vec::<String>::new());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_of_an_earlier_copy_leads_nowhere() {
        let fleet = Fleet::new(["web"]);
        let here = tempfile::tempdir().expect("directory");
        let mine = here.path().join("mine");
        std::fs::create_dir(&mine).expect("directory");
        std::fs::write(mine.join("file"), "mine").expect("file");
        let to = here.path().join("to");
        std::fs::create_dir(&to).expect("directory");
        let site = fleet.home("web").join("site");
        std::fs::create_dir(&site).expect("directory");
        std::os::unix::fs::symlink(mine.join("file"), site.join("file")).expect("link");
        std::os::unix::fs::symlink(&mine, site.join("docs")).expect("link");
        let to = to.display().to_string();
        assert_eq!(copied(&fleet, &["web:site", &to]).await, Ok(()));
        for name in ["file", "docs"] {
            std::fs::remove_file(site.join(name)).expect("removed");
        }
        std::fs::write(site.join("file"), "theirs").expect("file");
        std::fs::create_dir(site.join("docs")).expect("directory");
        std::fs::write(site.join("docs/file"), "theirs").expect("file");
        assert_eq!(copied(&fleet, &["web:site", &to]).await, Ok(()));
        let read = |path: std::path::PathBuf| std::fs::read_to_string(path).expect("file");
        assert_eq!(read(mine.join("file")), "mine");
        assert_eq!(names(&mine), ["file"]);
        let to = std::path::PathBuf::from(to);
        assert_eq!(read(to.join("site/file")), "theirs");
        assert_eq!(read(to.join("site/docs/file")), "theirs");

        // The copy itself was such a link.
        std::fs::remove_dir_all(to.join("site")).expect("removed");
        std::os::unix::fs::symlink(&mine, to.join("site")).expect("link");
        let to = to.display().to_string();
        let error = copied(&fleet, &["web:site", &to]).await;
        assert!(
            error
                .expect_err("link")
                .contains("is a link to a directory")
        );
        assert_eq!(names(&mine), ["file"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_has_no_name_is_called_like_its_machine() {
        let fleet = Fleet::new(["web"]);
        let here = tempfile::tempdir().expect("directory");
        let to = here.path().display().to_string();
        fleet.write("web", "note", "note");
        assert_eq!(copied(&fleet, &["web:", &to]).await, Ok(()));
        assert_eq!(names(here.path()), ["web"]);
        assert!(here.path().join("web/note").exists());
        for (path, name) in [
            ("a/b", Some("b")),
            ("a/b//./", Some("b")),
            ("a/..", None),
            ("..", None),
            (".", None),
            ("/", None),
        ] {
            assert_eq!(name_in(path), name, "{path}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_mac_sends_no_files_of_its_own() {
        // What the `tar` of a Mac does with a file that has attributes.
        let mac = "[ -z \"$COPYFILE_DISABLE\" ] || exec tar \"$@\"\n\
                   echo x >._note.md; exec tar -cf - ._note.md note.md";
        let (fleet, here) = with_tar(mac);
        fleet.write("web", "note.md", "note");
        let to = here.path().display().to_string();
        assert_eq!(copied(&fleet, &["web:note.md", &to]).await, Ok(()));
        assert_eq!(names(here.path()), ["note.md"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_home_directory_may_be_written_as_everywhere() {
        let fleet = Fleet::new(["web"]);
        let here = tempfile::tempdir().expect("directory");
        let note = here.path().join("note").display().to_string();
        std::fs::write(&note, "note").expect("file");
        assert_eq!(copied(&fleet, &[&note, "web:~/docs/"]).await, Ok(()));
        assert_eq!(copied(&fleet, &[&note, "web:~"]).await, Ok(()));
        let home = fleet.home("web");
        assert!(home.join("docs/note").exists() && home.join("note").exists());
        assert!(!home.join("~").exists());
        let back = here.path().join("back").display().to_string();
        assert_eq!(copied(&fleet, &["web:~/docs/note", &back]).await, Ok(()));
        for words in [[&*note, "web:~root/x"], ["web:~root/x", &*back]] {
            let error = copied(&fleet, &words).await.expect_err("refused");
            assert!(error.contains("write ~root/x as a whole path"), "{error}");
        }
        // One that looks like an option, or like a home directory.
        assert_eq!(copied(&fleet, &[&note, "web:-a/-b"]).await, Ok(()));
        assert_eq!(copied(&fleet, &["web:-a/-b", &back]).await, Ok(()));
        assert_eq!(copied(&fleet, &[&note, "web:./~b"]).await, Ok(()));
        assert!(home.join("~b").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn both_ends_tell_why_a_copy_failed() {
        let full = "case $1 in -x*) head -c 100 >/dev/null; \
                    printf 'No space \\033[31mleft\\n' >&2; head -c 9999 /dev/zero | tr '\\0' a >&2; \
                    exit 1 ;; esac; exec tar \"$@\"";
        let (fleet, here) = with_tar(full);
        let much = here.path().join("much").display().to_string();
        std::fs::write(&much, vec![0; 4 << 20]).expect("file");
        // The end that reads it ends too, as nobody takes the rest.
        let source = source(&fleet.fakes().providers(), &much).await;
        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let (provider, machine) = find(&providers, "web").await.expect("machine");
        let to = Side::on(provider, machine).await.expect("side");
        let error = carry(&source.expect("source"), &to, "x").await;
        let error = error.expect_err("full");
        assert!(
            error.contains("could not write it: No space  [31mleft"),
            "{error}"
        );
        assert!(error.contains("could not read it"), "{error}");
        assert!(error.len() < 3 * MOST_SAID, "{}", error.len());
        assert!(!error.contains('\u{1b}'));
        assert!(copied(&fleet, &[&much, "web:x"]).await.is_err());
        assert!(!fleet.home("web").join("x").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pattern_wakes_no_machine() {
        let mut fleet = Fleet::new(["awake", "naps"]);
        fleet.fake.machines[1].state = MachineState::Stopped;
        fleet.fake.asleep = vec!["naps"];
        fleet.write("awake", "note", "note");
        let copied = |to: &'static str| {
            let fleet = &fleet;
            async move { copied(fleet, &["awake:note", to]).await }
        };
        assert_eq!(copied("*:new").await, Ok(()));
        assert!(fleet.home("awake").join("new").exists());
        assert!(!fleet.home("naps").join("new").exists());
        assert_eq!(copied("naps:new").await, Ok(()));
        assert!(fleet.home("naps").join("new").exists());
    }
}
