//! What Bcode needs to choose where a machine runs, and to make it at most once.
use crate::{
    free::{self, Used},
    oci::{Failure, UNSUPPORTED},
    oracle::{ATTEMPT, Oracle, SIZES, Sized},
    settings::Settings,
};
use bcode_machine_models::{
    AttemptName, AttemptRequest, AttemptResult, Machine, MachineCreateRequest, Price, Rate,
    Refused, Room, RoomRequest, Size, SizeList, is_attempt,
};
use rand::TryRngCore as _;
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const GB: u64 = 1_000_000_000;
/// USD for an hour of a processor and of a GB of memory, and for a month of a GB of disk with the
/// usual speed, from <https://www.oracle.com/cloud/price-list/>.
pub const PROCESSOR_HOUR: f64 = 0.01;
pub const MEMORY_HOUR: f64 = 0.0015;
const DISK_MONTH: f64 = 0.0425;
/// Oracle counts a month as so many hours.
const MONTH_HOURS: f64 = 744.0;
pub const NOT_INCLUDED: &str = "traffic beyond 10 TB a month";
/// How long after it was asked for a machine may still be made.
const TO_MAKE: Duration = Duration::from_mins(5);

fn now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_secs()
}

/// USD for an hour of the machine and for one of its disk.
pub fn list_price(size: &Sized, settings: &Settings) -> (f64, f64) {
    let memory = f64::from(size.memory) * MEMORY_HOUR;
    let machine = f64::from(size.processors).mul_add(PROCESSOR_HOUR, memory);
    let disk = f64::from(settings.disk_gb) * DISK_MONTH / MONTH_HOURS;
    (machine, disk)
}

fn price(size: &Sized, settings: &Settings, used: Option<&Used>) -> Price {
    // Where only what is free is made, it costs nothing. Otherwise that has to be known.
    let is_free = used.is_none_or(|used| free::fits(used, size.need(settings)).is_ok());
    let rates = |amount: f64| {
        let what = "time".to_owned();
        if is_free {
            Vec::new()
        } else {
            vec![Rate { what, amount }]
        }
    };
    let (machine, disk) = list_price(size, settings);
    Price {
        unit: "USD".to_owned(),
        awake: rates(machine + disk),
        asleep: Some(rates(disk)),
        plan_per_hour: None,
        not_included: Some(NOT_INCLUDED.to_owned()),
        at_most: Some(if is_free { 0.0 } else { machine + disk }),
        step_seconds: None,
        least_seconds: None,
        holds_until: None,
    }
}

/// What came of asking for a machine, where that is certain.
fn without_machine(failure: Failure) -> Result<AttemptResult, Failure> {
    let Some(reason) = failure.refused else {
        return Err(failure);
    };
    let mut result = AttemptResult::refused(reason, failure.message);
    if let Some(refusal) = &mut result.refused {
        refusal.retry_after_seconds = failure.retry_after;
    }
    Ok(result)
}

impl Oracle {
    pub fn sizes(&self) -> Result<SizeList, Failure> {
        let (settings, cloud) = self.open()?;
        let used = settings.paid.then(|| free::used(&cloud));
        let sizes = SIZES.iter().filter(|size| settings.paid || !size.is_paid);
        let sizes = sizes.map(|size| Size {
            value: size.name.to_owned(),
            processors: Some(size.processors),
            memory_bytes: Some(u64::from(size.memory) * GB),
            disk_bytes: Some(u64::from(settings.disk_gb) * GB),
            system: Some("linux".to_owned()),
            architecture: Some("aarch64".to_owned()),
            price: Some(price(size, &settings, used.as_ref())),
            may_end_early: None,
        });
        Ok(SizeList {
            sizes: sizes.collect(),
            ends: None,
            project: Some(cloud.project()),
            only_for: None,
        })
    }

    /// What is left of what is free. Where machines may cost money, that is no limit, and the
    /// account's others are only told when one is reached.
    pub fn room(&self, request: &RoomRequest) -> Result<Room, Failure> {
        let (settings, cloud) = self.open()?;
        cloud.is_here(request.project.as_deref())?;
        let size = Sized::of(request.size.as_deref(), &settings)?;
        let pools = if settings.paid {
            Vec::new()
        } else {
            free::pools(&free::used(&cloud), size.need(&settings))
        };
        Ok(Room {
            pools,
            wait_seconds: None,
        })
    }

    /// Create a machine for whoever does not look for it again.
    pub fn create(self: &Arc<Self>, request: &MachineCreateRequest) -> Result<Machine, Failure> {
        let (settings, cloud) = self.open()?;
        let random = rand::rngs::OsRng.try_next_u64().map_err(|error| {
            let message = format!("could not name the attempt: {error}");
            Failure::failed(message).because(Refused::Down)
        })?;
        let attempt = format!("m{random:016x}");
        let end = SystemTime::now() + TO_MAKE;
        let instance = self.make(&cloud, &settings, request, &attempt, end)?;
        Ok(self.machine(&cloud, &instance))
    }

    /// Create a machine that `find_attempt` finds. Every error leaves open whether it was made.
    pub fn create_once(
        self: &Arc<Self>,
        request: &AttemptRequest,
    ) -> Result<AttemptResult, Failure> {
        let impossible = |code, message: &str| {
            without_machine(Failure::new(code, message).because(Refused::Impossible))
        };
        if !is_attempt(&request.attempt) {
            return impossible(UNSUPPORTED, "an attempt cannot be called that");
        }
        if request.snapshot.is_some() {
            return impossible(UNSUPPORTED, "there are no snapshots here");
        }
        if now() >= request.create_before {
            let message = "it was too late to make a machine";
            return Ok(AttemptResult::refused(Refused::None, message));
        }
        let end = UNIX_EPOCH.checked_add(Duration::from_secs(request.create_before));
        let end = end.unwrap_or_else(|| SystemTime::now() + TO_MAKE);
        let (settings, cloud) = match self.open() {
            Ok(open) => open,
            // Nothing was asked for yet.
            Err(failure) => {
                let reason = failure.refused.unwrap_or(Refused::Down);
                return without_machine(failure.because(reason));
            }
        };
        match self.make(&cloud, &settings, &request.machine, &request.attempt, end) {
            Ok(instance) => Ok(AttemptResult::made(self.machine(&cloud, &instance))),
            Err(failure) => without_machine(failure),
        }
    }

    /// The machine of an attempt, by the tag that it was made with.
    pub fn find_attempt(&self, request: &AttemptName) -> Result<AttemptResult, Failure> {
        if !is_attempt(&request.attempt) {
            let message = "no attempt is called that";
            return Ok(AttemptResult::refused(Refused::None, message));
        }
        let (_, cloud) = self.open()?;
        // Elsewhere it would not be seen, so that it is not known whether it is there.
        cloud.is_here(request.project.as_deref())?;
        let machines = cloud.machines()?;
        let mut machines = machines.iter();
        let found = machines.find(|one| one.tag(ATTEMPT) == Some(&request.attempt));
        Ok(found.map_or_else(
            || AttemptResult::not_found(request.create_before, now()),
            |found| AttemptResult::made(self.machine(&cloud, found)),
        ))
    }
}
