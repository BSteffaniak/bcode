//! What Bcode needs to choose where a machine runs, and to make it at most once.
use crate::{
    account::{Account, CORE_HOUR, COST_UNKNOWN, GB_MONTH},
    codespaces::{ASKING, Codespace, Codespaces, cores_of, mark, shortened, size_of},
    gh::{Failure, MISSING, NOT_PAID, NOT_SIGNED_IN, UNSUPPORTED},
    offers::CORES,
    place::{BLANK, Place},
};
use bcode_machine_models::{
    AttemptName, AttemptRequest, AttemptResult, MachineCreateRequest, OtherUse, Pool, Price, Rate,
    Refused, Room, RoomRequest, Size, SizeList, SizesRequest, is_attempt,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Hours of an average month.
const MONTH: f64 = 730.0;

fn now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_secs()
}

fn price(cores: u32, is_free: bool) -> Price {
    let rate = |what: &str, amount| Rate {
        what: what.to_owned(),
        amount,
    };
    let disk = rate("disk", GB_MONTH / MONTH);
    Price {
        unit: "USD".to_owned(),
        awake: vec![rate("time", f64::from(cores) * CORE_HOUR), disk.clone()],
        asleep: Some(vec![disk]),
        plan_per_hour: is_free.then(|| f64::from(cores)),
        not_included: None,
        at_most: None,
        step_seconds: None,
        least_seconds: None,
        holds_until: None,
    }
}

impl Codespaces {
    /// The sizes that codespaces can have where this one would be made. Nothing is said of their
    /// end, which is counted from the last use: GitHub ends none at a time.
    pub async fn sizes(&self, request: &SizesRequest) -> Result<SizeList, Failure> {
        let place = self.place(request.project.as_deref(), request.origin.as_deref());
        let Place {
            repository, payer, ..
        } = place.await?;
        let kinds = self.kinds(&repository).await?;
        // The free amount is only for what the user's own account pays.
        let is_free = match payer {
            None => repository == BLANK,
            Some(payer) => (self.account().await)
                .is_ok_and(|account| account.login.eq_ignore_ascii_case(&payer)),
        };
        let known = kinds.iter().filter(|kind| CORES.contains(&kind.cpus));
        let sizes = known.map(|kind| Size {
            value: size_of(kind.cpus),
            processors: Some(kind.cpus),
            memory_bytes: Some(kind.memory_in_bytes).filter(|bytes| *bytes > 0),
            disk_bytes: Some(kind.storage_in_bytes).filter(|bytes| *bytes > 0),
            system: Some("linux".to_owned()),
            architecture: Some("x86_64".to_owned()),
            price: Some(price(kind.cpus, is_free)),
            may_end_early: None,
        });
        Ok(SizeList {
            sizes: sizes.collect(),
            ends: None,
            // GitHub's terms: work on the project of the repository that it was made for.
            only_for: Some(vec![format!("github.com/{repository}").to_lowercase()]),
            project: Some(repository),
        })
    }

    /// GitHub tells no limit of codespaces at once, only that there is one.
    pub async fn room(&self, request: &RoomRequest) -> Result<Room, Failure> {
        let all = self.all().await?;
        let active = all.iter().filter(|one| one.is_active());
        let (own, others): (Vec<_>, Vec<_>) = active.partition(|one| one.is_machine());
        let count = |some: &[&Codespace]| f64::from(u32::try_from(some.len()).unwrap_or(u32::MAX));
        let machines = Pool {
            id: "codespaces".to_owned(),
            title: "running codespaces of the account".to_owned(),
            unit: "machines".to_owned(),
            takes: 1.0,
            most: None,
            used: Some(count(&own) + count(&others)),
            complete: true,
            free: None,
            others: if others.is_empty() {
                Vec::new()
            } else {
                vec![OtherUse {
                    what: "codespaces that Bcode did not make".to_owned(),
                    used: count(&others),
                    waiting: None,
                }]
            },
        };
        let mut pools = vec![machines];
        if !(self.settings)()?.allow_paid {
            let cores = if let Some(size) = request.size.as_deref() {
                cores_of(size)
            } else {
                let origin = request.origin.as_deref();
                let place = self.place(request.project.as_deref(), origin).await?;
                let kinds = self.kinds(&place.repository).await?;
                kinds.first().map(|kind| kind.cpus)
            };
            let cores = cores.ok_or_else(|| {
                Failure::new(UNSUPPORTED, "GitHub offers no codespace of that size there")
            })?;
            // Without an answer, nothing of it is known.
            let account = self.account().await.ok();
            let now = chrono::Utc::now();
            let promised = |account: &Account| account.used.0 + account.promised(all.iter(), now);
            pools.push(Pool {
                id: "core-hours".to_owned(),
                title: "free this month, until those that run are 12 hours old".to_owned(),
                unit: "core-hours".to_owned(),
                takes: f64::from(cores) * 12.0,
                most: account.as_ref().map(Account::core_hours),
                used: account.as_ref().map(promised),
                // GitHub counts them an hour late.
                complete: false,
                free: None,
                others: Vec::new(),
            });
        }
        Ok(Room {
            pools,
            wait_seconds: None,
        })
    }

    /// Create a machine that `find_attempt` finds. Every error leaves open whether it was made.
    pub async fn create_once(&self, request: &AttemptRequest) -> Result<AttemptResult, Failure> {
        let refuse = |reason, message: &str| Ok(AttemptResult::refused(reason, message));
        if !is_attempt(&request.attempt) {
            return refuse(Refused::Impossible, "an attempt cannot be called that");
        }
        if request.snapshot.is_some() {
            return refuse(Refused::Impossible, "a codespace has no snapshots");
        }
        let wanted = MachineCreateRequest {
            name: shortened(&request.machine.name),
            ..request.machine.clone()
        };
        let left = || Duration::from_secs(request.create_before.saturating_sub(now()));
        let until = tokio::time::Instant::now() + left().min(ASKING);
        let mark = mark(&request.attempt);
        let start = match self.prepared(&wanted, Some(&mark), until).await {
            Ok(start) => start,
            // Nothing was asked for yet.
            Err(failure) => {
                let reason = refused(&failure).unwrap_or(match failure.code {
                    NOT_PAID => Refused::Limit,
                    UNSUPPORTED | MISSING | NOT_SIGNED_IN | COST_UNKNOWN => Refused::Impossible,
                    _ => Refused::Down,
                });
                return refuse(reason, &failure.message);
            }
        };
        let left = left();
        if left.is_zero() {
            return refuse(Refused::None, "it was too late to make a machine");
        }
        match self.begin(&start, left).await {
            Ok(machine) => Ok(AttemptResult::made(machine)),
            Err(failure) => match refused(&failure) {
                Some(reason) => refuse(reason, &failure.message),
                None => Err(failure),
            },
        }
    }

    /// The machine of an attempt, by the mark in its name.
    pub async fn find_attempt(&self, request: &AttemptName) -> Result<AttemptResult, Failure> {
        if !is_attempt(&request.attempt) {
            let message = "no attempt is called that";
            return Ok(AttemptResult::refused(Refused::None, message));
        }
        let mark = mark(&request.attempt);
        let all = self.all().await?;
        let mut machines = all.iter().filter(|one| one.is_machine());
        let made = machines.find(|one| one.attempt() == Some(&mark));
        Ok(made.map_or_else(
            || AttemptResult::not_found(request.create_before, now()),
            |one| AttemptResult::made(one.machine()),
        ))
    }
}

/// Why GitHub made nothing, if that is certain: it said no. When it broke or could not be reached,
/// a codespace may still come.
fn refused(failure: &Failure) -> Option<Refused> {
    let message = failure.message.to_ascii_lowercase();
    let is_limit = || {
        ["limit", "maximum", "exceed", "billing", "quota"]
            .iter()
            .any(|sign| message.contains(sign))
    };
    match failure.status? {
        402 | 429 => Some(Refused::Limit),
        408 | 409 => None,
        400..=499 if is_limit() => Some(Refused::Limit),
        400..=499 => Some(Refused::Impossible),
        _ => None,
    }
}
