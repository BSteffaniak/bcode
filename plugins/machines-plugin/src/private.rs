//! Which computers the user calls private, where their provider cannot tell.
//!
//! The settings name them. A name may be that of another computer later, such as one that was paired
//! after the first was forgotten, so it stands only for the one that had it when it was first used.
use crate::{claude::write_private, record};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{ErrorKind, IsTerminal as _},
    path::PathBuf,
};

/// What is known of one name.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct Meant {
    /// What the computer that is private is known by.
    id: String,
    /// What else the user said yes to. One computer may be reached in several ways, by the network that
    /// this one is in.
    also: BTreeSet<String>,
    /// Those of later ones that are not, as the user said.
    not: BTreeSet<String>,
}

/// By provider and by name.
type Known = BTreeMap<String, BTreeMap<String, Meant>>;

/// What the user says of another computer with the name of a private one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Word {
    Yes,
    No,
    /// Nobody is there to say it.
    Nobody,
}

/// Whether a computer is private.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Is {
    Private,
    /// Nobody says so.
    NotNamed,
    /// Its name was that of another one, with what the user should know.
    Another(String),
}

fn file() -> PathBuf {
    record::directory().join("credentials").join("private.json")
}

fn read() -> Result<Known, String> {
    let path = file();
    match std::fs::read(&path) {
        Ok(text) => {
            serde_json::from_slice(&text).map_err(|_| format!("{} is damaged", path.display()))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Known::new()),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// Whether the computer with this name and [identity](crate::providers::Provider::identity) is private,
/// when the settings of its provider call these names so.
///
/// # Errors
/// When it is not known, or cannot be noted, for which computer a name was used.
pub fn settle(
    named: &BTreeSet<String>,
    provider: &str,
    (name, identity): (&str, &str),
    ask: impl FnOnce(&str) -> Word,
) -> Result<Is, String> {
    if !named.contains(name) {
        return Ok(Is::NotNamed);
    }
    let another = || {
        Is::Another(format!(
            "{name} is another computer than the one that was called so when you named it private, \
             or is reached in another way, so it does not count as private. `bcode machine setup {provider}/{name}` in a terminal \
             asks whether it is"
        ))
    };
    let known = read()?;
    let meant = known.get(provider).and_then(|names| names.get(name));
    let word = match meant {
        Some(meant) if meant.id == identity || meant.also.contains(identity) => {
            return Ok(Is::Private);
        }
        Some(meant) if meant.not.contains(identity) => return Ok(another()),
        Some(_) => ask(&format!("{provider}/{name}")),
        None => Word::Yes,
    };
    match word {
        Word::Nobody => Ok(another()),
        Word::Yes => {
            note(provider, name, |meant| {
                meant.not.remove(identity);
                if meant.id.is_empty() {
                    identity.clone_into(&mut meant.id);
                } else if meant.id != identity {
                    meant.also.insert(identity.to_owned());
                }
            })?;
            Ok(Is::Private)
        }
        Word::No => {
            note(provider, name, |meant| {
                meant.not.insert(identity.to_owned());
            })?;
            Ok(another())
        }
    }
}

/// Forget that the user said no about this computer, as when they set it up again.
pub fn ask_again(provider: &str, name: &str, identity: &str) -> Result<(), String> {
    let known = read()?;
    let meant = known.get(provider).and_then(|names| names.get(name));
    if meant.is_none_or(|meant| !meant.not.contains(identity)) {
        return Ok(());
    }
    note(provider, name, |meant| {
        meant.not.remove(identity);
    })
}

/// Change what is known of one name. The user is never waited for meanwhile.
fn note(provider: &str, name: &str, change: impl FnOnce(&mut Meant)) -> Result<(), String> {
    let _alone = record::alone()?;
    let mut known = read()?;
    let names = known.entry(provider.to_owned()).or_default();
    change(names.entry(name.to_owned()).or_default());
    let text = serde_json::to_string(&known).map_err(|error| error.to_string())?;
    write_private(&file(), &text).map_err(|error| format!("{}: {error}", file().display()))
}

/// Ask in the terminal, where there is one.
pub fn ask(name: &str) -> Word {
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return Word::Nobody;
    }
    eprint!(
        "Your settings call {name} private, but that was another computer or another way to it. Can \
         nobody but you get at this one either? Sign-ins may be copied there then. [y/N] "
    );
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return Word::No;
    }
    match &*line.trim().to_lowercase() {
        "y" | "yes" => Word::Yes,
        _ => Word::No,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_private_only_for_the_computer_that_had_it() {
        let directory = tempfile::tempdir().expect("directory");
        record::use_directory(directory.path().join("machines"));
        let named = BTreeSet::from(["desk".to_owned()]);
        let is = |id: &str, name: &str, word: Option<Word>| {
            let ask = |asked: &str| {
                assert_eq!(asked, "bmux/desk");
                word.expect("nothing is asked")
            };
            settle(&named, "bmux", (name, id), ask).expect("settled")
        };
        assert_eq!(is("a", "lap", None), Is::NotNamed);
        assert_eq!(is("mine", "desk", None), Is::Private);
        assert_eq!(is("mine", "desk", None), Is::Private);
        // A friend's one is called so now.
        let not = |is| matches!(is, Is::Another(told) if told.contains("another computer"));
        assert!(not(is("friend", "desk", Some(Word::Nobody))));
        assert!(not(is("friend", "desk", Some(Word::No))));
        assert!(not(is("friend", "desk", None)));
        assert_eq!(is("mine", "desk", None), Is::Private);
        // It is asked again when the user sets it up.
        ask_again("bmux", "desk", "friend").expect("forgotten");
        assert_eq!(is("friend", "desk", Some(Word::Yes)), Is::Private);
        // The first one stays private, as the user said so of both. A third one is asked for.
        assert_eq!(is("mine", "desk", None), Is::Private);
        assert_eq!(is("friend", "desk", None), Is::Private);
        assert!(not(is("third", "desk", Some(Word::Nobody))));
        // The same name at another provider is one more computer.
        let ssh = settle(&named, "ssh", ("desk", "x"), |_| Word::Nobody);
        assert_eq!(ssh, Ok(Is::Private));
    }

    #[test]
    fn what_cannot_be_read_makes_nothing_private() {
        let directory = tempfile::tempdir().expect("directory");
        record::use_directory(directory.path().join("machines"));
        write_private(&file(), "{").expect("damage");
        let named = BTreeSet::from(["desk".to_owned()]);
        let is = settle(&named, "bmux", ("desk", "a"), |_| Word::Yes);
        assert!(is.is_err());
    }
}
