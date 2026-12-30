//! `bcode broker`: one command sets up the user's auth broker, and few others look after it.
use crate::{
    access,
    at::{self, At, Told},
    keeper::{self, TO_BROKER},
    keys::{DEFAULT, Held},
    own::Own,
    place::{self, Agreed, Applied, Found, Place},
    plugins::{Plugins, printable},
    record::{Access, Broker, Given, Known, Locked, Placed, Route, Routes, Store, absent},
    serve::PATIENCE,
    service::Manager,
    settings::{self, Source, Wanted},
};
use bcode_auth_broker_provider_plugin::device::{Device, KeyLook};
use bcode_broker_models::{BrokerOffer, PlaceCost, Refusal, offers, place as places_api, refusals};
use bcode_machine_models::{contract, contract::client as machines_api, sleep};
use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead as _, IsTerminal as _, Read as _},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};

/// What this computer is called at the broker that it administers.
const OWNER: &str = "bcode-owner";
/// How long a broker may take until it answers. A service may first download Bcode.
const START_LIMIT: Duration = Duration::from_mins(2);
const SERVICE_START_LIMIT: Duration = Duration::from_mins(15);
/// How long a command waits for another one that changes the broker.
const LOCK_LIMIT: Duration = Duration::from_secs(30);
/// How long `status` waits for it.
const ANSWER_LIMIT: Duration = Duration::from_secs(20);

#[derive(Debug, Parser)]
#[command(
    name = "broker",
    about = "Let machines use your sign-ins without having them",
    long_about = "Let machines use your sign-ins without having them.\n\n\
                  The auth broker keeps your sign-ins in one place, and each machine asks it for what \
                  you allowed. `bcode broker up` sets it up, and `bcode machine` uses it from then on."
)]
struct Cli {
    #[command(subcommand)]
    command: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Set up your broker, or repair the one that you have.
    Up {
        /// Where it runs: `here`, a machine of `bcode machine`, or a service. `places` lists them
        /// [default: as configured, else this computer].
        #[arg(long, value_name = "PLACE")]
        on: Option<String>,
        /// What to choose at a service, such as a region.
        #[arg(long, value_name = "CHOICE")]
        choice: Option<String>,
        /// Do not ask before it costs something.
        #[arg(long)]
        yes: bool,
        /// Leave what an earlier move left in a place that cannot be reached any more.
        #[arg(long)]
        forget: bool,
    },
    /// Show where your broker runs and how it is.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Move your broker to another place, with its machines and keys.
    Move {
        /// `here`, a machine of `bcode machine`, or a service.
        #[arg(value_name = "PLACE")]
        to: String,
        #[arg(long, value_name = "CHOICE")]
        choice: Option<String>,
        /// Do not ask.
        #[arg(long)]
        yes: bool,
    },
    /// Have your broker run with this version of Bcode and your current settings.
    Update {
        /// Do not ask before it costs something.
        #[arg(long)]
        yes: bool,
    },
    /// End your broker and delete everything of it.
    Down {
        /// Do not ask.
        #[arg(long)]
        yes: bool,
        /// Forget it even when its place cannot be reached any more, and leave there what is there.
        #[arg(long)]
        forget: bool,
    },
    /// List where a broker can run.
    Places,
    /// Give the broker a sign-in or a key that machines may use.
    SignIn {
        /// What to sign in to. Without it, you are asked.
        name: Option<String>,
        /// Read a key from standard input.
        #[arg(long, requires = "name")]
        key_stdin: bool,
        /// What to call a key beside others for the same. The broker goes on with the next one when
        /// one is used up [default: default].
        #[arg(long = "as", value_name = "KEY", requires = "name")]
        key: Option<String>,
    },
    /// Delete a sign-in or a key from the broker. Machines cannot use it any more.
    SignOut {
        name: String,
        /// Only the key of this name. Without it, all keys for NAME are deleted.
        #[arg(long = "as", value_name = "KEY")]
        key: Option<String>,
        /// Do not ask before several keys are deleted.
        #[arg(long)]
        yes: bool,
    },
    /// List the keys by name, which one is used, and why others are not.
    Keys {
        /// What they are for, such as `anthropic`.
        name: Option<String>,
        /// Use them in this order from now on. Those that rest are tried again.
        #[arg(long, value_name = "KEY,KEY", value_delimiter = ',', requires = "name")]
        order: Vec<String>,
    },
    /// Show what the broker wrote lately.
    Log,
    /// Used by Bcode where the broker runs.
    #[command(hide = true)]
    At(At),
    /// Used by Bcode to take machines to the broker.
    #[command(hide = true)]
    KeepLinks {
        #[arg(long)]
        directory: PathBuf,
    },
}

/// The command contribution for statically linked hosts.
#[must_use]
pub fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        // Those that need it start it. Where the broker runs, there may be no other use for one.
        requires_daemon: |_| false,
        command: Cli::command,
        invoke,
        invoke_with_execution: None,
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let cli = Cli::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        let exit_code = match cli.command {
            Operation::At(at) => at::run(at).await?,
            Operation::KeepLinks { directory } => {
                keeper::run(&directory).await?;
                0
            }
            operation => {
                run(operation).await?;
                0
            }
        };
        Ok(StaticCliOutcome {
            exit_code,
            ..StaticCliOutcome::default()
        })
    })
}

async fn run(operation: Operation) -> Result<(), String> {
    let store = Store::usual();
    let engine = Engine {
        own: Own::load()?,
        plugins: Plugins::read().await?,
        store,
    };
    match operation {
        Operation::Up {
            on,
            choice,
            yes,
            forget,
        } => engine.up(on, choice, yes, forget).await,
        Operation::Status { json } => engine.status(json).await,
        Operation::Move { to, choice, yes } => engine.move_to(&to, choice, yes).await,
        Operation::Update { yes } => engine.update(yes).await,
        Operation::Down { yes, forget } => engine.down(yes, forget).await,
        Operation::Places => engine.places().await,
        Operation::SignIn {
            name,
            key_stdin,
            key,
        } => engine.sign_in(name, key_stdin, key.as_deref()).await,
        Operation::SignOut { name, key, yes } => engine.sign_out(&name, key.as_deref(), yes).await,
        Operation::Keys { name, order } => engine.keys(name.as_deref(), &order).await,
        Operation::Log => {
            let broker = engine.broker()?;
            println!("{}", engine.at(&broker.placed).log().await?);
            Ok(())
        }
        Operation::At(_) | Operation::KeepLinks { .. } => Ok(()),
    }
}

/// Everything that the commands work with.
struct Engine {
    store: Store,
    own: Own,
    plugins: Plugins,
}

fn is_there() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Ask a question that is answered with yes or no.
fn agrees(question: &str) -> bool {
    eprint!("{question} [y/N] ");
    let mut answer = String::new();
    let read = std::io::stdin().lock().read_line(&mut answer);
    read.is_ok() && matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
}

/// Ask before something is done, unless it was agreed to already.
fn agree(question: &str, yes: bool) -> Result<(), String> {
    if yes {
        return Ok(());
    }
    if !is_there() {
        return Err("nobody is there to agree. Add `--yes` if you do".to_owned());
    }
    if agrees(question) {
        Ok(())
    } else {
        Err("nothing was changed".to_owned())
    }
}

fn cost(cost: Option<&PlaceCost>) -> String {
    let Some(cost) = cost else {
        return "What it costs is not known.".to_owned();
    };
    let month = cost.month.map(|month| {
        let currency = cost.currency.as_deref().unwrap_or_default();
        format!("It costs up to {month:.2} {} a month.", printable(currency))
    });
    let about = cost.about.as_deref().map(printable);
    let parts: Vec<_> = [month, about].into_iter().flatten().collect();
    parts.join(" ")
}

fn names(names: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    let names: Vec<_> = (names.into_iter())
        .map(|name| printable(name.as_ref()))
        .collect();
    names.join(", ")
}

/// What to ask before a place is forgotten that cannot be reached, with what stays there.
fn stays(placed: &Placed) -> String {
    let rest = if matches!(placed, Placed::Service { .. }) {
        " It may still cost something."
    } else {
        " If it comes back, `bcode broker at remove` deletes them there."
    };
    format!(
        "Whatever is still on {} stays there: the broker, its keys and its sign-ins. End these at their \
         services.{rest}\nForget it?",
        placed.shown()
    )
}

/// Whether somebody is there who agrees to forget this place.
fn may_forget(placed: &Placed) -> bool {
    is_there() && agrees(&stays(placed))
}

/// Sign in to one service where the broker runs, in this terminal.
async fn sign_in(place: &Place<'_>, name: &str, known: &Known) -> Result<(), String> {
    if !is_there() {
        return Err(format!("sign in to {} in a terminal", known.title));
    }
    let status = place
        .at(&["sign-in", name], true)
        .await?
        .stdin(Stdio::inherit())
        .status()
        .await
        .map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("the sign-in to {} was not finished", known.title))
    }
}

fn ask_key(known: &Known) -> Result<String, String> {
    if !is_there() {
        return Err(format!(
            "give the key for {} with `--key-stdin`, or use a terminal",
            known.title
        ));
    }
    let question = format!("Key for {} (input hidden): ", known.title);
    rpassword::prompt_password(question).map_err(|error| error.to_string())
}

/// Whether the user means this place.
fn is_called(placed: &Placed, named: &str) -> bool {
    match placed {
        Placed::Here => matches!(named, "here" | "this-computer"),
        Placed::Machine { provider, name, .. } => {
            named == name || named.split_once('/') == Some((provider, name))
        }
        Placed::Service { place_id, .. } => named == place_id,
    }
}

impl Engine {
    fn broker(&self) -> Result<Broker, String> {
        (self.store.broker()?)
            .ok_or_else(|| "you have no broker. `bcode broker up` sets one up".to_owned())
    }

    const fn at<'a>(&'a self, placed: &'a Placed) -> Place<'a> {
        Place {
            plugins: &self.plugins,
            placed,
        }
    }

    async fn lock(&self) -> Result<Locked, String> {
        self.store.lock(LOCK_LIMIT).await
    }

    /// The broker as it is now, when it is still where it was before somebody was asked. The lock
    /// has to be held.
    fn unchanged(&self, before: &Broker) -> Result<Broker, String> {
        let now = self.broker()?;
        if now.placed == before.placed && now.origin == before.origin && now.left == before.left {
            Ok(now)
        } else {
            Err(
                "your broker was moved, or its machine renamed, meanwhile. `bcode broker status` \
                 shows how it is; try again"
                    .to_owned(),
            )
        }
    }

    /// Every service that plugins know, once, in the order of their plugin, with that plugin.
    async fn offers(&self) -> Vec<(String, BrokerOffer)> {
        let mut found = Vec::<(String, BrokerOffer)>::new();
        for plugin_id in self.plugins.serving(offers::INTERFACE_ID_STR) {
            let answer = self
                .plugins
                .call::<offers::client::OffersEndpoint>(plugin_id, &())
                .await;
            match answer {
                Ok(list) => {
                    for mut offer in list.offers {
                        if let Some(used_by) = self.own.uses.get(&offer.name) {
                            offer.used_by.clone_from(used_by);
                        }
                        let is_new = !found.iter().any(|(_, one)| one.name == offer.name);
                        if is_new && settings::is_name(&offer.name) {
                            found.push((plugin_id.to_owned(), offer));
                        }
                    }
                }
                Err(error) => eprintln!("{plugin_id}: {}", printable(&error.message)),
            }
        }
        found
    }

    /// What services say about a key when they refuse a request, by offer. A plugin need not know, and
    /// is only asked about its own offers.
    async fn refusals(&self, offers: &[(String, BrokerOffer)]) -> BTreeMap<String, Vec<Refusal>> {
        let mut found = BTreeMap::new();
        for plugin_id in self.plugins.serving(refusals::INTERFACE_ID_STR) {
            let answer = self
                .plugins
                .call::<refusals::client::RefusalsEndpoint>(plugin_id, &())
                .await;
            match answer {
                Ok(list) => {
                    let is_own = |name: &str| {
                        (offers.iter())
                            .any(|(owner, offer)| *owner == plugin_id && offer.name == name)
                    };
                    let own = list.offers.into_iter().filter(|one| is_own(&one.offer));
                    found.extend(own.map(|one| (one.offer, one.refusals)));
                }
                Err(error) => eprintln!("{plugin_id}: {}", printable(&error.message)),
            }
        }
        found
    }

    /// What is to run, with what it then offers.
    async fn wanted(
        &self,
        origin: &str,
        listen: &str,
        owner: &Device,
    ) -> Result<(Wanted, BTreeMap<String, Known>), String> {
        let offers = self.offers().await;
        let wanted = Wanted {
            version: settings::VERSION,
            origin: origin.to_owned(),
            listen: listen.to_owned(),
            owners: BTreeMap::from([(OWNER.to_owned(), owner.public_key()?)]),
            extra: self.own.extra()?,
            refusals: self.refusals(&offers).await,
            offers: offers.into_iter().map(|(_, offer)| offer).collect(),
            pools: self.own.pools.clone(),
        };
        // This also finds mistakes in the user's own settings before anything is made.
        let (_, sources) = wanted.settings(std::path::Path::new("/"), &Held::default())?;
        let known = sources.into_iter().map(|(name, source)| {
            let order = wanted.offers.iter().position(|offer| offer.name == name);
            let offer = order.map(|order| &wanted.offers[order]);
            let used_by = || self.own.uses.get(&name).unwrap_or(&name).clone();
            let known = Known {
                title: offer.map_or_else(|| name.clone(), |offer| printable(&offer.title)),
                used_by: offer.map_or_else(used_by, |offer| offer.used_by.clone()),
                given: match source {
                    Source::Key(_) | Source::Keys(_) => Given::Key,
                    Source::SignIn(..) => Given::SignIn,
                    Source::Own => Given::Settings,
                },
                note: offer.and_then(|offer| offer.note.as_deref().map(printable)),
                // The user's own come first: they chose them.
                order: order.map_or(0, |order| order + 1),
            };
            (name, known)
        });
        let known = known.collect();
        Ok((wanted, known))
    }

    /// What can be used there now is noted here, so that setting a machine up needs to ask nobody.
    async fn note_sign_ins(&self, broker: &mut Broker) -> Result<(), String> {
        broker.signed_in = self.at(&broker.placed).state().await?.signed_in;
        self.store.save(broker)
    }

    /// Wait until the broker answers this computer.
    async fn wait(&self, broker: &Broker, owner: &Device) -> Result<(), String> {
        let limit = match broker.placed {
            Placed::Service { .. } => SERVICE_START_LIMIT,
            _ => START_LIMIT,
        };
        let mut is_told = false;
        let begun = tokio::time::Instant::now();
        // It says early why it does not start. A service may still be downloading Bcode.
        let mut look_at = match broker.placed {
            Placed::Service { .. } => limit,
            _ => PATIENCE,
        };
        loop {
            let Err(error) = owner.machines().await else {
                return Ok(());
            };
            if !std::mem::replace(&mut is_told, true) {
                eprintln!("Waiting until it answers…");
            }
            if begun.elapsed() > look_at {
                look_at = begun.elapsed() + PATIENCE / 4;
                let state = self.at(&broker.placed).state().await;
                let failed =
                    (state.as_ref()).map_or(true, |told| !told.running && told.detail.is_some());
                if !failed && begun.elapsed() < limit {
                    continue;
                }
                let link = keeper::links(&self.store).and_then(|mut links| links.remove(TO_BROKER));
                let detail = state
                    .map_or_else(Some, |told| told.detail)
                    .or_else(|| link.and_then(|link| link.detail))
                    .unwrap_or_else(|| error.to_owned());
                return Err(format!(
                    "the broker does not answer: {detail}. `bcode broker log` shows more, and \
                     `bcode broker up` tries again"
                ));
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Start or change the broker of the record, and what leads to it.
    async fn apply(&self, broker: &mut Broker, agreed: Agreed) -> Result<Applied, String> {
        let owner = self.store.owner()?;
        let (wanted, known) = self.wanted(&broker.origin, &broker.listen, &owner).await?;
        broker.offers = known;
        self.store.save(broker)?;
        let place = self.at(&broker.placed);
        match place.apply(&wanted, agreed).await? {
            Applied::Done(Some(note)) => eprintln!("Note: {note}."),
            Applied::Done(None) => {}
            refused => return Ok(refused),
        }
        if let Some(note) = keeper::ensure(&self.store, broker)?
            && broker.placed != Placed::Here
        {
            eprintln!("Note: what looks after your machines runs on this computer: {note}.");
        }
        self.wait(broker, &owner).await?;
        place.give_extra(&wanted).await?;
        self.wait(broker, &owner).await?;
        self.note_sign_ins(broker).await?;
        Ok(Applied::Done(None))
    }

    /// Have the broker that there is run as it should. What costs something else is only done when
    /// the user agrees to it now.
    async fn repair(&self, is_update: bool, yes: bool) -> Result<Broker, String> {
        let mut broker = self.broker()?;
        let mut agreed = Agreed::default();
        let lost = |placed: &Placed, error: String| placed.or_forget(&error);
        if is_update {
            let updated = self.at(&broker.placed).update().await;
            updated.map_err(|error| lost(&broker.placed, error))?;
        }
        loop {
            let locked = self.lock().await?;
            broker = self.unchanged(&broker)?;
            let runs = self.apply(&mut broker, agreed).await;
            let runs = runs.map_err(|error| lost(&broker.placed, error))?;
            let (what, question) = match runs {
                Applied::Done(_) => {
                    self.settle(&locked).await;
                    return Ok(broker);
                }
                Applied::Missing => {
                    agreed.make = true;
                    (
                        "has no broker of yours any more, or no machine for it. A new one begins \
                         without sign-ins, and machines need `bcode machine setup NAME` again.",
                        "Make it again?",
                    )
                }
                Applied::CostChanged => {
                    agreed.cost = true;
                    (
                        "has your broker on something else than your settings ask for now.",
                        "Change it to that?",
                    )
                }
            };
            drop(locked);
            let price = place::cost_again(&self.plugins, &broker.placed).await;
            eprintln!("{} {what}\n{}", broker.placed.shown(), cost(price.as_ref()));
            agree(question, yes)?;
        }
    }

    async fn up(
        &self,
        on: Option<String>,
        choice: Option<String>,
        yes: bool,
        forget: bool,
    ) -> Result<(), String> {
        if let Some(broker) = self.store.broker()? {
            if let Some(on) = &on
                && !is_called(&broker.placed, on)
            {
                let runs = format!(
                    "your broker runs on {}. `bcode broker move {on}` moves it",
                    broker.placed.shown()
                );
                return Err(broker.placed.or_forget(&runs));
            }
            self.tidy(forget).await?;
            let broker = self.repair(false, yes).await?;
            eprintln!("Your broker runs on {}.", broker.placed.shown());
            return self.offer_sign_ins(&broker).await;
        }
        let named = on.or_else(|| self.own.place.clone());
        let named = named.as_deref().unwrap_or("here");
        let Found { placed, plan } = place::find(&self.plugins, named, choice.as_deref()).await?;
        let way = self.own.way(plan.as_ref().map(|(plan, _)| plan), None)?;
        if placed == Placed::Here || way.port.is_some() {
            Manager::here()?;
        }
        if let Some((plan, secrets)) = &plan {
            eprintln!(
                "The broker will run on {}, at {}. {} {secrets}",
                placed.shown(),
                way.origin,
                cost(plan.cost.as_ref())
            );
            agree("Set it up?", yes)?;
        }
        let locked = self.lock().await?;
        if self.store.broker()?.is_some() {
            return Err("another command set your broker up meanwhile".to_owned());
        }
        self.is_free(&placed).await?;
        // Without a record, the key is of a broker that never was.
        self.store.forget()?;
        Device::create(&self.store.owner_file(), &way.origin, OWNER)?;
        let mut broker = Broker::new(placed, way.origin, way.port, way.listen);
        eprintln!("Setting up the broker on {}…", broker.placed.shown());
        self.apply(&mut broker, Agreed::NEW).await?;
        drop(locked);
        eprintln!("Your broker runs on {}.", broker.placed.shown());
        if broker.placed == Placed::Here && broker.port.is_some() {
            eprintln!(
                "While this computer sleeps or is off, machines cannot use it, and their agents wait \
                 or have to repeat. `bcode broker places` shows where it would stay on."
            );
        } else if broker.port.is_some() {
            eprintln!(
                "Machines get to it through this computer, so it has to be on while they work."
            );
        } else if plan.is_none() {
            eprintln!(
                "Your proxy has to lead {} to {} there.",
                broker.origin, broker.listen
            );
        }
        self.offer_sign_ins(&broker).await?;
        eprintln!(
            "`bcode machine create` uses it from now on, and `bcode machine setup NAME` for a machine \
             that you have."
        );
        Ok(())
    }

    /// Fails when a broker is there already, such as one that was forgotten or that another computer
    /// administers. Its keys and machines must neither get into this one nor be deleted with it.
    async fn is_free(&self, placed: &Placed) -> Result<(), String> {
        // Each one at a service has a name of its own.
        if matches!(placed, Placed::Service { .. }) || !self.at(placed).state().await?.installed {
            return Ok(());
        }
        Err(format!(
            "another broker is on {0} already: one that you forgot, or that another computer set up. \
             If nobody needs it, delete it with `bcode broker at remove`, run on {0}",
            placed.shown()
        ))
    }

    /// End accesses that could not be ended before. What fails is tried again later.
    async fn settle(&self, locked: &Locked) {
        let _ = access::settle(&self.store, locked).await;
    }

    /// Ask what machines may use, when somebody is there.
    async fn offer_sign_ins(&self, broker: &Broker) -> Result<(), String> {
        let mut missing: Vec<_> = (broker.offers.iter())
            .filter(|(name, known)| {
                known.given != Given::Settings && !broker.signed_in.contains(*name)
            })
            .collect();
        missing.sort_by_key(|(_, known)| known.order);
        if missing.is_empty() {
            return Ok(());
        }
        if !is_there() {
            if broker.signed_in.is_empty() {
                eprintln!(
                    "It has no sign-in yet. Give it one with `bcode broker sign-in NAME`: {}",
                    names(missing.iter().map(|(name, _)| name))
                );
            }
            return Ok(());
        }
        eprintln!("\nWhat may machines use?");
        for (name, known) in missing {
            if agrees(&format!("{}?", known.title))
                && let Err(error) = self.give(broker, name, None, DEFAULT).await
            {
                eprintln!("{error}. `bcode broker sign-in {name}` tries again.");
            }
        }
        Ok(())
    }

    /// Give the broker one sign-in or key, and note that it has it. It must still be where it was.
    async fn give(
        &self,
        broker: &Broker,
        name: &str,
        key: Option<String>,
        called: &str,
    ) -> Result<(), String> {
        let known = broker.offers.get(name).ok_or_else(|| {
            format!(
                "the broker offers nothing called {name}. It can have: {}",
                names(broker.offers.keys())
            )
        })?;
        if let Some(note) = &known.note {
            eprintln!("{note}");
        }
        let place = self.at(&broker.placed);
        let _locked = match (known.given, key) {
            (Given::Settings, _) => {
                return Err(
                    "your own settings for the broker give it; change them there".to_owned(),
                );
            }
            (Given::SignIn, _) if called != DEFAULT => {
                return Err(format!(
                    "{} is a sign-in, of which there is one",
                    known.title
                ));
            }
            (Given::SignIn, Some(_)) => {
                return Err(format!("{} is a sign-in, not a key", known.title));
            }
            (Given::SignIn, None) => {
                sign_in(&place, name, known).await?;
                self.lock().await?
            }
            (Given::Key, key) => {
                let key = key.map_or_else(|| ask_key(known), Ok)?;
                if key.trim().is_empty() {
                    return Err("no key was given".to_owned());
                }
                let locked = self.lock().await?;
                self.unchanged(broker)?;
                let mut words = vec!["key", name];
                // An older Bcode there knows only the usual one.
                if called != DEFAULT {
                    words.extend(["--as", called]);
                }
                place.run(&words, key.as_bytes()).await?;
                locked
            }
        };
        self.note_sign_ins(&mut self.unchanged(broker)?).await
    }

    async fn sign_in(
        &self,
        name: Option<String>,
        key_stdin: bool,
        called: Option<&str>,
    ) -> Result<(), String> {
        let broker = self.broker()?;
        let Some(name) = name else {
            if !is_there() {
                return Err(format!("name one of: {}", names(broker.offers.keys())));
            }
            return self.offer_sign_ins(&broker).await;
        };
        let key = key_stdin
            .then(|| {
                let mut key = String::new();
                (std::io::stdin().take(128 * 1024))
                    .read_to_string(&mut key)
                    .map(|_| key)
                    .map_err(|error| error.to_string())
            })
            .transpose()?;
        let called = called.unwrap_or(DEFAULT);
        self.give(&broker, &name, key, called).await?;
        if called != DEFAULT {
            return self.keys(Some(&name), &[]).await;
        }
        eprintln!(
            "Machines may use it once they are set up: `bcode machine setup NAME` for those that \
             you have."
        );
        Ok(())
    }

    async fn sign_out(&self, name: &str, key: Option<&str>, yes: bool) -> Result<(), String> {
        let broker = self.broker()?;
        let title = |broker: &Broker| broker.offers.get(name).map(|known| known.title.clone());
        let mut words = vec!["sign-out", name];
        if let Some(key) = key {
            words.extend(["--as", key]);
        } else {
            let told = self.at(&broker.placed).state().await?;
            let keys = told.keys.get(name).map_or(&[][..], Vec::as_slice);
            if keys.len() > 1 {
                eprintln!(
                    "This deletes all {} keys for {} from the broker: {}. With `--as KEY`, only one \
                     is deleted.",
                    keys.len(),
                    title(&broker).unwrap_or_else(|| name.to_owned()),
                    names(keys)
                );
                agree("Delete all of them?", yes)?;
            }
        }
        let _locked = self.lock().await?;
        let mut broker = self.unchanged(&broker)?;
        self.at(&broker.placed).run(&words, &[]).await?;
        self.note_sign_ins(&mut broker).await?;
        if let Some(key) = key {
            eprintln!(
                "The broker does not have the key {} any more. It still counts at the service itself \
                 until you end it there.",
                printable(key)
            );
        } else if let Some(known) = broker.offers.get(name) {
            eprintln!(
                "The broker does not have {} any more. A key or sign-in still counts at the \
                 service itself until you end it there.",
                known.title
            );
        }
        Ok(())
    }

    /// Show the keys, or change their order first.
    async fn keys(&self, name: Option<&str>, order: &[String]) -> Result<(), String> {
        let broker = self.broker()?;
        if let Some(name) = name
            && !broker.offers.contains_key(name)
        {
            return Err(format!("the broker offers nothing called {name}"));
        }
        let place = self.at(&broker.placed);
        if let Some(name) = name.filter(|_| !order.is_empty()) {
            let _locked = self.lock().await?;
            self.unchanged(&broker)?;
            let words = ["order", name]
                .into_iter()
                .chain(order.iter().map(|key| &**key));
            place.run(&words.collect::<Vec<_>>(), &[]).await?;
        }
        let told = place.state().await?;
        let looks = self.key_looks(&told.keys).await;
        let mut is_any = false;
        for (service, keys) in &looks {
            if name.is_none_or(|name| name == service) {
                is_any = true;
                println!("{service}");
                for key in keys {
                    println!("  {}\t{}", printable(&key.name), key_state(key));
                }
            }
        }
        let mut unknown: BTreeSet<_> = (looks.iter())
            .filter(|(service, keys)| keys.len() > 1 && !told.refusals.contains(*service))
            .map(|(service, _)| service)
            .collect();
        if !unknown.is_empty() {
            let known = self.refusals(&self.offers().await).await;
            let before = unknown.len();
            unknown.retain(|service| !known.contains_key(*service));
            if unknown.len() < before {
                eprintln!(
                    "The broker cannot tell yet when a key is used up. `bcode broker update` changes \
                     that."
                );
            }
        }
        if !unknown.is_empty() {
            eprintln!(
                "Nothing here knows how these say that a key is used up, so the broker only goes on \
                 with another key when they do not accept one at all: {}",
                names(unknown)
            );
        }
        if !is_any {
            println!("The broker has no key for that. `bcode broker sign-in NAME` gives it one.");
        }
        Ok(())
    }

    /// How the keys are, by service. When the broker does not tell, only what there is.
    async fn key_looks(&self, held: &KeyNames) -> BTreeMap<String, Vec<KeyLook>> {
        let told = async { self.store.owner()?.keys().await.map_err(str::to_owned) };
        let told = tokio::time::timeout(ANSWER_LIMIT, told).await;
        let mut told = told.ok().and_then(Result::ok).unwrap_or_default();
        (held.iter())
            .map(|(service, names)| {
                let mut told = told.remove(service).unwrap_or_default();
                // It may only be starting again with what was changed just now.
                let keys = names.iter().map(|name| {
                    let known = told.iter().position(|key| key.name == *name);
                    known.map_or_else(
                        || KeyLook {
                            name: name.clone(),
                            state: "unknown".to_owned(),
                            reason: None,
                            cooldown_until_unix: None,
                        },
                        |at| told.swap_remove(at),
                    )
                });
                (service.clone(), keys.collect())
            })
            .collect()
    }

    async fn update(&self, yes: bool) -> Result<(), String> {
        let broker = self.repair(true, yes).await?;
        eprintln!("Your broker on {} is up to date.", broker.placed.shown());
        Ok(())
    }

    /// The machines that the broker knows.
    async fn machines(&self) -> Result<BTreeSet<String>, String> {
        let owner = self.store.owner()?;
        let listed = tokio::time::timeout(ANSWER_LIMIT, owner.machines()).await;
        let listed = listed.map_err(|_| "it does not answer".to_owned())??;
        let listed: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(&listed).map_err(|error| error.to_string())?;
        Ok(listed.into_keys().collect())
    }

    /// What a machine is called at the broker is an identifier, so tell which one it is.
    async fn shown(&self, access: &BTreeSet<String>, routes: &Routes) -> Vec<String> {
        let mut called = BTreeMap::new();
        for plugin_id in self.plugins.serving(contract::INTERFACE_ID_STR) {
            if !routes.values().any(|route| route.plugin_id == plugin_id) {
                continue;
            }
            let list = self
                .plugins
                .call::<machines_api::ListMachinesEndpoint>(plugin_id, &());
            if let Ok(Ok(list)) = tokio::time::timeout(ANSWER_LIMIT, list).await {
                called.extend(
                    (list.machines.into_iter())
                        .map(|machine| ((plugin_id.to_owned(), machine.id), machine.name)),
                );
            }
        }
        (access.iter())
            .map(|name| {
                let route = routes.get(name);
                let called = route.and_then(|route| {
                    called.get(&(route.plugin_id.clone(), route.machine.clone()))
                });
                called.map_or_else(|| printable(name), |called| printable(called))
            })
            .collect()
    }

    /// Remove what an earlier move left behind. The lock has to be held.
    async fn clean_up(&self, broker: &mut Broker) {
        let Some(left) = broker.left.clone() else {
            return;
        };
        match self.at(&left).remove().await {
            Ok(note) => {
                if let Some(note) = note {
                    eprintln!("{note}");
                }
                broker.left = None;
                if let Err(error) = self.store.save(broker) {
                    eprintln!("{error}");
                }
            }
            Err(error) => eprintln!(
                "What is left of your broker on {} could not be deleted: {error}. `bcode broker up` \
                 tries again.",
                left.shown()
            ),
        }
    }

    /// The same, and let the user forget what cannot be reached any more.
    async fn tidy(&self, forget: bool) -> Result<(), String> {
        if self.broker()?.left.is_none() {
            return Ok(());
        }
        let locked = self.lock().await?;
        let mut broker = self.broker()?;
        self.clean_up(&mut broker).await;
        drop(locked);
        let Some(left) = broker.left.clone() else {
            return Ok(());
        };
        if !forget && !may_forget(&left) {
            return Ok(());
        }
        let _locked = self.lock().await?;
        let mut broker = self.unchanged(&broker)?;
        broker.left = None;
        self.store.save(&broker)
    }

    async fn move_to(&self, to: &str, choice: Option<String>, yes: bool) -> Result<(), String> {
        self.tidy(false).await?;
        let before = self.broker()?;
        let is_there = || format!("your broker runs on {}", before.placed.shown());
        if is_called(&before.placed, to) && choice.is_none() {
            return Err(is_there());
        }
        if let Some(left) = &before.left {
            return Err(format!(
                "nothing was moved. If {} is gone for good, `bcode broker up --forget` forgets what \
                 is left there",
                left.shown()
            ));
        }
        let Found { placed, plan } = place::find(&self.plugins, to, choice.as_deref()).await?;
        let way = (self.own).way(plan.as_ref().map(|(plan, _)| plan), Some(&before))?;
        if placed == before.placed {
            return Err(is_there());
        }
        if placed == Placed::Here || way.port.is_some() {
            Manager::here()?;
        }
        // Everything that it needs is asked first, also whether the present one answers.
        let access = (self.machines().await).map_err(|error| before.placed.or_forget(&error))?;
        let routes = self.store.routes()?;
        let shown = self.shown(&access, &routes).await;
        let is_new_way = way.origin != before.origin;
        eprintln!(
            "Your broker moves from {} to {}.",
            before.placed.shown(),
            placed.shown()
        );
        if let Some((plan, secrets)) = &plan {
            eprintln!("{} {secrets}", cost(plan.cost.as_ref()));
        }
        if !access.is_empty() {
            if is_new_way {
                eprintln!(
                    "Its address changes, so these machines cannot use it until you repeat `bcode \
                     machine setup NAME` for each: {}",
                    names(&shown)
                );
            } else {
                eprintln!("Your machines go on with it as they are.");
            }
        }
        agree("Move it?", yes)?;
        let next = Broker::new(placed, way.origin, way.port, way.listen);
        let next = self.move_agreed(&before, next).await?;
        eprintln!("Your broker runs on {}.", next.placed.shown());
        let missing: Vec<_> = before.signed_in.difference(&next.signed_in).collect();
        if !missing.is_empty() {
            eprintln!(
                "Sign in again there with `bcode broker sign-in NAME`: {}",
                names(missing)
            );
        }
        if is_new_way && !access.is_empty() {
            eprintln!(
                "Now set these up again, with `bcode machine setup NAME`: {}",
                names(&shown)
            );
        }
        self.tell_asleep(&next, &routes).await;
        Ok(())
    }

    /// Move the broker to where `next` is. Nobody else changes it, except while the user signs in.
    async fn move_agreed(&self, before: &Broker, mut next: Broker) -> Result<Broker, String> {
        let locked = self.lock().await?;
        let mut before = self.unchanged(before)?;
        self.is_free(&next.placed).await?;
        let is_new_way = next.origin != before.origin;
        let owner = if is_new_way {
            let file = self.store.next_owner_file();
            absent(std::fs::remove_file(&file)).map_err(|error| error.to_string())?;
            Device::create(&file, &next.origin, OWNER)?
        } else {
            self.store.owner()?
        };
        let (wanted, known) = self.wanted(&next.origin, &next.listen, &owner).await?;
        next.offers = known;
        // If this ends here, `up` and `down` know what to delete.
        before.left = Some(next.placed.clone());
        self.store.save(&before)?;
        let ready = async {
            self.prepare(&next, &wanted, &owner).await?;
            let keys = self.at(&before.placed).state().await?.keys;
            self.can_keep(&next, &keys).await
        };
        if let Err(error) = ready.await {
            eprintln!(
                "The move failed, so your broker stays on {}.",
                before.placed.shown()
            );
            self.clean_up(&mut before).await;
            return Err(error);
        }
        drop(locked);
        self.sign_in_again(&before, &next).await;
        let locked = self.lock().await?;
        let mut before = self.unchanged(&before)?;
        if let Err(error) = self.switch(&before, &next, &wanted, &owner).await {
            eprintln!(
                "The move failed, so your broker stays on {}.",
                before.placed.shown()
            );
            let again = self.at(&before.placed).start().await;
            let again = again.and_then(|()| keeper::ensure(&self.store, &before));
            let again = match again {
                Ok(_) => self.wait(&before, &self.store.owner()?).await,
                Err(error) => Err(error),
            };
            if let Err(again) = again {
                eprintln!("It could not be started again: {again}. Try `bcode broker up`.");
            }
            self.clean_up(&mut before).await;
            return Err(error);
        }
        if is_new_way {
            std::fs::rename(self.store.next_owner_file(), self.store.owner_file())
                .map_err(|error| error.to_string())?;
        }
        next.left = Some(before.placed.clone());
        self.store.save(&next)?;
        keeper::ensure(&self.store, &next)?;
        // The old one is deleted only once this computer reaches the new one as machines will.
        self.wait(&next, &self.store.owner()?).await?;
        self.note_sign_ins(&mut next).await?;
        // The old one may have handed over a machine whose access was to be ended meanwhile.
        self.settle(&locked).await;
        self.clean_up(&mut next).await;
        Ok(next)
    }

    /// Whether the next broker will take over these keys, as far as that is known before.
    async fn can_keep(&self, next: &Broker, keys: &KeyNames) -> Result<(), String> {
        let unknown = without_offer(keys, &next.offers);
        if !unknown.is_empty() {
            return Err(format!(
                "no plugin that is enabled takes keys for these now: {}. Enable the plugin again, or \
                 delete the keys with `bcode broker sign-out NAME`",
                names(unknown)
            ));
        }
        self.at(&next.placed).can_keep(keys).await
    }

    /// Have everything ready in the next place that somebody needs to sign in there.
    async fn prepare(&self, next: &Broker, wanted: &Wanted, owner: &Device) -> Result<(), String> {
        eprintln!("Preparing {}…", next.placed.shown());
        let new = self.at(&next.placed);
        new.prepare(wanted).await?;
        if matches!(next.placed, Placed::Service { .. }) {
            self.wait(next, owner).await?;
            new.give_extra(wanted).await?;
        }
        Ok(())
    }

    /// Renewing one sign-in in two places ends it, so it is not copied.
    async fn sign_in_again(&self, before: &Broker, next: &Broker) {
        for name in &before.signed_in {
            let known = next.offers.get(name);
            if let Some(known) = known.filter(|known| known.given == Given::SignIn)
                && is_there()
            {
                eprintln!("Sign in to {} for the new place.", known.title);
                if let Err(error) = sign_in(&self.at(&next.placed), name, known).await {
                    eprintln!("{error}.");
                }
            }
        }
    }

    /// Say which machines cannot get to a broker without a public address.
    async fn tell_asleep(&self, next: &Broker, routes: &Routes) {
        let asleep: BTreeSet<_> = (routes.iter())
            .filter(|(_, route)| next.port.is_some() && route.sleeps)
            .map(|(name, _)| name.clone())
            .collect();
        if !asleep.is_empty() {
            eprintln!(
                "These sleep when nobody uses them, and cannot get to a broker without a public \
                 address: {}",
                names(self.shown(&asleep, routes).await)
            );
        }
    }

    /// Have the next broker do the work of the one before.
    async fn switch(
        &self,
        before: &Broker,
        next: &Broker,
        wanted: &Wanted,
        owner: &Device,
    ) -> Result<(), String> {
        let (old, new) = (self.at(&before.placed), self.at(&next.placed));
        // One may have been added while the user signed in.
        let had = old.state().await?.keys;
        self.can_keep(next, &had).await?;
        // From here on, machines wait.
        keeper::end(&self.store)?;
        old.stop().await?;
        old.hand_over(&new).await?;
        match new.apply(wanted, Agreed::NEW).await? {
            Applied::Done(Some(note)) => eprintln!("Note: {note}."),
            Applied::Done(None) => {}
            Applied::Missing | Applied::CostChanged => {
                return Err("your settings for it changed meanwhile; try again".to_owned());
            }
        }
        // The keeper goes by the record, which has the present broker until this one works. So the
        // next one is brought here without it, and has to answer as it will for machines.
        let brought = keeper::bring(&self.store, next).await?;
        let works = async {
            self.wait(next, owner).await?;
            // The old one is deleted next, and nobody else has them.
            arrived(START_LIMIT, &had, || new.state())
                .await
                .map_err(|error| format!("{}: {error}", next.placed.shown()))
        }
        .await;
        if let Some(brought) = brought {
            brought.end().await;
        }
        works
    }

    async fn down(&self, yes: bool, forget: bool) -> Result<(), String> {
        self.tidy(forget).await?;
        let broker = self.broker()?;
        if let Some(left) = &broker.left {
            return Err(format!(
                "nothing else was deleted. If {} is gone for good, add `--forget`",
                left.shown()
            ));
        }
        let routes = self.store.routes()?;
        match self.machines().await {
            Ok(access) if access.is_empty() => {}
            Ok(access) => eprintln!(
                "These machines lose the sign-ins that they have through it: {}",
                names(self.shown(&access, &routes).await)
            ),
            Err(error) => eprintln!(
                "The broker does not tell which machines use it now ({error}). All of them lose the \
                 sign-ins that they have through it."
            ),
        }
        if !broker.signed_in.is_empty() {
            let titles = broker.signed_in.iter().map(|name| {
                let known = broker.offers.get(name);
                known.map_or(name, |known| &known.title)
            });
            eprintln!(
                "What it is signed in to stays valid at the services themselves until you end it \
                 there: {}",
                names(titles)
            );
        }
        agree(
            &format!(
                "End your broker on {} and delete it with its keys and sign-ins?",
                broker.placed.shown()
            ),
            yes,
        )?;
        let mut locked = self.lock().await?;
        self.unchanged(&broker)?;
        match self.at(&broker.placed).remove().await {
            Ok(Some(note)) => eprintln!("{note}"),
            Ok(None) => {}
            Err(error) => {
                eprintln!("It could not be deleted: {error}.");
                drop(locked);
                if !forget && !may_forget(&broker.placed) {
                    return Err(format!(
                        "your broker is kept. If {} is gone for good, `bcode broker down --forget` \
                         forgets it",
                        broker.placed.shown()
                    ));
                }
                locked = self.lock().await?;
                self.unchanged(&broker)?;
            }
        }
        keeper::end(&self.store)?;
        if broker.port.is_some() {
            keeper::detach(&self.plugins, &routes).await;
        }
        self.store.forget()?;
        drop(locked);
        eprintln!(
            "Your broker is gone. `bcode machine setup NAME` gives a machine its sign-ins in \
             another way."
        );
        Ok(())
    }

    async fn places(&self) -> Result<(), String> {
        println!("here\tThis computer. It costs nothing, and works while this computer is on.");
        for plugin_id in self.plugins.serving(places_api::INTERFACE_ID_STR) {
            let info = self
                .plugins
                .call::<places_api::client::DescribeEndpoint>(plugin_id, &())
                .await;
            match info {
                Ok(info) => {
                    let state = info
                        .problem
                        .as_deref()
                        .map_or_else(String::new, |why| format!(" Not ready: {}", printable(why)));
                    println!(
                        "{}\t{}. {} {}{state}",
                        printable(&info.place_id),
                        printable(&info.display_name),
                        printable(&info.stays_up),
                        printable(&info.secrets),
                    );
                    if !info.choices.is_empty() {
                        println!("\tWith `--choice`: {}", names(info.choices));
                    }
                }
                Err(error) => eprintln!("{plugin_id}: {}", printable(&error.message)),
            }
        }
        for plugin_id in self.plugins.serving(contract::INTERFACE_ID_STR) {
            let info = self
                .plugins
                .call::<machines_api::DescribeEndpoint>(plugin_id, &());
            let Ok(info) = info.await else { continue };
            if info.disposable
                || info.problem.is_some()
                || self.plugins.serves(plugin_id, sleep::INTERFACE_ID_STR)
            {
                continue;
            }
            let list = self
                .plugins
                .call::<machines_api::ListMachinesEndpoint>(plugin_id, &());
            let Ok(Ok(list)) = tokio::time::timeout(ANSWER_LIMIT, list).await else {
                eprintln!("{} does not tell its machines now.", info.display_name);
                continue;
            };
            for machine in list.machines {
                if machine.stops_at.is_none() {
                    println!(
                        "{}/{}\tYour machine, for as long as it is on.",
                        printable(&info.provider_id),
                        printable(&machine.name)
                    );
                }
            }
        }
        Ok(())
    }

    async fn status(&self, json: bool) -> Result<(), String> {
        let Some(broker) = self.store.broker()? else {
            if json {
                println!("null");
            } else {
                println!("You have no broker. `bcode broker up` sets one up.");
            }
            return Ok(());
        };
        if let Ok(locked) = self.store.lock(Duration::ZERO).await {
            self.settle(&locked).await;
        }
        let place = self.at(&broker.placed);
        let state = tokio::time::timeout(ANSWER_LIMIT, place.state()).await;
        let state = state.unwrap_or_else(|_| Err("it does not answer".to_owned()));
        let access = self.machines().await;
        let routes = self.store.routes()?;
        let links = keeper::links(&self.store);
        // One whose access is still to be ended is told, whatever the broker says.
        let known = access.as_ref().map_or_else(
            |_| routes.keys().cloned().collect(),
            |access| {
                let due = |(name, route): (&String, &Route)| {
                    (route.access != Access::Given).then(|| name.clone())
                };
                access
                    .iter()
                    .cloned()
                    .chain(routes.iter().filter_map(due))
                    .collect()
            },
        );
        let held = state
            .as_ref()
            .map_or_else(|_| BTreeMap::new(), |told| told.keys.clone());
        let look = Look {
            keys: self.key_looks(&held).await,
            place: broker.placed.shown(),
            address: &broker.origin,
            answers: access.is_ok(),
            problem: match (&state, &access) {
                (Err(error), _) => Some(error.clone()),
                (Ok(told), Err(error)) => {
                    Some(told.detail.clone().unwrap_or_else(|| error.clone()))
                }
                _ => None,
            },
            version: state.as_ref().ok().and_then(|told| told.version.clone()),
            signed_in: state.map_or_else(|_| broker.signed_in.clone(), |told: Told| told.signed_in),
            can_have: broker.offers.keys().cloned().collect(),
            machines: self
                .machine_looks(&known, &routes, &broker, links.as_ref())
                .await,
            link: links
                .as_ref()
                .and_then(|links| links.get(TO_BROKER))
                .cloned(),
            left_on: broker.left.as_ref().map(Placed::shown),
        };
        if json {
            let text = serde_json::to_string_pretty(&look).map_err(|error| error.to_string())?;
            println!("{text}");
        } else {
            print!("{}", look.text(&broker));
        }
        Ok(())
    }

    async fn machine_looks(
        &self,
        access: &BTreeSet<String>,
        routes: &Routes,
        broker: &Broker,
        links: Option<&keeper::Links>,
    ) -> Vec<MachineLook> {
        let shown = self.shown(access, routes).await;
        let looks = access.iter().zip(shown).map(|(name, shown)| {
            let route = routes.get(name);
            let is_there = matches!((&broker.placed, route), (Placed::Machine { plugin_id, id, .. }, Some(route))
                if *plugin_id == route.plugin_id && *id == route.machine);
            let link = links.and_then(|links| links.get(name));
            let problem = if route.is_some_and(|route| route.access != Access::Given) {
                Some(
                    "its access is still to be ended, which happens once the broker answers"
                        .to_owned(),
                )
            } else if broker.port.is_none() || is_there {
                None
            } else if route.is_some_and(|route| route.sleeps) {
                Some("it sleeps, so it needs a broker with a public address".to_owned())
            } else {
                match link {
                    Some(link) if link.is_up => None,
                    Some(link) => Some(link.detail.clone().unwrap_or_default()),
                    None if route.is_none() => {
                        Some("nothing here takes it to the broker".to_owned())
                    }
                    None if links.is_none() => Some(
                        "the service that connects it does not run; `bcode broker up` starts it"
                            .to_owned(),
                    ),
                    None => Some("it is not connected yet".to_owned()),
                }
            };
            MachineLook {
                name: shown,
                access: name.clone(),
                problem,
            }
        });
        looks.collect()
    }
}

/// The names of keys, by service.
type KeyNames = BTreeMap<String, Vec<String>>;

/// How a key is, for the user.
fn key_state(key: &KeyLook) -> String {
    let until = key.cooldown_until_unix.and_then(|until| {
        let until = chrono::DateTime::from_timestamp(i64::try_from(until).ok()?, 0)?;
        Some(until.format("%F %H:%M UTC").to_string())
    });
    // One that may still work, although it was refused.
    let but =
        (key.reason.as_deref()).map_or_else(String::new, |why| format!("; {}", printable(why)));
    match (&*key.state, until) {
        ("used", _) => format!("is used now{but}"),
        ("ready", _) => format!("is next when those before it are used up{but}"),
        ("off", _) => "is not used, as switching is off".to_owned(),
        ("rests", Some(until)) => format!(
            "rests until {until}: {}",
            printable(key.reason.as_deref().unwrap_or("used up"))
        ),
        _ => "is there; the broker does not tell more now".to_owned(),
    }
}

/// The services with keys that a broker with these offers would not take.
fn without_offer<'a>(keys: &'a KeyNames, offers: &BTreeMap<String, Known>) -> Vec<&'a String> {
    let is_taken =
        |service: &String| (offers.get(service)).is_some_and(|known| known.given == Given::Key);
    keys.keys().filter(|service| !is_taken(service)).collect()
}

/// Wait until a broker has these keys. One that ran before they were handed over only takes them as it
/// starts again, and may not answer meanwhile.
async fn arrived<Asked>(
    limit: Duration,
    keys: &KeyNames,
    state: impl Fn() -> Asked + Send + Sync,
) -> Result<(), String>
where
    Asked: Future<Output = Result<Told, String>> + Send,
{
    let begun = tokio::time::Instant::now();
    loop {
        let why = match state().await {
            Ok(told) if !told.running => "it does not run".to_owned(),
            Ok(told) => {
                let lacks = told.lacks(keys);
                if lacks.is_empty() {
                    return Ok(());
                }
                format!("it did not take over these keys: {}", names(lacks))
            }
            Err(error) => error,
        };
        if begun.elapsed() > limit {
            return Err(why);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// What `status` tells.
#[derive(Serialize)]
struct Look<'a> {
    place: String,
    address: &'a str,
    answers: bool,
    problem: Option<String>,
    version: Option<String>,
    signed_in: BTreeSet<String>,
    can_have: BTreeSet<String>,
    /// The keys by name, the preferred one first. Never any part of one.
    keys: BTreeMap<String, Vec<KeyLook>>,
    machines: Vec<MachineLook>,
    /// How this computer gets to it, when it has no public address.
    link: Option<keeper::LinkState>,
    left_on: Option<String>,
}

#[derive(Serialize)]
struct MachineLook {
    name: String,
    /// What it is called at the broker.
    access: String,
    /// Why it cannot use the broker now.
    problem: Option<String>,
}

impl Look<'_> {
    fn text(&self, broker: &Broker) -> String {
        use std::fmt::Write as _;
        let mut text = format!("Your broker runs on {}.\n", self.place);
        let mut line = |name: &str, value: &str| {
            let _ = writeln!(text, "  {name:<11}{value}");
        };
        let own = env!("CARGO_PKG_VERSION");
        let version = self.version.as_ref().map(|version| {
            if version == own {
                format!(", Bcode {}", printable(version))
            } else {
                format!(
                    ", Bcode {}; this is {own}, so use `bcode broker update`",
                    printable(version)
                )
            }
        });
        let state = if self.answers {
            "works"
        } else {
            "does not answer"
        };
        line("State", &format!("{state}{}", version.unwrap_or_default()));
        if let Some(problem) = &self.problem {
            line("Problem", &printable(problem));
        }
        if let Some(why) = self.link.as_ref().filter(|link| !link.is_up) {
            line(
                "Reached",
                &format!("not now: {}", why.detail.as_deref().unwrap_or_default()),
            );
        }
        let through = if broker.port.is_some() {
            " (on each of your machines, through this computer)"
        } else {
            ""
        };
        line("Address", &format!("{}{through}", self.address));
        let titles = |chosen: &BTreeSet<String>| {
            names(chosen.iter().map(|name| {
                let known = broker.offers.get(name);
                let known = known.filter(|known| known.title != *name);
                known.map_or_else(|| name.clone(), |known| format!("{} ({name})", known.title))
            }))
        };
        if self.signed_in.is_empty() {
            line("Signed in", "nowhere; `bcode broker sign-in` changes that");
        } else {
            line("Signed in", &titles(&self.signed_in));
        }
        // One key that is simply used needs no words.
        let telling = self
            .keys
            .iter()
            .filter(|(_, keys)| keys.len() > 1 || keys.iter().any(|key| key.reason.is_some()));
        for (service, keys) in telling {
            for key in keys {
                let name = format!("{service}/{}", printable(&key.name));
                line("Key", &format!("{name}: {}", key_state(key)));
            }
        }
        if self.machines.is_empty() {
            line(
                "Machines",
                "none yet; `bcode machine setup NAME` lets one use it",
            );
        }
        for (index, machine) in self.machines.iter().enumerate() {
            let state = machine.problem.as_deref().unwrap_or("can use it");
            let name = if index == 0 { "Machines" } else { "" };
            line(name, &format!("{}: {}", machine.name, printable(state)));
        }
        if broker.port.is_some() {
            line(
                "Sleep",
                "while this computer sleeps, machines wait for the broker and go on afterwards; \
                 what was in progress is repeated by the tools or fails",
            );
        }
        if let Some(left) = &self.left_on {
            line(
                "Left over",
                &format!("something is still on {left}; `bcode broker up` deletes it"),
            );
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_is_named_as_the_user_knows_it() {
        let machine = Placed::Machine {
            plugin_id: "plugin".to_owned(),
            provider: "ssh".to_owned(),
            id: "ssh-web".to_owned(),
            name: "web".to_owned(),
        };
        assert!(is_called(&Placed::Here, "here"));
        assert!(is_called(&machine, "web") && is_called(&machine, "ssh/web"));
        assert!(!is_called(&machine, "boat/web") && !is_called(&machine, "here"));
    }

    #[test]
    fn a_cost_that_is_not_known_is_not_made_up() {
        assert_eq!(cost(None), "What it costs is not known.");
        let known = PlaceCost {
            month: Some(3.5),
            currency: Some("USD".to_owned()),
            about: Some("Without traffic.".to_owned()),
        };
        assert_eq!(
            cost(Some(&known)),
            "It costs up to 3.50 USD a month. Without traffic."
        );
    }

    #[tokio::test]
    async fn a_move_waits_for_the_keys() {
        let keys = BTreeMap::from([(
            "ai".to_owned(),
            vec!["default".to_owned(), "work".to_owned()],
        )]);
        let told = |running, keys: &KeyNames| {
            Ok(Told {
                running,
                keys: keys.clone(),
                ..Told::default()
            })
        };
        // It runs without them, starts again, cannot be asked, and then has them.
        let answers = std::sync::Mutex::new(vec![
            told(true, &keys),
            Err("it does not answer".to_owned()),
            told(false, &keys),
            told(true, &BTreeMap::new()),
        ]);
        let next = || std::future::ready(answers.lock().expect("answers").pop().expect("answer"));
        let limit = Duration::from_mins(1);
        assert_eq!(arrived(limit, &keys, next).await, Ok(()));
        let never = || std::future::ready(told(true, &BTreeMap::new()));
        let error = (arrived(Duration::ZERO, &keys, never).await).expect_err("missing");
        assert!(error.contains("ai/work"), "{error}");
    }

    #[test]
    fn keys_that_nobody_takes_now_are_known_before_a_move() {
        let known = |given| Known {
            title: String::new(),
            used_by: String::new(),
            given,
            note: None,
            order: 0,
        };
        let key = |name: &str| (name.to_owned(), vec!["default".to_owned()]);
        let keys = BTreeMap::from(["ai", "gone", "own"].map(key));
        let offers = BTreeMap::from([
            ("ai".to_owned(), known(Given::Key)),
            ("own".to_owned(), known(Given::Settings)),
        ]);
        assert_eq!(without_offer(&keys, &offers), ["gone", "own"]);
    }

    #[test]
    fn why_a_key_rests_and_until_when_is_told() {
        let mut key = KeyLook {
            name: "work".to_owned(),
            state: "rests".to_owned(),
            reason: Some("out of\u{1b} credit".to_owned()),
            cooldown_until_unix: Some(1_798_761_600),
        };
        assert_eq!(
            key_state(&key),
            "rests until 2027-01-01 00:00 UTC: out of  credit"
        );
        key.state = "used".to_owned();
        assert_eq!(key_state(&key), "is used now; out of  credit");
        // A newer broker may know more states.
        key.state = "another".to_owned();
        assert!(key_state(&key).contains("does not tell"));
    }

    #[test]
    fn keys_are_named_on_the_command_line() {
        let parse = |words: &[&str]| {
            let words = std::iter::once(&"broker").chain(words);
            Cli::try_parse_from(words).map(|cli| cli.command)
        };
        let order = parse(&["keys", "anthropic", "--order", "work,default"]);
        assert!(matches!(order, Ok(Operation::Keys { order, .. }) if order == ["work", "default"]));
        assert!(parse(&["sign-in", "anthropic", "--as", "work", "--key-stdin"]).is_ok());
        assert!(parse(&["sign-in", "--as", "work"]).is_err());
        assert!(parse(&["keys", "--order", "work"]).is_err());
        // By this a move tells whether a Bcode knows several keys.
        let asked = parse(&["at", "order", "--help"]).expect_err("help");
        assert_eq!(asked.kind(), clap::error::ErrorKind::DisplayHelp);
    }
}
