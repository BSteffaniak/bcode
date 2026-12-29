//! `bcode machine copy`: files to, from and between machines, over the way that every provider has.
use crate::{
    choose::{LOOKS_AT_ONCE, Which, at_once, choose, is_pattern},
    cli::{check_name, printable, printable_lines},
    config::local_path,
    ending::{self, Agreed, Lost},
    find::find,
    placement::going::For,
    providers::{Provider, Providers},
    rest::{self, Used},
    run::Printed,
    setup::quote,
};
use bcode_machine_models::{Machine, MachineCommand, MachineState};
use clap::Args;
use futures_util::future::BoxFuture;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    process::Stdio,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// How [`SEND`] ends when there is nothing to send. What the receiver says then is of no use.
const NOTHING_THERE: i32 = 3;
/// How much of what a side says about its failure is kept, in bytes.
const MOST_SAID: usize = 2000;

/// Separates what is there from what a shell prints first.
const MARK: &str = "--- there ---";

/// Finds what is to be sent.
const FROM: &str = r#"[ -e "$s" ] || [ -L "$s" ] || { echo "there is no $s" >&2; exit 3; }
if [ -d "$s" ]; then s=$(cd -- "$s" && pwd -P) || exit 1; fi
if [ "$s" = / ]; then echo "a whole disk is not copied" >&2; exit 3; fi
"#;

/// Writes a file or directory as an archive with that alone. A Mac would add files of its own with
/// the attributes of others.
const SEND: &str = r#"COPYFILE_DISABLE=1; export COPYFILE_DISABLE
cd -- "$(dirname -- "$s")" && exec tar -cf - -- "$(basename -- "$s")""#;

/// Tells of everything in a file or directory whether it is a directory, `d`, or not, `f`.
const KINDS: &str = r#"kinds() {
    if [ -d "$1" ] && [ ! -L "$1" ]; then
        (cd -- "$1" && find . -type d | sed 's/^/d /' && find . ! -type d | sed 's/^/f /')
    else echo 'f .'; fi
}
"#;

/// Where the one thing that arrives is put: into a directory that exists or ends in `/`, as `$n`, or
/// under the name that is written.
const TO: &str = r#"into=
if [ -d "$t" ]; then into=$t; else case $t in */) into=$t ;; esac; fi
if [ -n "$into" ]; then
    to=${into%/}/$n
    if [ -L "$to" ] && [ -d "$to" ]; then
        echo "$to is a link to a directory; name that directory to copy into it" >&2; exit 1
    fi
else into=$(dirname -- "$t"); to=$t; fi
"#;

/// Tells what exists of the things that [`KINDS`] names, and would not be there any more as it is. With
/// `strict`, a line that names nothing counts too: it is of a name with a line break.
const TAKEN: &str = r#"taken() {
    if [ ! -e "$to" ] && [ ! -L "$to" ]; then cat >/dev/null; return 0; fi
    while IFS= read -r one; do
        case $one in 'd .'* | 'f .'*) ;; *) [ -z "$strict" ] || printf '%s\n' "$one"; continue ;; esac
        at=$to${one#? .}
        if [ -d "$at" ] && [ ! -L "$at" ]; then
            case $one in
            d*) continue ;;
            'f .') echo "$to is a directory" >&2; return 1 ;;
            esac
        fi
        if [ -e "$at" ] || [ -L "$at" ]; then printf '%s\n' "$at"; fi
    done
}
"#;

/// Puts the one thing that arrives where [`TO`] says. It is unpacked beside that first, so that what
/// another computer sends can only be there, and what that computer calls it is not used: it could be
/// the name of any file here. For the same reason nothing is written through links that came with an
/// earlier copy, which `tar` replaces. Unless `$y` tells that the user agreed to anything, only what
/// the file `$a` names is replaced: the rest may have come since somebody looked, or be more than the
/// sender said.
const RECEIVE: &str = r#"umask 022
# What is reached through a link that is replaced stays where it is.
direct() {
    while IFS= read -r one; do
        up=$one
        while [ "$up" != "$to" ]; do
            case $up in */*) up=${up%/*} ;; *) break ;; esac
            [ ! -L "$up" ] || continue 2
        done
        printf '%s\n' "$one"
    done
}
trap '[ -z "$a" ] || rm -f -- "$a"' EXIT
COPYFILE_DISABLE=1; export COPYFILE_DISABLE
mkdir -p -- "$into" && p=$(mktemp -d "$into/.copy.XXXXXX") || exit 1
trap 'rm -rf -- "$p"; [ -z "$a" ] || rm -f -- "$a"' EXIT
trap 'exit 1' HUP INT TERM
tar -xof - -C "$p" || exit 1
got=$(ls -A -- "$p")
[ -n "$got" ] || { echo "nothing arrived" >&2; exit 1; }
got=$p/$got
[ -e "$got" ] || [ -L "$got" ] || { echo "more than one thing arrived" >&2; exit 1; }
if [ -z "$y" ]; then
    strict=1
    had=$(kinds "$got" | taken) || exit 1
    if [ -n "$a" ] && [ -n "$had" ]; then
        had=$(printf '%s\n' "$had" | direct | grep -vxFf "$a")
        [ $? -le 1 ] || exit 1
    fi
    if [ -n "$had" ]; then
        echo "nobody agreed to replace $(printf '%s\n' "$had" | head -n 3)" >&2; exit 1
    fi
fi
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
    /// Do not ask, whatever is replaced.
    #[arg(long, short)]
    yes: bool,
    /// Do not ask, and replace only the files that standard input names, one on each line. For
    /// programs that asked.
    #[arg(long, hide = true, conflicts_with = "yes")]
    agreed: bool,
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
        rest::start_if_stopping(provider, &machine).await?;
        let (used, machine) = rest::keep_running(provider, &machine, For::Moment).await?;
        let reach = provider.reach(&machine.id, false).await?;
        Ok(Self {
            reach,
            _used: Some(used),
        })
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

    /// Put these paths in a file there, one on each line, and tell its name. There may be more than
    /// fit in a command.
    async fn note(&self, paths: &BTreeSet<String>) -> Result<String, String> {
        let script = format!("f=$(mktemp) && cat >\"$f\" && echo '{MARK}' && echo \"$f\"");
        let mut child = self.start(&[], &script, Stdio::piped(), Stdio::piped())?;
        if let Some(mut input) = child.stdin.take() {
            let lines: String = paths.iter().flat_map(|path| [path, "\n"]).collect();
            // One that ends early tells why.
            let _ = input.write_all(lines.as_bytes()).await;
        }
        let output = child.wait_with_output().await.map_err(|e| e.to_string())?;
        let told = String::from_utf8_lossy(&output.stdout);
        let file = told.rsplit_once(&format!("{MARK}\n"));
        file.map(|(_, file)| file.trim_end().to_owned())
            .filter(|_| output.status.success())
            .ok_or_else(|| "what may be replaced could not be told there".to_owned())
    }
}

/// What to copy.
struct Source {
    side: Side,
    path: String,
    /// What it is called where it arrives.
    name: String,
}

/// How one end of a copy failed: its exit code and what it said.
type Failed = (Option<i32>, String);

/// Wait for one end of a copy. Fails with what it said, and with its exit code.
async fn end(mut child: tokio::process::Child) -> Result<(), Failed> {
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

/// Start a script on both sides, of which the second reads what the first writes.
fn joined(
    from: &Source,
    send: &str,
    to: &Side,
    names: &[(&str, &str)],
    take: &str,
    output: Stdio,
) -> Result<(tokio::process::Child, tokio::process::Child), String> {
    let what = [("s", &*from.path)];
    let mut sender = (from.side).start(&what, send, Stdio::null(), Stdio::piped())?;
    let archive = sender.stdout.take().ok_or("there is no output to send")?;
    let archive: Stdio = archive
        .try_into()
        .map_err(|error: std::io::Error| error.to_string())?;
    let taker = to.start(names, take, archive, output)?;
    Ok((sender, taker))
}

/// Copy to `path`. What exists there is only replaced when the user agreed to that.
async fn carry(from: &Source, to: &Side, path: &str, agreed: &Agreed) -> Result<(), String> {
    let (all, only) = match agreed {
        Agreed::All => ("1", String::new()),
        Agreed::Only(paths) if paths.is_empty() => ("", String::new()),
        Agreed::Only(paths) => ("", to.note(paths).await?),
    };
    let names = [("t", path), ("n", &*from.name), ("y", all), ("a", &only)];
    let send = [FROM, SEND].concat();
    let take = [KINDS, TO, TAKEN, RECEIVE].concat();
    let (sender, taker) = joined(from, &send, to, &names, &take, Stdio::null())?;
    both(futures_util::future::join(end(sender), end(taker)).await)
}

/// What exists at `path` and would be replaced, by its path there.
async fn look(from: &Source, to: &Side, path: &str) -> Result<Vec<String>, String> {
    let names = [("t", path), ("n", &*from.name), ("strict", "")];
    let send = [FROM, KINDS, "kinds \"$s\""].concat();
    let take = [TO, TAKEN, &format!("echo '{MARK}'; taken")].concat();
    let (sender, mut taker) = joined(from, &send, to, &names, &take, Stdio::piped())?;
    let mut told = Vec::new();
    let output = taker.stdout.take();
    let read = async {
        if let Some(mut output) = output {
            // The end of the program tells whether that was all.
            let _ = output.read_to_end(&mut told).await;
        }
    };
    let (ended, ()) =
        futures_util::future::join(futures_util::future::join(end(sender), end(taker)), read).await;
    both(ended)?;
    let told = String::from_utf8_lossy(&told);
    let (_, there) = (told.rsplit_once(&format!("{MARK}\n")))
        .ok_or("what is there now could not be looked up")?;
    let all: BTreeSet<_> = there.lines().map(Path::new).collect();
    // What is reached through a link that is replaced stays where it is.
    let whole = |path: &&str| {
        let mut above = Path::new(path).ancestors().skip(1);
        !above.any(|above| all.contains(above))
    };
    Ok(there.lines().filter(whole).map(str::to_owned).collect())
}

/// Why a copy failed, when one of its ends did.
fn both(ended: (Result<(), Failed>, Result<(), Failed>)) -> Result<(), String> {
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

impl Source {
    fn here(path: &str) -> Result<Self, String> {
        let path = path_here(path)?;
        let name = match name_in(&path) {
            Some(name) => name.to_owned(),
            None => name_here(&path)?,
        };
        let side = Side::here();
        Ok(Self { side, path, name })
    }

    async fn on(provider: &Provider<'_>, machine: Machine, path: &str) -> Result<Self, String> {
        let path = path_there(path)?;
        // Only this computer may choose it.
        let name = name_in(path).unwrap_or(&machine.name).to_owned();
        check_file_name(&name)?;
        let side = Side::on(provider, machine).await?;
        let path = path.to_owned();
        Ok(Self { side, path, name })
    }
}

async fn source(providers: &Providers<'_>, word: &str) -> Result<Source, String> {
    match place(word) {
        Place::Here(path) => Source::here(path),
        Place::On(name, _) if is_pattern(name) || name.contains(',') => {
            Err("copy from one machine at a time".to_owned())
        }
        Place::On(name, path) => {
            path_there(path)?;
            let (provider, machine) = find(providers, name).await?;
            Source::on(provider, machine, path).await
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

/// What is lost of files on a machine, by their paths there.
pub fn lost_there(paths: &[String]) -> Vec<String> {
    let whole = |path: &String| match path.strip_prefix("./").unwrap_or(path) {
        path if path.starts_with('/') => path.to_owned(),
        path => format!("~/{path}"),
    };
    ending::replaced(&paths.iter().map(whole).collect::<Vec<_>>())
}

/// What a copy to a machine would replace there, by the paths there. It is looked up without changing
/// anything.
#[cfg(any(test, feature = "tui"))]
pub async fn replaced_there(
    provider: &Provider<'_>,
    machine: &Machine,
    from: &str,
    to: &str,
) -> Result<Vec<String>, String> {
    let to = path_there(to)?;
    let side = Side::on(provider, machine.clone()).await?;
    look(&Source::here(from)?, &side, to).await
}

/// What a copy from a machine would replace on this computer.
#[cfg(any(test, feature = "tui"))]
pub async fn replaced_here(
    provider: &Provider<'_>,
    machine: &Machine,
    from: &str,
    to: &str,
) -> Result<Vec<String>, String> {
    let from = Source::on(provider, machine.clone(), from).await?;
    look(&from, &Side::here(), &path_here(to)?).await
}

/// Copy to this computer.
async fn to_here(sources: &[Source], path: &str, agreed: Option<Agreed>) -> Result<(), String> {
    let here = Side::here();
    let agreed = if let Some(agreed) = agreed {
        agreed
    } else {
        let mut there = Vec::new();
        for source in sources {
            there.extend(look(source, &here, path).await?);
        }
        let lost = Lost::of("this computer".to_owned(), &ending::replaced(&there));
        ending::agree_to(("Copy to", "copied"), &[lost], false)?;
        Agreed::Only(there.into_iter().collect())
    };
    for source in sources {
        carry(source, &here, path, &agreed).await?;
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
    // What was agreed to before, whichever machine it is.
    let before = if options.agreed {
        Some(Agreed::read()?)
    } else {
        options.yes.then_some(Agreed::All)
    };
    let Some(machines) = machines else {
        return to_here(&sources, &path, before).await;
    };
    let which = Which::new(&[machines.to_owned()], false);
    let (sources, path) = (&sources, &*path);
    let chosen = (choose(providers, &which).await.found()?)
        .in_state(&which, &[MachineState::Running])
        .await;
    // What is replaced on each machine, which the user agreed to.
    let mut agreed = BTreeMap::new();
    if before.is_none() {
        let mut looks: Vec<BoxFuture<'_, _>> = Vec::new();
        for one in &chosen.machines {
            looks.push(Box::pin(async move {
                let mut there = Vec::new();
                let to = Side::on(one.provider, one.machine.clone()).await?;
                for source in sources {
                    there.extend(look(source, &to, path).await?);
                }
                Ok::<_, String>(there)
            }));
        }
        let looks = at_once(LOOKS_AT_ONCE, looks).await;
        let mut lost = Vec::new();
        for (one, there) in chosen.machines.iter().zip(looks) {
            // Copying to it fails for the same reason, and otherwise replaces nothing.
            let there = there.unwrap_or_default();
            lost.push(Lost::of(one.machine.name.clone(), &lost_there(&there)));
            agreed.insert(one.key(), Agreed::Only(there.into_iter().collect()));
        }
        ending::agree_to(("Copy to", "copied"), &lost, false)?;
    }
    let (agreed, before) = (&agreed, &before);
    chosen
        .each(|provider, machine| {
            let copied: BoxFuture<'_, _> = Box::pin(async move {
                let key = (provider.info.provider_id.clone(), machine.id.clone());
                let nothing = Agreed::nothing();
                let agreed = before.as_ref().or_else(|| agreed.get(&key));
                let agreed = agreed.unwrap_or(&nothing);
                let to = Side::on(provider, machine).await?;
                for source in sources {
                    carry(source, &to, path, agreed).await?;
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

    const fn asking(paths: Vec<String>, yes: bool) -> Copy {
        Copy {
            paths,
            yes,
            agreed: false,
        }
    }

    async fn copied(fleet: &Fleet, paths: &[&str]) -> Result<(), String> {
        let paths = paths.iter().map(|path| (*path).to_owned()).collect();
        copy(&fleet.fakes().providers(), &asking(paths, false)).await
    }

    /// The same, after the user agreed.
    async fn replaced(fleet: &Fleet, paths: &[&str]) -> Result<(), String> {
        let paths = paths.iter().map(|path| (*path).to_owned()).collect();
        copy(&fleet.fakes().providers(), &asking(paths, true)).await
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
        // Nothing of this exists yet, not even the second time, as it goes into the directory then.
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
        // The link is replaced, and with it nothing of where it leads.
        let error = copied(&fleet, &["web:site", &to]).await;
        let error = error.expect_err("nobody to ask");
        assert!(error.contains("/site/docs as it is now"), "{error}");
        assert!(!error.contains("docs/file"), "{error}");
        assert_eq!(replaced(&fleet, &["web:site", &to]).await, Ok(()));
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
        assert_eq!(replaced(&fleet, &["web:-a/-b", &back]).await, Ok(()));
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
        let error = carry(&source.expect("source"), &to, "x", &Agreed::nothing()).await;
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

    #[tokio::test(flavor = "multi_thread")]
    async fn nothing_that_exists_is_replaced_without_a_question() {
        let fleet = Fleet::new(["bm1", "bm2", "bm3"]);
        let here = tempfile::tempdir().expect("directory");
        let path = |name: &str| here.path().join(name).display().to_string();
        let notes = here.path().join("notes");
        std::fs::create_dir_all(notes.join("sub")).expect("directory");
        std::fs::write(notes.join("a b"), "new").expect("file");
        std::fs::write(notes.join("sub/c"), "new").expect("file");
        for name in ["bm1", "bm3"] {
            std::fs::create_dir_all(fleet.home(name).join("to/notes/sub")).expect("directory");
        }
        fleet.write("bm1", "to/notes/a b", "old");
        fleet.write("bm1", "to/notes/kept", "old");
        let on = |name: &str, file: &str| {
            std::fs::read_to_string(fleet.home(name).join(file)).unwrap_or_default()
        };
        // There is no terminal to ask in here.
        let words = [&*path("notes"), "bm*:to/"];
        let error = copied(&fleet, &words).await.expect_err("nobody to ask");
        assert!(
            error.contains("bm1 loses:\n  ~/to/notes/a b as it is now\n"),
            "{error}"
        );
        assert!(
            error.contains("Nothing is lost on bm2, bm3.") && error.contains("--yes"),
            "{error}"
        );
        assert!(!error.contains("kept") && !error.contains("sub"), "{error}");
        assert_eq!(on("bm1", "to/notes/a b"), "old");
        assert!(!fleet.home("bm2").join("to").exists());
        // Directories alone are joined, and nothing is lost by that.
        assert_eq!(
            copied(&fleet, &[&path("notes"), "bm2,bm3:to/"]).await,
            Ok(())
        );
        assert_eq!(on("bm3", "to/notes/sub/c"), "new");
        assert_eq!(replaced(&fleet, &words).await, Ok(()));
        assert_eq!(on("bm1", "to/notes/a b"), "new");
        assert_eq!(on("bm1", "to/notes/kept"), "old");

        // To this computer too.
        fleet.write("bm1", "log", "theirs");
        std::fs::write(here.path().join("log"), "mine").expect("file");
        let words = ["bm1:log", &*path("log")];
        let error = copied(&fleet, &words).await.expect_err("nobody to ask");
        let lost = format!("this computer loses:\n  {} as it is now", path("log"));
        assert!(error.contains(&lost), "{error}");
        let read = || std::fs::read_to_string(here.path().join("log")).expect("file");
        assert_eq!(read(), "mine");
        assert_eq!(replaced(&fleet, &words).await, Ok(()));
        assert_eq!(read(), "theirs");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_came_after_the_look_is_not_replaced_either() {
        let fleet = Fleet::new(["web"]);
        let here = tempfile::tempdir().expect("directory");
        let note = here.path().join("note").display().to_string();
        std::fs::write(&note, "new").expect("file");
        fleet.write("web", "note", "old");
        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let (provider, machine) = find(&providers, "web").await.expect("machine");
        let lost = replaced_there(provider, &machine, &note, "").await;
        assert_eq!(lost, Ok(vec!["./note".to_owned()]));
        let lost = replaced_here(provider, &machine, "note", &note).await;
        assert_eq!(lost, Ok(vec![note.clone()]));
        let to = Side::on(provider, machine).await.expect("side");
        let from = Source::here(&note).expect("source");
        let read = || std::fs::read_to_string(fleet.home("web").join("note")).expect("file");
        let only = |paths: &[&str]| Agreed::Only(paths.iter().map(|it| (*it).to_owned()).collect());
        // Who agreed to one file did not agree to another.
        for agreed in [only(&[]), only(&["./other", "./not", "note"])] {
            let error = carry(&from, &to, ".", &agreed).await.expect_err("refused");
            assert!(error.contains("nobody agreed to replace ./note"), "{error}");
            assert_eq!(read(), "old");
        }
        assert_eq!(carry(&from, &to, ".", &only(&["./note"])).await, Ok(()));
        assert_eq!(read(), "new");

        // In a directory, with a link that is replaced and what is reached through it.
        let site = here.path().join("site");
        std::fs::create_dir_all(site.join("docs")).expect("directory");
        for file in ["a", "docs/c"] {
            std::fs::write(site.join(file), "new").expect("file");
        }
        let there = fleet.home("web").join("site");
        std::fs::create_dir(fleet.home("web").join("far")).expect("directory");
        std::fs::create_dir(&there).expect("directory");
        fleet.write("web", "site/a", "old");
        fleet.write("web", "far/c", "far");
        std::os::unix::fs::symlink("../far", there.join("docs")).expect("link");
        let from = Source::here(&site.display().to_string()).expect("source");
        let error = carry(&from, &to, ".", &only(&["./site/a"])).await;
        let error = error.expect_err("the link came later");
        assert!(error.contains("replace ./site/docs"), "{error}");
        assert!(
            !error.contains("site/a") && !error.contains("docs/c"),
            "{error}"
        );
        let both = only(&["./site/a", "./site/docs"]);
        assert_eq!(carry(&from, &to, ".", &both).await, Ok(()));
        let on = |file: &str| std::fs::read_to_string(fleet.home("web").join(file)).expect("file");
        assert_eq!(
            (on("site/a"), on("site/docs/c")),
            ("new".into(), "new".into())
        );
        assert_eq!(on("far/c"), "far");
        // Nothing is left of what was refused.
        let left = names(&fleet.home("web"));
        assert!(
            left.iter().all(|name| !name.starts_with(".copy")),
            "{left:?}"
        );
    }
}
