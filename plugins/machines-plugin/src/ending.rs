//! Asking before something is lost that cannot be brought back.
use crate::{
    choose::{LOOKS_AT_ONCE, One, at_once},
    look,
    overview::look_at,
};
use bcode_machine_models::{Ending, Losses};
use futures_util::future::BoxFuture;
use std::io::{BufRead, IsTerminal as _, Write};

/// What one machine loses.
pub struct Lost {
    pub name: String,
    pub losses: Losses,
}

/// What each of these machines would lose, without those that lose nothing.
pub async fn losses(ending: Ending, machines: &[One<'_, '_>]) -> Vec<Lost> {
    let mut looks: Vec<BoxFuture<'_, _>> = Vec::new();
    for one in machines {
        looks.push(Box::pin(async move {
            let status = look_at(one.clone(), look::LIMIT).await;
            Lost {
                losses: Losses::of(ending, &status, &one.provider.info),
                name: one.machine.name.clone(),
            }
        }));
    }
    let mut found = at_once(LOOKS_AT_ONCE, looks).await;
    found.retain(|lost| !lost.losses.is_empty());
    found
}

/// Return only when nothing is lost, or when the user agrees. `yes` tells that they did already.
///
/// # Errors
/// When the user does not agree, or when there is nobody to ask.
pub fn agree(ending: Ending, lost: &[Lost], yes: bool) -> Result<(), String> {
    let stdin = std::io::stdin();
    let terminal = stdin.is_terminal();
    let input = terminal.then(|| stdin.lock());
    ask(ending, lost, yes, input, &mut std::io::stderr())
}

fn ask(
    ending: Ending,
    lost: &[Lost],
    yes: bool,
    input: Option<impl BufRead>,
    output: &mut impl Write,
) -> Result<(), String> {
    if yes || lost.is_empty() {
        return Ok(());
    }
    let (does, done) = match ending {
        Ending::Stop => ("Stop", "stopped"),
        Ending::Delete => ("Delete", "deleted"),
    };
    let mut question = String::new();
    for Lost { name, losses } in lost {
        question.push_str(name);
        question.push_str(" loses:\n");
        for line in losses.lines() {
            question.push_str("  ");
            question.push_str(&line);
            question.push('\n');
        }
    }
    let Some(mut input) = input else {
        return Err(format!(
            "{question}Nothing was {done}, because there is no terminal to ask in. Say that you \
             mean it with --yes."
        ));
    };
    let which = match lost {
        [one] => one.name.clone(),
        several => format!("these {} machines", several.len()),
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
            Ending::Delete,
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
}
