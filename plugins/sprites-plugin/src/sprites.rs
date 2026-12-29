//! The operations on sprites.
use crate::{
    flyctl,
    reach::{Ssh, Target},
    service::{Failure, NOT_FOUND, Repeat, SPENT, Service, UNSUPPORTED},
    token::{self, Token},
};
use bcode_machine_models::{
    AccountCheck, Machine, MachineAmount, MachineCommand, MachineCreateRequest,
    MachineProviderInfo, MachineState, MachineUsage, OtherSizes,
};
use chrono::{DateTime, FixedOffset, SecondsFormat};
use rand::TryRngCore as _;
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

/// Where the service is.
pub const ADDRESS: &str = "https://api.sprites.dev";
/// Begins the names of this plugin's sprites, so that a token can be limited to them.
pub const PREFIX: &str = "bcode-";
/// Marks them. Others are neither shown nor changed.
pub const LABEL: &str = "machine=managed";
/// The size of a machine for which none was chosen.
pub const USUAL_SIZE: &str = "default";
/// By name: processors and gigabytes of memory. With more than 16, the service cannot keep the memory
/// of one that sleeps.
pub const SIZES: [(&str, u32, u32); 3] = [("default", 4, 8), ("small", 2, 4), ("large", 8, 16)];
/// Gigabytes that a disk can hold. Only what is used costs anything, and a copy cannot have more.
pub const DISK: u64 = 100;

/// Dollars at the list prices of December 2026: for an hour of a processor, of a gigabyte of memory,
/// and of a gigabyte of disk while the sprite is awake and always.
pub const PROCESSOR: f64 = 0.0385;
pub const MEMORY: f64 = 0.021_875;
pub const DISK_IN_USE: f64 = 0.000_683;
pub const DISK_KEPT: f64 = 0.000_027;
/// For a thousand requests that write to the disk.
pub const WRITES: f64 = 0.005;
/// The longest name that the service takes.
const LONGEST_NAME: usize = 64;

#[derive(Clone, Debug, Deserialize)]
pub struct Sprite {
    id: String,
    name: String,
    organization: String,
    /// Another one, of its virtual machine, is wrong while it sleeps.
    status: String,
    created_at: String,
    #[serde(default, deserialize_with = "lenient")]
    created_at_ms: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    labels: Vec<String>,
    #[serde(default, deserialize_with = "lenient")]
    config: Option<Config>,
    #[serde(default, deserialize_with = "lenient")]
    last_error: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    last_error_message: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    stop_reason: Option<StopReason>,
    #[serde(default, deserialize_with = "lenient")]
    spend_limit: Option<SpendLimit>,
    #[serde(default, deserialize_with = "lenient")]
    last_start: Option<LastStart>,
}

#[derive(Clone, Debug, Deserialize)]
struct Config {
    #[serde(default, deserialize_with = "lenient")]
    max_cpus: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    max_ram_gb: Option<f64>,
}

#[derive(Clone, Debug, Deserialize)]
struct StopReason {
    #[serde(default, deserialize_with = "lenient")]
    reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct SpendLimit {
    #[serde(default, deserialize_with = "lenient")]
    reached: Option<bool>,
}

#[derive(Clone, Debug, Deserialize)]
struct LastStart {
    #[serde(default, deserialize_with = "lenient")]
    at_ms: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    from: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    resumed: Option<bool>,
}

/// A field that is not needed. What cannot be read counts as missing, rather than hide the sprite.
fn lenient<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

impl Sprite {
    fn is_ours(&self) -> bool {
        self.name.starts_with(PREFIX) && self.labels.iter().any(|label| label == LABEL)
    }

    fn is_spent(&self) -> bool {
        let limit = self.spend_limit.as_ref();
        let reason = self.stop_reason.as_ref();
        limit.and_then(|limit| limit.reached) == Some(true)
            || reason.and_then(|reason| reason.reason.as_deref()) == Some("spend_limit")
    }

    /// Whether it wakes when it is used.
    pub fn is_asleep(&self) -> bool {
        matches!(&*self.status, "suspended" | "warm" | "cold") && !self.is_spent()
    }

    /// Whether it may be what a request without an answer made: it is marked, and it is newer than
    /// the last look at which its name was free.
    fn is_made_since(&self, free: Option<DateTime<FixedOffset>>) -> bool {
        let made = DateTime::parse_from_rfc3339(&self.created_at).ok();
        self.is_ours() && free.is_some_and(|free| made.is_some_and(|made| made >= free))
    }

    fn is_going(&self) -> bool {
        self.status == "deleting"
    }

    /// The service finds sprites by name, and a name can be used again.
    pub fn machine_id(&self) -> String {
        format!("{}--{}", self.name, self.id)
    }

    fn size(&self) -> Option<String> {
        let config = self.config.as_ref()?;
        let (processors, memory) = (config.max_cpus?, config.max_ram_gb?);
        // The service writes whole numbers with a fraction, too.
        let is = |known: u32, told: f64| (f64::from(known) - told).abs() < 0.01;
        let known = SIZES
            .iter()
            .find(|size| is(size.1, processors) && is(size.2, memory));
        Some(known.map_or_else(
            || format!("{processors} processors, {memory} GB"),
            |size| size.0.to_owned(),
        ))
    }

    fn machine(&self) -> Machine {
        let (state, detail) = match &*self.status {
            "running" => (MachineState::Running, self.forgot().map(str::to_owned)),
            "suspended" => (
                MachineState::Stopped,
                self.is_spent().then(|| SPENT.to_owned()),
            ),
            "warm" | "cold" => {
                let told = if self.is_spent() { SPENT } else { ENDED };
                (MachineState::Stopped, Some(told.to_owned()))
            }
            "error" => (
                MachineState::Failed,
                (self.last_error_message.clone()).or_else(|| self.last_error.clone()),
            ),
            other => (MachineState::Starting, Some(other.to_owned())),
        };
        Machine {
            id: self.machine_id(),
            name: self
                .name
                .strip_prefix(PREFIX)
                .unwrap_or(&self.name)
                .to_owned(),
            state,
            detail,
            stops_at: None,
            size: self.size(),
        }
    }

    /// The service keeps the memory of one that sleeps, but does not promise it. One that was turned
    /// off says that it resumed too, though its programs are gone.
    fn forgot(&self) -> Option<&'static str> {
        let start = self.last_start.as_ref()?;
        let after = start.at_ms.zip(self.created_at_ms);
        let is_first = after.is_some_and(|(start, made)| start - made < FIRST_START_MS);
        match (start.from.as_deref()?, start.resumed) {
            ("suspended", Some(true)) => None,
            // Nothing ran on a new one before.
            ("stopped", _) if is_first => None,
            // A copy may start so later, too, and cannot be told from others.
            ("stopped", _) => Some("it started from its disk, without any program that ran before"),
            _ => Some("it started from its disk, so programs that ran before have ended"),
        }
    }
}

/// The name of a sprite and its own identifier, from that of a machine.
fn parts(id: &str) -> Result<(&str, &str), Failure> {
    let word = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    };
    id.rsplit_once("--")
        .filter(|(name, own)| name.starts_with(PREFIX) && word(name) && word(own))
        .ok_or_else(|| Failure::new(NOT_FOUND, "that is not a sprite of Bcode"))
}

/// The name of the sprite for a machine.
fn sprite_name(name: &str) -> Result<String, Failure> {
    let full = format!("{PREFIX}{}", name.to_ascii_lowercase());
    let valid = name.starts_with(|first: char| first.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        && full.len() <= LONGEST_NAME
        && !full.contains("--");
    valid.then_some(full).ok_or_else(|| {
        Failure::failed(format!(
            "a sprite's name has up to {} letters, digits, dots, dashes and underscores, without \
             two dashes in a row",
            LONGEST_NAME - PREFIX.len()
        ))
    })
}

/// Fly.io Sprites, as far as they were made here.
pub struct Sprites {
    address: String,
    token: PathBuf,
    ssh: Ssh,
    /// How long a new sprite is looked for whose request got no answer.
    patience: Duration,
}

impl Default for Sprites {
    fn default() -> Self {
        Self::new(ADDRESS.to_owned(), token::file(), Ssh::default())
    }
}

impl Sprites {
    pub const fn new(address: String, token: PathBuf, ssh: Ssh) -> Self {
        Self {
            address,
            token,
            ssh,
            patience: Duration::from_secs(10),
        }
    }

    pub fn describe(&self) -> MachineProviderInfo {
        let (problem, not_set_up) = match token::find(&self.token) {
            Ok(Some(_)) => (self.ssh.missing(), false),
            Ok(None) => (Some(SIGNED_OUT.to_owned()), true),
            Err(failure) => (Some(failure.message), false),
        };
        MachineProviderInfo {
            provider_id: "sprites".to_owned(),
            display_name: "Fly.io Sprites".to_owned(),
            problem,
            not_set_up,
            existing: false,
            no_copies: false,
            disposable: false,
        }
    }

    /// Whether there is no token.
    pub fn lacks_sign_in(&self) -> bool {
        matches!(token::find(&self.token), Ok(None))
    }

    fn signed_in(&self) -> Result<(Service, bool), Failure> {
        let Token { text, is_own } =
            token::find(&self.token)?.ok_or_else(|| Failure::failed(SIGNED_OUT))?;
        Ok((Service::new(&self.address, text)?, is_own))
    }

    fn service(&self) -> Result<Service, Failure> {
        self.signed_in().map(|(service, _)| service)
    }

    /// The API with the token that may read usage, which the saved one for sprites may not.
    fn usage_service(&self) -> Result<Service, Failure> {
        let (service, is_own) = self.signed_in()?;
        if !is_own {
            return Ok(service);
        }
        let token = token::read(&token::usage_file(&self.token))?.ok_or_else(|| {
            Failure::failed(
                "this sign-in has no token that reads usage; use `bcode machine login sprites` again",
            )
        })?;
        Service::new(&self.address, token)
    }

    pub async fn sprites(&self) -> Result<Vec<Sprite>, Failure> {
        let mut found = listed(&self.service()?, PREFIX).await?;
        found.retain(|sprite| sprite.is_ours() && !sprite.is_going());
        Ok(found)
    }

    pub async fn list(&self) -> Result<Vec<Machine>, Failure> {
        let sprites = self.sprites().await?;
        Ok(sprites.iter().map(Sprite::machine).collect())
    }

    pub async fn get(&self, id: &str) -> Result<Machine, Failure> {
        Ok(find(&self.service()?, id).await?.machine())
    }

    pub async fn create(&self, request: &MachineCreateRequest) -> Result<Machine, Failure> {
        let (service, is_own) = self.signed_in()?;
        let name = sprite_name(&request.name)?;
        if let Some(source) = &request.copy_of {
            return self.copy(&service, source, &name, request).await;
        }
        let size = request.size.as_deref().unwrap_or(USUAL_SIZE);
        let Some((_, processors, memory)) = SIZES.iter().find(|known| known.0 == size) else {
            let known = SIZES.map(|size| size.0).join(", ");
            return Err(Failure::failed(format!(
                "there is no size {size}; there are {known}"
            )));
        };
        let free = free_at(&service, &name).await?;
        // The token of `login` labels them itself and may not do so here, nor add a mark of ours.
        let mut wanted = json!({
            "name": name,
            // Its own choice would be more than the usual size.
            "config": { "max_cpus": processors, "max_ram_gb": memory, "max_disk_gb": DISK },
        });
        if !is_own {
            wanted["labels"] = json!([LABEL]);
        }
        let began = Instant::now();
        let mut is_unsure = false;
        let new = loop {
            let failure = match service.make("/sprites", &wanted).await {
                Ok(sprite) => break New::Told(sprite),
                Err(failure) => failure,
            };
            is_unsure |= failure.is_unsure;
            // It may have been made nevertheless, by this request or by one before.
            if (failure.is_unsure || is_unsure && failure.reason == "already_exists")
                && let Some(sprite) = self.settle(&service, &name, &failure).await?
            {
                break New::found(sprite, free)?;
            }
            // Now it is known that there is none.
            match failure.again_after {
                Some(wait) if began.elapsed() + wait < Duration::from_mins(1) => {
                    tokio::time::sleep(wait).await;
                }
                _ => return Err(failure),
            }
        };
        let mut machine = finished(&service, new, request.lifetime_seconds).await?;
        if !has_tools(&service, &name).await {
            // It can be used nevertheless.
            machine.detail = Some("zstd could not be installed there, which packs need".to_owned());
        }
        Ok(machine)
    }

    /// Look for the sprite of a request that got no answer. Nothing when it was surely not made.
    async fn settle(
        &self,
        service: &Service,
        name: &str,
        failure: &Failure,
    ) -> Result<Option<Sprite>, Failure> {
        let began = Instant::now();
        loop {
            match look(service, name).await {
                Ok(Some(sprite)) => return Ok(Some(sprite)),
                // A limited token may not look at one of somebody else.
                Ok(None) | Err(_) if !failure.is_unsure => return Ok(None),
                Ok(None) if began.elapsed() >= self.patience => return Ok(None),
                Err(_) if began.elapsed() >= self.patience => {
                    return Err(Failure::failed(format!(
                        "{}. Nobody knows whether there is a new sprite now: look with `bcode \
                         machine list`, and remove it with `bcode machine delete`",
                        failure.message
                    )));
                }
                _ => tokio::time::sleep(self.patience.min(Duration::from_secs(1))).await,
            }
        }
    }

    /// Create a machine with the disk of another one, which keeps a checkpoint of it.
    async fn copy(
        &self,
        service: &Service,
        source: &str,
        name: &str,
        request: &MachineCreateRequest,
    ) -> Result<Machine, Failure> {
        let source = find(service, source).await?;
        let size = source.size();
        if let Some(wanted) = &request.size
            && size.as_ref() != Some(wanted)
        {
            return Err(Failure::failed(format!(
                "a copy has the size of its source, which is {}",
                size.as_deref().unwrap_or("not known")
            )));
        }
        let free = free_at(service, name).await?;
        // What programs there wrote may still be in memory, which a checkpoint does not keep.
        if !run(service, &source.name, "sync").await? {
            return Err(Failure::failed("the machine could not write its disk"));
        }
        let checkpoint = random()?;
        service
            .follow(
                &format!("/sprites/{}/checkpoint", source.name),
                &json!({ "id": checkpoint, "comment": "for a copy by Bcode" }),
                &["info", "complete"],
                Repeat::Refused,
            )
            .await?;
        let made = service
            .follow(
                &format!("/sprites/{}/fork", source.name),
                &json!({ "id": checkpoint, "new_sprite_name": name }),
                &["fork"],
                Repeat::Refused,
            )
            .await;
        let (failure, is_told) = match made {
            Ok(_) => (Failure::unexpected(), true),
            Err(failure) if failure.is_unsure => (failure, false),
            Err(failure) => return Err(failure),
        };
        let sprite = self.settle(service, name, &failure).await?;
        let sprite = sprite.ok_or(failure)?;
        let new = if is_told {
            New::Told(sprite)
        } else {
            New::found(sprite, free)?
        };
        // It has the end of its source until then.
        finished(service, new, request.lifetime_seconds).await
    }

    /// Wake it, and have agents keep it awake for so long.
    pub async fn start(&self, id: &str, seconds: u64) -> Result<Machine, Failure> {
        let service = self.service()?;
        let sprite = find(&service, id).await?;
        if sprite.status != "running" {
            let path = format!("/sprites/{}/start", sprite.name);
            let ends = ["sprite_resumed", "vm"];
            service
                .follow(&path, &json!({}), &ends, Repeat::Always)
                .await?;
            end_after(&service, &sprite.name, seconds).await?;
        }
        Ok(find(&service, id).await?.machine())
    }

    /// The disk has the same size with all of them.
    pub async fn sizes_for(&self, id: &str) -> Result<OtherSizes, Failure> {
        let now = find(&self.service()?, id).await?.size();
        let other = SIZES.iter().map(|size| size.0.to_owned());
        Ok(OtherSizes {
            sizes: other.filter(|size| Some(size) != now.as_ref()).collect(),
            now,
            why: None,
        })
    }

    /// Start one that sleeps with another size. The service applies that only when it starts from
    /// its disk, so what is kept of its memory is given up.
    pub async fn start_sized(
        &self,
        id: &str,
        size: &str,
        seconds: u64,
    ) -> Result<Machine, Failure> {
        let service = self.service()?;
        let sprite = find(&service, id).await?;
        if sprite.is_spent() {
            return Err(Failure::failed(SPENT));
        }
        if !sprite.is_asleep() {
            return Err(Failure::failed(
                "it is awake; its size changes only while it is off",
            ));
        }
        let (_, processors, memory) = (SIZES.iter().find(|known| known.0 == size))
            .ok_or_else(|| Failure::failed(format!("there is no size {size}")))?;
        let path = format!("/sprites/{}", sprite.name);
        // First, as a token that may not do it is told so before the memory is gone.
        let config = json!({ "config": { "max_cpus": processors, "max_ram_gb": memory } });
        service.change(&path, &config).await?;
        if find(&service, id).await?.size().as_deref() != Some(size) {
            return Err(Failure::failed("Fly.io did not change its size"));
        }
        if sprite.status != "cold" {
            let stop = json!({ "cold": true });
            (service.follow(
                &format!("{path}/stop"),
                &stop,
                &["sprite_stopped"],
                Repeat::Always,
            ))
            .await?;
        }
        self.start(id, seconds).await
    }

    /// Have agents keep it awake for so long from now, which wakes it.
    pub async fn extend(&self, id: &str, seconds: u64) -> Result<Machine, Failure> {
        let service = self.service()?;
        let sprite = find(&service, id).await?;
        end_after(&service, &sprite.name, seconds).await?;
        Ok(find(&service, id).await?.machine())
    }

    /// Have it sleep now, with its memory where the service can keep that.
    pub async fn stop(&self, id: &str) -> Result<Machine, Failure> {
        let service = self.service()?;
        let sprite = find(&service, id).await?;
        let lost = if sprite.status == "running" {
            let path = format!("/sprites/{}/suspend", sprite.name);
            let stopped = service
                .follow(&path, &json!({}), &["sprite_stopped"], Repeat::Always)
                .await?;
            lost_memory(&stopped)
        } else {
            None
        };
        let mut machine = find(&service, id).await?.machine();
        if lost.is_some() {
            machine.detail = lost;
        }
        Ok(machine)
    }

    pub async fn delete(&self, id: &str) -> Result<(), Failure> {
        let service = self.service()?;
        match find(&service, id).await {
            Err(failure) if failure.code == NOT_FOUND => Ok(()),
            Err(failure) => Err(failure),
            Ok(sprite) => destroy(&service, &sprite).await,
        }
    }

    pub async fn reach(&self, id: &str, terminal: bool) -> Result<MachineCommand, Failure> {
        let service = self.service()?;
        let sprite = find(&service, id).await?;
        if sprite.is_spent() {
            return Err(Failure::failed(SPENT));
        }
        let target = Target {
            sprite: &sprite.name,
            organization: &sprite.organization,
            terminal,
        };
        self.ssh.command(&service, target).await
    }

    pub async fn check(&self) -> Result<AccountCheck, Failure> {
        let (account, problem) = match token::organization(&self.service()?).await {
            Ok(name) => (name.map(|name| format!("organization {name}")), None),
            Err(failure) => (None, Some(failure.message)),
        };
        Ok(AccountCheck {
            account,
            problems: problem.into_iter().chain(self.ssh.missing()).collect(),
        })
    }

    /// Returns what is still possible then.
    pub fn sign_out(&self) -> Result<String, Failure> {
        token::forget(&self.token)?;
        token::forget(&token::usage_file(&self.token))?;
        self.ssh.forget()?;
        let left = token::find(&self.token)?.map_or("", |_| "; SPRITE_TOKEN is still set");
        Ok(format!(
            "the tokens “{}” and “{}” are valid until you revoke them at Fly.io, and so is the one \
             that made them, “{}” or your own, with which they may end{left}",
            token::CALLED,
            token::CALLED_FOR_USAGE,
            flyctl::CALLED
        ))
    }

    pub async fn usage(&self, id: &str) -> Result<MachineUsage, Failure> {
        #[derive(Deserialize)]
        struct Usage {
            usage: Vec<Bucket>,
            /// Whether something is missing, such as the last minutes.
            #[serde(default)]
            partial: bool,
        }
        let service = self.service()?;
        let sprite = find(&service, id).await?;
        let path = format!("/usage/{}", sprite.name);
        // It takes no time finer than a millisecond, though it tells finer ones.
        let start = DateTime::parse_from_rfc3339(&sprite.created_at).map_or_else(
            |_| sprite.created_at.clone(),
            |made| made.to_rfc3339_opts(SecondsFormat::Millis, true),
        );
        let query = [("start", &*start)];
        let usage: Usage = self.usage_service()?.read(&path, &query).await?;
        let sum = |part: fn(&Bucket) -> f64| usage.usage.iter().map(part).sum::<f64>();
        let amount = |amount: f64, unit: &str| MachineAmount {
            amount,
            unit: unit.to_owned(),
        };
        Ok(MachineUsage {
            used: vec![
                amount(sum(|it| it.cpu_time_sec) / HOUR, "processor hours"),
                amount(
                    sum(|it| it.reserved_memory_byte_sec) / GIB / HOUR,
                    "GB hours of memory",
                ),
                amount(
                    sum(Bucket::dollars),
                    if usage.partial {
                        "USD or more, as Fly.io has not counted everything yet"
                    } else {
                        "USD"
                    },
                ),
            ],
            per_hour: Vec::new(),
        })
    }
}

const SIGNED_OUT: &str = "not signed in; use `bcode machine login sprites`";
/// What to know about one that sleeps without its memory.
const ENDED: &str = "Fly.io did not keep its memory, so its programs have ended; its disk is kept";
/// How soon after it was made a sprite starts for the first time. Making one starts it.
const FIRST_START_MS: f64 = 120_000.0;
const HOUR: f64 = 3600.0;
const GIB: f64 = 1_073_741_824.0;

/// What was counted in a time.
#[derive(Deserialize)]
struct Bucket {
    cpu_time_sec: f64,
    reserved_memory_byte_sec: f64,
    hot_storage_byte_sec: f64,
    storage_byte_sec: f64,
    #[serde(default)]
    storage_write_requests: f64,
}

impl Bucket {
    /// At the list prices, which are the service's before credits.
    fn dollars(&self) -> f64 {
        let stored = |byte_seconds: f64, price: f64| byte_seconds / GIB / HOUR * price;
        let parts = [
            self.cpu_time_sec / HOUR * PROCESSOR,
            stored(self.reserved_memory_byte_sec, MEMORY),
            stored(self.hot_storage_byte_sec, DISK_IN_USE),
            stored(self.storage_byte_sec, DISK_KEPT),
            self.storage_write_requests / 1000.0 * WRITES,
        ];
        parts.iter().sum()
    }
}

/// What to tell when a sprite that was suspended ended its programs instead. Its answer says so only here.
fn lost_memory(stopped: &Value) -> Option<String> {
    let status = stopped["status"].as_str()?;
    let why = match stopped["reason"].as_str().unwrap_or_default() {
        "memory_too_large" => "it has too much memory",
        "network_policy" => "it has a network policy",
        "ephemeral_disk" => "it has a disk that is not kept",
        "suspend_failed" => "saving it failed",
        _ => "Fly.io does not say why",
    };
    (status != "suspended").then(|| format!("{ENDED} ({why})"))
}

/// All sprites whose names begin so.
async fn listed(service: &Service, prefix: &str) -> Result<Vec<Sprite>, Failure> {
    #[derive(Deserialize)]
    struct Page {
        sprites: Vec<Value>,
        #[serde(default)]
        has_more: bool,
        #[serde(default)]
        next_continuation_token: Option<String>,
    }
    let mut found = Vec::new();
    let mut next: Option<String> = None;
    loop {
        let mut query = vec![("prefix", prefix), ("max_results", "500")];
        query.extend(next.as_deref().map(|next| ("continuation_token", next)));
        let page: Page = service.read("/sprites", &query).await?;
        // One that cannot be read must not hide the others.
        let sprites = page.sprites.into_iter();
        found.extend(sprites.filter_map(|sprite| serde_json::from_value::<Sprite>(sprite).ok()));
        match page.next_continuation_token.filter(|_| page.has_more) {
            // The same page again would never end.
            Some(token) if next.as_ref() != Some(&token) => next = Some(token),
            _ => return Ok(found),
        }
    }
}

/// The sprite with a name, if there is one.
async fn look(service: &Service, name: &str) -> Result<Option<Sprite>, Failure> {
    match service.read(&format!("/sprites/{name}"), &[]).await {
        Ok(sprite) => Ok(Some(sprite)),
        Err(failure) if failure.code == NOT_FOUND => Ok(None),
        Err(failure) => Err(failure),
    }
}

/// When there was no sprite with a name, by the service's clock. Nothing when that is not known:
/// making one tells then whether the name is taken.
async fn free_at(service: &Service, name: &str) -> Result<Option<DateTime<FixedOffset>>, Failure> {
    match service
        .read::<Sprite>(&format!("/sprites/{name}"), &[])
        .await
    {
        Ok(sprite) if sprite.is_going() => Ok(None),
        Ok(_) => Err(Failure::failed("there is already a sprite with that name")),
        Err(failure) if failure.code == NOT_FOUND => Ok(failure.at),
        Err(_) => Ok(None),
    }
}

/// The sprite of a machine. A new one with the same name is another machine.
async fn find(service: &Service, id: &str) -> Result<Sprite, Failure> {
    let (name, own) = parts(id)?;
    let sprite = look(service, name).await?;
    let sprite = sprite
        .filter(|sprite| sprite.id == own && !sprite.is_going())
        .ok_or_else(|| Failure::new(NOT_FOUND, "that machine no longer exists"))?;
    if sprite.is_ours() {
        Ok(sprite)
    } else {
        Err(Failure::new(
            UNSUPPORTED,
            format!("the sprite {name} lost its label {LABEL}, so it is left alone"),
        ))
    }
}

/// The sprite of a request to make one.
enum New {
    /// The service said that it made this one.
    Told(Sprite),
    /// Its answer was lost, and this one appeared. Only most likely it is that of the request.
    Found(Sprite),
}

impl New {
    fn found(sprite: Sprite, free: Option<DateTime<FixedOffset>>) -> Result<Self, Failure> {
        if sprite.is_made_since(free) {
            return Ok(Self::Found(sprite));
        }
        Err(Failure::failed(format!(
            "Fly.io did not say whether it made the sprite {}. There is one now, but it may be \
             somebody else's, so it is left alone. If it is yours, remove it with `bcode machine \
             delete`, or at Fly.io",
            sprite.name
        )))
    }
}

/// A new sprite as a machine. One that is of no use would cost money unseen, so it is removed,
/// unless it may be somebody else's.
async fn finished(service: &Service, new: New, seconds: u64) -> Result<Machine, Failure> {
    let (mut sprite, is_told) = match new {
        New::Told(sprite) => (sprite, true),
        New::Found(sprite) => (sprite, false),
    };
    let problem = if sprite.status == "error" {
        let why = sprite.machine().detail;
        format!("it failed: {}", why.as_deref().unwrap_or("nobody says why"))
    } else if !sprite.is_ours() {
        format!("Fly.io did not give it the label {LABEL}")
    } else if let Err(failure) = end_after(service, &sprite.name, seconds).await {
        failure.message
    } else {
        // That woke it. No program ran there before.
        "running".clone_into(&mut sprite.status);
        sprite.last_start = None;
        return Ok(sprite.machine());
    };
    let name = &sprite.name;
    let left = if is_told {
        destroy(service, &sprite)
            .await
            .err()
            .map(|left| format!("it could not be removed either: {}", left.message))
    } else {
        Some(
            "Fly.io did not say that it made this one; if it is yours, remove it with `bcode \
              machine delete`"
                .to_owned(),
        )
    };
    let left = left.map(|why| format!(". The new sprite {name} is still there, because {why}"));
    Err(Failure::failed(problem + &left.unwrap_or_default()))
}

/// Run a short command on a sprite, which wakes it. Returns whether it succeeded.
async fn run(service: &Service, name: &str, command: &str) -> Result<bool, Failure> {
    let argv = ["sh", "-c", command];
    let ran = service
        .follow(
            &format!("/sprites/{name}/exec"),
            &json!({ "argv": argv, "timeout_ms": 120_000, "stream": false }),
            &["exec"],
            Repeat::Always,
        )
        .await?;
    Ok(ran["exit_status"].as_f64() == Some(0.0))
}

/// The command that sets when `awake.sh` stops keeping a machine awake, by the machine's own clock.
fn set_end(seconds: u64) -> String {
    format!(
        r#"cd "${{HOME:?}}" && mkdir -p .local/state/bcode && cd .local/state/bcode &&
echo "$(($(date +%s) + {seconds}))" >ends.new && mv ends.new ends"#
    )
}

/// Set for how long from now agents keep a sprite awake. This wakes it.
async fn end_after(service: &Service, name: &str, seconds: u64) -> Result<(), Failure> {
    let problem = match run(service, name, &set_end(seconds)).await {
        Ok(true) => return Ok(()),
        Ok(false) => Failure::failed("the machine could not write it"),
        Err(failure) => failure,
    };
    Err(Failure {
        message: format!("its time limit could not be set: {}", problem.message),
        ..problem
    })
}

/// Install what the service's image lacks. Its lists of packages are empty at first.
async fn has_tools(service: &Service, name: &str) -> bool {
    let install =
        "command -v zstd || { sudo -n apt-get update && sudo -n apt-get install -y zstd; }";
    run(service, name, install).await.unwrap_or(false)
}

/// Delete a sprite, and wait until its name can be used again and no list shows it.
async fn destroy(service: &Service, sprite: &Sprite) -> Result<(), Failure> {
    match service.remove(&format!("/sprites/{}", sprite.name)).await {
        Err(failure) if failure.code == NOT_FOUND => return Ok(()),
        // It may be going already.
        Err(failure) if !failure.is_unsure => return Err(failure),
        _ => {}
    }
    let began = Instant::now();
    let mut pause = Duration::from_millis(100);
    loop {
        let now = look(service, &sprite.name).await?;
        let now = now.filter(|now| now.id == sprite.id);
        if now.is_none() {
            // Lists are behind. It is gone, also when they cannot be read.
            let shown = listed(service, &sprite.name).await.unwrap_or_default();
            if !(shown.iter()).any(|shown| shown.id == sprite.id && !shown.is_going()) {
                return Ok(());
            }
        }
        if began.elapsed() > Duration::from_mins(1) {
            return if now.is_none_or(|now| now.is_going()) {
                Ok(())
            } else {
                Err(Failure::failed("Fly.io did not delete it within a minute"))
            };
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_secs(5));
    }
}

fn random() -> Result<String, Failure> {
    let mut bytes = [0; 8];
    (rand::rngs::OsRng.try_fill_bytes(&mut bytes))
        .map_err(|_| Failure::failed("this computer has no random numbers"))?;
    Ok(format!("{PREFIX}{:016x}", u64::from_be_bytes(bytes)))
}

#[cfg(all(test, unix))]
#[path = "tests/mod.rs"]
mod tests;
