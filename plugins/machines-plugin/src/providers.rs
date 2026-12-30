//! The enabled providers and their machines.
use crate::{
    channel::Channels,
    cli::{printable, printable_lines, status},
    config::BrokerConfig,
    held::Concern,
    placement::{
        starts::{Attempt, Clock, Starts},
        used::Reading,
    },
    record::Called,
    service, short,
    sign_ins::there::ToOffer,
};
use bcode_broker_models::{
    BrokerEndRequest, BrokerGrantRequest, BrokerRenamedRequest, BrokerRoute, BrokerView,
    access as broker_access, access::client as broker_api,
};
use bcode_client::{BcodeClient, DaemonAvailability, SessionSubscription, SessionSubscriptions};
use bcode_machine_models::{
    Ability, AccountCheck, ActionRequest, ActionResult, AttemptName, AttemptRequest, AttemptResult,
    EntryRequest, KeptMachine, KindOfMachines, LimitAnswer, LimitCheck, LimitRequest, LimitResult,
    LimitState, LogRequest, Machine, MachineAllowance, MachineCommand, MachineCommandRequest,
    MachineCreateRequest, MachineExtendRequest, MachineList, MachineProviderInfo, MachineRequest,
    MachineState, MachineUsage, NoticeRequest, Offered, Offers, OtherSizes, Project, Refused,
    RenameRequest, Room, RoomRequest, SignInPage, SignInRequest, SizeList, SizedResult, SizedStart,
    SizesRequest, Snapshot, SnapshotCreateRequest, SnapshotRequest, SnapshotSaveRequest,
    StartRequest, StartResult, account::client as account_api, actions::client as actions_api,
    agent, agent_check, agent_share, agent_use, allowances, attempts, care::client as care_api,
    contract, contract::client as api, credential, entries, identity, kind, looks, notices, offers,
    offers::client as offers_api, projects, reclaim, resize, room, sign_in, sign_in_page, sizes,
    sleep, snapshots::client as snapshots_api, spending_limit, starting,
};
use bcode_plugin_sdk::{ServiceError, ServiceRequest, ServiceResponse};
use bcode_session_models::{
    SessionSubscriptionBudgets, SessionSubscriptionPayload, SessionSubscriptionTarget,
};
use bmux_plugin_sdk::TypedServiceEndpoint;
use futures_util::{
    future::{BoxFuture, join, join_all},
    stream::{self, BoxStream},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::sync::OnceCell;

/// How long a plugin may take to describe itself, or to declare what it can do. It asks no service for that.
pub const DESCRIBE_LIMIT: Duration = Duration::from_secs(10);
/// How long it may take to list its machines or to tell of one. One that needs longer must not hide
/// the others'.
pub const LIST_LIMIT: Duration = Duration::from_secs(20);

/// What reaches plugins: the daemon's client.
pub trait Host: Sync {
    fn invoke(&self, plugin_id: String, request: ServiceRequest) -> BoxFuture<'_, ServiceResponse>;

    /// Tells each time that something of this interface may have changed, also at the beginning and after the
    /// daemon was away. It never ends.
    fn changes(&self, interface_id: &'static str) -> BoxStream<'static, ()> {
        let _ = interface_id;
        Box::pin(stream::pending())
    }
}

type Subscription = (SessionSubscriptions, SessionSubscription);

async fn subscribe(client: &BcodeClient, interface_id: &str) -> Option<Subscription> {
    let budgets = SessionSubscriptionBudgets {
        plugins: 1,
        ..SessionSubscriptionBudgets::default()
    };
    let subscriptions = client.open_session_subscriptions(budgets).await.ok()?;
    let target = SessionSubscriptionTarget::PluginNotifications {
        interface_id: interface_id.to_owned(),
    };
    let subscription = subscriptions.subscribe(target).await.ok()?;
    Some((subscriptions, subscription))
}

/// The next change, with what the one after it comes from.
async fn next_change(
    client: &BcodeClient,
    interface_id: &str,
    mut from: Option<Subscription>,
) -> Subscription {
    let mut failures = 0;
    loop {
        let Some((subscriptions, mut subscription)) = from.take() else {
            tokio::time::sleep(Duration::from_secs(failures)).await;
            failures = (failures * 2).clamp(1, 16);
            from = subscribe(client, interface_id).await;
            continue;
        };
        match subscription.recv().await.map(|told| told.payload) {
            Some(SessionSubscriptionPayload::PluginNotifications { .. }) => {
                return (subscriptions, subscription);
            }
            Some(SessionSubscriptionPayload::Ended { .. }) | None => {}
            Some(_) => from = Some((subscriptions, subscription)),
        }
    }
}

impl Host for BcodeClient {
    fn invoke(&self, plugin_id: String, request: ServiceRequest) -> BoxFuture<'_, ServiceResponse> {
        Box::pin(async move {
            let response = self
                .invoke_plugin_service(
                    plugin_id,
                    request.interface_id,
                    request.operation,
                    request.payload,
                )
                .await;
            match response {
                Ok(response) => ServiceResponse {
                    payload: response.payload,
                    error: response.error.map(|error| ServiceError {
                        code: error.code,
                        message: error.message,
                    }),
                },
                Err(error) => ServiceResponse::error("daemon_unavailable", error.to_string()),
            }
        })
    }

    fn changes(&self, interface_id: &'static str) -> BoxStream<'static, ()> {
        // Whoever only listens starts no daemon.
        let client = self.clone();
        let client = client.with_daemon_availability(DaemonAvailability::RequireRunning);
        let changes = stream::unfold((client, None), move |(client, from)| async move {
            let from = next_change(&client, interface_id, from).await;
            Some(((), (client, Some(from))))
        });
        Box::pin(changes)
    }
}

async fn look_at_broker(host: &dyn Host, plugin_id: &str) -> Result<Option<BrokerView>, String> {
    let look = call::<broker_api::LookEndpoint>(host, plugin_id, &()).await;
    look.map(|look| look.broker)
        .map_err(|error| printable(&error.message))
}

/// None when it has nothing for machines.
fn broker_settings(broker: BrokerView) -> Option<BrokerConfig> {
    let used_by = |tool: &str| {
        let one = broker.credentials.iter().find(|one| one.used_by == tool);
        one.map(|one| one.name.clone())
    };
    let (claude, codex, github) = (used_by("claude"), used_by("codex"), used_by("github"));
    let has_any = claude.is_some() || codex.is_some() || github.is_some();
    has_any.then(|| BrokerConfig {
        claude,
        codex,
        github,
        ..BrokerConfig::own(broker.address)
    })
}

/// The enabled provider plugins. Each is first asked when it is needed, because that may take time
/// and requests to its service.
pub struct Providers<'a> {
    host: &'a dyn Host,
    plugins: Vec<(Plugin, Asked<'a>)>,
    /// The plugins that serve kinds of credentials.
    credentials: Vec<String>,
    /// The plugin that knows the user's own broker.
    broker: Option<String>,
    /// The plugins that have sign-ins of agents.
    sign_ins: Vec<String>,
    /// Those that know whether somebody is signed in on a machine itself.
    checks: Vec<String>,
    /// Those that can have one made there used on other machines too.
    shares: Vec<String>,
    /// Those that know whether a machine uses the file of such a one.
    uses: Vec<String>,
    /// How long one may take to list its machines.
    pub list_limit: Duration,
    /// By plugin, those of providers that were asked before or may be asked.
    channels: BTreeMap<String, Arc<Channels>>,
    /// The identifier of the one machine that a name may stand for, whatever is called so now.
    only: Mutex<Option<String>>,
    /// Whether somebody is there who can sign in when only that is missing, or answer a question.
    pub lets_sign_in: bool,
    /// Whether the command offers the sign-ins of agents that are made on a machine itself.
    pub offers_there: bool,
    /// Why a sign-in failed, by plugin. It is tried once, and one at a time has the terminal.
    failed: tokio::sync::Mutex<BTreeMap<String, String>>,
}

/// What a plugin told about itself.
#[derive(Default)]
struct Asked<'a> {
    first: OnceCell<Provider<'a>>,
    /// After somebody signed in, which is told apart as the first may be in use.
    signed_in: OnceCell<Provider<'a>>,
}

impl<'a> Asked<'a> {
    fn now(&self) -> &OnceCell<Provider<'a>> {
        if self.signed_in.initialized() {
            &self.signed_in
        } else {
            &self.first
        }
    }
}

/// A plugin's identifier, with the interfaces that it serves.
type Plugin = (String, BTreeSet<String>);

impl<'a> Providers<'a> {
    pub fn new(host: &'a dyn Host, plugins: impl IntoIterator<Item = Plugin>) -> Self {
        let (mut of_machines, mut credentials, mut sign_ins) = (Vec::new(), Vec::new(), Vec::new());
        let (mut broker, mut checks, mut shares) = (None, Vec::new(), Vec::new());
        let mut uses = Vec::new();
        for (plugin_id, serves) in plugins {
            if serves.contains(credential::INTERFACE_ID_STR) {
                credentials.push(plugin_id.clone());
            }
            if serves.contains(broker_access::INTERFACE_ID_STR) {
                broker = Some(plugin_id.clone());
            }

            if serves.contains(agent::INTERFACE_ID_STR) {
                sign_ins.push(plugin_id.clone());
            }
            if serves.contains(agent_check::INTERFACE_ID_STR) {
                checks.push(plugin_id.clone());
            }
            if serves.contains(agent_share::INTERFACE_ID_STR) {
                shares.push(plugin_id.clone());
            }
            if serves.contains(agent_use::INTERFACE_ID_STR) {
                uses.push(plugin_id.clone());
            }
            if serves.contains(contract::INTERFACE_ID_STR) {
                of_machines.push(((plugin_id, serves), Asked::default()));
            }
        }
        Self {
            host,
            plugins: of_machines,
            credentials,
            broker,
            sign_ins,
            checks,
            shares,
            uses,
            list_limit: LIST_LIMIT,
            channels: BTreeMap::new(),
            only: Mutex::default(),
            lets_sign_in: false,
            offers_there: false,
            failed: tokio::sync::Mutex::default(),
        }
    }

    /// The same providers, of which nothing is known yet.
    pub fn afresh(&self) -> Self {
        let plugins = self.plugins.iter().map(|(plugin, _)| plugin.clone());
        Self {
            list_limit: self.list_limit,
            credentials: self.credentials.clone(),
            broker: self.broker.clone(),
            sign_ins: self.sign_ins.clone(),
            checks: self.checks.clone(),
            shares: self.shares.clone(),
            uses: self.uses.clone(),
            ..Self::new(self.host, plugins)
        }
    }

    /// The plugins that serve kinds of credentials, with what reaches them.
    pub fn credentials(&self) -> (&'a dyn Host, &[String]) {
        (self.host, &self.credentials)
    }

    /// The plugins that have sign-ins of agents, with what reaches them.
    pub fn sign_ins(&self) -> (&'a dyn Host, &[String]) {
        (self.host, &self.sign_ins)
    }

    /// The broker that `bcode broker` set up, as settings for machines that can get to it.
    pub async fn own_broker(&self) -> Result<Option<BrokerConfig>, String> {
        let Some(plugin_id) = &self.broker else {
            return Ok(None);
        };
        let broker = look_at_broker(self.host, plugin_id).await?;
        Ok(broker.and_then(broker_settings))
    }

    /// From now on, a name with its provider stands for the machine of this identifier alone, or for
    /// what is called so again.
    pub fn mean_only(&self, id: Option<String>) {
        *self.only.lock().unwrap_or_else(PoisonError::into_inner) = id;
    }

    /// The identifier of the only machine that may be meant.
    pub fn only(&self) -> Option<String> {
        let only = self.only.lock().unwrap_or_else(PoisonError::into_inner);
        only.clone()
    }

    /// What reaches the plugins.
    pub const fn host(&self) -> &'a dyn Host {
        self.host
    }

    /// Forget what providers told that had a problem. It may be solved by now.
    pub fn ask_again(&mut self) {
        for (_, asked) in &mut self.plugins {
            let failed = |one: &Provider<'_>| {
                let is_unsure = one.concern.as_ref().is_some_and(|it| it.is_unsure);
                one.problem().is_some() || one.undeclared.is_some() || is_unsure
            };
            if asked.now().get().is_some_and(failed) {
                *asked = Asked::default();
            }
        }
    }

    /// The same providers, asked again what they are and whether they can be used now. They use
    /// the channels of the `earlier` ones, and none of theirs touches the terminal.
    #[cfg(feature = "tui")]
    pub fn quietly_after(mut self, earlier: Option<&Self>) -> Self {
        if let Some(earlier) = earlier {
            self.channels.clone_from(&earlier.channels);
        }
        for ((plugin_id, _), _) in &self.plugins {
            self.channels
                .entry(plugin_id.clone())
                .or_insert_with(|| Arc::new(Channels::quiet()));
        }
        self
    }

    /// Every provider, whether or not it can be used now.
    pub async fn all(&self) -> Vec<&Provider<'a>> {
        let plugins = self.plugins.iter();
        join_all(plugins.map(|(plugin, asked)| self.described(plugin, asked.now()))).await
    }

    /// The provider of a plugin, unless that is not enabled.
    pub async fn of(&self, plugin_id: &str) -> Option<&Provider<'a>> {
        let (plugin, asked) = (self.plugins.iter()).find(|((id, _), _)| id == plugin_id)?;
        Some(self.described(plugin, asked.now()).await)
    }

    /// The provider that the user named to use it. When only a sign-in is missing, that comes first.
    pub async fn wanted(&self, id: &str) -> Result<&Provider<'a>, String> {
        self.signed_in(self.named(id).await?).await
    }

    /// This provider, after a sign-in when only that is missing and somebody can do it.
    ///
    /// # Errors
    /// Nobody was signed in.
    pub async fn signed_in<'b>(
        &'b self,
        provider: &'b Provider<'a>,
    ) -> Result<&'b Provider<'a>, String> {
        let plugin_id = &provider.plugin_id;
        let entry = (self.plugins.iter()).find(|((id, _), _)| id == plugin_id);
        let Some((plugin, asked)) = entry.filter(|_| self.lets_sign_in && provider.lacks_sign_in)
        else {
            return Ok(provider);
        };
        let mut failed = self.failed.lock().await;
        if let Some(problem) = failed.get(plugin_id) {
            return Err(problem.clone());
        }
        if !asked.signed_in.initialized()
            && let Err(problem) = service::sign_in_first(provider).await
        {
            failed.insert(plugin_id.clone(), problem.clone());
            drop(failed);
            return Err(problem);
        }
        Ok(self.described(plugin, &asked.signed_in).await)
    }

    /// The provider that the user named. Its plugin's identifier will do, as when it cannot tell
    /// its own.
    pub async fn named(&self, id: &str) -> Result<&Provider<'a>, String> {
        let all = self.all().await;
        let named = |provider: &&&Provider<'a>| provider.info.provider_id == id;
        if let Some(provider) = all.iter().find(named) {
            return Ok(provider);
        }
        if let Some(provider) = all.iter().find(|provider| provider.plugin_id == id) {
            return Ok(provider);
        }
        let known: Vec<_> = all.iter().map(|one| &*one.info.provider_id).collect();
        let silent = all.iter().filter(|provider| !provider.is_described);
        let problems: String = silent
            .filter_map(|provider| provider.problem())
            .flat_map(|problem| ["\n".to_owned(), problem])
            .collect();
        Err(format!(
            "no provider is called {id}; there are {}{problems}",
            known.join(", ")
        ))
    }

    async fn described<'b>(
        &self,
        (plugin_id, serves): &Plugin,
        provider: &'b OnceCell<Provider<'a>>,
    ) -> &'b Provider<'a> {
        let declare = async || {
            if serves.contains(offers::INTERFACE_ID_STR) {
                in_time(call::<offers_api::DeclareEndpoint>(
                    self.host,
                    plugin_id,
                    &(),
                ))
                .await
            } else {
                Ok(NOTHING)
            }
        };
        let describe = async || {
            let info = in_time(call::<api::DescribeEndpoint>(self.host, plugin_id, &()));
            let of_kind = kind_of(self.host, plugin_id, serves);
            let ((info, offers), (kind, concern)) = join(join(info, declare()), of_kind).await;
            let mut provider = Provider {
                serves: serves.clone(),
                broker: self.broker.clone(),
                undeclared: offers.as_ref().err().map(|error| error.message.clone()),
                offers: offers.unwrap_or(NOTHING),
                kind,
                is_described: info.is_ok(),
                host: self.host,
                sign_ins: self.sign_ins.clone(),
                checks: self.checks.clone(),
                shares: self.shares.clone(),
                uses: self.uses.clone(),
                to_offer: self.offers_there.then(Mutex::default),
                plugin_id: plugin_id.to_owned(),
                // One that cannot even say this must not stop the others.
                info: info.map_or_else(
                    |error| MachineProviderInfo {
                        provider_id: plugin_id.to_owned(),
                        display_name: plugin_id.to_owned(),
                        problem: Some(printable_lines(&error.message)),
                        not_set_up: false,
                        existing: false,
                        no_copies: false,
                        disposable: false,
                    },
                    |info| MachineProviderInfo {
                        provider_id: printable(&info.provider_id),
                        display_name: printable(&info.display_name),
                        problem: info.problem.as_deref().map(printable_lines),
                        ..info
                    },
                ),
                channels: self.channels.get(plugin_id).cloned().unwrap_or_default(),
                asleep: Mutex::default(),
                agreed: Mutex::default(),
                concern,
                can_ask: self.lets_sign_in,
                lacks_sign_in: false,
            };
            provider.see_sign_in().await;
            provider
        };
        // Several questions at once are large, and everything here waits for them.
        provider.get_or_init(|| Box::pin(describe())).await
    }
}

/// The kind of a plugin's machines, and what speaks against credentials on them. When it has an answer
/// and cannot give it now, that does.
async fn kind_of(
    host: &dyn Host,
    plugin_id: &str,
    serves: &BTreeSet<String>,
) -> (KindOfMachines, Option<Concern>) {
    if !serves.contains(kind::INTERFACE_ID_STR) {
        return (UNKNOWN_KIND, None);
    }
    match in_time(call::<kind::client::KindEndpoint>(host, plugin_id, &())).await {
        Ok(told) => {
            let concern = told.against_credentials.clone().map(|concern| {
                let link = concern.link.filter(|link| link.starts_with("https://"));
                let why = [Some(concern.why), link].into_iter().flatten();
                Concern {
                    why: printable(&why.collect::<Vec<_>>().join(" ")),
                    is_unsure: false,
                }
            });
            (told, concern)
        }
        Err(error) => {
            let concern = Concern {
                why: format!(
                    "Its plugin could not say whether credentials may go there: {}.",
                    printable(error.message.trim_end_matches('.'))
                ),
                is_unsure: true,
            };
            (UNKNOWN_KIND, Some(concern))
        }
    }
}

/// What a plugin tells about itself, or that it took too long.
async fn in_time<T>(
    answer: impl Future<Output = Result<T, ServiceError>>,
) -> Result<T, ServiceError> {
    let answer = tokio::time::timeout(DESCRIBE_LIMIT, answer).await;
    answer.unwrap_or_else(|_| {
        Err(ServiceError {
            code: "no_answer".to_owned(),
            message: format!("it did not answer within {}", seconds(DESCRIBE_LIMIT)),
        })
    })
}

/// The declarations of a plugin without any.
const NOTHING: Offers = Offers {
    abilities: BTreeMap::new(),
    sizes: Vec::new(),
    places: Vec::new(),
    actions: Vec::new(),
};

/// The kind of machines of which nobody says that they are private: what is not known is not trusted.
pub const UNKNOWN_KIND: KindOfMachines = KindOfMachines {
    private: false,
    kept: false,
    against_credentials: None,
};

/// What became of a machine that was asked for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Tried {
    Made(Machine),
    Refused(Refused, String),
    /// Nobody knows it, until this time at least.
    Unclear(Option<u64>, String),
}

/// What came of a start.
pub enum Begun {
    On(Machine),
    /// Nothing, as the user has to know this first.
    Asks(String),
}

/// One provider plugin.
pub struct Provider<'a> {
    host: &'a dyn Host,
    /// The plugins that have sign-ins of agents, for its machines.
    sign_ins: Vec<String>,
    /// Those of them that know whether somebody is signed in on a machine itself.
    checks: Vec<String>,
    /// Those of them that can have one made there used on other machines too.
    shares: Vec<String>,
    /// Those of them that know whether a machine uses the file of such a one.
    uses: Vec<String>,
    /// By the identifier of a machine and their names, the sign-ins that nobody made there yet and
    /// that are offered once it is up to date. Absent when the command offers none.
    to_offer: Option<Mutex<BTreeMap<String, BTreeMap<String, ToOffer>>>>,
    plugin_id: String,
    /// The plugin that knows the user's own broker.
    broker: Option<String>,
    serves: BTreeSet<String>,
    /// Whether it told about itself. Otherwise its identifier here is that of its plugin.
    pub is_described: bool,
    pub info: MachineProviderInfo,
    pub offers: Offers,
    /// What kind its machines are, which decides what they may get.
    pub kind: KindOfMachines,
    /// Why it could not say what it offers.
    pub undeclared: Option<String>,
    pub channels: Arc<Channels>,
    /// What speaks against credentials on its machines, unless its own settings name them.
    pub concern: Option<Concern>,
    /// Whether it could be used after a sign-in, which it offers.
    pub lacks_sign_in: bool,
    /// Those of its machines that slept when it was last asked about any.
    asleep: Mutex<BTreeSet<String>>,
    /// What may lose something, and the user agreed to.
    agreed: Mutex<BTreeSet<Ability>>,
    /// Whether somebody is there to answer a question about it.
    pub can_ask: bool,
}

/// A machine as a provider told of it, without anything in its texts that controls a terminal.
fn told(mut machine: Machine) -> Machine {
    machine.name = printable(&machine.name);
    machine.detail = machine.detail.as_deref().map(printable);
    machine.size = machine.size.as_deref().map(printable);
    machine
}

/// A time limit for people.
pub fn seconds(limit: Duration) -> String {
    format!("{} seconds", limit.as_secs())
}

impl Provider<'_> {
    /// The plugins that have sign-ins of agents, with what reaches them.
    pub fn sign_ins(&self) -> (&dyn Host, &[String]) {
        (self.host, &self.sign_ins)
    }

    /// Whether this plugin knows if somebody is signed in on a machine itself.
    pub fn has_checks(&self, plugin_id: &str) -> bool {
        self.checks.iter().any(|one| one == plugin_id)
    }

    /// Whether this plugin can have a sign-in that was made on one machine used on others.
    pub fn has_shares(&self, plugin_id: &str) -> bool {
        self.shares.iter().any(|one| one == plugin_id)
    }

    /// Whether this plugin knows if a machine uses the file of such a one.
    pub fn has_uses(&self, plugin_id: &str) -> bool {
        self.uses.iter().any(|one| one == plugin_id)
    }

    /// Whether sign-ins that are made on its machines are offered now: somebody is there, and the
    /// machines can show them a terminal.
    pub fn offers_there(&self) -> bool {
        self.to_offer.is_some() && self.gives_terminals().is_ok()
    }

    /// Have a sign-in offered once this machine is up to date.
    pub fn offer_later(&self, machine: &str, one: ToOffer) {
        let Some(all) = &self.to_offer else {
            return;
        };
        let name = one.found.told.name.clone();
        let mut all = all.lock().unwrap_or_else(PoisonError::into_inner);
        all.entry(machine.to_owned()).or_default().insert(name, one);
    }

    /// Whether something is to be offered for this machine.
    pub fn has_to_offer(&self, machine: &str) -> bool {
        self.to_offer.as_ref().is_some_and(|all| {
            let all = all.lock().unwrap_or_else(PoisonError::into_inner);
            all.contains_key(machine)
        })
    }

    /// What is to be offered for this machine, once.
    pub fn take_to_offer(&self, machine: &str) -> BTreeMap<String, ToOffer> {
        let all = self.to_offer.as_ref();
        let all = all.map(|all| all.lock().unwrap_or_else(PoisonError::into_inner));
        all.and_then(|mut all| all.remove(machine))
            .unwrap_or_default()
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// A message with the provider's name, as it may be shown in a terminal.
    pub fn says(&self, message: &str) -> String {
        format!("{}: {}", self.info.display_name, printable_lines(message))
    }

    /// Why it cannot be used now, if it cannot.
    pub fn problem(&self) -> Option<String> {
        self.info
            .problem
            .as_deref()
            .map(|problem| self.says(problem))
    }

    /// Learn whether its problem is only that nobody is signed in, and say how to do that.
    async fn see_sign_in(&mut self) {
        let can = self.serves.contains(sign_in::INTERFACE_ID_STR);
        let Some(problem) = &mut self.info.problem else {
            return;
        };
        if !can || self.undeclared.is_some() {
            return;
        }
        let state = call::<sign_in::client::StateEndpoint>(self.host, &self.plugin_id, &());
        if !in_time(state).await.is_ok_and(|state| state.missing) {
            return;
        }
        let command = format!("bcode machine login {}", self.info.provider_id);
        if !problem.contains(&command) {
            problem.push_str("; sign in with `");
            problem.push_str(&command);
            problem.push('`');
        }
        self.lacks_sign_in = self.offered().can(Ability::SignIn);
    }

    /// Whether its service takes back machines that do too little.
    pub fn may_be_reclaimed(&self) -> bool {
        self.serves.contains(reclaim::INTERFACE_ID_STR)
    }

    /// Whether its machines may sleep.
    pub fn lets_sleep(&self) -> bool {
        self.serves.contains(sleep::INTERFACE_ID_STR)
    }

    /// The broker that `bcode broker` set up, as settings for these machines. None when there is
    /// none, when it has nothing for them, or when they cannot get to it.
    pub async fn own_broker(&self) -> Result<Option<BrokerConfig>, String> {
        let Some(plugin_id) = &self.broker else {
            return Ok(None);
        };
        // A lasting connection through this computer would keep them awake.
        let reaches = |broker: &BrokerView| !(broker.through_here && self.lets_sleep());
        let broker = look_at_broker(self.host, plugin_id).await?;
        Ok(broker.filter(reaches).and_then(broker_settings))
    }

    /// How the broker is taken to one of its machines that cannot reach it by itself.
    pub fn route(&self, id: &str) -> BrokerRoute {
        BrokerRoute {
            plugin_id: self.plugin_id.clone(),
            machine: id.to_owned(),
            sleeps: self.lets_sleep(),
        }
    }

    /// Let one of its machines use that broker.
    pub async fn admit(&self, request: BrokerGrantRequest) -> Result<(), String> {
        let plugin_id = self
            .broker
            .as_ref()
            .ok_or("`bcode.broker` is not enabled")?;
        let request = broker_api::GrantRequest { request };
        call::<broker_api::GrantEndpoint>(self.host, plugin_id, &request)
            .await
            .map(drop)
            .map_err(|error| printable(&error.message))
    }

    /// End the access that a machine has there under this name, if it has any. Returns why it has
    /// not ended yet, when the broker ends it later.
    pub async fn end_admission(&self, name: &str) -> Result<Option<String>, String> {
        let Some(plugin_id) = &self.broker else {
            return Ok(None);
        };
        let request = BrokerEndRequest {
            name: name.to_owned(),
        };
        let request = broker_api::EndRequest { request };
        call::<broker_api::EndEndpoint>(self.host, plugin_id, &request)
            .await
            .map(|ended| ended.later.as_deref().map(printable))
            .map_err(|error| printable(&error.message))
    }

    /// Fails when the user's own broker runs on this machine, which must not be deleted then.
    pub async fn has_no_broker(&self, id: &str) -> Result<(), String> {
        let Some(plugin_id) = &self.broker else {
            return Ok(());
        };
        let look = call::<broker_api::LookEndpoint>(self.host, plugin_id, &()).await;
        // Without an answer nothing says that it runs there, and other machines have to go.
        let host = look.ok().and_then(|look| look.broker?.host);
        if host.is_some_and(|host| host.plugin_id == self.plugin_id && host.machine == id) {
            return Err(
                "your auth broker runs on it. Move that with `bcode broker move PLACE` or end it \
                 with `bcode broker down` first"
                    .to_owned(),
            );
        }
        Ok(())
    }

    /// Have the user's own broker follow one of these machines that was renamed.
    pub async fn tell_broker(&self, before: &str, renamed: &Machine) -> Result<(), String> {
        let Some(plugin_id) = &self.broker else {
            return Ok(());
        };
        let request = BrokerRenamedRequest {
            plugin_id: self.plugin_id.clone(),
            machine: before.to_owned(),
            now: renamed.id.clone(),
            name: renamed.name.clone(),
        };
        let request = broker_api::RenamedRequest { request };
        call::<broker_api::RenamedEndpoint>(self.host, plugin_id, &request)
            .await
            .map(drop)
            .map_err(|error| printable(&error.message))
    }

    /// End the connection to one of its machines after a look, when that would keep it awake.
    pub fn leave(&self, id: &str) {
        if self.lets_sleep() {
            self.channels.end(id);
        }
    }

    /// Whether it can tell what is left there.
    pub fn tells_allowance(&self) -> bool {
        self.serves.contains(allowances::INTERFACE_ID_STR)
    }

    pub const fn offered(&self) -> Offered<'_> {
        Offered {
            info: &self.info,
            offers: &self.offers,
        }
    }

    /// Fails with the reason when it cannot do something, or not for so many seconds. When it did
    /// not tell what it can do, nothing is known of its limits and of what it would lose, so it
    /// can do nothing but stop a machine, which would cost money otherwise. [`Self::loses`] tells
    /// that its losses are not known.
    pub fn able(&self, ability: Ability, seconds: Option<u64>) -> Result<(), String> {
        if ability != Ability::Stop
            && let Some(silent) = self.silent()
        {
            return Err(self.says(&silent));
        }
        let able = self.offered().check(ability, seconds);
        able.map_err(|reason| self.says(&reason))
    }

    /// Why no computer is added here or taken off the list, when that is somebody else's.
    pub fn lists_itself(&self) -> Option<String> {
        let reason = self.offered().missing(Ability::Add);
        reason
            .filter(|_| self.info.existing)
            .map(|reason| self.says(&reason))
    }

    /// Fails with the reason where no command gets a terminal. One that did not tell what it can do
    /// is tried.
    pub fn gives_terminals(&self) -> Result<(), String> {
        let reason = self.offered().missing(Ability::Terminal);
        reason.map_or(Ok(()), |reason| Err(self.says(&reason)))
    }

    /// That it could not say what it offers, when it could not.
    fn silent(&self) -> Option<String> {
        let reason = self.undeclared.as_ref()?;
        Some(format!("it did not tell what it can do ({reason})"))
    }

    /// What it says that something may lose, whichever machine it is done to, or that this is not
    /// known.
    pub fn loses(&self, ability: Ability) -> Option<String> {
        match self.silent() {
            Some(silent) => Some(format!("maybe more, which nobody knows: {silent}")),
            None => self.offered().told(ability)?.loses.clone(),
        }
    }

    /// Note that the user agreed to what something may lose, as far as this command goes.
    pub fn agree(&self, ability: Ability) {
        let mut agreed = self.agreed.lock().unwrap_or_else(PoisonError::into_inner);
        agreed.insert(ability);
    }

    /// As [`Self::able`], right before it is done. Whatever may lose something has to be agreed to,
    /// which [`crate::ending::agree_told`] asks for. This only stops a command that forgot to.
    fn may(&self, ability: Ability, seconds: Option<u64>) -> Result<(), String> {
        self.able(ability, seconds)?;
        let agreed = self.agreed.lock().unwrap_or_else(PoisonError::into_inner);
        match self.loses(ability) {
            Some(loses) if !agreed.contains(&ability) => {
                Err(self.says(&format!("nobody was asked about what it may lose: {loses}")))
            }
            _ => Ok(()),
        }
    }

    /// One of its machines, under the name that it has on this computer.
    fn here(&self, machine: Machine) -> Machine {
        Called::on(&self.info.provider_id).name(told(machine))
    }

    pub async fn machines(&self) -> Result<MachineList, String> {
        let now = crate::cli::now();
        let known = Starts::here().listed(&self.info.provider_id, Clock::now());
        let mut list = self.call::<api::ListMachinesEndpoint>(&()).await?;
        // One that is missing in a whole list was deleted elsewhere, or is of another account.
        let is_whole = list.problems.is_empty();
        for one in known {
            let is_there = list.machines.iter().any(|machine| machine.id == one.id);
            let changed = if is_there {
                one.is_missing
            } else {
                is_whole && !one.is_missing
            };
            if changed {
                let since = (!is_there).then_some(now);
                self.note(&one.id, |starts, own| {
                    starts.is_missing(own, &one.id, since)
                });
            }
        }
        let called = Called::on(&self.info.provider_id);
        let machines = list.machines.into_iter().map(told);
        list.machines = machines.map(|machine| called.name(machine)).collect();
        self.see_asleep(&list.machines).await;
        Ok(list)
    }

    /// Learn which of these sleep. That wakes none of them.
    async fn see_asleep(&self, machines: &[Machine]) {
        let mut states = machines.iter().map(|machine| machine.state);
        if !states.any(|state| state == MachineState::Stopped) || !self.lets_sleep() {
            return;
        }
        // One that fails to tell has machines that are off, which nothing wakes by accident.
        let found = self.call::<sleep::client::AsleepEndpoint>(&()).await;
        let ids = found.map_or_default(|found| found.ids);
        for id in &ids {
            self.note(id, |starts, own| starts.sleeps(own, id, crate::cli::now()));
        }
        *self.asleep.lock().unwrap_or_else(PoisonError::into_inner) = ids.into_iter().collect();
    }

    /// Whether it is not off, but wakes when it is used.
    pub fn is_asleep(&self, machine: &Machine) -> bool {
        let asleep = self.asleep.lock().unwrap_or_else(PoisonError::into_inner);
        machine.state == MachineState::Stopped && asleep.contains(&machine.id)
    }

    /// The state of one of its machines, for people.
    pub fn status(&self, machine: &Machine) -> String {
        if self.is_asleep(machine) {
            "asleep".to_owned()
        } else {
            status(machine)
        }
    }

    /// The machine to run something on, or an error when it is off. One that sleeps wakes with that,
    /// so this is only for machines that the user named.
    pub fn usable(&self, mut machine: Machine) -> Result<Machine, String> {
        if self.is_asleep(&machine) {
            machine.state = MachineState::Running;
        }
        if machine.state == MachineState::Running {
            Ok(machine)
        } else {
            Err(format!("{} is {}", machine.name, status(&machine)))
        }
    }

    /// The machine as it is now, or nothing when it no longer exists.
    pub async fn look_up(&self, id: &str) -> Result<Option<Machine>, String> {
        let request = api::GetRequest {
            request: MachineRequest { id: id.to_owned() },
        };
        let answer = call::<api::GetEndpoint>(self.host, &self.plugin_id, &request);
        let Ok(answer) = tokio::time::timeout(LIST_LIMIT, answer).await else {
            return Err(self.says(&format!("did not answer within {}", seconds(LIST_LIMIT))));
        };
        match answer {
            // One that keeps nothing is no machine any more once it has ended.
            Ok(machine) if self.info.disposable && machine.state == MachineState::Failed => {
                Ok(None)
            }
            Ok(machine) => {
                self.see_asleep(std::slice::from_ref(&machine)).await;
                Ok(Some(self.here(machine)))
            }
            Err(error) if error.code == "machine_not_found" => Ok(None),
            Err(error) => Err(self.says(&error.message)),
        }
    }

    pub async fn get(&self, id: &str) -> Result<Machine, String> {
        let request = MachineRequest { id: id.to_owned() };
        let get = api::GetRequest { request };
        let machine = self.call::<api::GetEndpoint>(&get).await?;
        self.see_asleep(std::slice::from_ref(&machine)).await;
        Ok(self.here(machine))
    }

    pub async fn create(&self, request: MachineCreateRequest) -> Result<Machine, String> {
        // Computers that exist are added in the same way.
        if !self.info.existing {
            self.may(Ability::Create, Some(request.lifetime_seconds))?;
        }
        if request.copy_of.is_some() {
            self.may(Ability::Copy, None)?;
        }
        self.call::<api::CreateEndpoint>(&api::CreateRequest { request })
            .await
            .map(told)
    }

    /// Whether it can say for certain what became of a machine that was asked for.
    pub fn knows_attempts(&self) -> bool {
        self.serves.contains(attempts::INTERFACE_ID_STR)
    }

    /// As [`Self::create`] or [`Self::create_from_snapshot`], at most once with each attempt.
    pub async fn create_once(
        &self,
        attempt: &Attempt,
        machine: MachineCreateRequest,
        snapshot: Option<String>,
    ) -> Result<Tried, String> {
        self.may(Ability::Create, Some(machine.lifetime_seconds))?;
        if machine.copy_of.is_some() {
            self.may(Ability::Copy, None)?;
        }
        if snapshot.is_some() {
            self.may(Ability::Snapshots, None)?;
        }
        let request = AttemptRequest {
            attempt: attempt.name.clone(),
            create_before: attempt.create_before,
            machine,
            snapshot,
        };
        let request = attempts::client::CreateOnceRequest { request };
        let result = self.call::<attempts::client::CreateOnceEndpoint>(&request);
        Ok(self.tried(result.await))
    }

    /// What became of an attempt. `name` is what its machine was to be called.
    pub async fn find_attempt(&self, attempt: &Attempt, name: &str) -> Tried {
        let request = AttemptName {
            attempt: attempt.name.clone(),
            create_before: attempt.create_before,
            name: name.to_owned(),
            project: attempt.project.clone(),
        };
        let request = attempts::client::FindAttemptRequest { request };
        let result = self.call::<attempts::client::FindAttemptEndpoint>(&request);
        self.tried(result.await)
    }

    fn tried(&self, result: Result<AttemptResult, String>) -> Tried {
        let unclear = |until| Tried::Unclear(until, self.says("it cannot tell yet"));
        match result {
            Err(error) => Tried::Unclear(None, error),
            Ok(AttemptResult {
                made: Some(machine),
                ..
            }) => Tried::Made(told(machine)),
            Ok(AttemptResult {
                refused: Some(refusal),
                ..
            }) => Tried::Refused(Refused::of(&refusal.reason), self.says(&refusal.message)),
            Ok(result) => unclear(result.unclear_until),
        }
    }

    pub fn tells_sizes(&self) -> bool {
        self.serves.contains(sizes::INTERFACE_ID_STR)
    }

    /// The sizes of its machines, unless it cannot tell them.
    pub async fn sizes(&self, request: SizesRequest) -> Option<Result<SizeList, String>> {
        if !self.tells_sizes() {
            return None;
        }
        let request = sizes::client::SizesRequest { request };
        Some(self.call::<sizes::client::SizesEndpoint>(&request).await)
    }

    /// Whether there is room for another machine, unless it cannot tell.
    pub async fn room(&self, request: RoomRequest) -> Option<Result<Room, String>> {
        if !self.serves.contains(room::INTERFACE_ID_STR) {
            return None;
        }
        let request = room::client::RoomRequest { request };
        Some(self.call::<room::client::RoomEndpoint>(&request).await)
    }

    /// What the user should know before it makes a machine for this request.
    pub async fn notices(&self, request: &MachineCreateRequest) -> Vec<String> {
        if !self.serves.contains(notices::INTERFACE_ID_STR) {
            return Vec::new();
        }
        let request = NoticeRequest {
            project: request.project.clone(),
            origin: request.origin.clone(),
        };
        let request = notices::client::BeforeCreateRequest { request };
        let told = self.call::<notices::client::BeforeCreateEndpoint>(&request);
        match told.await {
            Ok(notices) => notices.lines,
            Err(error) => vec![format!("what to know before is not known: {error}")],
        }
    }

    /// What is known of the limit at its service, unless it has none.
    pub async fn spending_limit(
        &self,
        request: LimitRequest,
    ) -> Option<Result<LimitState, String>> {
        if !self.serves.contains(spending_limit::INTERFACE_ID_STR) {
            return None;
        }
        let request = spending_limit::client::StateRequest { request };
        let state = self.call::<spending_limit::client::StateEndpoint>(&request);
        let state = tokio::time::timeout(LIST_LIMIT, state).await;
        let late = || self.says(&format!("did not answer within {}", seconds(LIST_LIMIT)));
        Some(state.unwrap_or_else(|_| Err(late())))
    }

    /// Look at its service whether the limit is set now.
    pub async fn check_limit(&self, request: LimitRequest) -> Result<LimitCheck, String> {
        let request = spending_limit::client::CheckRequest { request };
        self.call::<spending_limit::client::CheckEndpoint>(&request)
            .await
    }

    /// The projects that its service put on a machine, unless it does no such thing.
    pub async fn projects(&self, id: &str) -> Result<Vec<Project>, String> {
        if !self.serves.contains(projects::INTERFACE_ID_STR) {
            return Ok(Vec::new());
        }
        let request = MachineRequest { id: id.to_owned() };
        let request = projects::client::ProjectsRequest { request };
        let told = self
            .call::<projects::client::ProjectsEndpoint>(&request)
            .await?;
        Ok(told.projects)
    }

    /// The page that its sign-in leads to, where it tells one.
    pub async fn sign_in_page(&self) -> Option<Result<SignInPage, String>> {
        if !self.serves.contains(sign_in_page::INTERFACE_ID_STR) {
            return None;
        }
        Some(self.call::<sign_in_page::client::PageEndpoint>(&()).await)
    }

    pub async fn answer_limit(
        &self,
        account: Option<String>,
        answer: &str,
    ) -> Result<LimitResult, String> {
        let request = spending_limit::client::AnswerRequest {
            request: LimitAnswer {
                account,
                answer: answer.to_owned(),
            },
        };
        self.call::<spending_limit::client::AnswerEndpoint>(&request)
            .await
    }

    /// What a machine is known by, however its name is used later. It is the identifier, unless its
    /// provider makes that from the name.
    pub async fn identity(&self, machine: &Machine) -> Result<String, String> {
        if !self.serves.contains(identity::INTERFACE_ID_STR) {
            return Ok(machine.id.clone());
        }
        let id = machine.id.clone();
        let request = identity::client::IdentifyRequest {
            request: MachineRequest { id },
        };
        let answer = self
            .call::<identity::client::IdentifyEndpoint>(&request)
            .await?;
        Ok(answer.identity)
    }

    /// Why one of its machines is to be left alone while nobody asks for it, if so.
    pub async fn left_alone(&self, id: &str) -> Result<Option<String>, String> {
        if !self.serves.contains(looks::INTERFACE_ID_STR) {
            return Ok(None);
        }
        let request = MachineRequest { id: id.to_owned() };
        let request = looks::client::MayLookRequest { request };
        let answer = self
            .call::<looks::client::MayLookEndpoint>(&request)
            .await?;
        Ok(answer.leave)
    }

    /// A change of one of its machines, for what was reserved for that. Limits then count the
    /// machine as it was, which must not stop what was done.
    fn note(&self, id: &str, note: impl FnOnce(&Starts, &str) -> Result<(), String>) {
        if let Err(error) = note(&Starts::here(), &self.info.provider_id) {
            eprintln!("{id}: limits do not know what was done with it: {error}");
        }
    }

    /// What a look at a machine printed, for its size and that of later ones.
    pub fn note_use(&self, id: &str, output: &str) {
        if let Some(reading) = Reading::read(output) {
            short::note(&self.info.provider_id, id, &reading, short::now());
            self.note(id, |starts, own| starts.uses(own, id, reading));
        }
    }

    /// An agent has a task on a machine.
    pub fn note_task(&self, id: &str) {
        self.note(id, |starts, own| starts.has_task(own, id));
    }

    pub async fn extend(&self, id: &str, lifetime_seconds: u64) -> Result<Machine, String> {
        self.may(Ability::Extend, Some(lifetime_seconds))?;
        let request = MachineExtendRequest {
            id: id.to_owned(),
            lifetime_seconds,
        };
        let machine = self
            .call::<api::ExtendEndpoint>(&api::ExtendRequest { request })
            .await?;
        self.runs(id, lifetime_seconds);
        Ok(self.here(machine))
    }

    /// Start a machine, unless the provider first wants the user to know something, such as that it
    /// might cost money. With `agreed`, the user knows.
    ///
    /// # Errors
    /// It was not started, or nobody knows whether it was.
    pub async fn start(
        &self,
        machine: &Machine,
        lifetime_seconds: u64,
        agreed: bool,
    ) -> Result<Begun, String> {
        self.may(Ability::Start, Some(lifetime_seconds))?;
        let id = machine.id.clone();
        let started = if self.serves.contains(starting::INTERFACE_ID_STR) {
            let request = StartRequest {
                id: id.clone(),
                lifetime_seconds,
                agreed,
            };
            let request = starting::client::StartRequest { request };
            let answer = self.call::<starting::client::StartEndpoint>(&request);
            match answer.await? {
                StartResult {
                    started: Some(started),
                    ..
                } => started,
                StartResult { ask: Some(ask), .. } => {
                    return Ok(Begun::Asks(self.says(&printable(&ask))));
                }
                _ => return Err(self.says("it did not say whether it started the machine")),
            }
        } else {
            let request = MachineExtendRequest {
                id: id.clone(),
                lifetime_seconds,
            };
            self.call::<api::StartEndpoint>(&api::StartRequest { request })
                .await?
        };
        self.runs(&id, lifetime_seconds);
        Ok(Begun::On(self.here(started)))
    }

    /// The sizes that a machine can be started with instead, unless its service cannot do that.
    pub async fn sizes_for(&self, id: &str) -> Option<Result<OtherSizes, String>> {
        if !self.serves.contains(resize::INTERFACE_ID_STR) {
            return None;
        }
        let request = MachineRequest { id: id.to_owned() };
        let request = resize::client::SizesForRequest { request };
        Some(
            self.call::<resize::client::SizesForEndpoint>(&request)
                .await,
        )
    }

    /// As [`Self::start`], with another size.
    ///
    /// # Errors
    /// It was not started, or nobody knows whether it was.
    pub async fn start_sized(
        &self,
        machine: &Machine,
        size: &str,
        lifetime_seconds: u64,
        agreed: bool,
    ) -> Result<Begun, String> {
        self.may(Ability::Start, Some(lifetime_seconds))?;
        let request = SizedStart {
            id: machine.id.clone(),
            size: size.to_owned(),
            lifetime_seconds,
            agreed,
        };
        let request = resize::client::StartSizedRequest { request };
        let answer = self.call::<resize::client::StartSizedEndpoint>(&request);
        match answer.await? {
            SizedResult {
                started: Some(started),
                ..
            } => {
                self.runs(&machine.id, lifetime_seconds);
                Ok(Begun::On(self.here(started)))
            }
            SizedResult { ask: Some(ask), .. } => Ok(Begun::Asks(self.says(&printable(&ask)))),
            _ => Err(self.says("it did not say whether it started the machine")),
        }
    }

    fn runs(&self, id: &str, seconds: u64) {
        let now = crate::cli::now();
        self.note(id, |starts, own| starts.runs(own, id, now, now + seconds));
    }

    pub async fn stop(&self, id: &str) -> Result<Machine, String> {
        self.may(Ability::Stop, None)?;
        self.channels.end(id);
        let request = MachineRequest { id: id.to_owned() };
        let machine = self
            .call::<api::StopEndpoint>(&api::StopRequest { request })
            .await?;
        self.note(id, |starts, own| starts.is_off(own, id, crate::cli::now()));
        crate::placement::told::forget_room(&self.info.provider_id);
        Ok(self.here(machine))
    }

    pub async fn delete(&self, id: &str) -> Result<(), String> {
        self.has_no_broker(id).await?;
        self.channels.end(id);
        let request = MachineRequest { id: id.to_owned() };
        self.call::<api::DeleteEndpoint>(&api::DeleteRequest { request })
            .await?;
        self.note(id, |starts, own| starts.is_gone(own, id, crate::cli::now()));
        crate::placement::told::forget_room(&self.info.provider_id);
        Ok(())
    }

    pub async fn reach(&self, id: &str, terminal: bool) -> Result<MachineCommand, String> {
        let request = MachineCommandRequest {
            id: id.to_owned(),
            terminal,
        };
        self.call::<api::ReachEndpoint>(&api::ReachRequest { request })
            .await
    }

    /// Ask the service whether everything works.
    pub async fn check(&self) -> Result<AccountCheck, String> {
        self.able(Ability::Check, None)?;
        self.call::<account_api::CheckEndpoint>(&()).await
    }

    /// What is left to use there. Only one that [tells it](Self::tells_allowance) can.
    pub async fn allowance(&self) -> Result<MachineAllowance, String> {
        self.call::<allowances::client::AllowanceEndpoint>(&())
            .await
    }

    /// The program that signs in, with a token from its standard input or in a terminal.
    pub async fn sign_in(&self, token: bool) -> Result<MachineCommand, String> {
        self.may(Ability::SignIn, None)?;
        let request = SignInRequest { token };
        self.call::<account_api::SignInEndpoint>(&account_api::SignInRequest { request })
            .await
    }

    /// Returns what is no longer possible, where that is told.
    pub async fn sign_out(&self) -> Result<Option<String>, String> {
        self.may(Ability::SignOut, None)?;
        let out = self.call::<account_api::SignOutEndpoint>(&()).await;
        out.map(|out| out.note)
    }

    /// The machine may have another identifier then.
    pub async fn rename(&self, id: &str, name: &str) -> Result<Machine, String> {
        self.may(Ability::Rename, None)?;
        self.channels.end(id);
        let request = RenameRequest {
            id: id.to_owned(),
            name: name.to_owned(),
        };
        let machine = self
            .call::<care_api::RenameEndpoint>(&care_api::RenameRequest { request })
            .await
            .map(told)?;
        self.note(id, |starts, own| {
            starts.is_now(own, id, &machine.id, &machine.name)
        });
        Ok(machine)
    }

    pub async fn recover(&self, id: &str) -> Result<Machine, String> {
        self.may(Ability::Recover, None)?;
        self.channels.end(id);
        let request = MachineRequest { id: id.to_owned() };
        self.call::<care_api::RecoverEndpoint>(&care_api::RecoverRequest { request })
            .await
            .map(|machine| self.here(machine))
    }

    pub async fn usage(&self, id: &str) -> Result<MachineUsage, String> {
        self.able(Ability::Usage, None)?;
        let request = MachineRequest { id: id.to_owned() };
        self.call::<care_api::UsageEndpoint>(&care_api::UsageRequest { request })
            .await
    }

    pub async fn logs(&self, id: &str, lines: u32) -> Result<Vec<String>, String> {
        self.able(Ability::Logs, None)?;
        let id = id.to_owned();
        let request = LogRequest { id, lines };
        self.call::<care_api::LogsEndpoint>(&care_api::LogsRequest { request })
            .await
            .map(|log| log.lines)
    }

    /// Until when the disks of its stopped machines are kept.
    pub async fn kept(&self) -> Result<Vec<KeptMachine>, String> {
        self.able(Ability::Kept, None)?;
        let kept = self.call::<care_api::KeptEndpoint>(&()).await;
        kept.map(|kept| kept.machines)
    }

    pub async fn snapshots(&self) -> Result<Vec<Snapshot>, String> {
        self.able(Ability::Snapshots, None)?;
        self.call::<snapshots_api::ListSnapshotsEndpoint>(&())
            .await
            .map(|list| list.snapshots)
    }

    pub async fn save_snapshot(&self, id: &str, name: &str) -> Result<Snapshot, String> {
        self.may(Ability::Snapshots, None)?;
        let request = SnapshotSaveRequest {
            id: id.to_owned(),
            name: name.to_owned(),
        };
        self.call::<snapshots_api::SaveSnapshotEndpoint>(&snapshots_api::SaveSnapshotRequest {
            request,
        })
        .await
    }

    pub async fn delete_snapshot(&self, name: &str) -> Result<(), String> {
        self.may(Ability::Snapshots, None)?;
        let name = name.to_owned();
        self.call::<snapshots_api::DeleteSnapshotEndpoint>(&snapshots_api::DeleteSnapshotRequest {
            request: SnapshotRequest { name },
        })
        .await
        .map(drop)
    }

    pub async fn create_from_snapshot(
        &self,
        name: String,
        machine: MachineCreateRequest,
    ) -> Result<Machine, String> {
        self.may(Ability::Snapshots, None)?;
        self.may(Ability::Create, Some(machine.lifetime_seconds))?;
        self.call::<snapshots_api::CreateFromSnapshotEndpoint>(
            &snapshots_api::CreateFromSnapshotRequest {
                request: SnapshotCreateRequest { name, machine },
            },
        )
        .await
        .map(told)
    }

    /// Run an action that it declared.
    pub async fn act(&self, request: ActionRequest) -> Result<ActionResult, String> {
        self.call::<actions_api::ActEndpoint>(&actions_api::ActRequest { request })
            .await
    }

    async fn call<E: TypedServiceEndpoint>(
        &self,
        request: &E::Request,
    ) -> Result<E::Response, String> {
        call::<E>(self.host, &self.plugin_id, request)
            .await
            .map_err(|error| self.says(&error.message))
    }
}

/// How long a provider's answer counts that a machine may be looked at. Some count requests.
pub const MAY_LOOK: Duration = Duration::from_mins(1);

/// Between a plugin's identifier, which never has it, and that of one of its entries.
const ENTRY: char = '/';

/// Ask a plugin, or one of its entries.
async fn invoke(host: &dyn Host, plugin_id: &str, request: ServiceRequest) -> ServiceResponse {
    let Some((plugin_id, entry)) = plugin_id.split_once(ENTRY) else {
        return host.invoke(plugin_id.to_owned(), request).await;
    };
    // Every question passes here, and most have no use for the room that this takes.
    Box::pin(ask_entry(host, plugin_id, entry, request)).await
}

async fn ask_entry(
    host: &dyn Host,
    plugin_id: &str,
    entry: &str,
    request: ServiceRequest,
) -> ServiceResponse {
    let request = entries::client::AskRequest {
        request: EntryRequest {
            entry: entry.to_owned(),
            interface_id: request.interface_id,
            operation: request.operation,
            request: request.payload,
        },
    };
    let answer = bcode_plugin_sdk::call_endpoint::<entries::client::AskEndpoint, _, _>(
        |request: ServiceRequest| host.invoke(plugin_id.to_owned(), request),
        &request,
    );
    match answer.await {
        Ok(answer) => ServiceResponse {
            payload: answer.response,
            error: None,
        },
        Err(error) => ServiceResponse {
            payload: Vec::new(),
            error: Some(error),
        },
    }
}

/// Each entry of a plugin that has several, in place of the plugin. One that cannot name them is
/// asked as if it had none, and then tells what is wrong.
async fn with_entries(host: &dyn Host, mut plugin: Plugin) -> Vec<Plugin> {
    let (plugin_id, serves) = &plugin;
    if !serves.contains(entries::INTERFACE_ID_STR) {
        return vec![plugin];
    }
    let told = call::<entries::client::EntriesEndpoint>(host, plugin_id, &());
    let Ok(list) = in_time(told).await else {
        plugin.1.insert(contract::INTERFACE_ID_STR.to_owned());
        return vec![plugin];
    };
    let fits = |id: &str| {
        let word = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
        (1..=64).contains(&id.len()) && id.bytes().all(word)
    };
    let named = list.entries.into_iter().filter(|entry| fits(&entry.id));
    let entries = named.map(|entry| {
        let key = format!("{plugin_id}{ENTRY}{}", entry.id);
        (key, entry.interfaces.into_iter().collect())
    });
    // What it serves for other things than machines stays the plugin's own.
    let mut own = serves.clone();
    own.remove(contract::INTERFACE_ID_STR);
    entries.chain([(plugin_id.clone(), own)]).collect()
}

/// Call one operation of a selected plugin.
pub async fn call<E: TypedServiceEndpoint>(
    host: &dyn Host,
    plugin_id: &str,
    request: &E::Request,
) -> Result<E::Response, ServiceError> {
    bcode_plugin_sdk::call_endpoint::<E, _, _>(
        |request: ServiceRequest| invoke(host, plugin_id, request),
        request,
    )
    .await
}

/// The enabled providers.
pub async fn enabled(client: &BcodeClient) -> Result<Providers<'_>, String> {
    let services = client
        .plugin_services()
        .await
        .map_err(|error| error.to_string())?;
    let mut plugins = BTreeMap::<String, BTreeSet<String>>::new();
    for service in services {
        let serves = plugins.entry(service.plugin_id).or_default();
        serves.insert(service.interface_id);
    }
    let plugins = plugins
        .into_iter()
        .map(|plugin| with_entries(client, plugin));
    Ok(Providers::new(client, join_all(plugins).await.concat()))
}

/// The provider to make a machine with, or with `existing` to add a computer with: the named one,
/// or the only one that is ready.
pub async fn choose<'a, 'b>(
    providers: &'b Providers<'a>,
    named: Option<&str>,
    existing: bool,
) -> Result<&'b Provider<'a>, String> {
    let named_one = |one: &&&Provider<'_>| Some(&*one.info.provider_id) == named;
    if let Some(provider) = providers.all().await.iter().find(named_one) {
        providers.signed_in(provider).await?;
    }
    let mut providers = providers.all().await;
    if existing {
        if let Some(provider) = providers.iter().find(named_one)
            && let Some(reason) = provider.lists_itself()
        {
            return Err(reason);
        }
        // The list of some is not Bcode's, such as that of another program.
        providers.retain(|one| one.lists_itself().is_none());
    }
    let infos: Vec<_> = providers.iter().map(|provider| &provider.info).collect();
    choose_index(&infos, named, existing).map(|index| providers[index])
}

fn choose_index(
    providers: &[&MachineProviderInfo],
    named: Option<&str>,
    existing: bool,
) -> Result<usize, String> {
    let explain = |info: &MachineProviderInfo| {
        info.problem
            .as_ref()
            .map(|problem| format!("{} is not ready: {problem}", info.display_name))
    };
    if let Some(named) = named {
        let index = providers
            .iter()
            .position(|info| info.provider_id == named)
            .ok_or_else(|| {
                let known: Vec<_> = providers.iter().map(|info| &*info.provider_id).collect();
                format!(
                    "no machine provider is called {named} (available: {})",
                    known.join(", ")
                )
            })?;
        let info = providers[index];
        return match explain(info) {
            Some(problem) => Err(problem),
            None if info.existing == existing => Ok(index),
            None if existing => Err(format!(
                "{} makes its own machines; use `bcode machine create`",
                info.display_name
            )),
            None => Err(format!(
                "{} machines are computers you already have; use `bcode machine add`",
                info.display_name
            )),
        };
    }
    let fitting: Vec<_> = (0..providers.len())
        .filter(|index| providers[*index].existing == existing)
        .collect();
    let ready: Vec<_> = fitting
        .iter()
        .copied()
        .filter(|index| providers[*index].problem.is_none())
        .collect();
    match ready[..] {
        [index] => Ok(index),
        [] if fitting.is_empty() => Err("no machine provider plugin is enabled".to_owned()),
        [] => Err(fitting
            .iter()
            .filter_map(|index| explain(providers[*index]))
            .collect::<Vec<_>>()
            .join("\n")),
        _ => Err(format!(
            "choose a provider with --provider: {}",
            ready
                .iter()
                .map(|index| &*providers[*index].provider_id)
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: &str, problem: Option<&str>) -> MachineProviderInfo {
        MachineProviderInfo {
            provider_id: id.into(),
            display_name: id.to_uppercase(),
            problem: problem.map(str::to_owned),
            not_set_up: false,
            existing: false,
            no_copies: false,
            disposable: false,
        }
    }

    #[test]
    fn the_only_ready_provider_is_chosen_and_a_choice_is_never_guessed() {
        let (one, two, out) = (
            info("one", None),
            info("two", None),
            info("out", Some("sign in")),
        );
        assert_eq!(choose_index(&[&out, &one], None, false), Ok(1));
        assert_eq!(choose_index(&[&one, &two], Some("two"), false), Ok(1));
        assert!(choose_index(&[&one, &two], None, false).is_err());
        assert!(choose_index(&[&one], Some("missing"), false).is_err());
        for named in [None, Some("out")] {
            let error = choose_index(&[&out], named, false).expect_err("not ready");
            assert_eq!(error, "OUT is not ready: sign in");
        }
        assert!(choose_index(&[], None, false).is_err());
    }

    #[test]
    fn existing_computers_are_added_and_never_created() {
        let service = info("service", None);
        let mut own = info("own", None);
        own.existing = true;
        let both = [&service, &own];
        assert_eq!(choose_index(&both, None, false), Ok(0));
        assert_eq!(choose_index(&both, None, true), Ok(1));
        assert!(choose_index(&both, Some("own"), false).is_err());
        assert!(choose_index(&both, Some("service"), true).is_err());
        assert!(choose_index(&[&service], None, true).is_err());
    }
}

#[cfg(test)]
#[path = "entries_tests.rs"]
mod entries_tests;
