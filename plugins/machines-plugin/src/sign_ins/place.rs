//! Placing sign-ins on a machine and taking them back.
//!
//! Each has a directory there, with what its plugin packed and the scripts that place, check and
//! remove it. So it can be taken back later without its plugin, which may be disabled or changed.
use super::{
    found::{Program, is_name},
    packing::Private,
    plan::Planned,
    rules::Way,
    shared::{self, Shared},
};
use crate::{
    cli::printable,
    providers::Provider,
    put::{Here, Put},
    setup::{archive, login, quote, remote},
};
use bcode_machine_models::{
    Machine,
    agent::{BrokerAccess, PackRequest, PackedSignIn, SignInWay},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeMap, fmt::Write as _};

/// Where they are on a machine.
const DIRECTORY: &str = "d=\"$HOME/.config/bcode/machine/sign-ins\"";
/// Separates an answer from what a login shell prints first.
const MARK: &str = "--- sign-ins ---";
/// What a check exits with when the program that signs in is not there.
const NO_PROGRAM: &str = "3";

/// Runs one of the scripts of the sign-in `$n`.
const SCRIPT: &str = "run() { SIGN_IN_DIRECTORY=\"$d/$n/files\" \
                      BROKER_DEVICE=\"$HOME/.config/bcode/auth-broker-device.json\" \
                      sh \"$d/$n/$1\" </dev/null; }";

/// Goes before the name of one that was taken back, when a file in its place there is somebody's own.
const STAYS: &str = "--- stays: ";
/// Goes before the path of a file that is somebody's own, so that nothing was placed there.
const THEIRS: &str = "--- theirs: ";
/// Goes before the new path of a file that was set aside.
const ASIDE: &str = "--- aside: ";

/// Takes back the sign-in `$n`, when it is there. Its script lists what stays.
const TAKE_BACK: &str = "if [ -d \"$d/$n\" ]; then if [ -e \"$d/$n/remove\" ]; then run remove; fi; \
                         if [ -s \"$d/$n/files/kept\" ]; then echo \"--- stays: $n\"; fi; \
                         rm -rf \"$d/$n\"; fi";

/// The rest of the line that begins with this in the answer of a machine.
fn after<'a>(answer: &'a str, begin: &str) -> Option<&'a str> {
    let mut lines = answer.lines();
    lines.find_map(|line| line.trim_end().strip_prefix(begin))
}

/// What became of one that was to be placed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Came {
    Placed(Placed),
    /// Somebody's own is there, in the file of this path, and stays.
    Theirs(String),
}

/// What became of one that was to be taken back.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Taken {
    Back,
    /// What somebody put in its place there stays.
    Stays,
}

impl Taken {
    /// What to say of the sign-in of this name.
    pub fn told(self, name: &str) -> String {
        match self {
            Self::Back => format!("{name} was taken back"),
            Self::Stays => format!(
                "{name} is not from here any more: somebody signed in there or changed it, and that stays"
            ),
        }
    }
}

/// What a machine got.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Placed {
    /// Absent for settings.
    pub way: Option<Way>,
    /// Another one differs in this.
    pub mark: String,
    /// UNIX-seconds time by which it has to be placed again.
    pub renew_by: Option<u64>,
}

/// Whether an agent can sign in with what it got.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Works {
    Yes,
    No,
    /// Its program is not there, or its plugin has no check.
    Untried,
}

impl From<Way> for SignInWay {
    fn from(way: Way) -> Self {
        match way {
            Way::Relay => Self::Relay,
            Way::Token => Self::Token,
            Way::Copy => Self::Copy,
        }
    }
}

/// What follows the way in the mark of one that is not placed yet, or not known to be.
const UNFINISHED: &str = "unfinished";

impl Placed {
    /// One that a machine may have from now on. No other mark is like this one, so that it is placed
    /// again.
    pub fn unfinished(way: Way) -> Self {
        Self {
            way: Some(way),
            mark: format!("{}-{UNFINISHED}", way.name()),
            renew_by: None,
        }
    }

    /// One as the mark on a machine tells it, with what was known of it `before`.
    pub fn of_mark(mark: String, before: Option<&Self>) -> Self {
        if let Some(before) = before.filter(|before| before.mark == mark) {
            return before.clone();
        }
        let mut ways = [Way::Relay, Way::Token, Way::Copy].into_iter();
        Self {
            way: ways.find(|way| mark.starts_with(&format!("{}-", way.name()))),
            mark,
            renew_by: None,
        }
    }
}

/// Without anything that means something to a shell.
fn clean(text: &str) -> String {
    text.replace(|letter: char| !letter.is_ascii_alphanumeric(), "_")
}

/// Changes when a machine has to get another one: with the sign-in, its way and the broker's
/// credential. What the broker gives does not change with the sign-in here.
pub fn mark(planned: &Planned) -> String {
    let fingerprint = planned.found.told.fingerprint.as_deref();
    let parts = [
        Some(planned.way.name()),
        fingerprint.filter(|_| planned.way != Way::Relay),
        planned.broker.as_deref(),
    ];
    let parts = parts.map(|part| part.map_or_else(String::new, clean));
    parts.join("-")
}

/// Where one is packed.
struct Packing {
    directory: Private,
    name: String,
}

fn failed(error: impl std::fmt::Display) -> String {
    format!("could not write a private file: {error}")
}

impl Packing {
    fn new(name: &str) -> Result<Self, String> {
        let packing = Self {
            directory: Private::new().map_err(failed)?,
            name: name.to_owned(),
        };
        bcode_confined_fs::create_private_dir_all(&packing.files()).map_err(failed)?;
        Ok(packing)
    }

    fn files(&self) -> std::path::PathBuf {
        self.directory.path().join(&self.name).join("files")
    }

    /// Changes with what is packed. Only for what holds no secret.
    fn fingerprint(&self, packed: &PackedSignIn) -> std::io::Result<String> {
        let mut digest = Sha256::new();
        digest.update(&packed.place);
        let mut names: Vec<_> = std::fs::read_dir(self.files())?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<_, _>>()?;
        names.sort();
        for name in names {
            let text = std::fs::read(name)?;
            digest.update(text.len().to_le_bytes());
            digest.update(text);
        }
        let digest = digest.finalize();
        Ok(digest.iter().take(8).fold(String::new(), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        }))
    }

    /// Send it. What was there before of this name goes first. What cannot be placed is taken back,
    /// and stays noted there when that fails too. Only one that was placed gets its `mark`. Returns the
    /// path of a file in its place that is somebody's own, if there is one.
    async fn send(
        self,
        provider: &Provider<'_>,
        machine: &Machine,
        packed: &PackedSignIn,
        way: Option<Way>,
        mark: &str,
    ) -> Result<Option<String>, String> {
        let unfinished =
            way.map_or_else(|| UNFINISHED.to_owned(), |way| Placed::unfinished(way).mark);
        let one = self.directory.path().join(&self.name);
        let put = Put::on(provider, machine)?;
        for (file, text) in [
            ("place", Some(&*packed.place)),
            ("remove", Some(&*packed.remove)),
            ("check", packed.check.as_deref()),
            ("mark", Some(&unfinished)),
            // Another computer may have placed one of the same name.
            ("owner", put.as_ref().map(|put| &*put.here.id)),
        ] {
            if let Some(text) = text {
                std::fs::write(one.join(file), text).map_err(failed)?;
            }
        }
        let name = &self.name;
        let archive = archive(self.directory.path(), &[name]).await?;
        let theirs = |files: &str| {
            format!(
                "if [ -s \"{files}/kept\" ]; then echo \"{THEIRS}$(head -n 1 \"{files}/kept\")\"; fi"
            )
        };
        let command = put.map_or_else(
            || {
                format!(
                    "set -e; umask 077; {DIRECTORY}; n={name}; {SCRIPT}; mkdir -p \"$d\"; {TAKE_BACK}; \
                     tar -xf - -C \"$d\"; if ! run place; then if run remove; then rm -rf \"$d/$n\"; fi; exit 1; fi; \
                     echo '{mark}' >\"$d/$n/mark\"; {}",
                    theirs("$d/$n/files")
                )
            },
            |put| {
                let theirs = theirs(&format!("$d/sign-ins/{name}/files"));
                format!("{}place_sign_in {name} '{mark}'\n{theirs}", put.begins())
            },
        );
        let answer = remote(provider, machine, &login(&command), &archive).await?;
        Ok(after(&answer, THEIRS).map(str::to_owned))
    }
}

/// Have the plugin pack a sign-in, and place it. `note` is called before anything there changes. Of one
/// that machines share, nothing stays where somebody's own is in its place.
pub async fn place(
    provider: &Provider<'_>,
    machine: &Machine,
    planned: &Planned,
    note: impl FnOnce() -> Result<(), String>,
) -> Result<Came, String> {
    let told = &planned.found.told;
    let packing = Packing::new(&told.name)?;
    let broker = planned.broker.clone();
    let request = PackRequest {
        name: told.name.clone(),
        way: planned.way.into(),
        directory: packing.files().display().to_string(),
        broker: broker.map(|credential| BrokerAccess { credential }),
    };
    if planned.way == Way::Copy && planned.found.shared == Shared::Kept {
        shared::put(&told.name, &packing.files())?;
    }
    let packed = planned.found.pack(provider.sign_ins().0, request).await?;
    let mark = mark(planned);
    note()?;
    let way = Some(planned.way);
    let sent = packing.send(provider, machine, &packed, way, &mark).await;
    let theirs = sent.map_err(|error| {
        let help = if planned.way == Way::Relay {
            " Check that Bcode there supports 'auth-broker connect' for this agent and update it if needed."
        } else {
            ""
        };
        format!("{} was not placed: {error}.{help}", told.title)
    })?;
    if planned.found.shared == Shared::Kept
        && let Some(path) = theirs
    {
        remove(provider, machine, &told.name).await?;
        return Ok(Came::Theirs(path));
    }
    Ok(Came::Placed(Placed {
        way: Some(planned.way),
        mark,
        renew_by: packed.renew_by,
    }))
}

/// Place a sign-in of this name, whose only file `key` has this text.
#[cfg(test)]
pub async fn place_packed(
    provider: &Provider<'_>,
    machine: &Machine,
    (name, key): (&str, &str),
    packed: &PackedSignIn,
) -> Result<(), String> {
    let packing = Packing::new(name)?;
    std::fs::write(packing.files().join("key"), key).map_err(failed)?;
    packing
        .send(provider, machine, packed, None, "copy-one-")
        .await
        .map(drop)
}

/// The name under which the settings of an agent are placed.
pub fn settings_name(harness: &str) -> String {
    format!("settings-{harness}")
}

/// Send the settings of an agent that every machine may have, unless it has these `before`. Returns
/// what it has now, if anything.
pub async fn send_settings(
    provider: &Provider<'_>,
    machine: &Machine,
    program: &Program,
    before: Option<&Placed>,
) -> Result<Option<Placed>, String> {
    let name = settings_name(&program.told.harness);
    if !is_name(&name) {
        return Err("unexpected name of a harness".to_owned());
    }
    let packing = Packing::new(&name)?;
    let directory = packing.files().display().to_string();
    let settings = program.settings(provider.sign_ins().0, directory).await?;
    let Some(packed) = settings.packed else {
        if before.is_some() {
            remove(provider, machine, &name).await?;
        }
        return Ok(None);
    };
    let mark = packing.fingerprint(&packed).map_err(failed)?;
    if let Some(before) = before.filter(|before| before.mark == mark) {
        return Ok(Some(before.clone()));
    }
    let sent = packing.send(provider, machine, &packed, None, &mark);
    sent.await?;
    Ok(Some(Placed {
        way: None,
        mark,
        renew_by: None,
    }))
}

/// Defines whether the sign-in `$n` is from here. On a machine that Bcode made all are. An earlier
/// version did not note it.
fn own(provider: &Provider<'_>) -> Result<String, String> {
    if !provider.info.existing {
        return Ok("is_own() { :; }".to_owned());
    }
    Ok(format!(
        "is_own() {{ [ ! -e \"$d/$n/owner\" ] || [ \"$(cat \"$d/$n/owner\")\" = {} ]; }}",
        Here::get()?.id
    ))
}

/// Take back one that a machine got. It is no error when it is not there.
pub async fn remove(
    provider: &Provider<'_>,
    machine: &Machine,
    name: &str,
) -> Result<Taken, String> {
    if !is_name(name) {
        return Err("unexpected name of a sign-in".to_owned());
    }
    let command = Put::on(provider, machine)?.map_or_else(
        || format!("set -e; {DIRECTORY}; n={name}; {SCRIPT}; {TAKE_BACK}"),
        |put| {
            format!(
                "{}undo_sign_in {name}\nif [ -e \"$T/said\" ] && \
                 grep -Eq '^(changed|holds)' \"$T/said\"; then echo '{STAYS}{name}'; fi",
                put.begins()
            )
        },
    );
    let answer = remote(provider, machine, &login(&command), &[]).await?;
    Ok(if after(&answer, STAYS).is_some() {
        Taken::Stays
    } else {
        Taken::Back
    })
}

/// Have nothing of one be from here any more, and leave alone what its agent uses there now: somebody
/// signed in there since.
pub async fn let_go(provider: &Provider<'_>, machine: &Machine, name: &str) -> Result<(), String> {
    if !is_name(name) {
        return Err("unexpected name of a sign-in".to_owned());
    }
    let command = Put::on(provider, machine)?.map_or_else(
        || format!("{DIRECTORY}; rm -rf \"$d/{name}\""),
        |put| {
            // What is still to be told of it stays noted.
            format!(
                "{}s=\"$d/sign-ins/{name}\"\n\
                 if [ -e \"$s/owner\" ] && ! has_line \"$me\" \"$s/owner\"; then exit 0; fi\n\
                 if [ -s \"$s/held/paths\" ]; then rm -f \"$s/mark\"; else discard \"$s\"; fi",
                put.begins()
            )
        },
    );
    remote(provider, machine, &login(&command), &[])
        .await
        .map(drop)
}

/// Give a file there that is somebody's own another name beside it, and return its new path.
pub async fn set_aside(
    provider: &Provider<'_>,
    machine: &Machine,
    path: &str,
) -> Result<String, String> {
    let command = format!(
        "set -e; p={}; n=; while [ -e \"$p.before-bcode$n\" ] || [ -L \"$p.before-bcode$n\" ]; do \
         n=$((${{n:-1}} + 1)); done; mv \"$p\" \"$p.before-bcode$n\"; echo \"{ASIDE}$p.before-bcode$n\"",
        quote(path)
    );
    let answer = remote(provider, machine, &login(&command), &[]).await?;
    let aside = after(&answer, ASIDE).map(str::to_owned);
    aside.ok_or_else(|| "unexpected output from the machine".to_owned())
}

/// Have a file that was set `aside` be at its `path` again, unless there is another one now.
pub async fn put_back(
    provider: &Provider<'_>,
    machine: &Machine,
    aside: &str,
    path: &str,
) -> Result<(), String> {
    let command = format!(
        "p={}; if [ -e \"$p\" ] || [ -L \"$p\" ]; then exit 1; fi; mv {} \"$p\"",
        quote(path),
        quote(aside)
    );
    remote(provider, machine, &login(&command), &[])
        .await
        .map(drop)
}

/// A removal script may deliberately leave a changed credential behind. Remember that
/// even after its staging directory is gone, including on a retry of preparation.
const REVIEW: &str = "$HOME/.config/bcode/machine/review-sign-ins";

/// Take back all of them, as before a machine is copied.
pub async fn remove_all(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    let command = format!(
        "set -e; {DIRECTORY}; {SCRIPT}; for one in \"$d\"/*; do [ -d \"$one\" ] || continue; \
         n=${{one##*/}}; if [ -f \"$one/remove\" ]; then run remove; else mkdir -p \"{REVIEW}\"; fi; \
         if [ -s \"$one/files/kept\" ]; then mkdir -p \"{REVIEW}\"; echo \"{STAYS}$n\"; fi; \
         rm -rf \"$one\"; done"
    );
    let answer = remote(provider, machine, &login(&command), &[]).await?;
    let lines = answer.lines();
    for name in lines.filter_map(|line| line.trim_end().strip_prefix(STAYS)) {
        eprintln!("{}: {}", machine.name, Taken::Stays.told(&printable(name)));
    }
    Ok(())
}

/// Check after all of setup's cleanup has run, so a changed file does not interrupt
/// removal of unrelated credentials. Never read credential contents into diagnostics.
pub(super) async fn check_removed(
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<(), String> {
    let command = format!(
        r#"set -e; {DIRECTORY}
for dir in "$d" "$HOME/.config/bcode/machine/credentials"; do
    if [ -L "$dir" ]; then exit 1; fi
    if [ -e "$dir" ]; then test -d "$dir" && test -r "$dir" && test -x "$dir" || exit 1; fi
    for path in "{REVIEW}" "$dir"/* "$dir"/.[!.]* "$dir"/..?*; do
        if [ -e "$path" ] || [ -L "$path" ]; then echo 'review sign-ins'; exit 0; fi
    done
done
echo 'sign-ins removed'"#
    );
    let answer = remote(provider, machine, &login(&command), &[]).await?;
    if answer.lines().last() != Some("sign-ins removed") {
        return Err(format!(
            "check remaining credentials on {} before publishing; remove {REVIEW} only after checking",
            machine.name
        ));
    }
    Ok(())
}

/// The sign-ins that a machine got from here and has now, with their marks.
pub async fn there(
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<BTreeMap<String, String>, String> {
    let own = own(provider)?;
    let command = format!(
        "echo '{MARK}'; {DIRECTORY}; {own}; for one in \"$d\"/*; do [ -e \"$one/mark\" ] || continue; \
         n=${{one##*/}}; is_own || continue; \
         echo \"${{one##*/}} $(cat \"$one/mark\")\"; done"
    );
    let answer = remote(provider, machine, &login(&command), &[]).await?;
    let (_, answer) = (answer.rsplit_once(MARK)).ok_or("unexpected output from the machine")?;
    let pairs = answer
        .lines()
        .filter_map(|line| line.trim().split_once(' '));
    Ok(pairs
        .filter(|(name, _)| is_name(name))
        .map(|(name, mark)| (name.to_owned(), mark.to_owned()))
        .collect())
}

/// Try on the machine whether its agent can sign in.
pub async fn check(
    provider: &Provider<'_>,
    machine: &Machine,
    name: &str,
) -> Result<Works, String> {
    if !is_name(name) {
        return Err("unexpected name of a sign-in".to_owned());
    }
    let command = format!(
        "{DIRECTORY}; n={name}; {SCRIPT}; if [ -e \"$d/$n/check\" ]; then run check >/dev/null 2>&1; \
         echo '{MARK}'\"$?\"; else echo '{MARK}{NO_PROGRAM}'; fi"
    );
    let answer = remote(provider, machine, &login(&command), &[]).await?;
    match answer.rsplit_once(MARK).map(|(_, status)| status.trim()) {
        Some("0") => Ok(Works::Yes),
        Some(NO_PROGRAM) => Ok(Works::Untried),
        Some(_) => Ok(Works::No),
        None => Err("unexpected output from the machine".to_owned()),
    }
}

#[cfg(all(test, unix))]
#[path = "place_tests.rs"]
pub mod tests;
