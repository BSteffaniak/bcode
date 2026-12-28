//! The user's word before the first copy of a sign-in leaves this computer.
//!
//! What was allowed for good is state and no configuration, which can be read-only.
use crate::{claude::write_private, record};
use std::{
    collections::BTreeSet,
    io::{ErrorKind, IsTerminal as _},
    path::PathBuf,
};

/// A copy that is about to be made.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Copy {
    pub name: String,
    pub title: String,
    pub account: Option<String>,
    pub risk: Option<String>,
}

/// What the user says.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Word {
    Once,
    Always,
    No,
    /// Nobody is there to say it.
    Nobody,
}

fn file() -> PathBuf {
    record::directory().join("credentials").join("copies.json")
}

/// The sign-ins whose copies are allowed for good.
///
/// # Errors
/// When that cannot be read. Nothing counts as allowed then.
pub fn allowed() -> Result<BTreeSet<String>, String> {
    let path = file();
    match std::fs::read(&path) {
        Ok(text) => {
            serde_json::from_slice(&text).map_err(|_| format!("{} is damaged", path.display()))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// Allow copies of these for good.
pub fn allow(names: impl IntoIterator<Item = String>) -> Result<(), String> {
    let mut all = allowed()?;
    all.extend(names);
    let text = serde_json::to_string(&all).map_err(|error| error.to_string())?;
    write_private(&file(), &text).map_err(|error| format!("{}: {error}", file().display()))
}

/// Ask again before these are copied.
pub fn forbid(name: &str) -> Result<bool, String> {
    let mut all = allowed()?;
    let was = all.remove(name);
    let text = serde_json::to_string(&all).map_err(|error| error.to_string())?;
    write_private(&file(), &text).map_err(|error| format!("{}: {error}", file().display()))?;
    Ok(was)
}

/// What is copied to where, as the user is asked.
pub fn question(copies: &[Copy], machine: &str) -> String {
    let mut text = format!("{machine} would get a copy of what you are signed in with here:");
    for copy in copies {
        text.push_str("\n  ");
        text.push_str(&copy.title);
        if let Some(account) = &copy.account {
            text.push_str(" of ");
            text.push_str(account);
        }
        if let Some(risk) = &copy.risk {
            text.push_str(". ");
            text.push_str(risk);
        }
    }
    text.push_str("\nCopy? [y] once, [a] always, [N] no: ");
    text
}

fn word(line: &str) -> Word {
    match &*line.trim().to_lowercase() {
        "y" | "yes" => Word::Once,
        "a" | "always" => Word::Always,
        _ => Word::No,
    }
}

/// Ask in the terminal, where there is one.
pub fn ask(copies: &[Copy], machine: &str) -> Word {
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return Word::Nobody;
    }
    eprint!("{}", question(copies, machine));
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return Word::No;
    }
    word(&line)
}

/// What the user said about copies.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Said {
    /// Those that may be made.
    pub may: BTreeSet<String>,
    /// Those that the user did not want.
    pub refused: BTreeSet<String>,
}

/// Which of those copies may be made, after a question about those that were not allowed before.
///
/// # Errors
/// When it is not known what was allowed, or it cannot be saved.
pub fn settle(
    copies: &[Copy],
    machine: &str,
    ask: impl FnOnce(&[Copy], &str) -> Word,
) -> Result<Said, String> {
    let mut may = allowed()?;
    let mut refused = BTreeSet::new();
    let new: Vec<_> = copies
        .iter()
        .filter(|copy| !may.contains(&copy.name))
        .cloned()
        .collect();
    if new.is_empty() {
        return Ok(Said { may, refused });
    }
    let names = || new.iter().map(|copy| copy.name.clone());
    match ask(&new, machine) {
        Word::Nobody => {}
        Word::No => refused.extend(names()),
        Word::Once => may.extend(names()),
        Word::Always => {
            allow(names())?;
            may.extend(names());
        }
    }
    Ok(Said { may, refused })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy(name: &str) -> Copy {
        Copy {
            name: name.to_owned(),
            title: format!("The {name} key"),
            account: Some("me@example.com".to_owned()),
            risk: Some("Whoever has it can use it".to_owned()),
        }
    }

    #[test]
    fn only_what_was_allowed_for_good_is_not_asked_again() {
        let directory = tempfile::tempdir().expect("directory");
        record::use_directory(directory.path().join("machines"));
        let both = [copy("a"), copy("b")];
        let no = settle(&both, "web", |_, _| Word::No).expect("no");
        assert!(no.may.is_empty() && no.refused.len() == 2);
        let nobody = settle(&both, "web", |_, _| Word::Nobody);
        assert_eq!(nobody, Ok(Said::default()));
        let once = settle(&both[..1], "web", |_, _| Word::Once).expect("once");
        assert!(once.may.contains("a"));
        // Once was not for good.
        settle(&both[..1], "web", |new, _| {
            assert_eq!(new.len(), 1);
            Word::Always
        })
        .expect("always");
        let may = settle(&both, "web", |new, machine| {
            assert_eq!((new, machine), (&both[1..], "web"));
            Word::No
        });
        assert_eq!(may.expect("one").may, BTreeSet::from(["a".to_owned()]));
        settle(&both[..1], "web", |_, _| panic!("it was allowed for good")).expect("quiet");
    }

    #[test]
    fn a_damaged_note_allows_nothing() {
        let directory = tempfile::tempdir().expect("directory");
        record::use_directory(directory.path().join("machines"));
        allow(["a".to_owned()]).expect("saved");
        std::fs::write(file(), "{").expect("damage");
        assert!(settle(&[copy("a")], "web", |_, _| Word::Once).is_err());
    }

    #[test]
    fn the_question_names_what_goes_where_and_its_risk() {
        let text = question(&[copy("a")], "web");
        for part in [
            "web",
            "The a key of me@example.com",
            "Whoever has it can use it",
            "always",
        ] {
            assert!(text.contains(part), "{text}");
        }
        assert_eq!(
            [word("a\n"), word("Y"), word("\n"), word("x")],
            [Word::Always, Word::Once, Word::No, Word::No]
        );
    }
}
