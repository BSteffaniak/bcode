//! Asking before something is lost that cannot be brought back.
use crate::{
    choose::{LOOKS_AT_ONCE, One, at_once},
    look,
    overview::look_at,
};
use bcode_machine_models::{Ability, Ending, Losses};
use futures_util::future::BoxFuture;
use std::io::{BufRead, IsTerminal as _, Write};

/// What one machine loses.
pub struct Lost {
    pub name: String,
    pub losses: Losses,
}

/// What each of these machines would lose. Of those that lose nothing, there is only the name.
pub async fn losses(ending: Ending, machines: &[One<'_, '_>]) -> Vec<Lost> {
    let mut looks: Vec<BoxFuture<'_, _>> = Vec::new();
    for one in machines {
        looks.push(Box::pin(async move {
            let status = look_at(one.clone(), look::LIMIT).await;
            let ability = match ending {
                Ending::Stop => Some(Ability::Stop),
                Ending::Recover => Some(Ability::Recover),
                Ending::Delete => None,
            };
            let told = ability.and_then(|ability| one.provider.offered().told(ability));
            let more = told.and_then(|told| told.loses.as_deref());
            Lost {
                losses: Losses::of(ending, &status, &one.provider.info).and(more),
                name: one.machine.name.clone(),
            }
        }));
    }
    at_once(LOOKS_AT_ONCE, looks).await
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
        question.push_str(name);
        question.push_str(" loses:\n");
        for line in losses.lines() {
            question.push_str("  ");
            question.push_str(&line);
            question.push('\n');
        }
    }
    if !safe.is_empty() {
        let names: Vec<_> = safe.iter().map(|lost| &*lost.name).collect();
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
        [one] => one.name.clone(),
        several => format!("all {} machines", several.len()),
    };
    let mut line = String::new();
    let asked = write!(output, "{question}{does} {which}? [y/N] ")
        .and_then(|()| output.flush())
        .and_then(|()| input.read_line(&mut line));
    asked.map_err(|error| error.to_string())?;
    if matches!(&*line.trim().to_lowercase(), "y" | "yes") {
        Ok(())
    } else {
        Err(format!("nothing was {done}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
