//! Who is signed in, what is left of the free amount, and whether a machine stays within it.
use crate::{
    codespaces::{Codespace, Codespaces, MOST_ON},
    gh::{Failure, LIMIT, MISSING, NOT_PAID, NOT_SIGNED_IN, parsed},
};
use bcode_machine_models::{AccountCheck, MachineAllowance, MachineCommand};
use chrono::{DateTime, Datelike as _, Utc};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest as _, Sha256};
use std::{io::Write as _, path::Path, time::Duration};

/// The right to use Codespaces.
const CODESPACE: &str = "codespace";
/// The right to read the plan and what was used, for which GitHub has no smaller one.
const USER: &str = "user";
/// What an hour of one processor costs, in USD, at the list prices of December 2026.
pub const CORE_HOUR: f64 = 0.09;
/// What keeping a GB for a month costs, in USD, at the same prices.
pub const GB_MONTH: f64 = 0.07;
/// Seconds for which what GitHub told is used again. It counts once an hour itself.
const FRESH: i64 = 600;
/// Minutes that a machine may have used without this knowing: GitHub counts once an hour, and what
/// it told is used again for a while.
const UNCOUNTED: u64 = 60 + FRESH.unsigned_abs() / 60;
/// Days for which a machine that is off is kept, unless the user says otherwise.
const KEEP_DAYS: u8 = 7;
/// How long the check of the rights may hold up a command.
const MOMENT: Duration = Duration::from_secs(10);

/// What the user configured in `[plugins.config."bcode.codespaces"]`.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Whether machines may cost money.
    pub allow_paid: bool,
    /// Days for which GitHub keeps one that is off, 30 at most and 7 without it.
    pub keep_days: Option<u8>,
}

impl Settings {
    /// Read the user's own settings. A repository cannot set these, as they spend the user's money.
    pub fn load() -> Result<Self, Failure> {
        let file = bcode_config::default_config_dir().join(bcode_config::DEFAULT_CONFIG_FILE_NAME);
        let mut overrides = bcode_config::ConfigLoadOverrides::from_environment();
        overrides.exclusive_config_path = bcode_config::process_exclusive_config_path();
        let config = bcode_config::load_config_from_paths_with_overrides(&[file], &overrides)
            .map_err(|error| Failure::failed(error.to_string()))?;
        let settings = config.plugins.config.get("bcode.codespaces").cloned();
        settings.map_or_else(|| Ok(Self::default()), Self::read)
    }

    fn read<'de, D: serde::Deserializer<'de>>(settings: D) -> Result<Self, Failure>
    where
        D::Error: std::fmt::Display,
    {
        let refused = |error: &dyn std::fmt::Display| {
            Failure::failed(format!(
                "invalid [plugins.config.\"bcode.codespaces\"]: {error}"
            ))
        };
        let read = Self::deserialize(settings).map_err(|error| refused(&error))?;
        // With 0, GitHub deletes a machine as soon as it is off.
        if read.keep_days.is_some_and(|days| !(1..=30).contains(&days)) {
            return Err(refused(&"`keep_days` is a number from 1 to 30"));
        }
        Ok(read)
    }

    pub fn keep_minutes(self) -> u64 {
        u64::from(self.keep_days.unwrap_or(KEEP_DAYS)) * 24 * 60
    }
}

/// The rights of the sign-in, as they were seen.
#[derive(Deserialize, Serialize)]
struct Rights {
    /// Tells apart sign-ins without telling what they are.
    of: String,
    /// Absent where GitHub does not tell them, as for tokens that are made for some purpose.
    scopes: Option<Vec<String>>,
    at: i64,
}

/// What GitHub told about the account.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Account {
    of: String,
    at: i64,
    pub login: String,
    /// Core-hours and GB-months that the plan has each month.
    included: (f64, f64),
    /// What was used of them this month.
    pub used: (f64, f64),
    /// GB-months that all codespaces took yesterday.
    stored: f64,
}

/// What a machine is about to be used for.
#[derive(Clone, Copy, Debug)]
pub enum Use {
    Create,
    Start,
    /// It runs, and each connection keeps it on.
    Reach,
}

#[allow(clippy::cast_precision_loss)] // They are minutes of at most days.
fn hours(minutes: u64) -> f64 {
    minutes as f64 / 60.0
}

/// Minutes that a machine still takes from what is left, when it may stay on for so many. Those that
/// GitHub has not counted belong to them, but no more than it can have run for.
fn counted(most: u64) -> u64 {
    (most + UNCOUNTED).min(MOST_ON)
}

impl Account {
    pub const fn core_hours(&self) -> f64 {
        self.included.0
    }

    /// Core-hours that are left, as GitHub counted them last.
    pub fn left(&self) -> f64 {
        (self.included.0 - self.used.0).max(0.0)
    }

    /// Core-hours that these may use until GitHub stops the last of them.
    pub fn promised<'a>(
        &self,
        codespaces: impl Iterator<Item = &'a Codespace>,
        now: DateTime<Utc>,
    ) -> f64 {
        codespaces
            .filter(|one| one.is_active() && self.pays(one))
            // One that does not tell counts as the largest there is.
            .map(|one| f64::from(one.cores().unwrap_or(32)) * hours(counted(one.most_minutes(now))))
            .sum()
    }

    /// GB-months that the codespaces there are will still take this month. GitHub does not tell the
    /// size of one, only what all took on a day. So that goes on until the last of them is gone.
    fn storage_needed(&self, all: &[Codespace], now: DateTime<Utc>) -> f64 {
        let Some(month) = renews(now).and_then(|at| DateTime::from_timestamp(at.cast_signed(), 0))
        else {
            return self.stored * 31.0;
        };
        let own = all.iter().filter(|one| self.pays(one));
        let ends = own.map(|one| one.kept_until(now).map_or(month, |until| until.min(month)));
        let minutes = ends.max().map_or(0, |end| (end - now).num_minutes().max(0));
        self.stored * hours(minutes.unsigned_abs()) / 24.0
    }

    /// Whether a codespace takes from this account.
    pub fn pays(&self, codespace: &Codespace) -> bool {
        let owner = codespace.billable_owner.as_ref();
        owner.is_none_or(|owner| owner.login.eq_ignore_ascii_case(&self.login))
    }
}

#[derive(Deserialize)]
pub struct User {
    pub login: String,
    #[serde(default)]
    plan: Option<Plan>,
}

#[derive(Deserialize)]
struct Plan {
    name: String,
}

/// What each plan of a personal account includes a month: core-hours and GB-months, as in
/// <https://docs.github.com/billing/concepts/product-billing/github-codespaces>.
fn included(plan: &str) -> Option<(f64, f64)> {
    match plan {
        "free" => Some((120.0, 15.0)),
        "pro" => Some((180.0, 20.0)),
        _ => None,
    }
}

fn unix(time: DateTime<Utc>) -> u64 {
    u64::try_from(time.timestamp()).unwrap_or_default()
}

/// When the free amount is filled up again: as the next month begins, in UTC.
fn renews(now: DateTime<Utc>) -> Option<u64> {
    let (year, month) = match now.month() {
        12 => (now.year() + 1, 1),
        month => (now.year(), month + 1),
    };
    let first = chrono::NaiveDate::from_ymd_opt(year, month, 1)?;
    Some(unix(first.and_hms_opt(0, 0, 0)?.and_utc()))
}

/// Core-hours and GB-months in a report of usage. They are taken from the money before discounts,
/// which has the same rate for a core-hour of every size. The error tells that it is not known.
fn used(report: &str) -> Result<(f64, f64), Failure> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Report {
        usage_items: Vec<Item>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Item {
        product: String,
        sku: String,
        quantity: f64,
        gross_amount: f64,
    }
    let report: Report = parsed(report)?;
    let (mut compute, mut storage) = (0.0, 0.0);
    for item in report.usage_items {
        if !item.product.eq_ignore_ascii_case("codespaces") {
            continue;
        }
        let sku = item.sku.to_ascii_lowercase();
        let is_told = item.gross_amount > 0.0 || item.quantity <= 0.0;
        if sku.contains("storage") {
            // So little that it costs less than what is told.
            storage += item.gross_amount / GB_MONTH;
        } else if sku.contains("compute") && is_told {
            compute += item.gross_amount / CORE_HOUR;
        } else {
            return Err(Failure::failed(
                "what GitHub tells about the use of Codespaces is not understood",
            ));
        }
    }
    Ok((compute, storage))
}

/// What a file of this plugin remembers, if it can be read.
pub fn remembered<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Remember something at once. Without that, it is only asked for again.
pub fn remember(path: &Path, value: &[u8]) {
    let write = || {
        let directory = path.parent()?;
        bcode_confined_fs::create_private_dir_all(directory).ok()?;
        let mut file = tempfile::NamedTempFile::new_in(directory).ok()?;
        file.write_all(value).ok()?;
        file.persist(path).ok()
    };
    let _ = write();
}

pub fn remember_json<T: Serialize>(path: &Path, value: &T) {
    if let Ok(value) = serde_json::to_vec(value) {
        remember(path, &value);
    }
}

fn name_of(token: &str) -> String {
    hex::encode(Sha256::digest(token))
}

impl Codespaces {
    /// Who is signed in, with the rights of the sign-in where GitHub tells them.
    pub async fn user(&self, limit: Duration) -> Result<(User, Option<Vec<String>>), Failure> {
        let args = ["api", "--hostname", "github.com", "--include", "user"];
        let answer = self.gh.run(&args, None, limit).await?;
        // The headers end with an empty line.
        let answer = answer.replace("\r\n", "\n");
        let (headers, body) = answer.split_once("\n\n").ok_or_else(Failure::unexpected)?;
        let scopes = headers.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("x-oauth-scopes").then(|| {
                let scopes = value.split(',').map(str::trim);
                scopes.map(str::to_owned).collect()
            })
        });
        Ok((parsed(body)?, scopes))
    }

    /// Which rights a sign-in lacks. GitHub is asked once for each sign-in, and about one that
    /// lacks some again after a while. Without an answer, none is known to be missing.
    async fn lacks(&self, token: &str, settings: Settings, again: bool) -> Vec<&'static str> {
        let file = self.home.join("rights.json");
        let (of, now) = (name_of(token), Utc::now().timestamp());
        let missing = |rights: &Rights| -> Vec<&'static str> {
            let needed = [CODESPACE, USER];
            let needed = needed.into_iter().filter(|right| {
                (*right != USER || !settings.allow_paid)
                    && (rights.scopes.as_ref())
                        .is_some_and(|scopes| !scopes.iter().any(|scope| scope == right))
            });
            needed.collect()
        };
        if let Some(rights) = remembered::<Rights>(&file).filter(|rights| rights.of == of && !again)
        {
            let missing = missing(&rights);
            if missing.is_empty() || (0..FRESH).contains(&(now - rights.at)) {
                return missing;
            }
        }
        let Ok((_, scopes)) = self.user(MOMENT).await else {
            return Vec::new();
        };
        let rights = Rights {
            of,
            scopes,
            at: now,
        };
        remember_json(&file, &rights);
        missing(&rights)
    }

    /// Why nothing works here, if so. `again` asks GitHub also about what is remembered.
    pub async fn ready(&self, again: bool) -> Result<(), Failure> {
        let settings = (self.settings)()?;
        let token = self.gh.token().await?;
        let path = std::env::var_os("PATH").unwrap_or_default();
        for program in ["ssh", "ssh-keygen"] {
            if !std::env::split_paths(&path).any(|at| at.join(program).is_file()) {
                return Err(Failure::new(
                    MISSING,
                    format!("install OpenSSH: there is no `{program}` on the PATH"),
                ));
            }
        }
        let lacks = self.lacks(&token, settings, again).await;
        let what = match lacks[..] {
            [] => return Ok(()),
            [USER] => {
                "the sign-in of gh lacks the right `user`, without which GitHub does not tell what \
                 is left of the free amount"
            }
            [_] => "the sign-in of gh lacks the right `codespace`",
            _ => "the sign-in of gh lacks the rights `codespace` and `user`",
        };
        Err(Failure::new(NOT_SIGNED_IN, what))
    }

    /// The account with what it used, where GitHub tells that, or more where more was seen here.
    pub async fn account(&self) -> Result<Account, Failure> {
        let mut account = self.told_account().await?;
        account.used.0 = account.used.0.max(self.seen(&account.login, Utc::now()));
        Ok(account)
    }

    /// Core-hours that GitHub told last for an account, if that was this month.
    pub fn told_last(&self, login: Option<&str>, now: DateTime<Utc>) -> Option<f64> {
        let known = remembered::<Account>(&self.home.join("account.json"))?;
        let at = DateTime::from_timestamp(known.at, 0)?;
        let is_same = login.is_none_or(|login| login.eq_ignore_ascii_case(&known.login));
        (is_same && (at.year(), at.month()) == (now.year(), now.month())).then_some(known.used.0)
    }

    async fn told_account(&self) -> Result<Account, Failure> {
        let file = self.home.join("account.json");
        let now = Utc::now();
        let of = name_of(&self.gh.token().await?);
        let known = remembered::<Account>(&file).filter(|known| {
            let at = DateTime::from_timestamp(known.at, 0).unwrap_or_default();
            known.of == of
                && (0..FRESH).contains(&(now.timestamp() - known.at))
                && at.month() == now.month()
        });
        if let Some(known) = known {
            return Ok(known);
        }
        let (user, _) = self.user(LIMIT).await?;
        let included = user.plan.as_ref().and_then(|plan| included(&plan.name));
        let included = included.ok_or_else(|| {
            Failure::failed(match user.plan {
                None => "GitHub does not tell this sign-in the plan of the account".to_owned(),
                Some(plan) => format!("it is not known what the plan {} includes", plan.name),
            })
        })?;
        let path = format!(
            "users/{}/settings/billing/usage?year={}&month={}",
            user.login,
            now.year(),
            now.month()
        );
        // The time before today is counted for the most part.
        let day = now - chrono::Duration::days(1);
        let yesterday = format!(
            "users/{}/settings/billing/usage?year={}&month={}&day={}",
            user.login,
            day.year(),
            day.month(),
            day.day()
        );
        let (_, stored) = used(&self.gh.call("GET", &yesterday, None, LIMIT).await?)?;
        let account = Account {
            stored,
            of,
            at: now.timestamp(),
            included,
            used: used(&self.gh.call("GET", &path, None, LIMIT).await?)?,
            login: user.login,
        };
        remember_json(&file, &account);
        Ok(account)
    }

    pub async fn allowance(&self) -> Result<MachineAllowance, Failure> {
        // Those that run are counted until now by this.
        let codespaces = self.all().await?;
        let account = self.account().await?;
        let active = codespaces.iter().filter(|one| one.is_active());
        let active = active.filter(|one| account.pays(one));
        Ok(MachineAllowance {
            left: account.left(),
            unit: "core-hours".to_owned(),
            // Nobody knows the sum when one of them does not tell its size.
            used_per_hour: active.map(|one| Some(f64::from(one.cores()?))).sum(),
            renews_at: renews(Utc::now()),
        })
    }

    /// Refuse a machine that would cost money, unless the user allows it. `one` is where it exists
    /// already.
    ///
    /// Whoever is connected keeps a machine on, and nothing tells how long that will be. So what is
    /// left has to last until GitHub stops every machine, 12 hours after its start.
    pub async fn pays(
        &self,
        cores: u32,
        how: Use,
        one: Option<&Codespace>,
        all: &[Codespace],
    ) -> Result<(), Failure> {
        if (self.settings)()?.allow_paid {
            return Ok(());
        }
        let allow = "or set `allow_paid = true` in [plugins.config.\"bcode.codespaces\"]";
        let account = self.account().await;
        let account = account.map_err(|failure| {
            let what = "it is not known what is left of the free amount of Codespaces";
            Failure {
                status: failure.status,
                ..Failure::new(
                    match failure.code {
                        code @ (MISSING | NOT_SIGNED_IN) => code,
                        _ => COST_UNKNOWN,
                    },
                    format!(
                        "{what}: {}; use `bcode machine login codespaces`, {allow}",
                        failure.message
                    ),
                )
            }
        })?;
        let now = Utc::now();
        // Using one that runs changes nothing about what is stored.
        if !matches!(how, Use::Reach) {
            let needs = account.storage_needed(all, now);
            if account.used.1 + needs >= account.included.1 {
                return Err(Failure::new(
                    NOT_PAID,
                    format!(
                        "{:.1} of {:.0} free GB-months of storage are used this month, and what is \
                         kept now needs {needs:.1} more; delete codespaces that you do not need, \
                         which counts from tomorrow, wait for the next month, {allow}",
                        account.used.1, account.included.1
                    ),
                ));
            }
        }
        let others = all
            .iter()
            .filter(|other| one.is_none_or(|one| one.name != other.name));
        let promised = account.promised(others, now);
        let minutes = match (how, one) {
            (Use::Reach, Some(one)) => counted(one.most_minutes(now)),
            // It may have run until just now.
            (Use::Start, _) => MOST_ON + UNCOUNTED,
            _ => MOST_ON,
        };
        let needed = f64::from(cores) * hours(minutes);
        if promised + needed <= account.left() {
            return Ok(());
        }
        Err(Failure::new(
            NOT_PAID,
            format!(
                "{:.0} of {:.0} free core-hours are left this month; this machine may use {:.0} \
                 until GitHub stops it, 12 hours after its start{}. Take a smaller size, stop \
                 others, wait for the next month, {allow}",
                account.left().floor(),
                account.core_hours(),
                needed.ceil(),
                if promised > 0.0 {
                    format!(", and those that run {:.0}", promised.ceil())
                } else {
                    String::new()
                },
            ),
        ))
    }

    /// Refuse what somebody pays for of whom GitHub does not tell, unless the user allows costs.
    pub fn payer_unknown(&self) -> Result<(), Failure> {
        if (self.settings)()?.allow_paid {
            return Ok(());
        }
        Err(Failure::new(
            COST_UNKNOWN,
            "GitHub does not tell who would pay for this codespace; set `allow_paid = true` in \
             [plugins.config.\"bcode.codespaces\"] to allow any costs",
        ))
    }

    /// Refuse a machine for which somebody else would pay, unless the user allows it.
    pub async fn is_own_cost(&self, payer: Option<&str>) -> Result<(), Failure> {
        let Some(payer) = payer else {
            return Ok(());
        };
        if (self.settings)()?.allow_paid {
            return Ok(());
        }
        let account = self.account().await?;
        if account.login.eq_ignore_ascii_case(payer) {
            return Ok(());
        }
        Err(Failure::new(
            NOT_PAID,
            format!(
                "{payer} would pay for codespaces of this repository, for whom none are free; set \
                 `allow_paid = true` in [plugins.config.\"bcode.codespaces\"] to allow that"
            ),
        ))
    }

    /// Ask GitHub whether everything that machines need works.
    pub async fn check(&self) -> Result<AccountCheck, Failure> {
        let mut problems = Vec::new();
        problems.extend(self.ready(true).await.err());
        let user = self.user(LIMIT).await;
        let account = user.as_ref().ok().map(|(user, _)| {
            let plan = user.plan.as_ref();
            plan.map_or_else(
                || user.login.clone(),
                |plan| format!("{}, {}", user.login, plan.name),
            )
        });
        if problems.is_empty() {
            problems.extend(user.err());
            problems.extend(self.all().await.err());
            if !(self.settings)()?.allow_paid {
                problems.extend(self.account().await.err());
            }
        }
        Ok(AccountCheck {
            account,
            problems: problems.into_iter().map(|one| one.message).collect(),
        })
    }

    /// A sign-in that exists keeps the rights that it has.
    pub async fn sign_in(&self, token: bool) -> MachineCommand {
        let scopes = format!("{CODESPACE},{USER}");
        let words: &[&str] = if token {
            &["login", "--hostname", "github.com", "--with-token"]
        } else if self.gh.token().await.is_ok() {
            &["refresh", "--hostname", "github.com", "--scopes", &scopes]
        } else {
            &["login", "--hostname", "github.com", "--scopes", &scopes]
        };
        MachineCommand {
            program: self.gh.program.display().to_string(),
            args: std::iter::once(&"auth")
                .chain(words)
                .map(|word| (*word).to_owned())
                .collect(),
        }
    }
}

/// The code of a refusal because it is not known what something would cost.
pub const COST_UNKNOWN: &str = "codespaces_cost_unknown";

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().expect("time")
    }

    #[test]
    fn the_free_amount_is_filled_up_as_the_next_month_begins() {
        for (now, next) in [
            ("2026-12-28T10:00:00Z", "2027-01-01T00:00:00Z"),
            ("2027-01-31T23:59:59Z", "2027-02-01T00:00:00Z"),
        ] {
            assert_eq!(renews(at(now)), Some(unix(at(next))));
        }
    }

    #[test]
    fn every_size_counts_by_its_processors() {
        let report = r#"{"usageItems":[
            {"product":"Codespaces","sku":"codespaces_compute_d2","quantity":10,"grossAmount":1.8,"netAmount":0},
            {"product":"codespaces","sku":"Codespaces compute 8-core","quantity":1,"grossAmount":0.72,"netAmount":0.72},
            {"product":"Codespaces","sku":"codespaces_storage","quantity":3,"grossAmount":0.21,"netAmount":0},
            {"product":"Actions","sku":"actions_linux","quantity":100,"grossAmount":0.8,"netAmount":0.8}]}"#;
        let (compute, storage) = used(report).expect("understood");
        assert!((compute - 28.0).abs() < 1e-9 && (storage - 3.0).abs() < 1e-9);
        assert_eq!(used(r#"{"usageItems":[]}"#).expect("nothing"), (0.0, 0.0));
        // Rather than to take it for free.
        for odd in [
            r#"{"product":"Codespaces","sku":"codespaces_gpu","quantity":1,"grossAmount":5}"#,
            r#"{"product":"Codespaces","sku":"codespaces_compute_d2","quantity":1,"grossAmount":0}"#,
        ] {
            used(&format!(r#"{{"usageItems":[{odd}]}}"#)).expect_err("not known");
        }
    }

    #[test]
    fn what_is_kept_takes_storage_until_it_is_gone_or_the_month_ends() {
        let account = Account {
            of: String::new(),
            at: 0,
            login: "me".to_owned(),
            included: (120.0, 15.0),
            used: (0.0, 0.0),
            stored: 0.5,
        };
        let one = |rest: &str| -> Codespace {
            let text = format!(r#"{{"name":"a","billable_owner":{{"login":"me"}},{rest}}}"#);
            serde_json::from_str(&text).expect("codespace")
        };
        let off = one(r#""state":"Shutdown","retention_expires_at":"2026-11-05T00:00:00Z""#);
        // It may run for 2 more hours and is kept for a day then.
        let on = one(
            r#""state":"Available","last_used_at":"2026-10-31T14:00:00Z","retention_period_minutes":1440"#,
        );
        let unknown = one(r#""state":"Shutdown""#);
        let mut other = one(r#""state":"Shutdown""#);
        other.billable_owner = serde_json::from_str(r#"{"login":"org"}"#).expect("owner");
        for (all, now, days) in [
            (vec![], "2026-11-01T00:00:00Z", 0.0),
            (vec![&other], "2026-11-01T00:00:00Z", 0.0),
            (vec![&off, &other], "2026-11-01T00:00:00Z", 4.0),
            (vec![&on], "2026-11-01T00:00:00Z", 1.0 + 2.0 / 24.0),
            (vec![&on, &off], "2026-11-01T00:00:00Z", 4.0),
            (vec![&unknown], "2026-11-01T00:00:00Z", 30.0),
            (vec![&off], "2026-10-31T12:00:00Z", 0.5),
        ] {
            let all: Vec<Codespace> = all.into_iter().cloned().collect();
            let needed = account.storage_needed(&all, at(now));
            assert!((needed / 0.5 - days).abs() < 1e-9, "{now}: {needed}");
        }
    }

    #[test]
    fn settings_that_would_delete_work_or_are_misspelled_are_refused() {
        let read = |text: &str| Settings::read(toml::from_str::<toml::Value>(text).expect("toml"));
        let settings = read("allow_paid = true\nkeep_days = 7").expect("settings");
        assert!(settings.allow_paid);
        assert_eq!(settings.keep_minutes(), 7 * 24 * 60);
        assert_eq!(Settings::default().keep_minutes(), 7 * 24 * 60);
        for wrong in ["keep_days = 0", "keep_days = 31", "allow_payed = true"] {
            read(wrong).expect_err(wrong);
        }
    }
}
