//! `bcode accounts`: every sign-in of agents and providers, here and on machines.
use crate::{
    MachinesPlugin,
    choose::{LOOKS_AT_ONCE, at_once},
    cli::{now, printable_lines},
    config::{MachinesConfig, Settings},
    credentials::{self, Listed, Slot, State, Usable},
    find,
    held::Limits,
    providers::{self, Provider, Providers},
    record::{self, Known, Record},
    sign_ins::{
        consent,
        found::{self, All, Found},
        older, place,
        plan::{has_credit, plan},
        rules::Way,
        shared,
    },
};
use bcode_client::BcodeClient;
use bcode_machine_models::{
    CLAUDE_CREDIT, KindOfMachines, Machine, MachineState,
    accounts::{
        self, Account, AccountList, AccountState, AccountWay, AccountsRequest, MachineAccount,
        MachineToken,
    },
    agent::SignInState,
};
use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use bmux_plugin_sdk::author::{self, Call};
use clap::{Args, CommandFactory as _, FromArgMatches as _, Parser, Subcommand};
use futures_util::future::BoxFuture;
use std::collections::BTreeMap;

/// The kind of machine for which it is told what is missing: one of the user's own.
const PRIVATE: KindOfMachines = KindOfMachines {
    private: true,
    kept: true,
    against_credentials: None,
};

/// Show what you are signed in to, here and on machines, and what is missing.
///
/// Every machine gets what it needs by itself. Where something is in the way, this names the one
/// command that changes it.
#[derive(Debug, Parser)]
#[command(name = "accounts", args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(flatten)]
    shown: Shown,
    #[command(subcommand)]
    command: Option<Operation>,
}

#[derive(Debug, Args)]
struct Shown {
    /// Print JSON.
    #[arg(long)]
    json: bool,
    /// Also ask services and running machines what works. This may use a little of a plan.
    #[arg(long)]
    check: bool,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Let machines get copies of a sign-in without being asked again.
    Allow {
        /// The sign-in, as `bcode accounts` shows it.
        name: String,
    },
    /// Keep a sign-in no longer that you made on a machine and that your private machines share.
    ///
    /// It is taken off those that run now, and off the others when they are used next. It stays valid
    /// until you end it at its service, and where you signed in yourself.
    Forget {
        /// The sign-in, as `bcode accounts` shows it.
        name: String,
    },
    /// Ask again before a sign-in is copied to a machine. Copies that are there stay.
    Forbid {
        /// The sign-in, as `bcode accounts` shows it.
        name: String,
    },
}

/// The command contribution for statically linked hosts.
pub fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        requires_daemon: |matches| matches!(matches.subcommand_name(), None | Some("forget")),
        command: Cli::command,
        invoke,
        invoke_with_execution: None,
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let cli = Cli::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        match cli.command {
            None => show(&cli.shown).await?,
            Some(Operation::Allow { name }) => {
                if !found::is_name(&name) {
                    return Err(format!("{name} is no name of a sign-in"));
                }
                consent::allow([name.clone()])?;
                println!("Machines may get copies of {name}, as your settings say which");
            }
            Some(Operation::Forget { name }) => {
                let client = client();
                let providers = providers::enabled(&client).await?;
                Box::pin(shared::forget(&providers, &name)).await?;
            }
            Some(Operation::Forbid { name }) => {
                if consent::forbid(&name)? {
                    println!("You are asked before {name} is copied to a machine");
                } else {
                    println!("{name} was not allowed for good, so you are asked already");
                }
            }
        }
        Ok(StaticCliOutcome::default())
    })
}

async fn show(shown: &Shown) -> Result<(), String> {
    let list = list(shown.check).await?;
    if shown.json {
        let text = serde_json::to_string_pretty(&list).map_err(|error| error.to_string())?;
        println!("{text}");
        return Ok(());
    }
    for problem in &list.problems {
        eprintln!("{}", printable_lines(problem));
    }
    if list.accounts.is_empty() {
        println!("No enabled plugin has sign-ins of agents.");
    }
    let (none, some): (Vec<_>, Vec<_>) =
        (list.accounts.iter()).partition(|one| is_nowhere(one) && !shared::is_kept(&one.name));
    for account in some {
        println!("{}", text_of(account, shared::is_kept(&account.name)));
    }
    if !none.is_empty() {
        println!("Not signed in");
    }
    for account in none {
        let fix = account.fix.as_deref().unwrap_or_default();
        let line = format!("  {}  {}  {fix}", account.name, account.title);
        println!("{}", printable_lines(line.trim_end()));
    }
    Ok(())
}

/// A connection to Bcode that waits for slow providers.
fn client() -> BcodeClient {
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let patience = client.request_timeout().max(crate::cli::PROVIDER_LIMIT);
    client.with_request_timeout(patience)
}

/// Everything, with a connection of its own to Bcode.
async fn list(check: bool) -> Result<AccountList, String> {
    let client = client();
    let providers = providers::enabled(&client).await?;
    let config = Settings::load()?.unplaced(None)?;
    Box::pin(collect(&providers, config, check)).await
}

impl accounts::v1::Accounts for MachinesPlugin {
    async fn list_accounts(
        &self,
        _cx: &Call,
        request: AccountsRequest,
    ) -> author::Result<AccountList> {
        let list = list(request.check).await;
        list.map_err(|error| author::Error::service("accounts_failed", error))
    }
}

/// The accounts as far as this computer knows, and with `check` as services and machines tell.
pub async fn collect(
    providers: &Providers<'_>,
    mut config: MachinesConfig,
    check: bool,
) -> Result<AccountList, String> {
    let (host, plugins) = providers.sign_ins();
    let mut all = found::ask(host, plugins).await;
    let mut problems = std::mem::take(&mut all.problems);
    if config.broker.is_none() {
        match providers.own_broker().await {
            Ok(broker) => config.broker = broker,
            Err(error) => problems.push(format!("your broker did not answer: {error}")),
        }
    }
    let allowed = consent::allowed()?;
    let records = record::all();
    let records: Vec<_> = (records.into_iter())
        .filter(|(_, record)| record.gone.is_none_or(|gone| gone >= now()))
        .collect();
    let works = if check {
        try_machines(providers, &records).await
    } else {
        BTreeMap::new()
    };
    let tokens = if check {
        let (listed, more) = credentials::list(providers, false, true).await?;
        problems.extend(more);
        listed
    } else {
        Vec::new()
    };
    older::apply(&mut config, &Record::default(), &Limits::open(PRIVATE))?;
    let mut accounts = Vec::new();
    for found in &all.sign_ins {
        let told = &found.told;
        let slot = Slot::of(&told.name);
        let machines = machines_with(&told.name, &records, &works);
        let is_credit = told.name == CLAUDE_CREDIT;
        if is_credit && machines.is_empty() && !has_credit(&config, &config.sign_ins) {
            continue;
        }
        let mut account = Account {
            name: told.name.clone(),
            title: told.title.clone(),
            harnesses: told.harnesses.clone(),
            state: match told.state {
                SignInState::SignedIn => AccountState::SignedIn,
                SignInState::Ended => AccountState::Ended,
                SignInState::SignedOut => AccountState::SignedOut,
                SignInState::Unknown => AccountState::Unknown,
            },
            account: told.account.clone(),
            ends_at: told.ends_at,
            token: None,
            machines,
            missing: None,
            fix: None,
        };
        let missing = if let Some(slot) = slot {
            account.token = token(slot, &tokens)?;
            let may_copy = allowed.contains(&told.name);
            lacks_older(&config, slot, account.token.is_some(), may_copy, found)
        } else {
            lacks(&all, &config, found, allowed.contains(&told.name))
        };
        if let Some((missing, fix)) = missing {
            account.missing = Some(missing);
            account.fix = fix;
        }
        accounts.push(account);
    }
    Ok(AccountList { accounts, problems })
}

/// What is missing, and the command that supplies it.
type Missing = (String, Option<String>);

/// What keeps a sign-in from the user's own machines.
fn lacks(all: &All, config: &MachinesConfig, found: &Found, allowed: bool) -> Option<Missing> {
    let harnesses = found.told.harnesses.iter().cloned().collect();
    let name = &found.told.name;
    let mut plan = plan(
        all,
        config,
        &BTreeMap::new(),
        &Limits::open(PRIVATE),
        &harnesses,
    );
    if let Some(planned) = (plan.gets.iter()).find(|planned| planned.found.told.name == *name) {
        return (planned.way == Way::Copy && !allowed).then(|| not_allowed(name));
    }
    plan.left.retain(|left| left.name == *name);
    let Some(left) = plan.left.pop() else {
        // What no agent needs is not missed on machines, but can be signed in to.
        let signed_out = found.told.state != SignInState::SignedIn;
        let sign_in = found.told.sign_in.clone().filter(|_| signed_out);
        return sign_in.map(|sign_in| ("nobody is signed in".to_owned(), Some(sign_in)));
    };
    let fix = left.fix.map(|fix| fix.command("MACHINE"));
    Some((left.why, fix))
}

fn not_allowed(name: &str) -> Missing {
    (
        "you have not allowed copies on machines for good, so you are asked for each".to_owned(),
        Some(format!("bcode accounts allow {name}")),
    )
}

/// The same for the two that are kept here.
fn lacks_older(
    config: &MachinesConfig,
    slot: Slot,
    has_token: bool,
    may_copy: bool,
    found: &Found,
) -> Option<Missing> {
    if has_token || !config.inherits() {
        return None;
    }
    let name = slot.kind();
    let broker = config.broker.as_ref();
    if broker.is_some_and(|broker| broker.credential(name).is_some()) {
        return None;
    }
    let ways = found.told.ways.iter();
    let can_copy = ways
        .map(|offer| Way::from(offer.way))
        .any(|way| way == Way::Copy);
    if can_copy && found.told.state == SignInState::SignedIn {
        return (!may_copy).then(|| not_allowed(name));
    }
    let why = "there is none for machines yet".to_owned();
    Some((why, Some(slot.command().to_owned())))
}

/// The credential that machines get, with what its service said of it.
fn token(slot: Slot, listed: &[Listed]) -> Result<Option<MachineToken>, String> {
    let Some(entry) = credentials::in_use(slot)? else {
        return Ok(None);
    };
    let mut listed = listed.iter();
    let listed = listed.find(|one| one.kind == slot.kind() && one.state == State::InUse);
    let checked = listed.and_then(|one| one.check.as_ref());
    Ok(Some(MachineToken {
        account: entry.account,
        ends_at: entry.ends,
        works: checked.and_then(|checked| match checked.state {
            Usable::Now | Usable::UsedUp => Some(true),
            Usable::Refused => Some(false),
            Usable::Unknown => None,
        }),
        used_up: checked.is_some_and(|checked| checked.state == Usable::UsedUp),
        usable_at: checked.and_then(|checked| checked.usable_at),
    }))
}

/// Whether the agents of machines can sign in, by the machine and the sign-in.
type Tried = BTreeMap<(Known, String), bool>;

fn machines_with(name: &str, records: &[(Known, Record)], works: &Tried) -> Vec<MachineAccount> {
    let with = records.iter().filter_map(|(known, record)| {
        let placed = record.sign_ins.get(name).and_then(|placed| placed.way);
        let held = record.holds.get(name).is_some_and(|held| !held.is_empty());
        let way = placed.or_else(|| held.then_some(Way::Token))?;
        Some(MachineAccount {
            provider: known.provider.clone(),
            machine: known.id.clone(),
            name: record.its_name().unwrap_or(&known.id).to_owned(),
            way: match way {
                Way::Relay => AccountWay::Relay,
                Way::Token => AccountWay::Token,
                Way::Copy => AccountWay::Copy,
            },
            works: works.get(&(known.clone(), name.to_owned())).copied(),
        })
    });
    with.collect()
}

/// Try on the running machines what they got. None that sleeps is woken.
async fn try_machines(providers: &Providers<'_>, records: &[(Known, Record)]) -> Tried {
    let answers = find::asked(providers).await;
    let mut looks: Vec<BoxFuture<'_, Tried>> = Vec::new();
    for (provider, machine) in &answers.machines {
        let mut known = records.iter();
        let known = known.find(|(known, _)| known.is_of(provider) && known.id == machine.id);
        if let Some((known, record)) = known
            && machine.state == MachineState::Running
            && !provider.is_asleep(machine)
        {
            looks.push(Box::pin(try_one(provider, machine, known, record)));
        }
    }
    let tried = at_once(LOOKS_AT_ONCE, looks).await;
    tried.into_iter().flatten().collect()
}

async fn try_one(
    provider: &Provider<'_>,
    machine: &Machine,
    known: &Known,
    record: &Record,
) -> Tried {
    let mut tried = Tried::new();
    let placed = record.sign_ins.iter();
    for (name, _) in placed.filter(|(_, placed)| placed.way.is_some()) {
        let works = match place::check(provider, machine, name).await {
            Ok(place::Works::Yes) => true,
            Ok(place::Works::No) => false,
            Ok(place::Works::Untried) | Err(_) => continue,
        };
        tried.insert((known.clone(), name.clone()), works);
    }
    provider.leave(&machine.id);
    tried
}

/// Whether nobody is signed in to it, neither here nor on a machine.
fn is_nowhere(account: &Account) -> bool {
    account.name != CLAUDE_CREDIT
        && matches!(account.state, AccountState::SignedOut)
        && account.token.is_none()
        && account.machines.is_empty()
}

/// An account for people. `is_shared` tells that it was made on a machine and is kept for the others.
fn text_of(account: &Account, is_shared: bool) -> String {
    let mut lines = vec![format!("{}  {}", account.name, account.title)];
    let mut here = match account.state {
        AccountState::SignedIn => "signed in",
        AccountState::Ended => "ended",
        AccountState::SignedOut => "not signed in",
        AccountState::Unknown => "not known",
    }
    .to_owned();
    if let Some(whose) = &account.account {
        here.push_str(", ");
        here.push_str(whose);
    }
    here.push_str(&until(account.ends_at));
    // Nobody signs in to that.
    if account.name != CLAUDE_CREDIT {
        lines.push(format!("  here      {here}"));
    }
    if let Some(token) = &account.token {
        let mut text = "one made for them".to_owned();
        if let Some(whose) = &token.account {
            text.push_str(", ");
            text.push_str(whose);
        }
        text.push_str(&until(token.ends_at));
        text.push_str(match (token.works, token.used_up) {
            (Some(true), true) => ", used up",
            (Some(true), false) => ", works",
            (Some(false), _) => ", does not work any more",
            (None, _) => "",
        });
        if let Some(at) = token.usable_at.filter(|_| token.used_up) {
            text.push_str(" until ");
            text.push_str(&credentials::minute(at));
        }
        lines.push(format!("  machines  {text}"));
    }
    if is_shared {
        lines.push(format!(
            "  machines  one that you made on a machine is kept here for your private ones. `bcode \
             accounts forget {}` takes it back",
            account.name
        ));
    }
    if !account.machines.is_empty() {
        let is_claude = [Slot::Claude.kind(), CLAUDE_CREDIT].contains(&&*account.name);
        let machines = account.machines.iter().map(|machine| {
            let way = match machine.way {
                AccountWay::Relay if is_claude => "API credit",
                AccountWay::Relay => "broker",
                AccountWay::Token if is_claude => "subscription",
                AccountWay::Token => "token",
                AccountWay::Copy => "copy",
            };
            let works = match machine.works {
                Some(true) => ", works",
                Some(false) => ", does not work",
                None => "",
            };
            format!("{} ({way}{works})", machine.name)
        });
        let machines = machines.collect::<Vec<_>>().join(", ");
        lines.push(format!("  on        {machines}"));
    }
    if account.name == CLAUDE_CREDIT {
        lines.push(
            "  used      when a subscription is at its limit. `bcode harness sign-ins` on a machine \
             shows and changes that"
                .to_owned(),
        );
    }
    if let Some(missing) = &account.missing {
        lines.push(format!("  missing   {missing}"));
    }
    if let Some(fix) = &account.fix {
        lines.push(format!("  run       {fix}"));
    }
    printable_lines(&lines.join("\n"))
}

fn until(time: Option<u64>) -> String {
    time.map_or_else(String::new, |time| {
        format!(", until {}", credentials::day(time))
    })
}

#[cfg(all(test, unix))]
#[path = "accounts_tests.rs"]
mod tests;
