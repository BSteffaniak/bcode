#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! What every provider of remote machines has to do, as one check for all of them.
//!
//! A provider plugin calls [`check`] in a test of its own, with a stand-in for its service. The
//! check goes through what the plugin declares: what it says it can do has to work, and what it says
//! it cannot do has to be refused with a reason.

use bcode_machine_models::{
    Ability, ActionRequest, EntryRequest, LimitAnswer, LimitFound, LimitRequest, LogRequest,
    Machine, MachineChoice, MachineCommandRequest, MachineCreateRequest, MachineExtendRequest,
    MachineProviderInfo, MachineRequest, MachineState, NoticeRequest, Offered, Offers,
    RenameRequest, SignInRequest, SizedStart, SizesRequest, SnapshotCreateRequest, SnapshotRequest,
    SnapshotSaveRequest, StartRequest, account, actions, allowances, attempts, care, contract,
    credential, entries, identity, kind, looks, notices, offers, projects, reclaim, resize, room,
    sign_in, sign_in_page, sizes, sleep, snapshots, spending_limit, starting,
};
use bmux_plugin_sdk::author::Error;
use std::{collections::BTreeSet, fmt::Debug, sync::Arc};

mod placing;

pub use placing::{Lost, check_lost};

/// A provider with the interfaces it serves.
#[derive(Clone)]
pub struct Provider {
    machines: contract::v1::Client,
    offers: Option<offers::v1::Client>,
    account: Option<account::v1::Client>,
    care: Option<care::v1::Client>,
    snapshots: Option<snapshots::v1::Client>,
    actions: Option<actions::v1::Client>,
    allowances: Option<allowances::v1::Client>,
    sign_in: Option<sign_in::v1::Client>,
    kind: Option<kind::v1::Client>,
    sleep: Option<sleep::v1::Client>,
    sizes: Option<sizes::v1::Client>,
    room: Option<room::v1::Client>,
    attempts: Option<attempts::v1::Client>,
    notices: Option<notices::v1::Client>,
    looks: Option<looks::v1::Client>,
    identity: Option<identity::v1::Client>,
    spending_limit: Option<spending_limit::v1::Client>,
    sign_in_page: Option<sign_in_page::v1::Client>,
    projects: Option<projects::v1::Client>,
    reclaim: Option<reclaim::v1::Client>,
    start: Option<starting::v1::Client>,
    resize: Option<resize::v1::Client>,
    manifest: String,
}

impl Provider {
    /// A plugin with its `bcode-plugin.toml`, which names the interfaces.
    #[must_use]
    pub fn new<P: contract::v1::MachineProvider>(plugin: &Arc<P>, manifest: &str) -> Self {
        Self {
            machines: contract::v1::Client::direct(plugin.clone()),
            offers: None,
            account: None,
            care: None,
            snapshots: None,
            actions: None,
            allowances: None,
            sign_in: None,
            kind: None,
            sleep: None,
            sizes: None,
            room: None,
            attempts: None,
            notices: None,
            looks: None,
            identity: None,
            spending_limit: None,
            sign_in_page: None,
            projects: None,
            reclaim: None,
            start: None,
            resize: None,
            manifest: manifest.to_owned(),
        }
    }

    /// It declares what it can do.
    #[must_use]
    pub fn with_offers<P: offers::v1::MachineOffers>(mut self, plugin: &Arc<P>) -> Self {
        self.offers = Some(offers::v1::Client::direct(plugin.clone()));
        self
    }

    /// It has an account.
    #[must_use]
    pub fn with_account<P: account::v1::MachineAccount>(mut self, plugin: &Arc<P>) -> Self {
        self.account = Some(account::v1::Client::direct(plugin.clone()));
        self
    }

    /// It can do more with one machine.
    #[must_use]
    pub fn with_care<P: care::v1::MachineCare>(mut self, plugin: &Arc<P>) -> Self {
        self.care = Some(care::v1::Client::direct(plugin.clone()));
        self
    }

    /// It keeps snapshots.
    #[must_use]
    pub fn with_snapshots<P: snapshots::v1::MachineSnapshots>(mut self, plugin: &Arc<P>) -> Self {
        self.snapshots = Some(snapshots::v1::Client::direct(plugin.clone()));
        self
    }

    /// It has actions of its own.
    #[must_use]
    pub fn with_actions<P: actions::v1::MachineActions>(mut self, plugin: &Arc<P>) -> Self {
        self.actions = Some(actions::v1::Client::direct(plugin.clone()));
        self
    }

    /// It tells what is left to use.
    #[must_use]
    pub fn with_allowances<P>(mut self, plugin: &Arc<P>) -> Self
    where
        P: allowances::v1::MachineAllowances,
    {
        self.allowances = Some(allowances::v1::Client::direct(plugin.clone()));
        self
    }

    /// It tells whether only a sign-in is missing.
    #[must_use]
    pub fn with_sign_in<P: sign_in::v1::MachineSignIn>(mut self, plugin: &Arc<P>) -> Self {
        self.sign_in = Some(sign_in::v1::Client::direct(plugin.clone()));
        self
    }

    /// It tells what kind of place its machines are.
    #[must_use]
    pub fn with_kind<P: kind::v1::MachineKind>(mut self, plugin: &Arc<P>) -> Self {
        self.kind = Some(kind::v1::Client::direct(plugin.clone()));
        self
    }

    /// Its machines sleep.
    #[must_use]
    pub fn with_sleep<P: sleep::v1::MachineSleep>(mut self, plugin: &Arc<P>) -> Self {
        self.sleep = Some(sleep::v1::Client::direct(plugin.clone()));
        self
    }

    /// It tells what its sizes have and cost.
    #[must_use]
    pub fn with_sizes<P: sizes::v1::MachineSizes>(mut self, plugin: &Arc<P>) -> Self {
        self.sizes = Some(sizes::v1::Client::direct(plugin.clone()));
        self
    }

    /// It tells whether another machine can run.
    #[must_use]
    pub fn with_room<P: room::v1::MachineRoom>(mut self, plugin: &Arc<P>) -> Self {
        self.room = Some(room::v1::Client::direct(plugin.clone()));
        self
    }

    /// It creates a machine at most once.
    #[must_use]
    pub fn with_attempts<P: attempts::v1::MachineAttempts>(mut self, plugin: &Arc<P>) -> Self {
        self.attempts = Some(attempts::v1::Client::direct(plugin.clone()));
        self
    }

    /// It has something to say before a machine is made.
    #[must_use]
    pub fn with_notices<P: notices::v1::MachineNotices>(mut self, plugin: &Arc<P>) -> Self {
        self.notices = Some(notices::v1::Client::direct(plugin.clone()));
        self
    }

    /// Its service puts projects on machines.
    #[must_use]
    pub fn with_projects<P: projects::v1::MachineProjects>(mut self, plugin: &Arc<P>) -> Self {
        self.projects = Some(projects::v1::Client::direct(plugin.clone()));
        self
    }

    /// It tells which page its sign-in opens.
    #[must_use]
    pub fn with_sign_in_page<P>(mut self, plugin: &Arc<P>) -> Self
    where
        P: sign_in_page::v1::MachineSignInPage,
    {
        self.sign_in_page = Some(sign_in_page::v1::Client::direct(plugin.clone()));
        self
    }

    /// Its service can stop what would cost money.
    #[must_use]
    pub fn with_spending_limit<P>(mut self, plugin: &Arc<P>) -> Self
    where
        P: spending_limit::v1::MachineSpendingLimit,
    {
        self.spending_limit = Some(spending_limit::v1::Client::direct(plugin.clone()));
        self
    }

    /// It tells which machines to leave alone.
    #[must_use]
    pub fn with_looks<P: looks::v1::MachineLooks>(mut self, plugin: &Arc<P>) -> Self {
        self.looks = Some(looks::v1::Client::direct(plugin.clone()));
        self
    }

    /// It tells which computers its machines are.
    #[must_use]
    pub fn with_identity<P: identity::v1::MachineIdentity>(mut self, plugin: &Arc<P>) -> Self {
        self.identity = Some(identity::v1::Client::direct(plugin.clone()));
        self
    }

    /// The user may have to know something before a start.
    #[must_use]
    pub fn with_start<P: starting::v1::MachineStart>(mut self, plugin: &Arc<P>) -> Self {
        self.start = Some(starting::v1::Client::direct(plugin.clone()));
        self
    }

    /// Its machines can get another size.
    #[must_use]
    pub fn with_resize<P: resize::v1::MachineResize>(mut self, plugin: &Arc<P>) -> Self {
        self.resize = Some(resize::v1::Client::direct(plugin.clone()));
        self
    }

    /// Its service takes back machines that do too little.
    #[must_use]
    pub fn with_reclaim<P: reclaim::v1::MachineReclaim>(mut self, plugin: &Arc<P>) -> Self {
        self.reclaim = Some(reclaim::v1::Client::direct(plugin.clone()));
        self
    }
}

/// What the stand-in for the service has.
#[derive(Clone, Copy, Debug)]
pub struct Given<'a> {
    /// Identifier of a machine that runs.
    pub running: &'a str,
    /// Identifier of one that is off, when there can be any.
    pub stopped: Option<&'a str>,
    /// Identifier as the provider writes them, of a machine that does not exist.
    pub gone: &'a str,
    /// Whether the provider cannot tell a machine that does not exist from one that it is not shown,
    /// such as one that was made with another key. It may then fail to delete either.
    pub may_be_hidden: bool,
    /// Address of a computer to add, for a provider of existing ones. One whose list is not Bcode's
    /// has to refuse it.
    pub address: Option<&'a str>,
}

/// Check a provider.
///
/// # Panics
///
/// Panics at the first thing that is not as the contract says.
pub async fn check(provider: &Provider, given: Given<'_>) {
    let info = provider.machines.describe().await.expect("described");
    assert!(info.provider_id.bytes().all(is_word_byte) && !info.provider_id.is_empty());
    is_line(&info.display_name);
    assert_eq!(info.problem, None, "the stand-in has to be ready");
    let told = match &provider.offers {
        Some(offers) => offers.declare().await.expect("declared"),
        None => Offers {
            abilities: [].into(),
            sizes: Vec::new(),
            places: Vec::new(),
            actions: Vec::new(),
        },
    };
    let offered = Offered {
        info: &info,
        offers: &told,
    };
    interfaces(provider, offered);
    declarations(&told);
    if let Some(client) = &provider.allowances {
        let left = client.allowance().await.expect("told what is left");
        is_line(&left.unit);
        assert!(left.left.is_finite());
    }
    if let Some(client) = &provider.sign_in {
        assert!(offered.can(Ability::SignIn), "nobody can sign in");
        let state = client.state().await.expect("told of the sign-in");
        assert!(!state.missing, "the stand-in has to be ready");
    }
    if let Some(client) = &provider.kind {
        kind_is_told(client, &info).await;
    }

    if let Some(client) = &provider.reclaim {
        let told = client.rule().await.expect("told when machines go");
        is_line(&told.rule);
        assert_ne!(told.after_seconds, Some(0));
    }
    start_works(provider, offered, given).await;
    sleep_works(provider).await;
    placing::sizes_are_told(provider, &told).await;
    placing::room_is_told(provider, &told).await;
    notices_are_lines(provider, given).await;
    a_limit_is_asked_about_once(provider).await;
    if let Some(client) = &provider.sign_in_page {
        let told = client.page().await.expect("told of the page");
        assert!(told.page.starts_with("https://"), "{}", told.page);
        is_line(&told.page);
        is_line(&told.about);
    }
    // First what needs the machine that runs, as the other stops it.
    care_works(provider, offered, given).await;
    first_interface(provider, offered, given).await;
    snapshots_work(provider, offered, given).await;
    placing::attempts_work(provider, offered, given).await;
    if let Some(actions) = &provider.actions {
        let unknown = ActionRequest {
            action: "no-such-action".to_owned(),
            id: Some(given.running.to_owned()),
            arguments: [].into(),
        };
        actions.act(unknown).await.expect_err("an unknown action");
        // Without what they need, they do nothing.
        for action in &told.actions {
            if action.of_machine || action.parameters.iter().any(|one| one.required) {
                let empty = ActionRequest {
                    action: action.id.clone(),
                    id: None,
                    arguments: [].into(),
                };
                actions.act(empty).await.expect_err("nothing was given");
            }
        }
    }
    // After the others, as a larger machine leaves less of an account for them.
    resize_works(provider, offered, given).await;
    // The last one, because it signs out.
    account_works(provider, offered).await;
}

/// Check a plugin that has several providers, each of which has a [`check`] of its own.
///
/// # Panics
///
/// Panics at the first thing that is not as the contract says.
pub async fn check_entries<P: entries::v1::MachineEntries>(plugin: &Arc<P>) {
    let client: entries::v1::Client = entries::v1::Client::direct(plugin.clone());
    let ask = |entry: &str, interface: &str| {
        let request = EntryRequest {
            entry: entry.to_owned(),
            interface_id: interface.to_owned(),
            operation: "no-such-operation".to_owned(),
            request: Vec::new(),
        };
        client.ask(request)
    };
    let list = client.entries().await.expect("told the entries").entries;
    let ids: BTreeSet<_> = list.iter().map(|entry| &entry.id).collect();
    assert_eq!(ids.len(), list.len(), "an entry is there twice");
    for entry in &list {
        let word = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
        assert!((1..=64).contains(&entry.id.len()) && entry.id.bytes().all(word));
        let serves = |id: &str| entry.interfaces.iter().any(|interface| interface == id);
        assert!(serves(contract::INTERFACE_ID_STR), "it is no provider");
        assert!(!serves(entries::INTERFACE_ID_STR), "entries have none");
        let odd = ask(&entry.id, contract::INTERFACE_ID_STR).await;
        odd.expect_err("nobody knows that operation");
        let odd = ask(&entry.id, "machine-nothing/v1").await;
        odd.expect_err("nobody serves that");
    }
    let odd = ask("no-such-entry", contract::INTERFACE_ID_STR).await;
    odd.expect_err("nobody is called that");
}

const fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

fn is_line(text: &str) {
    assert!(!text.trim().is_empty(), "an empty text");
    assert!(!text.contains(char::is_control), "not one line: {text:?}");
}

/// The manifest names what the plugin serves, and what it says it can do has an interface.
fn interfaces(provider: &Provider, offered: Offered<'_>) {
    let manifest: toml::Table = toml::from_str(&provider.manifest).expect("manifest");
    let services = manifest["services"].as_array().expect("services");
    let named: BTreeSet<_> = services
        .iter()
        .map(|service| service["interface_id"].as_str().expect("interface"))
        .filter(|interface| interface.starts_with("machine-"))
        // A contract of its own, which has nothing to do with being a provider.
        .filter(|interface| *interface != credential::INTERFACE_ID_STR)
        .collect();
    let served = [
        (contract::INTERFACE_ID_STR, true),
        (offers::INTERFACE_ID_STR, provider.offers.is_some()),
        (account::INTERFACE_ID_STR, provider.account.is_some()),
        (care::INTERFACE_ID_STR, provider.care.is_some()),
        (snapshots::INTERFACE_ID_STR, provider.snapshots.is_some()),
        (actions::INTERFACE_ID_STR, provider.actions.is_some()),
        (allowances::INTERFACE_ID_STR, provider.allowances.is_some()),
        (sleep::INTERFACE_ID_STR, provider.sleep.is_some()),
        (sizes::INTERFACE_ID_STR, provider.sizes.is_some()),
        (room::INTERFACE_ID_STR, provider.room.is_some()),
        (attempts::INTERFACE_ID_STR, provider.attempts.is_some()),
        (notices::INTERFACE_ID_STR, provider.notices.is_some()),
        (looks::INTERFACE_ID_STR, provider.looks.is_some()),
        (identity::INTERFACE_ID_STR, provider.identity.is_some()),
        (
            spending_limit::INTERFACE_ID_STR,
            provider.spending_limit.is_some(),
        ),
        (sign_in::INTERFACE_ID_STR, provider.sign_in.is_some()),
        (kind::INTERFACE_ID_STR, provider.kind.is_some()),
        (
            sign_in_page::INTERFACE_ID_STR,
            provider.sign_in_page.is_some(),
        ),
        (projects::INTERFACE_ID_STR, provider.projects.is_some()),
        (reclaim::INTERFACE_ID_STR, provider.reclaim.is_some()),
        (starting::INTERFACE_ID_STR, provider.start.is_some()),
        (resize::INTERFACE_ID_STR, provider.resize.is_some()),
    ];
    let served = served.into_iter().filter(|(_, serves)| *serves);
    assert_eq!(named, served.map(|(id, _)| id).collect::<BTreeSet<_>>());
    for ability in Ability::ALL {
        let has_interface = match ability {
            Ability::Create
            | Ability::Start
            | Ability::Stop
            | Ability::Extend
            | Ability::Copy
            | Ability::Add
            | Ability::Terminal => true,
            Ability::SetupDiskProbe => provider.offers.is_some(),
            Ability::Check | Ability::SignIn | Ability::SignOut => provider.account.is_some(),
            Ability::Rename | Ability::Recover | Ability::Usage | Ability::Logs | Ability::Kept => {
                provider.care.is_some()
            }
            Ability::Snapshots => provider.snapshots.is_some(),
        };
        assert!(
            has_interface || !offered.can(ability),
            "{} has no interface",
            ability.id()
        );
    }
    assert!(offered.offers.actions.is_empty() || provider.actions.is_some());
}

fn declarations(told: &Offers) {
    for (id, ability) in &told.abilities {
        let known = Ability::ALL.iter().find(|known| known.id() == id);
        let known = known.unwrap_or_else(|| panic!("nobody knows the ability {id}"));
        let harmless = ability.loses.is_none() || !known.only_tells();
        assert!(harmless, "{id} only tells something, so it loses nothing");
        let texts = [&ability.missing, &ability.limit, &ability.loses];
        texts.into_iter().flatten().for_each(|text| is_line(text));
        assert_ne!(ability.longest_seconds, Some(0));
    }
    choices(&told.sizes);
    choices(&told.places);
    let mut ids = BTreeSet::new();
    for action in &told.actions {
        assert!(ids.insert(&action.id), "{} is there twice", action.id);
        let word = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
        assert!(action.id.bytes().all(word) && !action.id.is_empty());
        is_line(&action.title);
        for parameter in &action.parameters {
            is_line(&parameter.title);
            assert!(parameter.id.bytes().all(is_word_byte) && !parameter.id.is_empty());
            choices(&parameter.options);
        }
    }
}

fn choices(choices: &[MachineChoice]) {
    let values: BTreeSet<_> = choices.iter().map(|choice| &choice.value).collect();
    assert_eq!(values.len(), choices.len(), "a choice is there twice");
    for value in values {
        is_line(value);
    }
}

/// What is offered has worked, and what is not has been refused.
fn as_told<T: Debug>(
    offered: Offered<'_>,
    ability: Ability,
    result: Result<T, Error>,
) -> Option<T> {
    match (offered.missing(ability), result) {
        (None, Ok(done)) => Some(done),
        (None, Err(error)) => panic!("{} failed: {error:?}", ability.id()),
        (Some(reason), Err(_)) => {
            is_line(&reason);
            None
        }
        (Some(_), Ok(done)) => panic!("{} is not offered, but did {done:?}", ability.id()),
    }
}

fn is_machine(machine: &Machine) {
    assert!((1..=128).contains(&machine.id.len()) && machine.id.bytes().all(is_word_byte));
    is_line(&machine.name);
}

fn request(id: &str) -> MachineRequest {
    MachineRequest { id: id.to_owned() }
}

/// A machine to create, for the usual time.
fn wanted(given: Given<'_>) -> MachineCreateRequest {
    MachineCreateRequest {
        name: "contract".to_owned(),
        copy_of: None,
        size: None,
        project: None,
        origin: None,
        address: given.address.map(str::to_owned),
        lifetime_seconds: 7200,
    }
}

async fn first_interface(provider: &Provider, offered: Offered<'_>, given: Given<'_>) {
    let client = &provider.machines;
    let list = client.list_machines().await.expect("listed");
    list.machines.iter().for_each(is_machine);
    assert!(list.machines.iter().any(|one| one.id == given.running));
    let running = client.get(request(given.running)).await.expect("found");
    assert_eq!(running.id, given.running);

    let error = client.get(request(given.gone)).await.expect_err("gone");
    assert_eq!(error.service_code(), Some("machine_not_found"));
    match client.delete(request(given.gone)).await {
        Ok(deleted) => assert_eq!(deleted.id, given.gone),
        Err(error) if given.may_be_hidden => {
            assert_eq!(error.service_code(), Some("machine_not_found"));
        }
        Err(error) => panic!("one that is gone is deleted: {error}"),
    }
    let reach = |id: &str, terminal| MachineCommandRequest {
        id: id.to_owned(),
        terminal,
    };
    let command = client.reach(reach(given.running, false)).await;
    is_line(&command.expect("reached").program);
    let command = client.reach(reach(given.running, true)).await;
    if let Some(command) = as_told(offered, Ability::Terminal, command) {
        is_line(&command.program);
    }
    client
        .reach(reach(given.gone, false))
        .await
        .expect_err("reached one that is gone");

    let limited = |id: &str| MachineExtendRequest {
        id: id.to_owned(),
        lifetime_seconds: 3600,
    };
    let extended = client.extend(limited(given.running)).await;
    as_told(offered, Ability::Extend, extended);
    let started = client.start(limited(given.stopped.unwrap_or(given.gone)));
    as_told(offered, Ability::Start, started.await);
    as_told(
        offered,
        Ability::Stop,
        client.stop(request(given.running)).await,
    );
    let mut copy = wanted(given);
    // A service may take each name only once.
    "contract-copy".clone_into(&mut copy.name);
    copy.copy_of = Some(given.running.to_owned());
    if offered.info.existing {
        let added = client.create(wanted(given)).await;
        if let Some(added) = as_told(offered, Ability::Add, added) {
            is_machine(&added);
            client.delete(request(&added.id)).await.expect("removed");
        } else {
            // Its list is somebody else's, so nothing is taken off it either.
            let deleted = client.delete(request(given.running)).await;
            deleted.expect_err("a computer was taken off a list that is not Bcode's");
            let left = client.get(request(given.running)).await;
            assert_eq!(left.expect("still there").id, given.running);
        }
        return;
    }
    as_told(offered, Ability::Copy, client.create(copy).await);
    if let Some(new) = as_told(offered, Ability::Create, client.create(wanted(given)).await) {
        is_machine(&new);
        let deleted = client.delete(request(&new.id)).await.expect("deleted");
        assert_eq!(deleted.id, new.id);
    }
}

async fn kind_is_told(client: &kind::v1::Client, info: &MachineProviderInfo) {
    let kind = client.kind().await.expect("told of the kind");
    assert!(
        !(kind.kept && info.disposable),
        "what is gone once it is off is not kept"
    );
    if let Some(concern) = &kind.against_credentials {
        is_line(&concern.why);
        if let Some(link) = &concern.link {
            let page = link.strip_prefix("https://");
            let page = page.unwrap_or_else(|| panic!("{link} does not begin with https://"));
            let plain = |byte: u8| byte.is_ascii_graphic();
            assert!(
                !page.is_empty() && page.bytes().all(plain),
                "no link: {link:?}"
            );
        }
    }
    let again = client.kind().await.expect("told again");
    assert_eq!(again, kind, "the kind of a place does not change by itself");
}

/// What is said before a machine is made, and why one is left alone.
async fn notices_are_lines(provider: &Provider, given: Given<'_>) {
    if let Some(client) = &provider.notices {
        let nothing = NoticeRequest {
            project: None,
            origin: None,
        };
        let told = client.before_create(nothing).await.expect("told");
        told.lines.iter().for_each(|line| is_line(line));
    }
    if let Some(client) = &provider.projects {
        let told = client.projects(request(given.running)).await;
        for project in told.expect("told of the projects").projects {
            is_line(&project.repository);
            is_line(&project.directory);
            assert!(project.directory.starts_with('/'), "{}", project.directory);
        }
    }
    if let Some(client) = &provider.looks {
        let answer = client.may_look(request(given.running)).await;
        let leave = answer.expect("told whether to look").leave;
        if let Some(why) = &leave {
            is_line(why);
        }
    }
}

/// The question about a limit at the service has all that a client shows, and an answer ends it.
async fn a_limit_is_asked_about_once(provider: &Provider) {
    let Some(client) = &provider.spending_limit else {
        return;
    };
    let request = |asked| LimitRequest {
        account: None,
        asked,
    };
    let state = client.state(request(false)).await;
    let state = state.expect("told of the limit");
    is_line(&state.told);
    if let Some(ask) = &state.ask {
        is_line(&ask.question);
        ask.about
            .iter()
            .chain(&ask.steps)
            .for_each(|it| is_line(it));
        let page = ask.page.as_deref();
        assert!(page.is_none_or(|page| page.starts_with("https://")));
        assert_eq!(
            page.is_some(),
            !ask.steps.is_empty(),
            "steps are for a page"
        );
        assert_eq!(page.is_some(), ask.page_about.is_some());
    }
    let answer = |word: &str| {
        client.answer(LimitAnswer {
            account: None,
            answer: word.to_owned(),
        })
    };
    answer("no-such-answer")
        .await
        .expect_err("an unknown answer");
    for word in ["later", "never"] {
        let result = answer(word).await.expect("answered");
        result.lines.iter().for_each(|line| is_line(line));
        let state = client.state(request(false)).await;
        let state = state.expect("told of the limit");
        assert!(state.ask.is_none(), "it asks again after {word}");
    }
    let check = client.check(request(false)).await.expect("looked");
    check.lines.iter().for_each(|line| is_line(line));
    check.question.iter().for_each(|line| is_line(line));
    assert_eq!(
        check.question.is_some(),
        check.found == LimitFound::Unknown,
        "the user is asked what the service does not tell, and only that"
    );
    if check.found != LimitFound::Set {
        assert!(!check.lines.is_empty(), "nothing says why it is not set");
        let state = client.state(request(true)).await.expect("told");
        assert!(state.ask.is_some(), "the user cannot come back to it");
    }
}

/// A start gives a machine or a question, and one that the user agreed to asks nothing.
async fn start_works(provider: &Provider, offered: Offered<'_>, given: Given<'_>) {
    let Some(client) = &provider.start else {
        return;
    };
    assert!(offered.can(Ability::Start), "nothing can be started");
    let wanted = |id: &str, agreed| StartRequest {
        id: id.to_owned(),
        lifetime_seconds: 3600,
        agreed,
    };
    let gone = client.start(wanted(given.gone, true)).await;
    gone.expect_err("started one that is gone");
    let Some(stopped) = given.stopped else {
        return;
    };
    let first = client.start(wanted(stopped, false)).await.expect("asked");
    assert_ne!(first.started.is_some(), first.ask.is_some(), "one of them");
    if let Some(ask) = &first.ask {
        is_line(ask);
        let machine = provider.machines.get(request(stopped)).await;
        assert_eq!(machine.expect("found").state, MachineState::Stopped);
    }
    let agreed = client.start(wanted(stopped, true)).await.expect("started");
    is_machine(&agreed.started.expect("nothing more to ask"));
    // Whatever comes next expects it to be off.
    provider
        .machines
        .stop(request(stopped))
        .await
        .expect("stopped");
}

/// A machine that is off gets each size that it is said to get, and nothing else does.
async fn resize_works(provider: &Provider, offered: Offered<'_>, given: Given<'_>) {
    let Some(client) = &provider.resize else {
        return;
    };
    assert!(offered.can(Ability::Start), "nothing can be started");
    let wanted = |id: &str, size: &str| SizedStart {
        id: id.to_owned(),
        size: size.to_owned(),
        lifetime_seconds: 3600,
        agreed: true,
    };
    let gone = client.sizes_for(request(given.gone)).await;
    gone.expect_err("told the sizes of one that is gone");
    for id in std::iter::once(given.running).chain(given.stopped) {
        let told = client.sizes_for(request(id)).await.expect("told the sizes");
        let sizes: BTreeSet<_> = told.sizes.iter().collect();
        assert_eq!(sizes.len(), told.sizes.len(), "a size is there twice");
        assert!(
            !told
                .sizes
                .iter()
                .any(|size| told.now.as_ref() == Some(size))
        );
        assert!(
            !told.sizes.is_empty() || told.why.is_some(),
            "nobody knows why"
        );
        let texts = told.now.iter().chain(&told.sizes).chain(&told.why);
        texts.for_each(|text| is_line(text));
        if let Some(sizes) = &provider.sizes {
            let known = sizes.sizes(SizesRequest::default()).await.expect("sizes");
            let is_known = |size: &String| known.sizes.iter().any(|one| one.value == *size);
            assert!(told.sizes.iter().all(is_known), "nobody knows its price");
        }
    }
    let Some(stopped) = given.stopped else {
        return;
    };
    let stop = provider.machines.stop(request(stopped)).await;
    stop.expect("stopped");
    let odd = client.start_sized(wanted(stopped, "--no-such-size")).await;
    odd.expect_err("started with a size that there is not");
    let told = client.sizes_for(request(stopped)).await.expect("told");
    let Some(size) = told.sizes.first() else {
        return;
    };
    let gone = client.start_sized(wanted(given.gone, size)).await;
    gone.expect_err("started one that is gone");
    let found = provider.machines.get(request(given.running)).await;
    if found.expect("found").state == MachineState::Stopped {
        let on = provider.machines.start(MachineExtendRequest {
            id: given.running.to_owned(),
            lifetime_seconds: 3600,
        });
        on.await.expect("started");
    }
    let running = client.start_sized(wanted(given.running, size)).await;
    running.expect_err("one that runs got another size");
    let started = client.start_sized(wanted(stopped, size)).await;
    let machine = started.expect("started").started;
    let machine = machine.expect("nothing more to ask");
    is_machine(&machine);
    assert_eq!(machine.id, stopped);
    assert_ne!(machine.state, MachineState::Stopped);
    let stop = provider.machines.stop(request(stopped)).await;
    stop.expect("stopped");
}

/// Reading leaves those that sleep asleep.
async fn sleep_works(provider: &Provider) {
    let Some(client) = &provider.sleep else {
        return;
    };
    let asleep = client.asleep().await.expect("told which sleep");
    let list = provider.machines.list_machines().await.expect("listed");
    for id in &asleep.ids {
        let listed = list.machines.iter().find(|one| one.id == *id);
        let found = provider.machines.get(request(id)).await.expect("found");
        for machine in [listed.expect("one that sleeps is listed"), &found] {
            assert_eq!(machine.state, MachineState::Stopped, "{id} sleeps");
        }
    }
    let after = client.asleep().await.expect("asked again");
    assert_eq!(after.ids, asleep.ids, "reading woke a machine");
}

async fn account_works(provider: &Provider, offered: Offered<'_>) {
    let Some(client) = &provider.account else {
        return;
    };
    if let Some(check) = as_told(offered, Ability::Check, client.check().await) {
        assert_eq!(check.problems, [""; 0], "the stand-in has to be ready");
    }
    for token in [false, true] {
        let command = client.sign_in(SignInRequest { token }).await;
        if let Some(command) = as_told(offered, Ability::SignIn, command) {
            is_line(&command.program);
        }
    }
    let out = client.sign_out().await;
    if as_told(offered, Ability::SignOut, out).is_some() {
        let loses = offered
            .told(Ability::SignOut)
            .and_then(|it| it.loses.clone());
        assert!(
            loses.is_some(),
            "signing out ends a sign-in, so it has to ask"
        );
    }
}

async fn care_works(provider: &Provider, offered: Offered<'_>, given: Given<'_>) {
    let Some(client) = &provider.care else {
        return;
    };
    let log = client.logs(LogRequest {
        id: given.running.to_owned(),
        lines: 5,
    });
    if let Some(log) = as_told(offered, Ability::Logs, log.await) {
        assert!(log.lines.len() <= 5, "more lines than asked for");
    }
    let usage = client.usage(request(given.running)).await;
    if let Some(usage) = as_told(offered, Ability::Usage, usage) {
        let amounts = usage.used.iter().chain(&usage.per_hour);
        amounts.for_each(|amount| is_line(&amount.unit));
    }
    as_told(offered, Ability::Kept, client.kept().await);
    as_told(
        offered,
        Ability::Recover,
        client.recover(request(given.running)).await,
    );
    let rename = |id: &str, name: &str| RenameRequest {
        id: id.to_owned(),
        name: name.to_owned(),
    };
    let before = provider.machines.get(request(given.running)).await;
    let before = before.expect("found").name;
    let renamed = client.rename(rename(given.running, "renamed")).await;
    if let Some(machine) = as_told(offered, Ability::Rename, renamed) {
        is_machine(&machine);
        let back = client.rename(rename(&machine.id, &before)).await;
        assert_eq!(back.expect("renamed back").id, given.running);
    }
}

async fn snapshots_work(provider: &Provider, offered: Offered<'_>, given: Given<'_>) {
    let Some(client) = &provider.snapshots else {
        return;
    };
    as_told(offered, Ability::Snapshots, client.list_snapshots().await);
    let save = client.save_snapshot(SnapshotSaveRequest {
        id: given.running.to_owned(),
        name: "contract".to_owned(),
    });
    let Some(saved) = as_told(offered, Ability::Snapshots, save.await) else {
        return;
    };
    assert_eq!(saved.name, "contract");
    let create = client.create_from_snapshot(SnapshotCreateRequest {
        name: "contract".to_owned(),
        machine: wanted(given),
    });
    let new = create.await.expect("created from a snapshot");
    is_machine(&new);
    let removed = provider.machines.delete(request(&new.id)).await;
    removed.expect("deleted");
    // The second time it is gone already.
    for _ in 0..2 {
        let name = "contract".to_owned();
        let deleted = client.delete_snapshot(SnapshotRequest { name }).await;
        deleted.expect("deleted");
    }
}
