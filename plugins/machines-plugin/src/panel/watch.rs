//! Following the machines: who asks the providers and the machines, and when.
//!
//! Machines are asked at the same time and each by itself, so that a slow one holds no other up.
//! What one of them told stays shown until it tells something newer.
//!
//! An open panel wakes no machine that sleeps, and keeps none awake that could sleep. Only what
//! the provider and the records say is looked up again and again. A machine is connected to only
//! while it runs, which its provider is asked right before unless the machine itself answered just
//! now. Where machines can sleep, one on which no agent works is looked at once and then left
//! alone, without a connection, until the user does something with it or looks again. The same goes
//! for one that its provider wants left alone, for as long as it does.
use super::{
    fleet,
    look::{self, Found},
};
use crate::{
    choose::{self, AT_ONCE, LOOKS_AT_ONCE},
    config::Settings,
    find,
    overview::kept_until,
    placement::starts::Starts,
    providers::{self, MAY_LOOK, Provider, Providers},
    record::{self, Record},
    runs, sizing,
};
use bcode_client::{BcodeClient, DaemonAvailability};
use bcode_machine_models::{
    AgentState, Machine, MachineAllowance, MachineLook, MachineProviderInfo, MachineState, Offers,
    runs::{self as runs_api, Run},
};
use bcode_machines_ui::{
    FeedEvent, FeedState, Redraw,
    models::{Conversation, Fleet, MachineKey, Reach, Sample},
};
use bcode_session_models::SessionId;
use futures_util::{
    future::{BoxFuture, join_all},
    stream::{BoxStream, FuturesUnordered, StreamExt as _},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};
use tokio::sync::{Notify, mpsc};

/// Between two questions to the providers. Some count requests.
const LIST_EVERY: Duration = Duration::from_secs(20);
/// The same while a machine starts or stops.
const LIST_SOON: Duration = Duration::from_secs(4);
/// How often in a row a provider that did not tell its machines is asked again that soon. It may only
/// have been slow, or begun just now. After that it is not hurried.
const SOON_AGAIN: u8 = 3;
/// Between two looks at a machine on which an agent works.
const LOOK_EVERY: Duration = Duration::from_secs(5);
/// Between two looks at any other machine, and at one that did not answer.
const LOOK_SELDOM: Duration = Duration::from_secs(15);
/// Between two looks at the checkouts of a machine.
const CHECKOUTS_EVERY: Duration = Duration::from_mins(1);
/// Between two questions to a provider that cannot be used, whether it can be by now.
const RENEW_EVERY: Duration = Duration::from_mins(1);
/// Between two reads of a conversation.
const TALK_EVERY: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 2000 });
/// A machine that answered this long ago has not fallen asleep since.
const STILL_AWAKE: Duration = Duration::from_secs(10);
/// How long a machine is looked at after the user did something with it, since an agent may take a
/// while to begin.
const ATTENDED: Duration = Duration::from_mins(1);
const TICK: Duration = Duration::from_millis(500);
/// A machine that did not answer for so long mostly waits, and holds no other up any more.
const SLOW: Duration = Duration::from_secs(5);
/// A daemon that takes longer than this to answer is told of as what the panel waits for.
const PROMPT: Duration = Duration::from_secs(1);
/// How long what was told is collected before it is shown, since many answer at about the same time.
const TOGETHER: Duration = Duration::from_millis(100);
/// How many samples of its use are kept of a machine.
const SAMPLES: usize = 400;

/// The daemon that knows the providers. A provider may take its time, and would go on after this
/// gave up. Nothing here submits model work, so the caller's account selection is irrelevant.
static DAEMON: LazyLock<BcodeClient> = LazyLock::new(|| {
    let client = BcodeClient::default_endpoint_without_runtime_context();
    let patience = client.request_timeout().max(crate::cli::PROVIDER_LIMIT);
    client.with_request_timeout(patience)
});

/// What is known of one machine.
pub struct One {
    pub machine: Machine,
    pub record: Option<Record>,
    /// What it has too little of, and what is done about that.
    pub short: Option<String>,
    /// What it is made of.
    pub layers: Vec<String>,
    /// Until when its disk is kept while it is off, where that ends.
    pub kept_until: Option<u64>,
    /// Why it is still there although nobody needs it.
    pub needless: Option<String>,
    /// Whether it wakes when it is used. Only the user does that.
    pub asleep: bool,
    /// Whether it falls asleep when nobody uses it.
    can_sleep: bool,
    /// The plugin of its provider.
    plugin: String,
    pub found: Found,
    pub reach: Reach,
    pub history: Vec<Sample>,
    /// Why its provider wants it left alone, if so.
    pub leave: Option<String>,
    /// Until when its provider need not be asked again whether it may be looked at.
    may_look: Option<Instant>,
    /// The user wants to know it now, whatever its provider says.
    wanted: bool,
    /// Since when it is being looked at.
    looking: Option<Instant>,
    /// Nothing when it is left alone, so that it can fall asleep.
    next_look: Option<Instant>,
    next_checkouts: Instant,
    /// When it answered last.
    answered: Option<Instant>,
    /// How many looks at it succeeded.
    looks: u64,
    /// Until when an agent may begin with what the user asked for.
    attended: Option<Instant>,
    /// The conversations that were read since the last look.
    read: BTreeMap<SessionId, Result<Conversation, String>>,
}

impl One {
    /// One of which nothing is known yet but what it told before.
    pub fn new(
        machine: Machine,
        plugin: String,
        can_sleep: bool,
        kept: Option<MachineLook>,
    ) -> Self {
        let now = Instant::now();
        Self {
            machine,
            record: None,
            short: None,
            layers: Vec::new(),
            kept_until: None,
            needless: None,
            asleep: false,
            can_sleep,
            plugin,
            found: Found {
                look: kept,
                ..Found::default()
            },
            reach: Reach::Unasked,
            history: Vec::new(),
            leave: None,
            may_look: None,
            wanted: false,
            looking: None,
            next_look: Some(now),
            next_checkouts: now,
            answered: None,
            looks: 0,
            attended: None,
            read: BTreeMap::new(),
        }
    }

    /// When it was last looked at, if it is left alone since then.
    pub fn left_alone_since(&self) -> Option<u64> {
        let look = self.found.look.as_ref()?;
        let alone = self.machine.state == MachineState::Running && self.is_left_alone();
        alone.then_some(look.observed_at_ms / 1000)
    }

    /// Whether nobody looks at it now.
    const fn is_left_alone(&self) -> bool {
        self.next_look.is_none() || self.leave.is_some()
    }

    fn is_attended(&self) -> bool {
        self.attended.is_some_and(|until| Instant::now() < until)
    }

    /// Whether looking at it again would only keep it awake.
    fn may_rest(&self, found: &Found) -> bool {
        // An agent that waits for somebody needs no machine meanwhile.
        let works = |state: &AgentState| {
            state.is_busy() && !matches!(state, AgentState::NeedsAnswer { .. })
        };
        let mut agents = found.look.iter().flat_map(|look| &look.agents);
        self.can_sleep && !self.is_attended() && !agents.any(|agent| works(&agent.state))
    }
}

/// What is known of one provider.
pub struct Known {
    pub info: MachineProviderInfo,
    pub offers: Offers,
    /// Why it could not say what it offers.
    pub undeclared: Option<String>,
    pub lacks_sign_in: bool,
    /// Why its machines may be missing.
    pub problem: Option<String>,
    pub allowance: Option<MachineAllowance>,
}

/// What was found out so far.
#[derive(Default)]
pub struct Seen {
    pub machines: BTreeMap<MachineKey, One>,
    pub providers: Vec<Known>,
    /// How many lists in a row did not have the machines of every provider.
    pub lacking: u8,
    /// The commands that this computer runs on machines.
    pub runs: Vec<Run>,
}

impl Seen {
    /// Take in what the providers told. A provider that failed keeps the machines it had.
    fn take_list(&mut self, listed: Listed) {
        let now = Instant::now();
        let mut machines = BTreeMap::new();
        for item in listed.machines {
            let machine = item.machine;
            let before = self.machines.remove(&item.key);
            let mut one = before.unwrap_or_else(|| {
                One::new(machine.clone(), item.plugin, item.can_sleep, item.kept)
            });
            if one.machine.state != machine.state {
                one.next_look = Some(now);
                one.reach = Reach::Unasked;
                one.leave = None;
                one.may_look = None;
            }
            one.machine = machine;
            one.record = item.record;
            one.short = item.short;
            one.layers = item.layers;
            one.kept_until = item.kept_until;
            one.needless = item.needless;
            one.asleep = item.asleep;
            one.can_sleep = item.can_sleep;
            machines.insert(item.key, one);
        }
        let failed = |key: &MachineKey| {
            listed
                .providers
                .iter()
                .any(|one| one.info.provider_id == key.provider && one.problem.is_some())
        };
        let kept = std::mem::take(&mut self.machines);
        machines.extend(kept.into_iter().filter(|(key, _)| failed(key)));
        self.machines = machines;
        self.providers = listed.providers;
        // One that cannot be used at all is asked anew by itself, and needs the user.
        let lacks = |one: &Known| one.problem.is_some() && one.info.problem.is_none();
        self.lacking = if self.providers.iter().any(lacks) {
            self.lacking.saturating_add(1)
        } else {
            0
        };
    }

    /// When the providers are to be asked the next time.
    fn next_list(&self) -> Duration {
        if self.is_changing() || (1..=SOON_AGAIN).contains(&self.lacking) {
            LIST_SOON
        } else {
            LIST_EVERY
        }
    }

    /// Take in what a machine told. It told nothing when it did not run any more.
    fn take_look(&mut self, key: &MachineKey, result: Result<Looked, String>) {
        let Some(one) = self.machines.get_mut(key) else {
            return;
        };
        one.looking = None;
        if let Ok(Looked::Left(why)) = result {
            one.leave = Some(why);
            one.may_look = None;
            // Its provider may think otherwise by then.
            one.next_look = Some(Instant::now() + MAY_LOOK);
            return;
        }
        one.wanted = false;
        let mut soon = false;
        let mut rests = false;
        match result {
            Ok(Looked::Off | Looked::Left(_)) => {}
            Ok(Looked::Found(found)) => {
                one.leave = None;
                one.reach = Reach::Reached;
                one.looks += 1;
                one.answered = Some(Instant::now());
                one.read.clear();
                rests = one.may_rest(&found);
                if let Some(look) = &found.look {
                    soon = look.agents.iter().any(|agent| agent.state.is_busy());
                    let now = look.observed_at_ms / 1000;
                    if let Some(usage) = fleet::usage(&look.resources) {
                        one.history.push(usage.sample(now));
                        let beyond = one.history.len().saturating_sub(SAMPLES);
                        one.history.drain(..beyond);
                    }
                }
                one.found = *found;
            }
            Err(error) => one.reach = Reach::Unreachable(super::talk::brief(&error, 300)),
        }
        let pause = if soon { LOOK_EVERY } else { LOOK_SELDOM };
        one.next_look = (!rests).then(|| Instant::now() + pause);
    }

    /// The machines to look at now, and whether at their checkouts too. Each look takes a
    /// connection and a program here, so that only some are under way at once, as with the
    /// commands. Those that wait longest come first.
    fn due(&mut self) -> Vec<(MachineKey, bool)> {
        let now = Instant::now();
        let looking = self.machines.values().filter_map(|one| one.looking);
        let (slow, quick): (Vec<_>, Vec<_>) =
            looking.partition(|since| now.duration_since(*since) >= SLOW);
        let free = AT_ONCE
            .saturating_sub(quick.len())
            .min(LOOKS_AT_ONCE.saturating_sub(quick.len() + slow.len()));
        let mut due: Vec<_> = (self.machines.iter_mut())
            .filter(|(_, one)| {
                one.machine.state == MachineState::Running
                    && one.looking.is_none()
                    && one.next_look.is_some_and(|next| next <= now)
            })
            .collect();
        due.sort_by_key(|(_, one)| one.next_look);
        due.truncate(free);
        let due = due.into_iter().map(|(key, one)| {
            one.looking = Some(now);
            let thorough = one.next_checkouts <= now;
            if thorough {
                one.next_checkouts = now + CHECKOUTS_EVERY;
            }
            (key.clone(), thorough)
        });
        due.collect()
    }

    fn is_changing(&self) -> bool {
        let mut machines = self.machines.values();
        machines.any(|one| {
            matches!(
                one.machine.state,
                MachineState::Starting | MachineState::Stopping
            )
        })
    }
}

/// When the commands on machines are asked for again that nobody told.
const RUNS_AGAIN: Duration = Duration::from_secs(2);

/// Whether the commands on machines are to be asked for.
#[derive(Default)]
struct Commands {
    /// Tells when they changed.
    changes: Option<BoxStream<'static, ()>>,
    changed: bool,
    /// Whether they are being asked for.
    asks: bool,
    /// Nobody told them the last time.
    failed: bool,
}

impl Commands {
    /// The question for them, when they changed and nobody asks yet.
    fn question(&mut self, watch: &Arc<Watch>) -> Option<BoxFuture<'static, Answer>> {
        if !self.changed || self.asks {
            return None;
        }
        (self.changed, self.asks) = (false, true);
        let watch = Arc::clone(watch);
        let pause = if self.failed {
            RUNS_AGAIN
        } else {
            Duration::ZERO
        };
        Some(Box::pin(async move {
            tokio::time::sleep(pause).await;
            Answer::Runs(watch.runs_now().await)
        }))
    }

    /// Take in whether they were told. They are asked for once more when not. After that, only the next change
    /// tells whether it is worth it.
    const fn told(&mut self, is_told: bool) {
        self.asks = false;
        self.changed |= !is_told && !self.failed;
        self.failed = !is_told;
    }

    /// Returns when they changed.
    async fn change(&mut self) {
        let change = match &mut self.changes {
            Some(changes) => changes.next().await,
            None => None,
        };
        if change.is_none() {
            std::future::pending::<()>().await;
        }
        self.changed = true;
    }
}

/// Everything that asks the daemon and the machines.
#[derive(Default)]
pub struct Watch {
    seen: Mutex<Seen>,
    providers: tokio::sync::Mutex<Option<(Arc<Providers<'static>>, Instant)>>,
    /// Something was done, so that everything is to be looked at again.
    again: Notify,
    /// The user wants to know it anew, also from the providers.
    renew: std::sync::atomic::AtomicBool,
    /// The user wants to know it of every machine, also of those that are left alone.
    all: std::sync::atomic::AtomicBool,
}

/// What came of a look at a machine.
#[derive(Debug)]
enum Looked {
    /// It does not run any more.
    Off,
    /// Its provider wants it left alone, for this reason.
    Left(String),
    Found(Box<Found>),
}

/// What came of asking.
enum Answer {
    Listed(Result<Listed, String>),
    Looked(MachineKey, Result<Looked, String>),
    Runs(Result<Vec<Run>, String>),
}

struct Item {
    key: MachineKey,
    machine: Machine,
    plugin: String,
    record: Option<Record>,
    short: Option<String>,
    layers: Vec<String>,
    kept_until: Option<u64>,
    needless: Option<String>,
    asleep: bool,
    can_sleep: bool,
    /// The last look at it from this computer, when it is new here.
    kept: Option<MachineLook>,
}

struct Listed {
    machines: Vec<Item>,
    providers: Vec<Known>,
}

/// What `bcode machine` calls a machine.
pub struct Called {
    pub name: String,
    /// Whether that is how the user would call it.
    pub is_name: bool,
    /// The option that rules every other machine out.
    pub only: String,
}

/// The way to one machine.
pub struct Way {
    providers: Arc<Providers<'static>>,
    plugin: String,
    pub machine: Machine,
}

impl Way {
    pub async fn provider(&self) -> Result<&Provider<'static>, String> {
        let provider = self.providers.of(&self.plugin).await;
        provider.ok_or_else(|| "its provider is not enabled any more".to_owned())
    }
}

impl Watch {
    /// Look at what is known. This must not wait for anything.
    pub fn read<T>(&self, look: impl FnOnce(&Seen) -> T) -> T {
        look(&self.seen.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn change<T>(&self, change: impl FnOnce(&mut Seen) -> T) -> T {
        change(&mut self.seen.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Look at everything again soon.
    pub fn look_again(&self) {
        self.again.notify_one();
    }

    /// The user does something with this machine, which is no longer left alone then.
    pub fn attend(&self, key: &MachineKey) {
        self.change(|seen| {
            if let Some(one) = seen.machines.get_mut(key) {
                one.attended = Some(Instant::now() + ATTENDED);
            }
        });
    }

    /// Look at every machine that runs, also at those that are left alone.
    pub fn look_at_all(&self) {
        self.all.store(true, std::sync::atomic::Ordering::Relaxed);
        self.renew();
    }

    /// The same, and ask the providers anew whether they can be used.
    pub fn renew(&self) {
        self.renew.store(true, std::sync::atomic::Ordering::Relaxed);
        self.look_again();
    }

    /// The enabled providers, whose connections to machines are kept.
    pub async fn providers(&self) -> Result<Arc<Providers<'static>>, String> {
        let mut known = self.providers.lock().await;
        let wanted = self.renew.swap(false, std::sync::atomic::Ordering::Relaxed);
        if let Some((providers, since)) = &*known
            && !wanted
        {
            let fine = since.elapsed() < RENEW_EVERY || {
                let all = providers.all().await;
                !all.is_empty()
                    && all
                        .iter()
                        .all(|one| one.info.problem.is_none() && one.undeclared.is_none())
            };
            if fine {
                return Ok(Arc::clone(providers));
            }
        }
        let earlier = known.as_ref().map(|(providers, _)| &**providers);
        let providers = providers::enabled(&DAEMON).await?.quietly_after(earlier);
        let providers = Arc::new(providers);
        *known = Some((Arc::clone(&providers), Instant::now()));
        drop(known);
        Ok(providers)
    }

    /// Whether the daemon answers promptly, or did already. This starts none.
    async fn daemon_answers(&self) -> bool {
        let answers = async {
            if self.providers.lock().await.is_some() {
                return true;
            }
            let client = DAEMON.clone();
            let client = client.with_daemon_availability(DaemonAvailability::RequireRunning);
            client.ping().await.is_ok()
        };
        tokio::time::timeout(PROMPT, answers).await.unwrap_or(false)
    }

    /// The machine as it was listed last.
    fn machine(&self, key: &MachineKey) -> Result<(String, Machine), String> {
        self.read(|seen| {
            let one = seen.machines.get(key)?;
            Some((one.plugin.clone(), one.machine.clone()))
        })
        .ok_or_else(|| "there is no such machine any more".to_owned())
    }

    /// A machine's name, after its provider.
    pub fn name(&self, key: &MachineKey) -> Result<String, String> {
        let (_, machine) = self.machine(key)?;
        Ok(format!("{}/{}", key.provider, machine.name))
    }

    /// How `bcode machine` is told of a machine, so that no other is meant.
    pub fn called(&self, key: &MachineKey) -> Result<Called, String> {
        let (_, machine) = self.machine(key)?;
        // Its identifier tells which one it is. A name that reads like something else, such as a
        // pattern or a path, is left out.
        let is_name = crate::cli::check_name(&machine.name).is_ok();
        let name = if is_name { &*machine.name } else { "machine" };
        Ok(Called {
            name: format!("{}/{name}", key.provider),
            is_name,
            only: format!("--machine-id={}", key.id),
        })
    }

    /// What reaches a machine.
    pub async fn way(&self, key: &MachineKey) -> Result<Way, String> {
        let (plugin, machine) = self.machine(key)?;
        Ok(Way {
            providers: self.providers().await?,
            plugin,
            machine,
        })
    }

    /// As [`Self::way`], with the machine as it is now when it may have fallen asleep since it was
    /// listed. Asking its provider does not wake it.
    pub async fn way_now(&self, key: &MachineKey) -> Result<Way, String> {
        let mut way = self.way(key).await?;
        let may_sleep = self.read(|seen| {
            let one = seen.machines.get(key);
            one.is_some_and(|one| {
                let answered = one.answered.map(|answered| answered.elapsed());
                one.can_sleep && answered.is_none_or(|ago| ago > STILL_AWAKE)
            })
        });
        if may_sleep {
            way.machine = way.provider().await?.get(&way.machine.id).await?;
        }
        Ok(way)
    }

    /// End the connection to a machine that is left alone.
    pub fn let_go(&self, key: &MachineKey, provider: &Provider<'_>) {
        let alone = |seen: &Seen| {
            let one = seen.machines.get(key);
            one.is_some_and(|one| one.leave.is_some() || one.can_sleep && one.next_look.is_none())
        };
        if self.read(alone) {
            provider.channels.end(&key.id);
        }
    }

    async fn list(&self) -> Result<Listed, String> {
        let providers = self.providers().await?;
        let answers = find::ask(providers.all().await, providers.list_limit).await;
        let known = answers.providers.iter().map(async |provider| {
            let mut failed = answers.failed.iter();
            let problem = failed.find(|(failed, _)| std::ptr::eq(*failed, *provider));
            // Some count requests, so nobody is asked in vain.
            let asks = provider.info.problem.is_none();
            let allowance = if asks && provider.tells_allowance() {
                provider.allowance().await.ok()
            } else {
                None
            };
            Known {
                info: provider.info.clone(),
                offers: provider.offers.clone(),
                undeclared: provider.undeclared.clone(),
                lacks_sign_in: provider.lacks_sign_in,
                problem: problem.map(|(_, problem)| problem.clone()),
                allowance,
            }
        });
        let listed: Vec<_> = (answers.machines.iter())
            .map(|(provider, machine)| choose::One {
                provider,
                machine: machine.clone(),
                named: false,
            })
            .collect();
        let (providers, kept_until) = tokio::join!(join_all(known), kept_until(&listed));
        drop(listed);
        // Without them only the names of layers are missing.
        let settings = Settings::load().ok();
        let starts = Starts::here().read();
        let machines = answers.machines.into_iter().map(|(provider, machine)| {
            let id = &provider.info.provider_id;
            let key = MachineKey {
                provider: id.clone(),
                id: machine.id.clone(),
            };
            let record = record::load(id, &machine);
            let mut layers = Vec::new();
            if let Some(record) = &record {
                let settings = settings.as_ref();
                let usual = settings.map(|one| one.profile_layers(record.profile.as_deref()));
                for layer in usual.iter().flatten().chain(&record.with) {
                    if !layers.contains(layer) {
                        layers.push(layer.clone());
                    }
                }
            }
            let kept = if self.read(|seen| seen.machines.contains_key(&key)) {
                None
            } else {
                crate::look::kept(provider, &machine)
            };
            if machine.state != MachineState::Running {
                provider.channels.end(&machine.id);
            }
            let kept_until = (kept_until.get(&(id.clone(), machine.id.clone()))).copied();
            Item {
                short: sizing::noted_of(provider, &machine),
                asleep: provider.is_asleep(&machine),
                can_sleep: provider.lets_sleep(),
                kept_until,
                needless: (starts.of(id, &machine.id)).and_then(|start| start.kept.clone()),
                key,
                machine,
                plugin: provider.plugin_id().to_owned(),
                record,
                layers,
                kept,
            }
        });
        Ok(Listed {
            machines: machines.collect(),
            providers,
        })
    }

    /// Tells when the commands on machines changed, once somebody knows of them.
    async fn changes(&self) -> Option<BoxStream<'static, ()>> {
        let providers = self.providers().await.ok()?;
        Some(providers.host().changes(runs_api::INTERFACE_ID_STR))
    }

    async fn runs_now(&self) -> Result<Vec<Run>, String> {
        runs::unfinished(self.providers().await?.host()).await
    }

    /// Why this machine is to be left alone now, if so. What the user does goes before that.
    async fn left_alone(
        &self,
        key: &MachineKey,
        provider: &Provider<'_>,
    ) -> Result<Option<String>, String> {
        let may = self.read(|seen| {
            let one = seen.machines.get(key);
            one.is_some_and(|one| {
                let lasts = one.may_look.is_some_and(|until| Instant::now() < until);
                lasts || one.wanted || one.is_attended()
            })
        });
        if may {
            return Ok(None);
        }
        let leave = provider.left_alone(&key.id).await?;
        if leave.is_none() {
            self.change(|seen| {
                if let Some(one) = seen.machines.get_mut(key) {
                    one.may_look = Some(Instant::now() + MAY_LOOK);
                }
            });
        }
        Ok(leave)
    }

    /// Look at a machine, unless it does not run any more or is to be left alone.
    async fn look(&self, key: &MachineKey, thorough: bool) -> Result<Looked, String> {
        let earlier = self.read(|seen| {
            let one = seen.machines.get(key);
            one.map_or_default(|one| one.found.clone())
        });
        let way = self.way_now(key).await?;
        if way.machine.state != MachineState::Running {
            return Ok(Looked::Off);
        }
        let provider = way.provider().await?;
        if let Some(why) = self.left_alone(key, provider).await? {
            // An open connection may count as use.
            drop(provider.channels.take(&key.id));
            return Ok(Looked::Left(why));
        }
        let found = look::at(provider, &way.machine, &earlier, thorough).await?;
        let rests = self.read(|seen| {
            let one = seen.machines.get(key);
            one.is_some_and(|one| one.may_rest(&found))
        });
        if rests {
            provider.channels.end(&key.id);
        }
        Ok(Looked::Found(Box::new(found)))
    }

    /// Whether this machine runs and is not left alone, so that a connection to it may stay. Before
    /// the first look nobody knows whether its provider wants that.
    pub fn is_watched(&self, key: &MachineKey) -> bool {
        self.read(|seen| {
            seen.machines.get(key).is_some_and(|one| {
                let runs = one.machine.state == MachineState::Running;
                runs && !one.is_left_alone() && !matches!(one.reach, Reach::Unasked)
            })
        })
    }

    /// How many looks at this machine succeeded. One that is left alone is only looked at when the
    /// user asks for it.
    pub fn looks(&self, key: &MachineKey) -> u64 {
        self.read(|seen| seen.machines.get(key).map_or(0, |one| one.looks))
    }

    /// Whether this machine runs, as far as is known.
    pub fn runs(&self, key: &MachineKey) -> bool {
        let running = |one: &One| one.machine.state == MachineState::Running;
        self.read(|seen| seen.machines.get(key).is_some_and(running))
    }

    /// Look at a machine again now, as when something goes on there.
    #[cfg(test)]
    pub fn look_now(&self, key: &MachineKey) {
        self.change(|seen| {
            if let Some(one) = seen.machines.get_mut(key) {
                one.next_look = Some(Instant::now());
            }
        });
    }

    /// It answered just now.
    pub fn note_answer(&self, key: &MachineKey) {
        self.change(|seen| {
            if let Some(one) = seen.machines.get_mut(key) {
                one.answered = Some(Instant::now());
            }
        });
    }

    /// What is to be told of a conversation now, reading it only where that is of use. Nothing
    /// when its machine does not run.
    async fn talk(
        &self,
        key: &MachineKey,
        session: &SessionId,
    ) -> Option<Result<Conversation, String>> {
        let known = self.read(|seen| {
            let one = seen.machines.get(key)?;
            let runs = one.machine.state == MachineState::Running;
            let read = one.read.get(session).filter(|_| one.is_left_alone());
            runs.then(|| read.cloned())
        })?;
        if known.is_some() {
            return known;
        }
        let read = async {
            let way = self.way_now(key).await?;
            if way.machine.state != MachineState::Running {
                return Ok(None);
            }
            let provider = way.provider().await?;
            let talk = look::conversation(provider, &way.machine, session).await;
            self.let_go(key, provider);
            talk.map(|talk| Some(talk.conversation))
        };
        let result = read.await.transpose()?;
        self.change(|seen| {
            if let Some(one) = seen.machines.get_mut(key) {
                if result.is_ok() {
                    one.answered = Some(Instant::now());
                }
                one.read.insert(*session, result.clone());
            }
        });
        Some(result)
    }

    /// Wait until the daemon told which providers there are. It may have to start first, which takes
    /// long for a new version, so the feed is told what it waits for. Returns when to list the
    /// machines, unless nobody follows any more.
    async fn await_daemon(
        &self,
        feed: &mpsc::Sender<FeedEvent<Fleet>>,
        redraw: &(impl Fn() -> Option<Redraw> + Sync),
    ) -> Option<Instant> {
        let waits = !self.daemon_answers().await;
        if waits {
            let what = "Bcode's daemon".to_owned();
            let waiting = FeedEvent::State(FeedState::Waiting { what });
            tell(feed, waiting, redraw).await.then_some(())?;
        }
        let providers = tokio::select! {
            () = feed.closed() => return None,
            providers = self.providers() => providers,
        };
        let (state, next_list) = match providers {
            Ok(_) if !waits => return Some(Instant::now()),
            Ok(_) => (FeedState::Live, Instant::now()),
            Err(reason) => (FeedState::Stale { reason }, Instant::now() + LIST_EVERY),
        };
        let told = tell(feed, FeedEvent::State(state), redraw).await;
        told.then_some(next_list)
    }

    /// Have all machines looked at now that are not left alone, or the user wants to know.
    fn look_at_those_soon(&self) {
        let now = Instant::now();
        let all = self.all.swap(false, std::sync::atomic::Ordering::Relaxed);
        self.change(|seen| {
            for one in seen.machines.values_mut() {
                if one.next_look.is_none() && !all && !one.is_attended() {
                    continue;
                }
                one.wanted |= all;
                one.next_look = Some(now);
                one.next_checkouts = now;
            }
        });
    }

    /// Fill a feed until nobody follows it any more.
    pub async fn follow(
        self: Arc<Self>,
        feed: mpsc::Sender<FeedEvent<Fleet>>,
        redraw: impl Fn() -> Option<Redraw> + Send + Sync,
    ) {
        let mut asked: FuturesUnordered<BoxFuture<'static, Answer>> = FuturesUnordered::new();
        let mut lists = false;
        let Some(mut next_list) = self.await_daemon(&feed, &redraw).await else {
            return;
        };
        let mut listed_once = false;
        // Bcode's server tells when the commands on machines changed, so nobody looks at them by the clock.
        let mut commands = Commands::default();
        // When to show what was told since the last time.
        let mut next_show: Option<Instant> = None;
        let list = |watch: &Arc<Self>| {
            let watch = Arc::clone(watch);
            Box::pin(async move { Answer::Listed(watch.list().await) })
        };
        self.change(|seen| {
            for one in seen.machines.values_mut() {
                // Whoever followed before is gone, with what they asked.
                one.looking = None;
                one.next_look = Some(Instant::now());
            }
        });
        loop {
            if !lists && next_list <= Instant::now() {
                lists = true;
                asked.push(list(&self));
            }
            asked.extend(commands.question(&self));
            for (key, thorough) in self.change(Seen::due) {
                let watch = Arc::clone(&self);
                asked.push(Box::pin(async move {
                    let result = watch.look(&key, thorough).await;
                    Answer::Looked(key, result)
                }));
            }
            if next_show.is_some_and(|at| at <= Instant::now()) {
                next_show = None;
                let now = crate::cli::now();
                let fleet = self.read(|seen| fleet::fleet(seen, now));
                if !tell(&feed, FeedEvent::Snapshot(fleet), &redraw).await {
                    return;
                }
            }
            let pause = next_show.map_or(TICK, |at| at.saturating_duration_since(Instant::now()));
            let answer = tokio::select! {
                () = feed.closed() => return,
                () = self.again.notified() => {
                    next_list = Instant::now();
                    self.look_at_those_soon();
                    continue;
                }
                Some(answer) = asked.next(), if !asked.is_empty() => answer,
                () = commands.change() => continue,
                () = tokio::time::sleep(pause.min(TICK)) => continue,
            };
            match answer {
                Answer::Listed(result) => {
                    lists = false;
                    let mut failed = false;
                    match result {
                        Ok(listed) => {
                            listed_once = true;
                            if commands.changes.is_none() {
                                commands.changes = self.changes().await;
                            }
                            self.change(|seen| seen.take_list(listed));
                        }
                        Err(reason) => {
                            let stale = FeedEvent::State(FeedState::Stale { reason });
                            if !tell(&feed, stale, &redraw).await {
                                return;
                            }
                            failed = true;
                        }
                    }
                    next_list = Instant::now() + self.read(Seen::next_list);
                    if failed {
                        continue;
                    }
                }
                Answer::Runs(result) => {
                    commands.told(result.is_ok());
                    if let Ok(runs) = result {
                        self.change(|seen| seen.runs = runs);
                    }
                }
                Answer::Looked(key, result) => {
                    if matches!(result, Ok(Looked::Off)) {
                        // Its provider tells what became of it.
                        next_list = Instant::now();
                    }
                    self.change(|seen| seen.take_look(&key, result));
                }
            }
            // Before the first list there is nothing to show, which is not the same as none.
            if listed_once && next_show.is_none() {
                next_show = Some(Instant::now() + TOGETHER);
            }
        }
    }

    /// Fill a feed with the end of a conversation until nobody follows it any more.
    pub async fn follow_conversation(
        self: Arc<Self>,
        key: MachineKey,
        session: SessionId,
        feed: mpsc::Sender<FeedEvent<Conversation>>,
        redraw: impl Fn() -> Option<Redraw> + Send + Sync,
    ) {
        let mut shown = None;
        let mut failed = false;
        // What the last look told is there at once.
        let known = self.read(|seen| {
            let talk = seen.machines.get(&key)?.found.talks.get(&session)?;
            Some(talk.conversation.clone())
        });
        if let Some(known) = known {
            tell(&feed, FeedEvent::Snapshot(known), &redraw).await;
        }
        loop {
            let result = tokio::select! {
                () = feed.closed() => return,
                result = self.talk(&key, &session) => result,
            };
            let event = match result {
                None => None,
                Some(Ok(talk)) if shown.as_ref() == Some(&talk) && !failed => None,
                Some(Ok(talk)) => {
                    shown = Some(talk.clone());
                    failed = false;
                    Some(FeedEvent::Snapshot(talk))
                }
                Some(Err(reason)) => {
                    failed = true;
                    Some(FeedEvent::State(FeedState::Stale { reason }))
                }
            };
            if let Some(event) = event
                && !tell(&feed, event, &redraw).await
            {
                return;
            }
            tokio::select! {
                () = feed.closed() => return,
                () = tokio::time::sleep(TALK_EVERY) => {}
            }
        }
    }
}

/// Show this. Returns whether anybody still follows.
async fn tell<T: Send>(
    feed: &mpsc::Sender<FeedEvent<T>>,
    event: FeedEvent<T>,
    redraw: &(impl Fn() -> Option<Redraw> + Sync),
) -> bool {
    let told = feed.send(event).await.is_ok();
    if told && let Some(redraw) = redraw() {
        redraw();
    }
    told
}

#[cfg(all(test, unix))]
#[path = "watch_tests.rs"]
pub mod tests;
