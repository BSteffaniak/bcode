//! Which sign-in the agent of a session uses, and what follows when one is at its limit.
//!
//! A harness that serves `harness-sign-ins/v1` can go on with a conversation under another sign-in,
//! by starting its native process again between two turns. This decides which one: the first in one
//! ordered list that is neither turned off nor at its limit. Subscriptions and what costs money or
//! credit stand in the same list, so there is one rule for all of them.
//!
//! Three things are kept in the session store's `sign-ins/` directory, for every daemon of the
//! computer: what the user set, when each sign-in can be used again, and for each session what was
//! set for it and what it used last. None of it is a secret. While a file cannot be read, sessions
//! wait and no kept sign-in that costs is used: nothing may cost anything because a file is damaged.
//!
//! A session changes its sign-in only while its agent rests. The daemon looks before each message
//! ([`SignIns::wants`]) and lets the old process go; the client that sends the message brings the
//! conversation back and sends it again. So a message never reaches a process with a sign-in that
//! was turned off meanwhile.

use bcode_config::harness::{
    HarnessAtLimit, HarnessSignInsConfig, HarnessSwitchBack, HarnessSwitchSessions,
};
use bcode_harness_models::{
    HarnessInstance, HarnessKeptCredential, HarnessObservation, HarnessObservationKind,
    HarnessSignIn, HarnessSignInEnd, HarnessUsageLimit, OWN_SIGN_IN, SIGN_IN_NOTE_CODE,
};
use bcode_session_models::SessionId;
use chrono::{DateTime, Datelike as _, Months, NaiveTime, Utc};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;
/// Directory under the session store root.
const DIRECTORY: &str = "sign-ins";
/// The file with what counts for the whole computer.
const ALL: &str = "all.json";
/// How long after its reset a limit is no longer counted: clocks differ.
const MARGIN: u64 = MINUTE / 2;
/// How long a sign-in is left alone when its reset is not known or did not help.
const GROWING: [u64; 4] = [5 * MINUTE, 15 * MINUTE, 30 * MINUTE, HOUR];
/// When one that ended is tried again, as somebody may have paid meanwhile.
const TRY_ENDED: u64 = DAY;
/// Another limit this soon after the last one means that its reset did not help.
const SOON_AGAIN: u64 = HOUR;
const MICROS: u64 = 1_000_000;

/// What the user calls a sign-in that is paid by a subscription.
pub const SUBSCRIPTION: &str = "subscription";
/// What the user calls a sign-in that is paid by use.
pub const API_CREDIT: &str = "api-credit";

/// Why a sign-in is not used now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Block {
    UsageLimit,
    NoCredit,
    SpendingLimit,
    Refused,
    /// The user's own limit of what it may cost.
    OwnLimit,
}

impl Block {
    /// What is said of a sign-in.
    pub const fn words(self) -> &'static str {
        match self {
            Self::UsageLimit => "is at its usage limit",
            Self::NoCredit => "has no credit left",
            Self::SpendingLimit => "is at the spending limit of its organization",
            Self::Refused => "is refused by the service",
            Self::OwnLimit => "has cost what you allow",
        }
    }
}

impl From<HarnessSignInEnd> for Block {
    fn from(end: HarnessSignInEnd) -> Self {
        match end {
            HarnessSignInEnd::NoCredit => Self::NoCredit,
            HarnessSignInEnd::SpendingLimit => Self::SpendingLimit,
            HarnessSignInEnd::Refused => Self::Refused,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Blocked {
    reason: Block,
    until_ms: u64,
    /// The reset that the harness told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resets_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window: Option<String>,
    /// How often in a row the limit was still reached.
    #[serde(default)]
    again: u32,
}

/// What a sign-in cost, by the estimate of the harness, in millionths of a US dollar.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Spent {
    /// `2026-01-31`, in UTC.
    day: String,
    day_micros: u64,
    month: String,
    month_micros: u64,
}

impl Spent {
    fn at(&self, now: u64) -> (u64, u64) {
        let (day, month) = periods(now);
        (
            if self.day == day { self.day_micros } else { 0 },
            if self.month == month {
                self.month_micros
            } else {
                0
            },
        )
    }

    /// When it may cost something again, if it cost as much as `settings` allow.
    fn exceeds(&self, settings: &HarnessSignInsConfig, now: u64) -> Option<u64> {
        let (in_day, in_month) = self.at(now);
        let reached = |spent: u64, allowed: Option<u32>| {
            allowed.is_some_and(|allowed| spent >= u64::from(allowed) * MICROS)
        };
        if reached(in_month, settings.per_month_usd) {
            Some(next_month(now))
        } else if reached(in_day, settings.per_day_usd) {
            Some((now / DAY + 1) * DAY)
        } else {
            None
        }
    }
}

fn at(now: u64) -> DateTime<Utc> {
    i64::try_from(now)
        .ok()
        .and_then(DateTime::from_timestamp_millis)
        .unwrap_or_default()
}

fn periods(now: u64) -> (String, String) {
    let at = at(now);
    (
        at.format("%Y-%m-%d").to_string(),
        at.format("%Y-%m").to_string(),
    )
}

fn next_month(now: u64) -> u64 {
    at(now)
        .date_naive()
        .with_day(1)
        .and_then(|first| first.checked_add_months(Months::new(1)))
        .map(|first| first.and_time(NaiveTime::MIN).and_utc().timestamp_millis())
        .and_then(|next| u64::try_from(next).ok())
        .unwrap_or(now + DAY)
}

/// What counts for the whole computer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct OfAll {
    settings: HarnessSignInsConfig,
    /// By [`key`].
    blocked: BTreeMap<String, Blocked>,
    /// By [`key`].
    spent: BTreeMap<String, Spent>,
}

/// What counts for one session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct OfSession {
    settings: HarnessSignInsConfig,
    /// The sign-in that it used last.
    #[serde(skip_serializing_if = "Option::is_none")]
    last: Option<String>,
    /// The sign-in that the conversation knows of. Another one than `last` when a process did not start,
    /// or when this daemon ended before it told of that one.
    #[serde(skip_serializing_if = "Option::is_none")]
    told: Option<String>,
    /// The one whose limit it left for that.
    #[serde(skip_serializing_if = "Option::is_none")]
    left: Option<String>,
}

/// The sign-ins of one instance and what is known of them.
#[derive(Debug, Clone)]
pub struct Catalog {
    pub instance: HarnessInstance,
    pub sign_ins: Vec<HarnessSignIn>,
    /// Where Bcode keeps those that it keeps, by name.
    pub kept: BTreeMap<String, HarnessKeptCredential>,
    /// The names of all that Bcode keeps, in the order in which they were added.
    pub added: Vec<String>,
    /// The settings of the configuration files.
    pub config: HarnessSignInsConfig,
}

impl Catalog {
    fn find(&self, name: &str) -> Option<&HarnessSignIn> {
        self.sign_ins.iter().find(|sign_in| sign_in.name == name)
    }

    /// Which limits the sign-in `name` shares with those of other instances and sessions.
    fn key(&self, name: &str) -> String {
        if name == OWN_SIGN_IN {
            crate::usage_limits::sign_in_key(&self.instance.auth)
        } else {
            name.to_owned()
        }
    }
}

/// Why a session uses its sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// It is the first in the order.
    First,
    /// The user chose it.
    Chosen,
    /// This one before it in the order is not used now.
    Instead {
        of: String,
        block: Block,
        until_ms: u64,
    },
    /// The session began with it.
    Began,
}

/// The sign-in to use.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Choice {
    name: String,
    why: Why,
    /// Whether it can be used now, as far as is known.
    is_free: bool,
}

/// What a session uses now.
#[derive(Debug, Clone)]
struct Use {
    generation: u64,
    name: String,
    why: Why,
    note: Option<String>,
    catalog: Catalog,
}

/// The sign-in of the next native process of a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Begins {
    pub name: String,
    pub kept: Option<HarnessKeptCredential>,
    /// What to tell in the conversation.
    pub note: Option<String>,
}

/// Whether a session can send its next message with the sign-in that it uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wants {
    /// It can, or nothing else is known.
    Same,
    /// It has to change first. `is_allowed` tells whether the one in use may still be used.
    Other { is_allowed: bool },
    /// Every sign-in is turned off or has cost what the user allows.
    Nothing,
}

/// What the end of a turn means for its session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// Nothing that has to do with the sign-in.
    Otherwise,
    /// It waits for this limit of the sign-in with this key, called `title` where there are several. With
    /// `goes_on` another one takes over at once.
    Waits {
        limit: HarnessUsageLimit,
        key: Option<String>,
        title: Option<String>,
        goes_on: bool,
        /// Another one that is free, where the user wants to be asked first.
        could_use: Option<String>,
    },
}

/// A sign-in as the user sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub name: String,
    pub title: String,
    pub costs: bool,
    pub is_off: bool,
    pub block: Option<(Block, u64)>,
    /// In a day and in a month, in millionths of a US dollar.
    pub spent: (u64, u64),
}

/// The sign-in of one session, as the user sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InUse {
    pub name: String,
    pub title: String,
    pub costs: bool,
    /// Why this one, in plain words.
    pub reason: String,
}

#[derive(Debug, Default)]
struct Inner {
    /// Without one, everything is kept in memory only.
    directory: Option<PathBuf>,
    all: OfAll,
    sessions: BTreeMap<SessionId, OfSession>,
    uses: BTreeMap<SessionId, Use>,
}

/// The sign-ins of this computer's harness sessions.
#[derive(Debug, Default)]
pub struct SignIns {
    inner: Mutex<Inner>,
}

fn read<T: DeserializeOwned + Default>(path: &Path) -> std::io::Result<T> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error),
    }
}

/// Replace the file at `path` as a whole, so that a daemon that ends in between damages nothing.
fn write<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(&serde_json::to_vec(value).map_err(std::io::Error::other)?)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

/// Hold the files of `directory`, which other daemons change too, until the returned file is dropped.
fn hold(directory: &Path) -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(directory)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(directory.join("lock"))?;
    lock.lock()?;
    Ok(lock)
}

impl Inner {
    fn all(&self) -> std::io::Result<OfAll> {
        (self.directory.as_ref()).map_or_else(
            || Ok(self.all.clone()),
            |directory| read(&directory.join(ALL)),
        )
    }

    fn session(&self, session: SessionId) -> std::io::Result<OfSession> {
        (self.directory.as_ref()).map_or_else(
            || Ok(self.sessions.get(&session).cloned().unwrap_or_default()),
            |directory| read(&directory.join(format!("{session}.json"))),
        )
    }

    fn change_all(&mut self, change: impl FnOnce(&mut OfAll)) -> std::io::Result<()> {
        let Some(directory) = &self.directory else {
            change(&mut self.all);
            return Ok(());
        };
        let _held = hold(directory)?;
        let path = directory.join(ALL);
        let before = read::<OfAll>(&path)?;
        let mut all = before.clone();
        change(&mut all);
        if all == before {
            return Ok(());
        }
        write(&path, &all)
    }

    fn change_session(
        &mut self,
        session: SessionId,
        change: impl FnOnce(&mut OfSession),
    ) -> std::io::Result<()> {
        let Some(directory) = &self.directory else {
            change(self.sessions.entry(session).or_default());
            return Ok(());
        };
        let _held = hold(directory)?;
        let path = directory.join(format!("{session}.json"));
        let before = read::<OfSession>(&path)?;
        let mut of_session = before.clone();
        change(&mut of_session);
        if of_session == before {
            return Ok(());
        }
        write(&path, &of_session)
    }

    /// All that a choice needs, read anew: another daemon or the user may have changed it.
    fn looked_up<'a>(
        &self,
        session: Option<SessionId>,
        catalog: &'a Catalog,
        now: u64,
    ) -> Looked<'a> {
        let of_session = session.map_or_else(|| Ok(OfSession::default()), |id| self.session(id));
        match (self.all(), of_session) {
            (Ok(all), Ok(of_session)) => Looked {
                settings: of_session
                    .settings
                    .over(&all.settings)
                    .over(&catalog.config),
                catalog,
                all,
                of_session,
                now,
            },
            (all, of_session) => {
                for error in (all.as_ref().err().into_iter()).chain(of_session.as_ref().err()) {
                    tracing::warn!(%error, "what is set for sign-ins cannot be read; no session goes on with another one");
                }
                // What costs may have been turned off there, or have cost enough.
                let mut settings = catalog.config.clone();
                settings.at_limit = Some(HarnessAtLimit::Wait);
                let costly = (catalog.sign_ins.iter())
                    .filter(|item| item.costs && item.name != OWN_SIGN_IN)
                    .map(|item| item.name.clone());
                (settings.off.get_or_insert_default()).extend(costly);
                Looked {
                    settings,
                    catalog,
                    all: OfAll::default(),
                    of_session: OfSession::default(),
                    now,
                }
            }
        }
    }
}

/// Everything that decides which sign-in is used.
struct Looked<'a> {
    catalog: &'a Catalog,
    settings: HarnessSignInsConfig,
    all: OfAll,
    of_session: OfSession,
    now: u64,
}

impl Looked<'_> {
    /// The order of all sign-ins: as the user set it, and then as they were added, with those that
    /// cost something last.
    fn order(&self) -> Vec<&HarnessSignIn> {
        let set = self.settings.order.as_deref().unwrap_or_default();
        let place = |sign_in: &HarnessSignIn| {
            let set = set.iter().position(|name| *name == sign_in.name);
            let added = (self.catalog.added.iter()).position(|name| *name == sign_in.name);
            let is_own = sign_in.name == OWN_SIGN_IN;
            (
                set.unwrap_or(usize::MAX),
                sign_in.costs,
                !is_own,
                added.unwrap_or(usize::MAX),
            )
        };
        let mut order = self.catalog.sign_ins.iter().collect::<Vec<_>>();
        order.sort_by_key(|sign_in| place(sign_in));
        order
    }

    fn is_off(&self, name: &str) -> bool {
        (self.settings.off.as_ref()).is_some_and(|off| off.contains(name))
    }

    /// The one that the user chose by its name or by what pays for it. One that is off is not used, whenever
    /// it was chosen.
    fn chosen(&self) -> Option<&HarnessSignIn> {
        let first = self.settings.first.as_deref()?;
        if let Some(named) = self.catalog.find(first) {
            return Some(named).filter(|named| !self.is_off(&named.name));
        }
        let costs = match first {
            SUBSCRIPTION => false,
            API_CREDIT => true,
            _ => return None,
        };
        (self.order().into_iter()).find(|item| item.costs == costs && !self.is_off(&item.name))
    }

    /// Why `name` is not used now, and until when.
    fn block(&self, name: &str) -> Option<(Block, u64)> {
        let key = self.catalog.key(name);
        if self.catalog.find(name).is_some_and(|item| item.costs)
            && let Some(until) =
                (self.all.spent.get(&key)).and_then(|spent| spent.exceeds(&self.settings, self.now))
        {
            return Some((Block::OwnLimit, until));
        }
        (self.all.blocked.get(&key))
            .filter(|blocked| blocked.until_ms > self.now)
            .map(|blocked| (blocked.reason, blocked.until_ms))
    }

    /// Those that may be used, in the order in which they are.
    fn allowed(&self) -> Vec<&HarnessSignIn> {
        let chosen = self.chosen();
        let is_chosen =
            |item: &&HarnessSignIn| chosen.is_some_and(|chosen| chosen.name == item.name);
        let rest =
            (self.order().into_iter()).filter(|item| !is_chosen(item) && !self.is_off(&item.name));
        (chosen.into_iter().chain(rest))
            .filter(|item| !matches!(self.block(&item.name), Some((Block::OwnLimit, _))))
            .collect()
    }

    /// The one that the session could go on with now if the user says so.
    fn could_use(&self) -> Option<&HarnessSignIn> {
        (self.allowed().into_iter())
            .filter(|_| self.at_limit() == HarnessAtLimit::Ask)
            .find(|item| self.block(&item.name).is_none())
    }

    /// The one that would be used if none had a limit.
    fn wanted(&self) -> Option<&HarnessSignIn> {
        self.chosen()
            .or_else(|| (self.order().into_iter()).find(|item| !self.is_off(&item.name)))
    }

    fn at_limit(&self) -> HarnessAtLimit {
        self.settings.at_limit.unwrap_or_default()
    }

    /// The sign-in for the next turn. `None` when none may be used.
    fn choose(&self) -> Option<Choice> {
        let allowed = self.allowed();
        // One that cost what the user allows is not in there, but it still says why.
        let chosen = self.chosen();
        let wanted = self.wanted()?;
        let only_first = self.at_limit() != HarnessAtLimit::Next;
        if only_first && allowed.first()?.name != wanted.name {
            return None;
        }
        let instead = |of: &HarnessSignIn| {
            self.block(&of.name).map(|(block, until_ms)| Why::Instead {
                of: of.title_and_name(),
                block,
                until_ms,
            })
        };
        let first_why = if chosen.is_some() {
            Why::Chosen
        } else {
            Why::First
        };
        let is_free = |item: &HarnessSignIn| self.block(&item.name).is_none();
        let choice = |item: &HarnessSignIn, why: Why| Choice {
            name: item.name.clone(),
            why,
            is_free: is_free(item),
        };
        // What was chosen for this very session always counts.
        let is_set_here = self.of_session.settings.first.is_some();
        let current = (self.of_session.last.as_deref())
            .and_then(|last| allowed.iter().find(|item| item.name == last))
            .filter(|_| !is_set_here);
        if let Some(current) = current {
            // One that it only came to at a limit is no longer used when that is turned off.
            let stays = self.settings.sessions == Some(HarnessSwitchSessions::New)
                && (!only_first || self.of_session.left.is_none());
            if stays {
                return Some(choice(current, Why::Began));
            }
            if !only_first
                && self.settings.back == Some(HarnessSwitchBack::Never)
                && self.of_session.left.as_deref() == Some(&wanted.name)
                && is_free(current)
            {
                return Some(choice(current, Why::Began));
            }
        }
        if only_first {
            return Some(choice(wanted, first_why));
        }
        if let Some(free) = allowed.iter().find(|item| is_free(item)) {
            let why = instead(wanted)
                .filter(|_| free.name != wanted.name)
                .unwrap_or(first_why);
            return Some(choice(free, why));
        }
        // All have to wait. Only a usage limit passes by itself.
        let next = (allowed.iter())
            .filter_map(|item| match self.block(&item.name)? {
                (Block::UsageLimit, until) => Some((until, *item)),
                _ => None,
            })
            .min_by_key(|(until, _)| *until)
            .map(|(_, item)| item);
        let item = next.or_else(|| allowed.first().copied())?;
        let why = instead(wanted)
            .filter(|_| item.name != wanted.name)
            .unwrap_or(first_why);
        Some(choice(item, why))
    }
}

/// What a sign-in is called where there are several.
trait Called {
    fn title_and_name(&self) -> String;
}

impl Called for HarnessSignIn {
    fn title_and_name(&self) -> String {
        if self.name == OWN_SIGN_IN {
            self.title.clone()
        } else {
            format!("{} \"{}\"", self.title, self.name)
        }
    }
}

impl Why {
    /// In plain words.
    fn words(&self) -> String {
        match self {
            Self::First => "it is the first in your order".to_owned(),
            Self::Chosen => "you chose it".to_owned(),
            Self::Began => "this session began with it".to_owned(),
            Self::Instead { of, block, .. } => format!("{of} {}", block.words()),
        }
    }
}

/// What the conversation tells when it goes on with another sign-in, or begins with one that costs.
fn note(item: &HarnessSignIn, why: &Why, is_change: bool) -> String {
    let begins = if is_change {
        "This session goes on with"
    } else {
        "This session uses"
    };
    let costs = if item.costs {
        " It costs money or credit. `bcode harness sign-ins --at-limit wait` turns off that sessions \
         go on with another sign-in."
    } else {
        ""
    };
    format!(
        "{begins} {}, because {}.{costs}",
        item.title_and_name(),
        why.words()
    )
}

impl SignIns {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keep everything under `store_root`.
    pub fn configure(&self, store_root: Option<&Path>) {
        self.lock().directory = store_root.map(|root| root.join(DIRECTORY));
    }

    /// Choose the sign-in for the native process that begins as `generation` of `session`.
    ///
    /// # Errors
    /// Fails when none may be used, or when it cannot be written down which one is.
    pub fn begin(
        &self,
        session: SessionId,
        generation: u64,
        catalog: &Catalog,
        now: u64,
    ) -> Result<Begins, NoSignIn> {
        let mut inner = self.lock();
        if let Some(used) = inner.uses.get(&session)
            && used.generation == generation
        {
            // The same process is asked for again.
            return Ok(Begins {
                kept: used.catalog.kept.get(&used.name).cloned(),
                name: used.name.clone(),
                note: used.note.clone(),
            });
        }
        let looked = inner.looked_up(Some(session), catalog, now);
        let choice = looked.choose().ok_or(NoSignIn)?;
        let item = catalog.find(&choice.name).ok_or(NoSignIn)?;
        let last = looked.of_session.last.clone();
        let told = looked.of_session.told.as_ref();
        let is_change = told.is_some_and(|told| *told != choice.name);
        let begins_costly = told.is_none() && item.costs && choice.name != OWN_SIGN_IN;
        let note = (is_change || begins_costly).then(|| note(item, &choice.why, is_change));
        let is_told = note.is_none();
        let left = match &choice.why {
            Why::Instead { .. } => looked.wanted().map(|item| item.name.clone()),
            Why::Began => looked.of_session.left.clone(),
            Why::First | Why::Chosen => None,
        };
        if catalog.sign_ins.len() > 1 || last.is_some() {
            inner
                .change_session(session, |of_session| {
                    of_session.last = Some(choice.name.clone());
                    if is_told {
                        of_session.told = Some(choice.name.clone());
                    }
                    of_session.left = left;
                })
                .map_err(|error| {
                    tracing::warn!(%session, %error, "the sign-in of a session is not kept");
                    NoSignIn
                })?;
        }
        tracing::info!(%session, sign_in = %choice.name, why = ?choice.why, "session uses a sign-in");
        let begins = Begins {
            kept: catalog.kept.get(&choice.name).cloned(),
            name: choice.name.clone(),
            note: note.clone(),
        };
        inner.uses.insert(
            session,
            Use {
                generation,
                name: choice.name,
                why: choice.why,
                note,
                catalog: catalog.clone(),
            },
        );
        drop(inner);
        Ok(begins)
    }

    /// Whether the host gave the native process `generation` of `session` this kept sign-in.
    pub fn admits(
        &self,
        session: SessionId,
        generation: u64,
        profile: &str,
        credential_namespace: &str,
    ) -> bool {
        self.lock().uses.get(&session).is_some_and(|used| {
            used.generation == generation
                && used.name == profile
                && (used.catalog.kept.get(profile))
                    .is_some_and(|kept| kept.credential_namespace == credential_namespace)
        })
    }

    /// Whether `session`, whose native process is `generation`, has to change its sign-in before the
    /// next message. Without a `catalog`, as when the plugin does not answer, the sign-ins count that
    /// there were when the process began, with the settings of now.
    pub fn wants(
        &self,
        session: SessionId,
        generation: u64,
        catalog: Option<&Catalog>,
        now: u64,
    ) -> Wants {
        let inner = self.lock();
        let Some(used) = inner
            .uses
            .get(&session)
            .filter(|used| used.generation == generation)
        else {
            return Wants::Same;
        };
        let catalog = catalog.unwrap_or(&used.catalog);
        let looked = inner.looked_up(Some(session), catalog, now);
        let Some(choice) = looked.choose() else {
            return Wants::Nothing;
        };
        if choice.name == used.name {
            return Wants::Same;
        }
        let is_allowed = looked.at_limit() == HarnessAtLimit::Next
            && looked.allowed().iter().any(|item| item.name == used.name);
        drop(inner);
        Wants::Other { is_allowed }
    }

    /// Whether `session`, which waits, can go on now with a sign-in that is not at its limit, and
    /// which limits that one shares.
    pub fn free_for(&self, session: SessionId, catalog: &Catalog, now: u64) -> Option<String> {
        if catalog.sign_ins.len() < 2 {
            return None;
        }
        let inner = self.lock();
        let choice = inner.looked_up(Some(session), catalog, now).choose()?;
        drop(inner);
        choice.is_free.then(|| catalog.key(&choice.name))
    }

    /// The conversation of `session` tells now which sign-in it uses.
    fn told(&self, session: SessionId) {
        let mut inner = self.lock();
        let Some(name) = inner.uses.get(&session).map(|used| used.name.clone()) else {
            return;
        };
        if let Err(error) = inner.change_session(session, |of| of.told = Some(name)) {
            tracing::warn!(%session, %error, "a change of the sign-in may be told again");
        }
    }

    /// Take from one page what it tells about the sign-in of `session`.
    pub fn observed(
        &self,
        session: SessionId,
        observations: &[HarnessObservation],
        now: u64,
    ) -> Ended {
        let limit = crate::usage_limits::reached(observations);
        let end = ended(observations);
        let cost = cost(observations);
        if observations.iter().any(tells_sign_in) {
            self.told(session);
        }
        if limit.is_none() && end.is_none() && cost == 0 {
            return Ended::Otherwise;
        }
        let mut inner = self.lock();
        let Some(used) = inner.uses.get(&session).cloned() else {
            return limit.map_or(Ended::Otherwise, |limit| Ended::Waits {
                limit,
                key: None,
                title: None,
                goes_on: false,
                could_use: None,
            });
        };
        let catalog = &used.catalog;
        let key = catalog.key(&used.name);
        let costs = catalog.find(&used.name).is_some_and(|item| item.costs);
        let blocked = inner.change_all(|all| {
            if costs && cost > 0 {
                let spent = all.spent.entry(key.clone()).or_default();
                let (day_micros, month_micros) = spent.at(now);
                let (day, month) = periods(now);
                *spent = Spent {
                    day,
                    day_micros: day_micros.saturating_add(cost),
                    month,
                    month_micros: month_micros.saturating_add(cost),
                };
            }
            let block = if let Some(limit) = &limit {
                limited(limit, all.blocked.get(&key), now)
            } else if let Some(end) = end {
                Blocked {
                    reason: end.into(),
                    until_ms: now + TRY_ENDED,
                    resets_at_ms: None,
                    window: None,
                    again: 0,
                }
            } else {
                return;
            };
            all.blocked.insert(key.clone(), block);
        });
        if limit.is_none() && end.is_none() {
            if let Err(error) = blocked {
                tracing::warn!(%session, %error, "what a sign-in cost is not kept");
            }
            return Ended::Otherwise;
        }
        let title = |name: &str| {
            (catalog.sign_ins.len() > 1)
                .then(|| catalog.find(name).map(Called::title_and_name))
                .flatten()
        };
        let own = |limit: HarnessUsageLimit| Ended::Waits {
            limit,
            key: Some(key.clone()),
            title: title(&used.name),
            goes_on: false,
            could_use: None,
        };
        if let Err(error) = blocked {
            tracing::warn!(%session, %error, "a reached limit is not kept; the session waits");
            return limit.map_or(Ended::Otherwise, own);
        }
        let looked = inner.looked_up(Some(session), catalog, now);
        drop(inner);
        let Some(choice) = looked.choose() else {
            return limit.map_or(Ended::Otherwise, own);
        };
        let key = catalog.key(&choice.name);
        if choice.is_free {
            return Ended::Waits {
                limit: limit.unwrap_or_default(),
                key: Some(key),
                title: title(&choice.name),
                goes_on: true,
                could_use: None,
            };
        }
        match looked.all.blocked.get(&key) {
            // It waits for the one that is reset first.
            Some(blocked) if blocked.reason == Block::UsageLimit => Ended::Waits {
                limit: HarnessUsageLimit {
                    resets_at_ms: blocked.resets_at_ms,
                    window: blocked.window.clone(),
                },
                title: title(&choice.name),
                key: Some(key),
                goes_on: false,
                could_use: looked.could_use().map(Called::title_and_name),
            },
            // Waiting for that does not help.
            _ => Ended::Otherwise,
        }
    }

    /// What was set for the whole computer, or for `session` alone.
    ///
    /// # Errors
    /// Fails when it cannot be read.
    pub fn settings(&self, session: Option<SessionId>) -> std::io::Result<HarnessSignInsConfig> {
        let inner = self.lock();
        match session {
            Some(session) => Ok(inner.session(session)?.settings),
            None => Ok(inner.all()?.settings),
        }
    }

    /// Set all of that anew. Sign-ins that are chosen are tried again, although they were at a limit.
    ///
    /// # Errors
    /// Refuses names that `catalog` does not have and turning off all of them, and fails when it
    /// cannot be written.
    pub fn set(
        &self,
        session: Option<SessionId>,
        settings: HarnessSignInsConfig,
        catalog: &Catalog,
        now: u64,
    ) -> Result<(), NotSet> {
        let mut inner = self.lock();
        let mut looked = inner.looked_up(session, catalog, now);
        let before = looked.settings.first.clone();
        let here = match session {
            Some(_) => &looked.of_session.settings,
            None => &looked.all.settings,
        };
        let is_new = settings.first != here.first;
        // Only what is new is checked. One that was taken away since must not keep anybody from turning
        // something off.
        let was_named = |name: &String| {
            here.first.as_ref() == Some(name)
                || here.order.iter().flatten().any(|one| one == name)
                || [&here.off, &here.on]
                    .into_iter()
                    .flatten()
                    .any(|names| names.contains(name))
        };
        let unknown = (settings.first.iter())
            .filter(|name| ![SUBSCRIPTION, API_CREDIT].contains(&name.as_str()))
            .chain(settings.order.iter().flatten())
            .chain(settings.off.iter().flatten())
            .chain(settings.on.iter().flatten())
            .find(|name| catalog.find(name).is_none() && !was_named(name));
        if let Some(unknown) = unknown {
            return Err(NotSet::Unknown(unknown.clone()));
        }
        let changes_off = settings.off != here.off;
        looked.settings = settings.over(&match session {
            Some(_) => looked.all.settings.over(&catalog.config),
            None => catalog.config.clone(),
        });
        // What is turned off stays so, also when it was chosen before.
        if let Some(first) = settings.first.as_ref().filter(|_| is_new)
            && looked.chosen().is_none()
        {
            return Err(if looked.is_off(first) {
                NotSet::Off(first.clone())
            } else {
                NotSet::Unknown(first.clone())
            });
        }
        if changes_off && looked.order().iter().all(|item| looked.is_off(&item.name)) {
            return Err(NotSet::AllOff);
        }
        let tried = (looked.settings.first != before)
            .then(|| looked.chosen().map(|item| catalog.key(&item.name)))
            .flatten();
        if let Some(key) = tried {
            inner.change_all(|all| {
                all.blocked.remove(&key);
            })?;
        }
        match session {
            Some(session) => inner.change_session(session, |of| of.settings = settings),
            None => inner.change_all(|all| all.settings = settings),
        }?;
        drop(inner);
        Ok(())
    }

    /// Use `name` again although it was at a limit, as after paying for it.
    ///
    /// # Errors
    /// Fails when that cannot be written.
    pub fn retry(&self, catalog: &Catalog, name: &str) -> Result<(), NotSet> {
        if catalog.find(name).is_none() {
            return Err(NotSet::Unknown(name.to_owned()));
        }
        let key = catalog.key(name);
        self.lock().change_all(|all| {
            all.blocked.remove(&key);
        })?;
        Ok(())
    }

    /// The sign-ins of `catalog` in their order, the settings that count, and the one that is used
    /// next.
    pub fn shown(
        &self,
        session: Option<SessionId>,
        catalog: &Catalog,
        now: u64,
    ) -> (Vec<Shown>, HarnessSignInsConfig, Option<InUse>) {
        let inner = self.lock();
        let looked = inner.looked_up(session, catalog, now);
        drop(inner);
        let shown = (looked.order().into_iter())
            .map(|item| Shown {
                name: item.name.clone(),
                title: item.title.clone(),
                costs: item.costs,
                is_off: looked.is_off(&item.name),
                block: looked.block(&item.name),
                spent: (looked.all.spent.get(&catalog.key(&item.name)))
                    .map_or((0, 0), |spent| spent.at(now)),
            })
            .collect();
        let next = looked.choose().and_then(|choice| {
            let item = catalog.find(&choice.name)?;
            Some(in_use(item, &choice.why))
        });
        (shown, looked.settings, next)
    }

    /// What `session` uses, or used last, where it is one of several.
    pub fn in_use(&self, session: SessionId) -> Option<InUse> {
        let inner = self.lock();
        let used = inner.uses.get(&session)?;
        if used.catalog.sign_ins.len() < 2 {
            return None;
        }
        let shown = used
            .catalog
            .find(&used.name)
            .map(|item| in_use(item, &used.why));
        drop(inner);
        shown
    }

    /// Forget a deleted session.
    pub fn forget(&self, session: SessionId) {
        let mut inner = self.lock();
        inner.uses.remove(&session);
        inner.sessions.remove(&session);
        if let Some(directory) = &inner.directory {
            let _ = std::fs::remove_file(directory.join(format!("{session}.json")));
        }
    }
}

fn in_use(item: &HarnessSignIn, why: &Why) -> InUse {
    InUse {
        name: item.name.clone(),
        title: item.title.clone(),
        costs: item.costs,
        reason: why.words(),
    }
}

/// No sign-in may be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoSignIn;

/// Why settings were not taken.
#[derive(Debug, thiserror::Error)]
pub enum NotSet {
    #[error("there is no sign-in \"{0}\"")]
    Unknown(String),
    #[error("the sign-in \"{0}\" is turned off; `--on {0}` turns it on again")]
    Off(String),
    #[error("at least one sign-in has to stay on")]
    AllOff,
    #[error("the settings of sign-ins cannot be kept: {0}")]
    NotKept(#[from] std::io::Error),
}

fn limited(limit: &HarnessUsageLimit, before: Option<&Blocked>, now: u64) -> Blocked {
    let resets_at_ms = crate::usage_limits::believable(limit.resets_at_ms, now);
    let again = before
        .filter(|before| before.reason == Block::UsageLimit)
        .filter(|before| before.until_ms.saturating_add(SOON_AGAIN) > now)
        // Several sessions that reach the same limit at once are not another attempt.
        .map_or(0, |before| before.again + u32::from(before.until_ms <= now));
    let step = usize::try_from(again).unwrap_or(usize::MAX);
    let at_least = now + GROWING[step.min(GROWING.len() - 1)];
    Blocked {
        reason: Block::UsageLimit,
        until_ms: resets_at_ms.map_or(at_least, |reset| at_least.max(reset + MARGIN)),
        resets_at_ms,
        window: limit.window.clone(),
        again,
    }
}

fn tells_sign_in(item: &HarnessObservation) -> bool {
    matches!(&item.kind, HarnessObservationKind::Diagnostic { code, .. } if code == SIGN_IN_NOTE_CODE)
}

fn cost(observations: &[HarnessObservation]) -> u64 {
    observations
        .iter()
        .filter_map(|item| match &item.kind {
            HarnessObservationKind::Usage {
                total_cost_micros, ..
            } => *total_cost_micros,
            _ => None,
        })
        .fold(0, u64::saturating_add)
}

/// The end of a sign-in that `observations` report, if they report one.
pub fn ended(observations: &[HarnessObservation]) -> Option<HarnessSignInEnd> {
    (observations.iter().rev()).find_map(|item| HarnessSignInEnd::from_observation(&item.kind))
}

#[cfg(test)]
#[path = "sign_ins_tests.rs"]
mod tests;
