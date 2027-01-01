//! What providers offer, and the user's account there. Nothing here knows any of them: all of it
//! comes from what they declare.
use crate::{
    carry::keep_work,
    cli::{printable, started, status, usual_lifetime},
    config::Settings,
    ending::{self, Lost},
    find::find,
    placement::told,
    providers::{Provider, Providers},
    rest,
    setup::quote,
};
use bcode_client::BcodeClient;
use bcode_machine_models::{
    Ability, AccountCheck, ActionRequest, LimitRequest, Losses, Machine, MachineAction,
    MachineChoice, MachineState, Offers,
};
use clap::Args;
use futures_util::future::{BoxFuture, join, join_all};
use serde::Serialize;
use std::{collections::BTreeMap, fmt::Write as _, io::IsTerminal as _, process::Stdio};

#[derive(Debug, Args)]
pub struct Shown {
    /// Only these providers.
    #[arg(value_name = "PROVIDER")]
    names: Vec<String>,
    /// Ask each service whether everything works. Fails when something does not.
    #[arg(long)]
    check: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub struct Act {
    /// The action, as shown without one.
    action: Option<String>,
    /// The machine, for an action of one, and what the action takes, as NAME=VALUE.
    #[arg(value_name = "MACHINE|NAME=VALUE")]
    words: Vec<String>,
    /// Provider whose action it is.
    #[arg(long, value_name = "PROVIDER")]
    provider: Option<String>,
    /// Do not ask, whatever is lost.
    #[arg(long, short)]
    yes: bool,
}

/// One provider, as `--json` tells it.
#[derive(Serialize)]
struct Told<'a> {
    provider: &'a str,
    name: &'a str,
    plugin: &'a str,
    problem: Option<&'a str>,
    /// Why it cannot do something, by the name of that.
    missing: BTreeMap<&'static str, String>,
    offers: &'a Offers,
    /// What is known of a limit at its service.
    #[serde(skip_serializing_if = "Option::is_none")]
    spending_limit: Option<String>,
    check: Option<AccountCheck>,
}

pub async fn show(providers: &Providers<'_>, options: Shown) -> Result<(), String> {
    let mut chosen = if options.names.is_empty() {
        providers.all().await
    } else {
        Vec::new()
    };
    for name in &options.names {
        chosen.push(providers.named(name).await?);
    }
    let mut checks: Vec<BoxFuture<'_, _>> = Vec::new();
    for provider in &chosen {
        // One that is no more than installed has no account to ask about.
        let asks = options.check && !provider.info.not_set_up;
        checks.push(Box::pin(async move {
            if asks {
                let (check, limit) = join(
                    provider.check(),
                    provider.spending_limit(LimitRequest::default()),
                )
                .await;
                Some((check, limit))
            } else {
                None
            }
        }));
    }
    let checks = join_all(checks).await;
    let (checks, limits): (Vec<_>, Vec<_>) = checks.into_iter().map(Option::unzip).unzip();
    // Nothing fails because of a limit at the service, or because it is not known.
    let limits = limits.into_iter().map(|limit| {
        let limit = limit.flatten()?;
        Some(limit.map_or_else(|error| format!("not known: {error}"), |limit| limit.told))
    });
    let works = checks.iter().flatten().all(|check| {
        let check = check.as_ref();
        check.is_ok_and(|check| check.problems.is_empty())
    });
    if options.json {
        let told: Vec<_> = chosen
            .iter()
            .zip(checks.into_iter().zip(limits))
            .map(|(provider, (check, limit))| Told {
                spending_limit: limit,
                ..told(provider, check)
            })
            .collect();
        let text = serde_json::to_string_pretty(&told).map_err(|error| error.to_string())?;
        println!("{text}");
    } else {
        for (provider, (check, limit)) in chosen.iter().zip(checks.iter().zip(limits)) {
            print!("{}", described(provider, check.as_ref()));
            if let Some(limit) = limit {
                println!("  limit at the service: {}", printable(&limit));
            }
        }
        if chosen.is_empty() {
            println!("no machine provider plugin is enabled");
        }
    }
    if works {
        Ok(())
    } else {
        Err("not everything works".to_owned())
    }
}

fn told<'a>(provider: &'a Provider<'_>, check: Option<Result<AccountCheck, String>>) -> Told<'a> {
    let missing = Ability::ALL.into_iter();
    let missing = missing.filter(|ability| is_shown(provider, *ability));
    let missing =
        missing.filter_map(|ability| Some((ability.id(), provider.offered().missing(ability)?)));
    Told {
        provider: &provider.info.provider_id,
        name: &provider.info.display_name,
        plugin: provider.plugin_id(),
        problem: provider.info.problem.as_deref(),
        missing: missing.collect(),
        offers: &provider.offers,
        spending_limit: None,
        check: check.map(|check| {
            check.unwrap_or_else(|problem| AccountCheck {
                account: None,
                problems: vec![problem],
            })
        }),
    }
}

/// Whether something is told of this provider. What goes without saying is not.
fn is_shown(provider: &Provider<'_>, ability: Ability) -> bool {
    match ability {
        Ability::Add => provider.info.existing,
        Ability::SetupDiskProbe => provider.offered().told(ability).is_some(),
        Ability::Terminal => {
            let offered = provider.offered();
            let told = offered.told(ability);
            !offered.can(ability) || told.is_some_and(|told| told.limit.is_some())
        }
        _ => true,
    }
}

/// One provider for people.
fn described(provider: &Provider<'_>, check: Option<&Result<AccountCheck, String>>) -> String {
    let info = &provider.info;
    let mut lines = vec![info.problem.as_ref().map_or_else(
        || "ready".to_owned(),
        |problem| format!("not ready: {problem}"),
    )];
    if let Some(problem) = &provider.undeclared {
        lines.push(format!("could not say what it offers: {problem}"));
    }
    match check {
        None => {}
        Some(Err(problem)) => lines.push(format!("not checked: {problem}")),
        Some(Ok(check)) => {
            let account = check.account.iter();
            lines.extend(account.map(|account| format!("signed in: {account}")));
            let problems = check.problems.iter();
            lines.extend(problems.map(|problem| format!("does not work: {problem}")));
            if check.problems.is_empty() {
                lines.push("everything works".to_owned());
            }
        }
    }
    let offered = provider.offered();
    let mut cannot = Vec::new();
    for ability in Ability::ALL {
        if !is_shown(provider, ability) {
            continue;
        }
        if let Some(reason) = offered.missing(ability) {
            cannot.push(format!("cannot {}: {reason}", ability.does()));
        } else {
            let told = offered.told(ability);
            let limit = told.and_then(|told| told.limit.as_ref());
            let limit = limit.map_or_else(String::new, |limit| format!(": {limit}"));
            lines.push(format!("can {}{limit}", ability.does()));
        }
    }
    lines.append(&mut cannot);
    let sizes = provider.offers.sizes.iter();
    lines.extend(sizes.map(|size| format!("size {}", choice(size))));
    let places = provider.offers.places.iter();
    lines.extend(places.map(|place| format!("place {}", choice(place))));
    let actions = provider.offers.actions.iter();
    lines.extend(actions.map(|action| format!("action {}", usage(action))));
    let mut text = format!("{} ({})\n", info.provider_id, info.display_name);
    for line in lines {
        let _ = writeln!(text, "  {}", printable(&line));
    }
    text
}

fn choice(choice: &MachineChoice) -> String {
    let words = [&choice.label, &choice.about];
    let words: Vec<_> = words.into_iter().flatten().map(String::as_str).collect();
    if words.is_empty() {
        choice.value.clone()
    } else {
        format!("{}: {}", choice.value, words.join(", "))
    }
}

/// How an action is written, and what it does.
fn usage(action: &MachineAction) -> String {
    let mut text = action.id.clone();
    if action.of_machine {
        text.push_str(" MACHINE");
    }
    for parameter in &action.parameters {
        let values: Vec<_> = (parameter.options.iter())
            .map(|option| &*option.value)
            .collect();
        let values = if values.is_empty() {
            "VALUE".to_owned()
        } else {
            values.join("|")
        };
        let word = format!("{}={values}", parameter.id);
        let _ = if parameter.required {
            write!(text, " {word}")
        } else {
            write!(text, " [{word}]")
        };
    }
    let _ = write!(text, ": {}", action.title);
    if let Some(about) = &action.about {
        let _ = write!(text, ". {about}");
    }
    text
}

/// Sign in with the provider's own program, in this terminal or with a token from standard input.
pub async fn sign_in(providers: &Providers<'_>, name: &str, yes: bool) -> Result<(), String> {
    let provider = providers.named(name).await?;
    let (done, problems) = signed_in(provider, yes, Stdio::inherit()).await?;
    println!("{done}");
    if problems.is_empty() {
        if !yes {
            crate::limit::offer(providers, provider).await;
        }
        Ok(())
    } else {
        Err(problems.join("\n"))
    }
}

/// Sign in to a provider that something else needs, in this terminal. What the command prints is
/// left to that.
pub async fn sign_in_first(provider: &Provider<'_>) -> Result<(), String> {
    eprintln!(
        "{}",
        provider.says("nobody is signed in, so that comes first")
    );
    let (done, problems) = signed_in(provider, false, Stdio::from(std::io::stderr())).await?;
    eprintln!("{done}");
    for problem in problems {
        eprintln!("{}", provider.says(&problem));
    }
    Ok(())
}

/// Run a provider's own sign-in. Returns what to say then, and what else does not work there.
async fn signed_in(
    provider: &Provider<'_>,
    yes: bool,
    output: Stdio,
) -> Result<(String, Vec<String>), String> {
    let name = &provider.info.display_name;
    let whose = [(provider, &**name)];
    ending::agree_told(&[Ability::SignIn], ("Sign in to", "changed"), &whose, yes)?;
    let token = !std::io::stdin().is_terminal();
    let command = provider.sign_in(token).await?;
    let mut program = tokio::process::Command::new(&command.program);
    program.args(&command.args);
    if !token {
        show_sign_in_page(provider, &mut program).await;
    }
    let status = program
        .stdout(output)
        .status()
        .await
        .map_err(|error| match error.kind() {
            // It may tell what to install.
            std::io::ErrorKind::NotFound => provider
                .problem()
                .unwrap_or_else(|| format!("install {} first", command.program)),
            _ => format!("could not run {}: {error}", command.program),
        })?;
    if !status.success() {
        return Err(provider.says("nobody was signed in"));
    }
    // Another account has other machines, prices and limits.
    told::forget(&provider.info.provider_id);
    if !provider.offered().can(Ability::Check) {
        return Ok((format!("Signed in to {name}"), Vec::new()));
    }
    let check = provider.check().await?;
    let account = check.account.as_deref().map(printable);
    let account = account.map_or_else(String::new, |account| format!(" ({account})"));
    Ok((format!("Signed in to {name}{account}"), check.problems))
}

/// Say which page the sign-in leads to. Its own program opens that, but only where the user sees it.
async fn show_sign_in_page(provider: &Provider<'_>, program: &mut tokio::process::Command) {
    let page = match provider.sign_in_page().await {
        None => return,
        Some(Ok(page)) => page,
        Some(Err(error)) => return eprintln!("{}", printable(&error)),
    };
    let opens = bcode_desktop_open::user_sees_a_browser();
    if !opens {
        // Else it may start one in this terminal, or on a screen that nobody sees.
        program.env("BROWSER", "true");
    }
    let told =
        bcode_desktop_open::tell_web_page(&mut std::io::stderr(), &page.page, &page.about, opens);
    if let Err(error) = told {
        eprintln!("{error}");
    }
}

pub async fn sign_out(providers: &Providers<'_>, name: &str, yes: bool) -> Result<(), String> {
    let provider = providers.named(name).await?;
    provider.able(Ability::SignOut, None)?;
    // It ends something in any case.
    let loses = provider.loses(Ability::SignOut);
    let loses = loses.as_deref().unwrap_or("this computer's sign-in");
    let lost = Lost {
        name: provider.info.display_name.clone(),
        losses: Losses::default().and(Some(loses)),
    };
    ending::agree_to(("Sign out of", "signed out"), &[lost], yes)?;
    provider.agree(Ability::SignOut);
    let note = provider.sign_out().await?;
    told::forget(&provider.info.provider_id);
    let note = note.map_or_else(String::new, |note| format!(". {}", printable(&note)));
    println!("{}{note}", provider.says("signed out"));
    Ok(())
}

/// What to say when a provider is written where the action belongs, with the line that is right.
fn misplaced_provider(all: &[&Provider<'_>], wanted: &str, options: &Act) -> Option<String> {
    let has = |action: &str| {
        (all.iter()).any(|one| one.offers.actions.iter().any(|known| known.id == action))
    };
    let is_provider = all.iter().any(|one| one.info.provider_id == wanted);
    if has(wanted) || !is_provider {
        return None;
    }
    let mut line = "bcode machine action".to_owned();
    // A machine tells its provider.
    if !options.words.iter().skip(1).any(|word| !word.contains('=')) {
        let _ = write!(line, " --provider {wanted}");
    }
    if options.yes {
        line.push_str(" --yes");
    }
    for word in &options.words {
        let is_plain = |letter: char| letter.is_ascii_alphanumeric() || "-_=./:".contains(letter);
        let _ = if !word.is_empty() && word.chars().all(is_plain) {
            write!(line, " {word}")
        } else {
            write!(line, " {}", quote(word))
        };
    }
    let does = if options.words.is_empty() {
        "This shows its actions"
    } else {
        "Write"
    };
    Some(format!(
        "{wanted} is a provider, and the action comes first. {does}: {line}"
    ))
}

/// Print what came of an action.
fn tell(name: &str, message: &str) {
    let lines: Vec<_> = message.lines().collect();
    for line in &lines {
        // An address within a longer text is alone on its line, so that it can be copied.
        if lines.len() > 1 && line.starts_with("https://") && !line.contains(' ') {
            println!("{}", printable(line));
        } else {
            println!("{}: {}", printable(name), printable(line));
        }
    }
}

/// Run an action that a provider declared, or show all of them.
pub async fn act(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    options: Act,
) -> Result<(), String> {
    let all = match &options.provider {
        Some(name) => vec![providers.wanted(name).await?],
        None => providers.all().await,
    };
    let Some(wanted) = &options.action else {
        let mut any = false;
        for provider in all {
            for action in &provider.offers.actions {
                any = true;
                println!(
                    "{}\t{}",
                    provider.info.provider_id,
                    printable(&usage(action))
                );
            }
        }
        if !any {
            println!("no provider has actions of its own");
        }
        return Ok(());
    };
    if let Some(problem) = misplaced_provider(&all, wanted, &options) {
        return Err(problem);
    }
    let (arguments, machines): (Vec<_>, Vec<_>) =
        (options.words.iter()).partition(|word| word.contains('='));
    let machine = match machines[..] {
        [] => None,
        [name] => Some(find(providers, name).await?),
        _ => {
            let words: Vec<_> = machines.iter().map(|word| &***word).collect();
            return Err(format!(
                "name one machine: {} are taken for names. What an action needs is given as \
                 NAME=VALUE, as `bcode machine action` shows",
                words.join(" and ")
            ));
        }
    };
    // The machine tells whose action is meant.
    let candidates = all.into_iter().filter(|provider| {
        (machine.as_ref())
            .is_none_or(|(owner, _)| owner.info.provider_id == provider.info.provider_id)
    });
    let found: Vec<_> = candidates
        .filter_map(|provider| {
            let mut actions = provider.offers.actions.iter();
            Some((provider, actions.find(|action| action.id == *wanted)?))
        })
        .collect();
    let (provider, action) = match found[..] {
        [one] => one,
        [] => {
            return Err(format!(
                "there is no action {wanted}; `bcode machine action` shows them"
            ));
        }
        _ => return Err("several providers have it; choose one with --provider".to_owned()),
    };
    if action.of_machine != machine.is_some() {
        return Err(format!("write it as: {}", usage(action)));
    }
    let arguments = checked(action, &arguments)?;
    let name = machine.as_ref().map_or_else(
        || provider.info.display_name.clone(),
        |(_, machine)| machine.name.clone(),
    );
    if let Some(loses) = &action.loses {
        let lost = Lost {
            name: name.clone(),
            losses: Losses::default().and(Some(loses)),
        };
        let does = format!("{}:", action.title);
        ending::agree_to((&does, "done"), &[lost], options.yes)?;
    }
    let machine = machine.map(|(_, machine)| machine);
    let _used = match &machine {
        Some(machine) => rest::using(&provider.info.provider_id, &machine.id, &machine.name).await,
        None => None,
    };
    let result = provider
        .act(ActionRequest {
            action: action.id.clone(),
            id: machine.as_ref().map(|machine| machine.id.clone()),
            arguments,
        })
        .await?;
    tell(&name, &result.message);
    match machine {
        Some(machine) if machine.state == MachineState::Stopped => {
            turned_on(client, settings, provider, &machine).await
        }
        _ => Ok(()),
    }
}

/// An action may have turned a machine on. It then runs for the usual time and gets what `start`
/// gives one, whatever the action did besides.
async fn turned_on(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<(), String> {
    let Some(now) = provider.look_up(&machine.id).await? else {
        return Ok(());
    };
    if !matches!(now.state, MachineState::Starting | MachineState::Running) {
        return Ok(());
    }
    let name = &now.name;
    let lifetime = usual_lifetime(settings, provider, &now, None)?;
    let now = started(client, settings, provider, now.clone()).await?;
    if provider.able(Ability::Extend, Some(lifetime)).is_err()
        || provider.loses(Ability::Extend).is_some()
    {
        eprintln!("{name}: it runs for as long as the provider set");
        return Ok(());
    }
    let now = provider.extend(&now.id, lifetime).await?;
    // What it saves tells when it ends.
    keep_work(client, settings, provider, &now).await;
    println!("{name}: {}", status(&now));
    Ok(())
}

/// The arguments by name, once they fit what the action declares.
fn checked(action: &MachineAction, words: &[&String]) -> Result<BTreeMap<String, String>, String> {
    let mut arguments = BTreeMap::new();
    for word in words {
        let (name, value) = word.split_once('=').unwrap_or((word, ""));
        let parameter = (action.parameters.iter()).find(|parameter| parameter.id == name);
        let parameter =
            parameter.ok_or_else(|| format!("it takes no {name}. Write: {}", usage(action)))?;
        let options = &parameter.options;
        if !options.is_empty() && !options.iter().any(|option| option.value == value) {
            let known: Vec<_> = options.iter().map(|option| &*option.value).collect();
            return Err(format!("{name} is one of {}", known.join(", ")));
        }
        if arguments
            .insert(name.to_owned(), value.to_owned())
            .is_some()
        {
            return Err(format!("{name} is there twice"));
        }
    }
    let missing = (action.parameters.iter())
        .find(|parameter| parameter.required && !arguments.contains_key(&parameter.id));
    if let Some(parameter) = missing {
        let usage = usage(action);
        return Err(format!("{} is missing. Write: {usage}", parameter.id));
    }
    Ok(arguments)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::fleet::Fleet;

    #[tokio::test]
    async fn a_terminal_is_told_of_where_there_is_something_to_say() {
        let mut fleet = Fleet::new(["web"]);
        fleet.fake = fleet.fake.offering(&Ability::ALL);
        let mut says = Vec::new();
        for (limit, missing) in [
            (None, None),
            (Some("with a new one"), None),
            (None, Some("there is none")),
        ] {
            let told = fleet.fake.told(Ability::Terminal);
            told.limit = limit.map(str::to_owned);
            told.missing = missing.map(str::to_owned);
            let fakes = fleet.fakes();
            let providers = fakes.providers();
            let provider = providers.named("one").await.expect("provider");
            let text = described(provider, None);
            let line = text.lines().find(|line| line.contains("open Bcode"));
            says.push(line.map(|line| line.trim().to_owned()));
        }
        let [none, can, cannot] = &says[..] else {
            panic!("{says:?}");
        };
        assert_eq!(none, &None, "it goes without saying");
        let can = can.as_deref();
        assert_eq!(
            can,
            Some("can open Bcode or a shell on machines: with a new one")
        );
        let cannot = cannot.as_deref();
        assert_eq!(
            cannot,
            Some("cannot open Bcode or a shell on machines: there is none")
        );
    }
}
