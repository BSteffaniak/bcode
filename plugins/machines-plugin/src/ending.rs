//! Asking before something is lost that cannot be brought back.
use crate::{
    choose::{LOOKS_AT_ONCE, One, at_once},
    cli::printable,
    look,
    overview::look_at,
    providers::Provider,
};
use bcode_machine_models::{Ability, Ending, Losses};
use futures_util::future::BoxFuture;
use std::{
    collections::BTreeSet,
    io::{BufRead, IsTerminal as _, Write},
};

/// What one machine loses.
pub struct Lost {
    pub name: String,
    pub losses: Losses,
}

/// Which files the user agreed to have replaced.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Agreed {
    /// Whatever is there, as with `--yes`.
    All,
    /// These alone, by the paths that a look told. Any other may have come since.
    Only(BTreeSet<String>),
}

impl Agreed {
    pub const fn nothing() -> Self {
        Self::Only(BTreeSet::new())
    }

    /// The paths that a program which asked the user gives on standard input, one on each line.
    pub fn read() -> Result<Self, String> {
        let text = std::io::read_to_string(std::io::stdin()).map_err(|error| error.to_string())?;
        Ok(Self::Only(text.lines().map(str::to_owned).collect()))
    }

    pub fn has(&self, path: &str) -> bool {
        match self {
            Self::All => true,
            Self::Only(paths) => paths.contains(path),
        }
    }
}

/// How many files a question names at most for one machine.
const MOST_FILES: usize = 20;

impl Lost {
    /// One that loses this, one line each.
    pub fn of(name: String, lines: &[String]) -> Self {
        let losses = lines
            .iter()
            .fold(Losses::default(), |losses, line| losses.and(Some(line)));
        Self { name, losses }
    }
}

/// What is lost when these files are replaced, or taken away for new ones.
pub fn replaced(paths: &[String]) -> Vec<String> {
    let mut lines: Vec<_> = (paths.iter().take(MOST_FILES))
        .map(|path| format!("{path} as it is now"))
        .collect();
    if let Some(more @ 1..) = paths.len().checked_sub(MOST_FILES) {
        lines.push(format!("and {more} more files as they are now"));
    }
    lines
}

/// What each of these machines would lose. Of those that lose nothing, there is only the name.
pub async fn losses(ending: Ending, machines: &[One<'_, '_>]) -> Vec<Lost> {
    let mut looks: Vec<BoxFuture<'_, _>> = Vec::new();
    for one in machines {
        looks.push(Box::pin(async move {
            let status = look_at(one.clone(), look::LIMIT).await;
            let more = ability(ending).and_then(|ability| one.provider.loses(ability));
            Lost {
                losses: Losses::of(ending, &status, &one.provider.info).and(more.as_deref()),
                name: one.machine.name.clone(),
            }
        }));
    }
    at_once(LOOKS_AT_ONCE, looks).await
}

/// What a provider declares of an ending. Deleting is lost in any case.
const fn ability(ending: Ending) -> Option<Ability> {
    match ending {
        Ending::Stop => Some(Ability::Stop),
        Ending::Recover => Some(Ability::Recover),
        Ending::Delete => None,
    }
}

/// Ask before machines end, with what each of them would lose. `yes` tells that the user agreed to
/// all of it.
///
/// # Errors
/// When the user does not agree, or when there is nobody to ask.
pub async fn agree_ending(
    ending: Ending,
    machines: &[One<'_, '_>],
    yes: bool,
) -> Result<(), String> {
    if !yes {
        agree(ending, &losses(ending, machines).await, yes)?;
    }
    if let Some(ability) = ability(ending) {
        for one in machines {
            one.provider.agree(ability);
        }
    }
    Ok(())
}

/// Ask before something else for which a provider declared that it may lose something, with that.
/// Every command that changes something passes here. `machines` are those that it is done to, by
/// name, and `words` as in [`agree_to`].
///
/// # Errors
/// When the user does not agree, or when there is nobody to ask.
pub fn agree_told(
    abilities: &[Ability],
    words: (&str, &str),
    machines: &[(&Provider<'_>, &str)],
    yes: bool,
) -> Result<(), String> {
    let lost: Vec<_> = (machines.iter())
        .map(|(provider, name)| {
            let told = abilities.iter().filter_map(|it| provider.loses(*it));
            Lost {
                name: (*name).to_owned(),
                losses: told.fold(Losses::default(), |losses, loses| losses.and(Some(&loses))),
            }
        })
        .collect();
    agree_to(words, &lost, yes)?;
    for (provider, _) in machines {
        for ability in abilities {
            provider.agree(*ability);
        }
    }
    Ok(())
}

/// Return only when nothing is lost, or when the user agrees. `lost` has every machine that ends, so
/// that the question tells of all. `yes` tells that they agreed already.
///
/// # Errors
/// When the user does not agree, or when there is nobody to ask.
pub fn agree(ending: Ending, lost: &[Lost], yes: bool) -> Result<(), String> {
    let words = match ending {
        Ending::Stop => ("Stop", "stopped"),
        Ending::Delete => ("Delete", "deleted"),
        Ending::Recover => ("Restart", "restarted"),
    };
    agree_to(words, lost, yes)
}

/// As [`agree`], for something else: what is about to be done, and what then was done, as in
/// `("Delete", "deleted")`.
///
/// # Errors
/// When the user does not agree, or when there is nobody to ask.
pub fn agree_to(words: (&str, &str), lost: &[Lost], yes: bool) -> Result<(), String> {
    let stdin = std::io::stdin();
    let terminal = stdin.is_terminal();
    let input = terminal.then(|| stdin.lock());
    ask(words, lost, yes, input, &mut std::io::stderr())
}

/// Ask a question that is answered with yes or no. Without a terminal, the answer is no.
///
/// # Errors
/// When it cannot be asked.
pub fn confirm(question: &str) -> Result<bool, String> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return Ok(false);
    }
    says_yes(question, &mut stdin.lock(), &mut std::io::stderr())
}

/// Ask a question whose answer is kept, so that only yes and no count as one, and pressing nothing but
/// the key for a new line as the `usual` one.
///
/// # Errors
/// When it cannot be asked, or the user ends the input instead.
pub fn decide(question: &str, usual: bool) -> Result<bool, String> {
    #[cfg(test)]
    if let Some(typed) = tests::ANSWER.get() {
        return says_yes_or_no(question, usual, &mut typed.as_bytes(), &mut std::io::sink());
    }
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return Err("there is no terminal to ask in".to_owned());
    }
    says_yes_or_no(question, usual, &mut stdin.lock(), &mut std::io::stderr())
}

fn says_yes(
    question: &str,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<bool, String> {
    let line = answer(&format!("{question} [y/N] "), input, output)?;
    Ok(matches!(&*line.trim().to_lowercase(), "y" | "yes"))
}

/// Whether the answer is yes. Anything but yes and no is asked again, and the end of the input is
/// neither.
fn says_yes_or_no(
    question: &str,
    usual: bool,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<bool, String> {
    let keys = if usual { "[Y/n]" } else { "[y/N]" };
    loop {
        let line = answer(&format!("{question} {keys} "), input, output)?;
        match &*line.trim().to_lowercase() {
            "" if line.is_empty() => return Err("cancelled".to_owned()),
            "" => return Ok(usual),
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => {}
        }
    }
}

fn answer(
    question: &str,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<String, String> {
    let mut line = String::new();
    write!(output, "{question}")
        .and_then(|()| output.flush())
        .and_then(|()| input.read_line(&mut line))
        .map_err(|error| error.to_string())?;
    Ok(line)
}

fn ask(
    (does, done): (&str, &str),
    lost: &[Lost],
    yes: bool,
    input: Option<impl BufRead>,
    output: &mut impl Write,
) -> Result<(), String> {
    let (losing, safe): (Vec<_>, Vec<_>) = lost.iter().partition(|lost| !lost.losses.is_empty());
    if yes || losing.is_empty() {
        return Ok(());
    }
    let mut question = String::new();
    for Lost { name, losses } in losing {
        question.push_str(&printable(name));
        question.push_str(" loses:\n");
        for line in losses.lines() {
            question.push_str("  ");
            question.push_str(&line);
            question.push('\n');
        }
    }
    if !safe.is_empty() {
        let names: Vec<_> = safe.iter().map(|lost| printable(&lost.name)).collect();
        question.push_str("Nothing is lost on ");
        question.push_str(&names.join(", "));
        question.push_str(".\n");
    }
    let Some(mut input) = input else {
        return Err(format!(
            "{question}Nothing was {done}, because there is no terminal to ask in. Say that you \
             mean it with --yes."
        ));
    };
    let which = match lost {
        [one] => printable(&one.name),
        several => format!("all {} machines", several.len()),
    };
    if says_yes(&format!("{question}{does} {which}?"), &mut input, output)? {
        Ok(())
    } else {
        Err(format!("nothing was {done}"))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    thread_local! {
        /// What the user of a test types at [`decide`].
        pub static ANSWER: std::cell::Cell<Option<&'static str>> =
            const { std::cell::Cell::new(None) };
    }

    fn asked(lost: &[Lost], yes: bool, typed: Option<&str>) -> (Result<(), String>, String) {
        let mut output = Vec::new();
        let answer = ask(
            ("Delete", "deleted"),
            lost,
            yes,
            typed.map(str::as_bytes),
            &mut output,
        );
        (answer, String::from_utf8(output).expect("text"))
    }

    #[test]
    fn only_a_clear_yes_ends_a_machine_that_loses_something() {
        let web = [Lost {
            name: "web".to_owned(),
            losses: Losses {
                disk: true,
                sessions: vec!["session “Tabs” is still working".to_owned()],
                ..Losses::default()
            },
        }];
        for typed in ["", "\n", "n\n", "yep\n"] {
            let (answer, question) = asked(&web, false, Some(typed));
            assert_eq!(answer, Err("nothing was deleted".to_owned()));
            assert_eq!(
                question,
                "web loses:\n  its disk with everything on it\n  session “Tabs” is still \
                 working\nDelete web? [y/N] "
            );
        }
        for typed in ["y\n", "Yes\n"] {
            assert_eq!(asked(&web, false, Some(typed)).0, Ok(()));
        }
        // Nobody is there.
        let (answer, question) = asked(&web, false, None);
        assert_eq!(question, "");
        let error = answer.expect_err("refused");
        assert!(error.contains("--yes") && error.contains("“Tabs”"));
        // No question where there is nothing to ask.
        assert_eq!(asked(&web, true, None), (Ok(()), String::new()));
        assert_eq!(asked(&[], false, None), (Ok(()), String::new()));
    }

    #[test]
    fn a_question_whose_answer_is_kept_needs_one() {
        let cancelled = || Err("cancelled".to_owned());
        for (typed, expected, asked) in [
            ("\n", Ok(true), 1),
            ("Y\n", Ok(true), 1),
            ("yes\n", Ok(true), 1),
            ("n\n", Ok(false), 1),
            ("No\n", Ok(false), 1),
            // Neither yes nor no.
            ("yep\nn\n", Ok(false), 2),
            ("what\n\n", Ok(true), 2),
            ("", cancelled(), 1),
            ("yep\n", cancelled(), 2),
        ] {
            let mut output = Vec::new();
            let answer = says_yes_or_no("Now?", true, &mut typed.as_bytes(), &mut output);
            assert_eq!(answer, expected, "{typed:?}");
            assert_eq!(output, b"Now? [Y/n] ".repeat(asked));
        }
        for (typed, expected) in [("\n", false), ("y\n", true), ("n\n", false)] {
            let mut output = Vec::new();
            let answer = says_yes_or_no("Now?", false, &mut typed.as_bytes(), &mut output);
            assert_eq!(answer, Ok(expected), "{typed:?}");
            assert_eq!(output, b"Now? [y/N] ");
        }
    }

    #[test]
    fn the_question_tells_of_every_machine_that_ends() {
        let lost = |name: &str, unknown: Option<&str>| Lost {
            name: name.to_owned(),
            losses: Losses {
                unknown: unknown.map(str::to_owned),
                ..Losses::default()
            },
        };
        let three = [
            lost("a", None),
            lost("b", Some("who knows")),
            lost("c", None),
        ];
        let (_, question) = asked(&three, false, Some("n\n"));
        assert_eq!(
            question,
            "b loses:\n  who knows\nNothing is lost on a, c.\nDelete all 3 machines? [y/N] "
        );
        assert_eq!(asked(&three[..1], false, None).0, Ok(()));
    }
}
