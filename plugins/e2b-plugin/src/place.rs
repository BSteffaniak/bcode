//! One service as a provider: its machines, and what can be done with them.
use crate::{
    config::{Entry, Network},
    envd::Envd,
    key, offers,
    renew::{LEAST, Renewal},
    service::{Failure, NOT_FOUND, REVOKED, Service, UNSUPPORTED},
};
use bcode_machine_models::{
    AccountCheck, AttemptName, AttemptRequest, AttemptResult, KeptMachine, KeptMachines, Machine,
    MachineAllowance, MachineAmount, MachineCommand, MachineCreateRequest, MachineProviderInfo,
    MachineState, MachineUsage, Pool, Refused, Room, SizeList, is_attempt,
};
use chrono::{DateTime, Utc};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Marks the machines of Bcode among all of the account. Those of `bmux machine` have it too.
const MARK: (&str, &str) = ("machine", "managed");
/// Has the name of the attempt that a machine was made in.
const ATTEMPT: &str = "attempt";
/// The service's words for a machine whose programs did not answer when it was paused. Its memory is of no
/// use then.
const UNRESPONSIVE: &str = "sandbox_snapshot_guest_agent_unresponsive";
/// For an account that cannot pause a machine without its memory.
const NO_DISK_ALONE: &str = "snapshot_filesystem_only_disabled";
const HOUR: f64 = 3600.0;
const DAY: u64 = 24 * 3600;

pub fn now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |now| now.as_secs())
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "settings hold at most a year, and nothing below 0"
)]
pub fn seconds(hours: f64) -> u64 {
    (hours * HOUR) as u64
}

/// A machine as the service tells of it.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sandbox {
    #[serde(rename = "sandboxID")]
    pub id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    alias: Option<String>,
    #[serde(rename = "templateID", default)]
    template: Option<String>,
    #[serde(default)]
    metadata: Option<BTreeMap<String, String>>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    pausing: bool,
    #[serde(default)]
    pause_reason: Option<String>,
    #[serde(default)]
    started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    end_at: Option<DateTime<Utc>>,
    /// When it is deleted, for a paused one of a service that tells it.
    #[serde(default)]
    expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    envd_unresponsive_at_pause: Option<bool>,
    #[serde(default)]
    pub envd_access_token: Option<String>,
    #[serde(default)]
    pub domain: Option<String>,
}

fn unix(at: DateTime<Utc>) -> u64 {
    u64::try_from(at.timestamp()).unwrap_or_default()
}

impl Sandbox {
    fn label(&self, name: &str) -> Option<&str> {
        self.metadata.as_ref()?.get(name).map(String::as_str)
    }

    fn is_ours(&self) -> bool {
        self.label(MARK.0) == Some(MARK.1) && matches!(&*self.state, "running" | "paused")
    }

    pub fn is_running(&self) -> bool {
        self.state == "running" && !self.pausing
    }

    fn is_paused(&self) -> bool {
        self.state == "paused"
    }

    /// When the service pauses it.
    pub fn ends(&self) -> Option<u64> {
        self.end_at.filter(|_| self.is_running()).map(unix)
    }

    /// What the user calls it.
    pub fn name(&self) -> &str {
        let given = self.name.as_deref().or_else(|| self.label("name"));
        given
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&self.id)
    }

    fn machine(&self) -> Machine {
        let detail = if self.is_paused() && self.envd_unresponsive_at_pause == Some(true) {
            Some("it did not answer when it was paused; `bcode machine recover` starts it afresh")
        } else {
            self.pause_reason
                .as_deref()
                .and_then(|reason| match reason {
                    "timeout" => Some("its time was up"),
                    "idle" => Some("nothing happened there"),
                    "memory_pressure" => Some("the service needed its memory"),
                    "maintenance" => Some("the service is being maintained"),
                    "hold" => Some("the account is on hold, such as without credit"),
                    "egress_unapplied" => Some("a change of its network could not be applied"),
                    _ => None,
                })
        };
        Machine {
            id: self.id.clone(),
            name: self.name().to_owned(),
            state: match &*self.state {
                "running" if self.pausing => MachineState::Stopping,
                "running" => MachineState::Running,
                _ => MachineState::Stopped,
            },
            detail: detail.map(str::to_owned),
            stops_at: self.ends(),
            size: self.alias.clone().or_else(|| self.template.clone()),
        }
    }
}

/// What a machine can be called in an address.
fn is_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// One service, with what this computer has for it.
#[derive(Clone)]
pub struct Place {
    pub entry: Entry,
    /// Where keys are saved.
    pub keys: PathBuf,
    /// This program, which reaches machines and signs in.
    pub program: Option<PathBuf>,
    /// Why the settings cannot be used. They are the bundled ones then.
    pub broken: Option<String>,
}

impl Place {
    pub fn new(entry: Entry) -> Self {
        Self {
            entry,
            keys: key::directory(),
            program: std::env::current_exe().ok(),
            broken: None,
        }
    }

    /// Whether nobody is signed in, and nothing else is wrong.
    pub fn lacks_key(&self) -> bool {
        self.broken.is_none() && matches!(key::find(&self.keys, &self.entry), Ok(None))
    }

    pub fn describe(&self) -> MachineProviderInfo {
        let not_set_up = self.lacks_key();
        let problem = match (&self.broken, key::find(&self.keys, &self.entry)) {
            (Some(error), _) => Some(error.clone()),
            (None, Err(error)) => Some(error),
            (None, Ok(None)) => Some(format!("there is no key for {}", self.entry.name)),
            (None, Ok(Some(_))) => None,
        };
        MachineProviderInfo {
            provider_id: self.entry.id.clone(),
            display_name: self.entry.name.clone(),
            problem,
            not_set_up,
            existing: false,
            no_copies: true,
            disposable: false,
        }
    }

    pub fn service(&self) -> Result<Service, Failure> {
        if let Some(error) = &self.broken {
            return Err(Failure::failed(error.clone()));
        }
        let key = key::find(&self.keys, &self.entry).map_err(Failure::failed)?;
        let key = key.ok_or_else(|| {
            Failure::new(
                REVOKED,
                format!(
                    "there is no key for {}; use `bcode machine login {}`",
                    self.entry.name, self.entry.id
                ),
            )
        })?;
        Service::new(self.entry.clone(), key)
    }

    /// Bcode's machines, or those among them that have another label.
    async fn sandboxes(&self, label: Option<(&str, &str)>) -> Result<Vec<Sandbox>, Failure> {
        // The labels are a query of their own. All that we make have no letter that needs care there.
        let labels: Vec<_> = [Some(MARK), label]
            .into_iter()
            .flatten()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        let query = [
            ("metadata", &*labels.join("&")),
            ("state", "running,paused"),
        ];
        let service = self.service()?;
        let mut all: Vec<Sandbox> = service.read_all("/v2/sandboxes", &query).await?;
        // Whatever the service made of the question.
        all.retain(|sandbox| {
            sandbox.is_ours()
                && label.is_none_or(|(name, value)| sandbox.label(name) == Some(value))
        });
        Ok(all)
    }

    pub async fn list(&self) -> Result<Vec<Machine>, Failure> {
        let all = self.sandboxes(None).await?;
        Ok(all.iter().map(Sandbox::machine).collect())
    }

    /// One of Bcode's machines. Others of the account do not exist here.
    pub async fn sandbox(&self, id: &str) -> Result<Sandbox, Failure> {
        let found = self.look_up(id).await?;
        found.ok_or_else(|| Failure::new(NOT_FOUND, "that is no machine of Bcode"))
    }

    /// Nothing for one that is there and not Bcode's.
    async fn look_up(&self, id: &str) -> Result<Option<Sandbox>, Failure> {
        if !is_id(id) {
            return Ok(None);
        }
        let read = self.service()?.read(&format!("/sandboxes/{id}")).await;
        let sandbox: Sandbox = read.map_err(|failure| self.gone_as_such(failure))?;
        Ok(Some(sandbox).filter(|sandbox| sandbox.is_ours() && sandbox.id == id))
    }

    /// What it means that the service knows no such machine.
    fn gone_as_such(&self, failure: Failure) -> Failure {
        if failure.status != Some(StatusCode::NOT_FOUND) {
            return failure;
        }
        let name = &self.entry.name;
        Failure::new(
            NOT_FOUND,
            if self.entry.keys_apart {
                format!(
                    "{name} shows no such machine to this key: it no longer exists, or it was made with \
                     another key; see {}",
                    self.page()
                )
            } else {
                "that machine no longer exists".to_owned()
            },
        )
    }

    pub async fn get(&self, id: &str) -> Result<Machine, Failure> {
        self.sandbox(id).await.map(|sandbox| sandbox.machine())
    }

    /// Change one machine, whose identifier in the path was looked at before.
    async fn change(&self, method: Method, path: &str, body: &Value) -> Result<(), Failure> {
        let changed = self.service()?.change(method, path, Some(body), None).await;
        changed
            .map(drop)
            .map_err(|failure| self.gone_as_such(failure))
    }

    /// For how long the service is asked to let a machine run.
    pub fn granted(&self, lifetime: u64) -> u64 {
        lifetime.min(seconds(self.entry.at_once_hours)).max(60)
    }

    /// Ask for a machine once.
    async fn make(
        &self,
        wanted: &MachineCreateRequest,
        attempt: &str,
        is_known: bool,
    ) -> Result<Machine, Failure> {
        let mut labels = BTreeMap::from([MARK, ("name", &*wanted.name)]);
        if is_known {
            labels.insert(ATTEMPT, attempt);
        }
        let mut body = json!({
            "templateID": wanted.size.as_deref().unwrap_or(&self.entry.template),
            "timeout": self.granted(wanted.lifetime_seconds),
            // Without this, a machine is deleted at its end, with all that is on it.
            "autoPause": true,
            "metadata": labels,
        });
        if self.entry.idle_pause {
            // What waits for a model does nothing. Bcode sees itself when a machine is not used.
            body["autoPauseIdle"] = json!(0);
        }
        self.open(&mut body);
        let made = self.service()?;
        let made = made.change(Method::POST, "/v2/sandboxes", Some(&body), Some(attempt));
        let made = made.await?;
        let id = made["sandboxID"]
            .as_str()
            .filter(|id| is_id(id))
            .ok_or_else(|| Failure {
                is_unsure: true,
                ..Failure::failed(format!("{} gave an unexpected answer", self.entry.name))
            })?;
        // It is there, and is not lost sight of only because it cannot be shown yet.
        Ok(self.get(id).await.unwrap_or_else(|_| Machine {
            id: id.to_owned(),
            name: wanted.name.clone(),
            state: MachineState::Starting,
            detail: None,
            stops_at: None,
            size: wanted.size.clone(),
        }))
    }

    /// What a machine may reach outside.
    fn open(&self, body: &mut Value) {
        let Entry { allow, .. } = &self.entry;
        match (self.entry.network, self.entry.network_lists) {
            (Network::Open, true) => body["egress"] = json!({ "mode": "open" }),
            (Network::Open, false) => body["allow_internet_access"] = json!(true),
            (Network::Closed, true) => body["egress"] = json!({ "mode": "closed" }),
            (Network::Closed, false) => body["allow_internet_access"] = json!(false),
            (Network::Listed, true) => body["egress"] = json!({ "add": allow }),
            (Network::Listed, false) => {
                body["network"] = json!({ "allowOut": allow, "denyOut": ["0.0.0.0/0"] });
            }
        }
    }

    pub async fn create(&self, wanted: &MachineCreateRequest) -> Result<Machine, Failure> {
        self.fits(wanted)?;
        // It is asked for once, so the name only has to be another one than all before.
        let time = SystemTime::now().duration_since(UNIX_EPOCH);
        let attempt = format!(
            "bcode-{}-{}",
            time.map_or(0, |time| time.as_nanos()),
            std::process::id()
        );
        self.make(wanted, &attempt, false).await
    }

    fn fits(&self, wanted: &MachineCreateRequest) -> Result<(), Failure> {
        if wanted.copy_of.is_some() {
            return Err(Failure::new(UNSUPPORTED, offers::NO_COPIES));
        }
        if wanted.lifetime_seconds > seconds(self.entry.longest_hours) {
            let hours = self.entry.longest_hours;
            return Err(Failure::failed(format!(
                "the longest time is {hours} hours"
            )));
        }
        Ok(())
    }

    /// Create a machine that `find_attempt` finds. Every error leaves open whether it was made.
    pub async fn create_once(&self, request: &AttemptRequest) -> Result<AttemptResult, Failure> {
        let refuse = |reason, message: &str| Ok(AttemptResult::refused(reason, message));
        if !is_attempt(&request.attempt) {
            return refuse(Refused::Impossible, "an attempt cannot be called that");
        }
        if request.snapshot.is_some() {
            return refuse(Refused::Impossible, offers::NO_COPIES);
        }
        if let Err(failure) = self.fits(&request.machine) {
            return refuse(Refused::Impossible, &failure.message);
        }
        let current = now();
        let Some(left) = request
            .create_before
            .checked_sub(current)
            .filter(|left| *left > 0)
        else {
            return refuse(Refused::None, "it was too late to make a machine");
        };
        let making = self.make(&request.machine, &request.attempt, true);
        let made = tokio::time::timeout(Duration::from_secs(left), making).await;
        let Ok(made) = made else {
            // It was sent, so it may still be made.
            return Err(Failure::failed(format!(
                "{} did not answer in time",
                self.entry.name
            )));
        };
        let failure = match made {
            Ok(machine) => return Ok(AttemptResult::made(machine)),
            Err(failure) => failure,
        };
        let Some(reason) = failure.refusal() else {
            return Err(failure);
        };
        let mut result = AttemptResult::refused(reason, failure.message);
        if let Some(refused) = &mut result.refused {
            refused.retry_after_seconds = failure.again_after.map(|wait| wait.as_secs());
        }
        Ok(result)
    }

    /// The machine of an attempt, by the label that it was made with.
    pub async fn find_attempt(&self, request: &AttemptName) -> Result<AttemptResult, Failure> {
        if !is_attempt(&request.attempt) {
            return Ok(AttemptResult::refused(
                Refused::None,
                "no attempt is called that",
            ));
        }
        let found = self.sandboxes(Some((ATTEMPT, &request.attempt))).await?;
        Ok(found.first().map_or_else(
            || AttemptResult::not_found(request.create_before, now()),
            |sandbox| AttemptResult::made(sandbox.machine()),
        ))
    }

    /// Set when the service pauses a machine that runs.
    pub async fn extend(&self, id: &str, lifetime: u64) -> Result<Machine, Failure> {
        let sandbox = self.sandbox(id).await?;
        if !sandbox.is_running() {
            return Err(Failure::failed(format!(
                "{} is stopped; start it with `bcode machine start`",
                sandbox.name()
            )));
        }
        self.set_time(id, self.granted(lifetime)).await?;
        self.get(id).await
    }

    pub async fn set_time(&self, id: &str, seconds: u64) -> Result<(), Failure> {
        let body = json!({ "timeout": seconds });
        self.change(Method::POST, &format!("/sandboxes/{id}/timeout"), &body)
            .await
    }

    pub async fn start(&self, id: &str, lifetime: u64) -> Result<Machine, Failure> {
        let sandbox = self.sandbox(id).await?;
        if sandbox.is_running() {
            // Somebody may have given it more time than this.
            let wanted = now() + self.granted(lifetime);
            return if sandbox.ends().is_none_or(|ends| ends < wanted) {
                self.extend(id, lifetime).await
            } else {
                Ok(sandbox.machine())
            };
        }
        let body = json!({ "timeout": self.granted(lifetime) });
        let started = self
            .change(Method::POST, &format!("/v2/sandboxes/{id}/connect"), &body)
            .await;
        started.map_err(|failure| {
            if failure.reason == UNRESPONSIVE {
                Failure::failed(format!(
                    "{} did not answer when it was paused, so it cannot go on where it was; `bcode \
                     machine recover` starts it from its disk",
                    sandbox.name()
                ))
            } else {
                failure
            }
        })?;
        self.get(id).await
    }

    /// Pause it, which keeps its disk and its memory.
    pub async fn stop(&self, id: &str) -> Result<Machine, Failure> {
        let sandbox = self.sandbox(id).await?;
        if sandbox.is_running() {
            self.pause(id, &json!({})).await?;
        }
        self.get(id).await
    }

    async fn pause(&self, id: &str, how: &Value) -> Result<(), Failure> {
        match self
            .change(Method::POST, &format!("/sandboxes/{id}/pause"), how)
            .await
        {
            // Somebody else, or its time, was faster.
            Err(failure) if failure.status == Some(StatusCode::CONFLICT) => {
                match self.sandbox(id).await {
                    Ok(sandbox) if !sandbox.is_running() => Ok(()),
                    _ => Err(failure),
                }
            }
            done => done,
        }
    }

    /// Start a machine from its disk alone.
    pub async fn recover(&self, id: &str) -> Result<Machine, Failure> {
        if !self.entry.reboots {
            return Err(Failure::new(UNSUPPORTED, offers::no_reboot(&self.entry)));
        }
        let sandbox = self.sandbox(id).await?;
        let left = sandbox.ends().map(|ends| ends.saturating_sub(now()));
        if sandbox.is_running() {
            match self.pause(id, &json!({ "memory": false })).await {
                // Its programs have to answer for that, and those of a machine that needs this may
                // not. With its memory it is paused all the same, and starts without.
                Err(failure)
                    if failure.status == Some(StatusCode::SERVICE_UNAVAILABLE)
                        || failure.reason == NO_DISK_ALONE =>
                {
                    self.pause(id, &json!({})).await?;
                }
                done => done?,
            }
        }
        let time = left.filter(|left| *left >= 600);
        let time = time.unwrap_or_else(|| self.granted(seconds(self.entry.at_once_hours)));
        let body = json!({ "timeout": time, "memory": false });
        self.change(Method::POST, &format!("/v2/sandboxes/{id}/connect"), &body)
            .await?;
        self.get(id).await
    }

    /// Delete a machine of Bcode. Others of the account are left alone.
    ///
    /// # Errors
    /// Also when the service knows no such machine but would not show one of another key, as then
    /// nobody knows whether it still costs money.
    pub async fn delete(&self, id: &str) -> Result<(), Failure> {
        match self.look_up(id).await {
            Ok(Some(_)) => {}
            Ok(None) => return Err(Failure::new(NOT_FOUND, "that is no machine of Bcode")),
            Err(failure) if failure.code == NOT_FOUND && !self.entry.keys_apart => return Ok(()),
            Err(failure) => return Err(failure),
        }
        let path = format!("/sandboxes/{id}");
        let service = self.service()?;
        match service.change(Method::DELETE, &path, None, None).await {
            // It was there a moment ago.
            Err(failure) if failure.status == Some(StatusCode::NOT_FOUND) => Ok(()),
            done => done.map(drop),
        }
    }

    pub async fn rename(&self, id: &str, name: &str) -> Result<Machine, Failure> {
        if !self.entry.renames {
            return Err(Failure::new(UNSUPPORTED, offers::no_new_name(&self.entry)));
        }
        self.sandbox(id).await?;
        self.change(
            Method::PATCH,
            &format!("/v1/sandboxes/{id}"),
            &json!({ "name": name }),
        )
        .await?;
        self.get(id).await
    }

    async fn used(&self, id: &str) -> Result<Used, Failure> {
        let path = format!("/v1/sandboxes/{id}/usage");
        self.service()?
            .read(&path)
            .await
            .map_err(|failure| self.gone_as_such(failure))
    }

    pub async fn usage(&self, id: &str) -> Result<MachineUsage, Failure> {
        if !self.entry.tells_usage {
            return Err(Failure::new(UNSUPPORTED, offers::no_usage(&self.entry)));
        }
        self.sandbox(id).await?;
        let used = self.used(id).await?;
        #[allow(
            clippy::cast_precision_loss,
            reason = "a machine runs for less than years"
        )]
        let hours = used.running_ms as f64 / 1000.0 / HOUR;
        let amount = |amount, unit: &str| MachineAmount {
            amount,
            unit: unit.to_owned(),
        };
        let credits = used.credits.map(|credits| amount(credits.total, "credits"));
        Ok(MachineUsage {
            used: [Some(amount(hours, "hours")), credits]
                .into_iter()
                .flatten()
                .collect(),
            per_hour: Vec::new(),
        })
    }

    /// Until when paused machines are kept at least.
    pub async fn kept(&self) -> Result<KeptMachines, Failure> {
        let mut machines = Vec::new();
        for sandbox in self
            .sandboxes(None)
            .await?
            .iter()
            .filter(|it| it.is_paused())
        {
            let until = match (sandbox.expires_at, self.entry.kept_days) {
                (Some(at), _) => Some(unix(at)),
                (None, Some(days)) => self.kept_until(sandbox, u64::from(days) * DAY).await,
                (None, None) => None,
            };
            machines.extend(until.map(|until| KeptMachine {
                id: sandbox.id.clone(),
                until,
            }));
        }
        Ok(KeptMachines { machines })
    }

    /// The service does not tell since when a machine is paused. It surely ran until then for as long
    /// as it ran in all, which is exactly that time unless it was paused before, too.
    async fn kept_until(&self, sandbox: &Sandbox, kept: u64) -> Option<u64> {
        let started = unix(sandbox.started_at?);
        let ran = if self.entry.tells_usage {
            let used = self.used(&sandbox.id).await;
            used.map_or(0, |used| used.running_ms / 1000)
        } else {
            0
        };
        Some(started + ran + kept)
    }

    pub async fn check(&self) -> Result<AccountCheck, Failure> {
        let problems = |failure: Failure| AccountCheck {
            account: None,
            problems: vec![failure.message],
        };
        if let Err(failure) = self.sandboxes(None).await {
            return Ok(problems(failure));
        }
        if !self.entry.tells_balance {
            return Ok(AccountCheck {
                account: None,
                problems: Vec::new(),
            });
        }
        let balance = match self.balance().await {
            Ok(balance) => balance,
            Err(failure) => return Ok(problems(failure)),
        };
        let left = balance.credits;
        Ok(AccountCheck {
            account: left.map(|left| format!("{left:.0} credits left")),
            problems: (!balance.hold.is_null())
                .then(|| format!("the account is on hold; see {}", self.page()))
                .into_iter()
                .collect(),
        })
    }

    pub fn page(&self) -> &str {
        self.entry.key_page.as_deref().unwrap_or(&self.entry.api)
    }

    async fn balance(&self) -> Result<Balance, Failure> {
        self.service()?.read("/v1/billing/balance").await
    }

    pub async fn allowance(&self) -> Result<MachineAllowance, Failure> {
        let balance = self.balance().await?;
        let left = balance.credits;
        let left = left.ok_or_else(|| Failure::failed("the account is not charged"))?;
        Ok(MachineAllowance {
            left,
            unit: "credits".to_owned(),
            used_per_hour: None,
            renews_at: None,
        })
    }

    pub async fn sizes(&self) -> SizeList {
        // A price that cannot be told now is not known. All else still is.
        let list = match (&self.entry.price_list, self.service()) {
            (Some(path), Ok(service)) => service.read(path).await.ok(),
            _ => None,
        };
        offers::sizes(&self.entry, list.as_ref())
    }

    /// How many machines of the account run, as far as the key sees them, also those that Bcode did not
    /// make.
    pub async fn room(&self) -> Result<Room, Failure> {
        let service = self.service()?;
        let all: Vec<Sandbox> = service
            .read_all("/v2/sandboxes", &[("state", "running")])
            .await?;
        let running = all
            .iter()
            .filter(|sandbox| sandbox.state == "running")
            .count();
        let running = u32::try_from(running).unwrap_or(u32::MAX);
        Ok(Room {
            pools: vec![Pool {
                id: "running".to_owned(),
                title: format!("running machines at {}", self.entry.name),
                unit: "machines".to_owned(),
                takes: 1.0,
                most: self.entry.most_running.map(f64::from),
                used: Some(f64::from(running)),
                // Others may run that this key does not see.
                complete: !self.entry.keys_apart,
                free: None,
                others: Vec::new(),
            }],
            wait_seconds: None,
        })
    }

    /// The local program that reaches a machine. It reads the key itself, so none is in here.
    pub async fn reach(&self, id: &str, terminal: bool) -> Result<MachineCommand, Failure> {
        self.sandbox(id).await?;
        self.runs(crate::cli::reach(&self.entry.id, id, terminal))
    }

    pub fn runs(&self, args: Vec<String>) -> Result<MachineCommand, Failure> {
        let program = self.program.as_ref();
        let program = program.ok_or_else(|| Failure::failed("could not find bcode"))?;
        Ok(MachineCommand {
            program: program.display().to_string(),
            args,
        })
    }

    /// The way to the programs of a machine that runs, when it ends, and what looks after that.
    #[allow(
        clippy::literal_string_with_formatting_args,
        reason = "the settings have these places to fill in"
    )]
    pub async fn connect(&self, id: &str) -> Result<(Envd, Option<u64>, Option<Renewal>), Failure> {
        let sandbox = self.sandbox(id).await?;
        if !sandbox.is_running() {
            // Merely asking a paused one would wake it at some services, which costs money.
            return Err(Failure::failed(format!(
                "{} is stopped; start it with `bcode machine start`",
                sandbox.name()
            )));
        }
        let domain = sandbox
            .domain
            .as_deref()
            .filter(|domain| !domain.is_empty());
        let address = self.entry.machines.replace("{id}", id);
        let address = address.replace("{domain}", domain.unwrap_or(&self.entry.domain));
        let envd = Envd::new(address, id, sandbox.envd_access_token.as_deref());
        let envd = envd.map_err(Failure::failed)?;
        let ends = sandbox.ends();
        let renewal = ends.map(|_| Renewal::new(self.clone(), envd.clone(), id.to_owned()));
        Ok((envd, ends, renewal))
    }

    /// Why nobody should look at a machine now without being asked to, if so.
    pub async fn left_alone(&self, id: &str) -> Result<Option<String>, Failure> {
        if !self.entry.wakes {
            return Ok(None);
        }
        let ends = self.sandbox(id).await?.ends();
        Ok(ends.filter(|ends| *ends <= now() + LEAST).map(|_| {
            "it is paused in a moment, and looking at it after that would start it again".to_owned()
        }))
    }

    pub fn sign_out(&self) -> Result<String, Failure> {
        key::forget(&self.keys, &self.entry).map_err(Failure::failed)?;
        let name = &self.entry.name;
        let page = self.page();
        Ok(
            match (key::in_environment(&self.entry), &self.entry.key_env) {
                (Some(_), Some(variable)) => {
                    format!(
                        "{variable} still has a key, which is used. The key is valid until you delete it at {page}"
                    )
                }
                _ => format!("the key is still valid at {name} until you delete it at {page}"),
            },
        )
    }
}

/// What a machine used up.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Used {
    #[serde(default)]
    running_ms: u64,
    #[serde(default)]
    credits: Option<Credits>,
}

#[derive(Deserialize)]
struct Credits {
    total: f64,
}

#[derive(Deserialize)]
struct Balance {
    credits: Option<f64>,
    #[serde(default)]
    hold: Value,
}
