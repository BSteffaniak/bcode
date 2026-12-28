//! The question whether the service itself is to stop what would cost money, and the way through it.
use crate::{
    cli::printable,
    providers::{Provider, Providers},
};
use bcode_machine_models::{LimitFound, LimitQuestion, LimitRequest};
use clap::Args;
use std::io::{BufRead as _, Write as _};

/// Whose limit is meant.
#[derive(Args, Debug)]
pub struct Limit {
    /// The provider, as `providers` shows it.
    provider: String,
    /// Another account that pays, such as an organization, by its name at the service.
    #[arg(long = "for", value_name = "ACCOUNT")]
    account: Option<String>,
}

/// Who answers.
trait User: Send {
    fn tell(&mut self, line: &str);
    /// Nothing when the input ended.
    fn ask(&mut self, question: &str) -> Option<String>;
    /// Show a page, whose address is told in any case.
    fn show(&mut self, page: &str, about: &str);
}

struct Terminal;

impl User for Terminal {
    fn tell(&mut self, line: &str) {
        eprintln!("{line}");
    }

    fn ask(&mut self, question: &str) -> Option<String> {
        eprint!("{question}");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        let read = std::io::stdin().lock().read_line(&mut line);
        if read.is_ok_and(|read| read > 0) {
            return Some(line);
        }
        eprintln!();
        None
    }

    fn show(&mut self, page: &str, about: &str) {
        if let Err(error) = bcode_desktop_open::show_web_page(&mut std::io::stderr(), page, about) {
            eprintln!("{error}");
        }
    }
}

/// Ask about a limit at the provider's service when nobody has answered yet and somebody is there.
/// Whatever comes of it, what the user wanted goes on.
pub async fn offer(providers: &Providers<'_>, provider: &Provider<'_>) {
    // An agent answers nothing about its user's money.
    if providers.lets_sign_in {
        offer_to(provider, &mut Terminal).await;
    }
}

async fn offer_to(provider: &Provider<'_>, user: &mut impl User) {
    match provider.spending_limit(LimitRequest::default()).await {
        None => {}
        Some(Ok(state)) => {
            if let Some(question) = state.ask {
                guide(provider, None, &question, user).await;
            }
        }
        Some(Err(error)) => user.tell(&printable(&error)),
    }
}

/// The same because the user asks for it, also for another account that pays.
pub async fn set(providers: &Providers<'_>, options: Limit) -> Result<(), String> {
    let Limit { provider, account } = options;
    let provider = providers.wanted(&provider).await?;
    let request = LimitRequest {
        account: account.clone(),
        asked: true,
    };
    let state = provider.spending_limit(request).await;
    let state = state.ok_or_else(|| provider.says("knows no limit that its service has"))??;
    println!("{}", printable(&state.told));
    if let Some(question) = state.ask.filter(|_| providers.lets_sign_in) {
        guide(provider, account, &question, &mut Terminal).await;
    }
    Ok(())
}

/// Ask until one of the answers is given, each with the words for it. Nothing when the input ends.
fn choose<T: Copy>(user: &mut impl User, question: &str, answers: &[(&[&str], T)]) -> Option<T> {
    loop {
        let said = user.ask(question)?.trim().to_lowercase();
        let found = answers.iter().find(|(words, _)| words.contains(&&*said));
        if let Some((_, answer)) = found {
            return Some(*answer);
        }
    }
}

/// Tell the provider what the user answered, and the user what came of it.
async fn answer(provider: &Provider<'_>, account: Option<&str>, word: &str, user: &mut impl User) {
    match provider
        .answer_limit(account.map(str::to_owned), word)
        .await
    {
        Ok(result) => tell_all(user, &result.lines),
        Err(error) => user.tell(&printable(&error)),
    }
}

fn tell_all(user: &mut impl User, lines: &[String]) {
    for line in lines {
        user.tell(&printable(line));
    }
}

/// Lead the user to the limit and look whether it is set, until it is or the user skips it.
/// Nothing is remembered when the input ends.
async fn guide(
    provider: &Provider<'_>,
    account: Option<String>,
    question: &LimitQuestion,
    user: &mut impl User,
) {
    let whose = account.as_deref();
    tell_all(user, &question.about);
    let ask = printable(&question.question);
    let ask = format!("{ask} [Y]es, [n]ot now, [d]o not ask again: ");
    let answers: [(&[&str], _); 3] = [
        (&["", "y", "yes"], "yes"),
        (&["n", "no", "not now"], "later"),
        (&["d", "do not ask again", "never"], "never"),
    ];
    match choose(user, &ask, &answers) {
        None => return,
        Some("yes") => {}
        Some(word) => return answer(provider, whose, word, user).await,
    }
    let mut opened = false;
    loop {
        if let Some(page) = &question.page {
            // Once is enough: the browser still has it when the steps are shown again.
            if opened {
                user.tell(&printable(page));
            } else {
                let about = question.page_about.as_deref();
                user.show(page, about.unwrap_or("the page of the service"));
                opened = true;
            }
            for (at, step) in question.steps.iter().enumerate() {
                user.tell(&format!("  {}. {}", at + 1, printable(step)));
            }
            let done: [(&[&str], _); 2] = [(&[""], true), (&["s", "skip"], false)];
            match choose(user, "Enter when it is done, or [s]kip: ", &done) {
                None => return,
                Some(true) => {}
                Some(false) => return answer(provider, whose, "later", user).await,
            }
        } else {
            answer(provider, whose, "yes", user).await;
        }
        match look(provider, question, whose, user).await {
            Some(Next::Again) => {}
            Some(Next::Skip) => return answer(provider, whose, "later", user).await,
            Some(Next::Said) => return answer(provider, whose, "yes", user).await,
            Some(Next::Set) | None => return,
        }
    }
}

/// How it goes on after a look at the service.
#[derive(Clone, Copy)]
enum Next {
    Set,
    /// The user says so, as the service does not tell.
    Said,
    Again,
    Skip,
}

async fn look(
    provider: &Provider<'_>,
    question: &LimitQuestion,
    account: Option<&str>,
    user: &mut impl User,
) -> Option<Next> {
    let request = LimitRequest {
        account: account.map(str::to_owned),
        asked: true,
    };
    let asks = match provider.check_limit(request).await {
        Ok(check) => {
            // A provider that has just set it itself has told that.
            if question.page.is_some() || check.found != LimitFound::Set {
                tell_all(user, &check.lines);
            }
            match check.found {
                LimitFound::Set => return Some(Next::Set),
                LimitFound::NotSet => None,
                LimitFound::Unknown => check.question.or_else(|| Some("Is it set?".to_owned())),
            }
        }
        Err(error) => {
            user.tell(&printable(&error));
            None
        }
    };
    if let Some(question) = asks {
        let question = printable(&question);
        // Enter alone is no answer here, as the user is to look first.
        let answers: [(&[&str], _); 3] = [
            (&["y", "yes"], Next::Said),
            (&["a", "again", "show the steps again"], Next::Again),
            (&["s", "skip"], Next::Skip),
        ];
        let question = format!("{question} [y]es, show the steps [a]gain, [s]kip: ");
        return choose(user, &question, &answers);
    }
    let answers: [(&[&str], _); 2] = [
        (&["", "t", "try again"], Next::Again),
        (&["s", "skip"], Next::Skip),
    ];
    choose(user, "[T]ry again, [s]kip: ", &answers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::find::tests::{Fake, Fakes};
    use bcode_machine_models::{LimitCheck, LimitState};
    use std::collections::VecDeque;

    /// Says these lines, and then the input ends.
    struct Script {
        says: VecDeque<&'static str>,
        output: Vec<String>,
        shown: usize,
    }

    impl User for Script {
        fn tell(&mut self, line: &str) {
            self.output.push(line.to_owned());
        }
        fn ask(&mut self, question: &str) -> Option<String> {
            self.output.push(question.to_owned());
            self.says.pop_front().map(|line| format!("{line}\n"))
        }
        fn show(&mut self, page: &str, about: &str) {
            self.shown += 1;
            self.output.push(format!("{about}: {page}"));
        }
    }

    fn asks(page: bool) -> LimitState {
        LimitState {
            told: "nobody knows".to_owned(),
            ask: Some(LimitQuestion {
                question: "Let it stop?".to_owned(),
                about: vec!["It counts from now on.".to_owned()],
                page: page.then(|| "https://example.com/limit".to_owned()),
                page_about: page.then(|| "its limits".to_owned()),
                steps: page.then(|| "Amount: 0".to_owned()).into_iter().collect(),
            }),
        }
    }

    fn found(found: LimitFound) -> LimitCheck {
        LimitCheck {
            found,
            lines: vec![format!("it is {found:?}")],
            question: (found == LimitFound::Unknown).then(|| "Is it on?".to_owned()),
        }
    }

    /// What reached the provider, and what the user saw.
    async fn run(
        page: bool,
        checks: &[LimitFound],
        says: &[&'static str],
    ) -> (Vec<String>, Script) {
        let fake = Fake {
            limit: Some(asks(page)),
            limit_checks: checks.iter().map(|one| found(*one)).collect(),
            ..Fake::default()
        };
        let fakes = Fakes::new([("asks", fake)]);
        let providers = fakes.providers();
        let provider = providers.named("asks").await.expect("provider");
        let mut user = Script {
            says: says.iter().copied().collect(),
            output: Vec::new(),
            shown: 0,
        };
        offer_to(provider, &mut user).await;
        assert!(user.says.is_empty(), "not asked for: {:?}", user.says);
        (fakes.changes(), user)
    }

    #[tokio::test]
    async fn what_the_service_tells_decides_where_it_tells_it() {
        use LimitFound::{NotSet, Set};
        for (checks, says, answers) in [
            (&[Set][..], &["", ""][..], &[][..]),
            (&[NotSet, Set], &["yes", "", "", ""], &[]),
            (&[NotSet], &["", "", "what", "s"], &["limit later"]),
            (&[NotSet], &["", ""], &[]),
            (&[], &["", "s"], &["limit later"]),
            (&[], &[""], &[]),
            (&[], &[], &[]),
            (&[], &["n"], &["limit later"]),
            (&[], &["what", "d"], &["limit never"]),
        ] {
            let (changes, user) = run(true, checks, says).await;
            assert_eq!(changes, answers, "{says:?}");
            let went = says.first().is_some_and(|it| matches!(*it, "" | "yes"));
            assert_eq!(user.shown, usize::from(went), "it opens once");
            for check in checks {
                assert!(user.output.contains(&format!("it is {check:?}")));
            }
        }
    }

    #[tokio::test]
    async fn what_the_service_does_not_tell_is_said_by_the_user_and_not_by_enter() {
        use LimitFound::Unknown;
        let (changes, user) = run(true, &[Unknown, Unknown], &["", "", "", "a", "", "y"]).await;
        assert_eq!(changes, ["limit yes"]);
        let steps = user.output.iter().filter(|line| line.contains("1. Amount"));
        assert_eq!(steps.count(), 2);
        let alone = user
            .output
            .iter()
            .any(|line| line == "https://example.com/limit");
        assert!(alone, "{:?}", user.output);
        let (changes, _) = run(true, &[Unknown], &["", "", "s"]).await;
        assert_eq!(changes, ["limit later"]);
    }

    #[tokio::test]
    async fn a_provider_that_sets_it_itself_is_looked_at_too() {
        use LimitFound::{NotSet, Set};
        let (changes, user) = run(false, &[NotSet, Set], &["", "t"]).await;
        assert_eq!(changes, ["limit yes", "limit yes"]);
        assert_eq!(user.shown, 0);
        // It cannot be looked at, which stops nobody.
        let (changes, _) = run(false, &[], &["", "s"]).await;
        assert_eq!(changes, ["limit yes", "limit later"]);
    }

    #[tokio::test]
    async fn nothing_is_asked_without_a_terminal_or_a_question() {
        let fake = |limit| Fake {
            limit,
            ..Fake::default()
        };
        let told = LimitState {
            ask: None,
            ..asks(true)
        };
        let fakes = Fakes::new([
            ("asks", fake(Some(asks(true)))),
            ("knows", fake(Some(told))),
            ("without", fake(None)),
        ]);
        let providers = fakes.providers();
        for name in ["asks", "knows", "without"] {
            let provider = providers.named(name).await.expect("provider");
            offer(&providers, provider).await;
            let options = Limit {
                provider: name.to_owned(),
                account: None,
            };
            assert_eq!(set(&providers, options).await.is_ok(), name != "without");
        }
        assert_eq!(fakes.changes(), Vec::<String>::new());
    }
}
