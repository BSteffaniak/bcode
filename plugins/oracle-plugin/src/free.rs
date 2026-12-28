//! What Oracle gives for nothing, and how much of it the account uses.
//!
//! The numbers are those of
//! <https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm>.
use crate::{
    cloud::{Cloud, Instance, SHAPE, Thing},
    oci::{Failure, encoded},
};
use bcode_machine_models::{Pool, Refused};
use chrono::{DateTime, Datelike as _, Days, Months, NaiveTime, SecondsFormat, Utc};
use serde::Deserialize;

const PROCESSORS: f64 = 2.0;
/// GB.
const MEMORY: f64 = 12.0;
/// GB of boot and block volumes together.
const DISK: f64 = 200.0;
const PROCESSOR_HOURS: f64 = 1500.0;
const MEMORY_HOURS: f64 = 9000.0;
/// GB that a disk has when nobody said how large it should be.
pub const USUAL_DISK: f64 = 50.0;
/// Oracle's names in the bill for the processors and the memory of these machines.
const PROCESSOR_PART: &str = "B93297";
const MEMORY_PART: &str = "B93298";
/// How many compartments are asked at the same time.
const AT_ONCE: usize = 4;

/// Something that a machine takes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Need {
    pub processors: f64,
    pub memory: f64,
    /// For a machine whose disk is not there yet.
    pub disk: Option<f64>,
}

/// What the account uses. What is absent is not known.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Used {
    pub processors: Option<f64>,
    pub memory: Option<f64>,
    pub disk: Option<f64>,
    /// Of this month until now.
    pub processor_hours: Option<f64>,
    pub memory_hours: Option<f64>,
}

/// A month as the bill has it, which is one of UTC.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Month {
    start: DateTime<Utc>,
    /// The end of today, as the service only takes whole days.
    until: DateTime<Utc>,
    hours_left: f64,
}

impl Month {
    fn of(now: DateTime<Utc>) -> Option<Self> {
        let today = now.date_naive();
        let first = today.with_day(1)?;
        let at = |date: chrono::NaiveDate| date.and_time(NaiveTime::MIN).and_utc();
        let left = at(first.checked_add_months(Months::new(1))?) - now;
        #[allow(clippy::cast_precision_loss)] // It is at most a month.
        let hours_left = left.num_seconds() as f64 / 3600.0;
        Some(Self {
            start: at(first),
            until: at(today.checked_add_days(Days::new(1))?),
            hours_left,
        })
    }
}

/// The processors and memory of machines that are not off, and the disks that are being made.
///
/// Those that are about to be off or deleted count, because it is not said when they stop to.
fn taken(instances: &[Instance]) -> (Option<f64>, Option<f64>, f64) {
    let on = instances.iter().filter(|one| {
        one.shape.contains(".A1.") && !matches!(&*one.lifecycle_state, "STOPPED" | "TERMINATED")
    });
    let config = on.map(|one| one.shape_config.unwrap_or_default());
    let config: Vec<_> = config.collect();
    // A sum of what is not known is not known.
    let processors = config.iter().map(|one| one.ocpus).sum();
    let memory = config.iter().map(|one| one.memory).sum();
    let coming = instances
        .iter()
        .filter(|one| one.lifecycle_state == "PROVISIONING")
        .map(|one| one.source_details.and_then(|source| source.disk))
        .map(|disk| disk.unwrap_or(USUAL_DISK))
        .sum();
    (processors, memory, coming)
}

/// What is in one compartment.
#[derive(Default)]
struct Part {
    instances: Option<Vec<Instance>>,
    disks: Option<f64>,
}

fn part(cloud: &Cloud, compartment: &str, with_disks: bool) -> Part {
    let disks = |kind: &str| {
        let found: Vec<Thing> = cloud.listed(kind, compartment, "").ok()?;
        let there = found.iter().filter(|disk| disk.is_there());
        there.map(|disk| disk.size).sum::<Option<f64>>()
    };
    Part {
        instances: cloud.listed("instances", compartment, "").ok(),
        disks: with_disks
            .then(|| Some(disks("bootVolumes")? + disks("volumes")?))
            .flatten(),
    }
}

/// Look at every compartment of the account, whoever made what is there.
fn parts(cloud: &Cloud, with_disks: bool) -> Option<Vec<Part>> {
    let compartments = cloud.compartments().ok()?;
    let mut parts = Vec::new();
    for some in compartments.chunks(AT_ONCE) {
        std::thread::scope(|scope| {
            // All of them are asked before the first is waited for.
            let mut asked = Vec::with_capacity(some.len());
            for one in some {
                asked.push(scope.spawn(move || part(cloud, one, with_disks)));
            }
            for one in asked {
                parts.push(one.join().unwrap_or_default());
            }
        });
    }
    Some(parts)
}

/// The processors and memory that are in use now.
pub fn running(cloud: &Cloud) -> Used {
    let instances = parts(cloud, false).and_then(|parts| {
        let instances: Option<Vec<_>> = parts.into_iter().map(|part| part.instances).collect();
        Some(instances?.concat())
    });
    let (processors, memory) = instances.map_or((None, None), |instances| {
        let (processors, memory, _) = taken(&instances);
        (processors, memory)
    });
    Used {
        processors,
        memory,
        ..Used::default()
    }
}

/// All that counts.
pub fn used(cloud: &Cloud) -> Used {
    let (parts, hours) = std::thread::scope(|scope| {
        let hours = scope.spawn(|| hours(cloud));
        (parts(cloud, true), hours.join().ok().flatten())
    });
    let parts = parts.unwrap_or_else(|| vec![Part::default()]);
    let disks: Option<f64> = parts.iter().map(|part| part.disks).sum();
    let instances: Option<Vec<_>> = parts.into_iter().map(|part| part.instances).collect();
    let instances = instances.map(|instances| taken(&instances.concat()));
    Used {
        processors: instances.and_then(|(processors, ..)| processors),
        memory: instances.and_then(|(_, memory, _)| memory),
        disk: disks
            .zip(instances)
            .map(|(disks, (.., coming))| disks + coming),
        processor_hours: hours.map(|(processors, _)| processors),
        memory_hours: hours.map(|(_, memory)| memory),
    }
}

/// The hours of processors and of GB that the bill of this month has.
fn hours(cloud: &Cloud) -> Option<(f64, f64)> {
    #[derive(Deserialize)]
    struct Usage {
        items: Vec<Item>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Item {
        #[serde(default)]
        sku_part_number: Option<String>,
        #[serde(default)]
        computed_quantity: Option<f64>,
    }
    let month = Month::of(Utc::now())?;
    let time = |time: DateTime<Utc>| time.to_rfc3339_opts(SecondsFormat::Millis, true);
    let body = serde_json::json!({
        "tenantId": cloud.tenancy,
        "timeUsageStarted": time(month.start),
        "timeUsageEnded": time(month.until),
        "granularity": "DAILY",
        "queryType": "USAGE",
        "groupBy": ["skuPartNumber"],
    });
    let region = &cloud.region;
    let address = format!("https://usageapi.{region}.oci.oraclecloud.com/20200107/usage");
    let mut page = address.clone();
    let mut items = Vec::new();
    // A month of days with a few kinds each fits into far fewer.
    for _ in 0..50 {
        let answer = cloud
            .send(crate::oci::Request {
                method: crate::oci::Method::Post,
                address: &page,
                body: Some(body.clone()),
                token: None,
                end: None,
            })
            .ok()?;
        items.extend(crate::cloud::parsed::<Usage>(answer.data).ok()?.items);
        let Some(next) = answer.next else {
            let of = |part: &str| {
                let mut items = items.iter();
                let found = items
                    .by_ref()
                    .filter(|item| item.sku_part_number.as_deref() == Some(part));
                // An amount that is not told is not known.
                found
                    .map(|item| item.computed_quantity)
                    .sum::<Option<f64>>()
            };
            // Without the names of what was used, nobody knows whether these are among it.
            if items.iter().any(|item| item.sku_part_number.is_none()) {
                return None;
            }
            return Some((of(PROCESSOR_PART)?, of(MEMORY_PART)?));
        };
        page = format!("{address}?page={}", encoded(&next));
    }
    None
}

/// What is free, with what is used and what one more machine takes.
pub fn pools(used: &Used, need: Need) -> Vec<Pool> {
    let hours_left = Month::of(Utc::now()).map(|month| month.hours_left);
    pools_with(used, need, hours_left)
}

fn pools_with(used: &Used, need: Need, hours_left: Option<f64>) -> Vec<Pool> {
    let pool = |id: &str, title: &str, unit: &str, takes: f64, most: f64, used: Option<f64>| Pool {
        id: id.to_owned(),
        title: title.to_owned(),
        unit: unit.to_owned(),
        takes,
        most: Some(most),
        used,
        complete: used.is_some(),
        free: None,
        others: Vec::new(),
    };
    // What runs now goes on until the end of the month as far as anybody knows.
    let by_then = |so_far: Option<f64>, now: Option<f64>| Some(now?.mul_add(hours_left?, so_far?));
    let left = hours_left.unwrap_or(31.0 * 24.0);
    let mut pools = vec![
        pool(
            "processors",
            "always free processors",
            "processors",
            need.processors,
            PROCESSORS,
            used.processors,
        ),
        pool(
            "memory",
            "always free memory",
            "memory",
            need.memory,
            MEMORY,
            used.memory,
        ),
    ];
    if let Some(disk) = need.disk {
        pools.push(pool(
            "disk",
            "always free disk",
            "GB",
            disk,
            DISK,
            used.disk,
        ));
    }
    pools.push(pool(
        "processor-hours",
        "always free processor hours of this month",
        "hours",
        need.processors * left,
        PROCESSOR_HOURS,
        by_then(used.processor_hours, used.processors),
    ));
    pools.push(pool(
        "memory-hours",
        "always free GB-hours of memory of this month",
        "GB-hours",
        need.memory * left,
        MEMORY_HOURS,
        by_then(used.memory_hours, used.memory),
    ));
    pools
}

/// Whether so much more is free for certain.
pub fn fits(used: &Used, need: Need) -> Result<(), Failure> {
    fits_in(&pools(used, need))
}

fn fits_in(pools: &[Pool]) -> Result<(), Failure> {
    const PAID: &str = "machines that cost money need `paid = true`";
    let over = |pool: &&Pool| {
        let taken = pool.used.map(|used| used + pool.takes);
        taken
            .zip(pool.most)
            .is_some_and(|(taken, most)| taken > most)
    };
    if let Some(pool) = pools.iter().find(over) {
        let message = format!(
            "that would not be free: the account uses {:.0} of {:.0} {}, and this takes {:.0} more; \
             {PAID}",
            pool.used.unwrap_or_default(),
            pool.most.unwrap_or_default(),
            pool.title,
            pool.takes,
        );
        return Err(Failure::failed(message).because(Refused::Limit));
    }
    if let Some(pool) = pools.iter().find(|pool| !pool.complete) {
        let message = format!(
            "it is not known how much the account uses of the {}, so this might cost money; {PAID}",
            pool.title
        );
        return Err(Failure::failed(message).because(Refused::Impossible));
    }
    Ok(())
}

/// Whether more runs than is free, as far as that is known.
pub fn is_over(used: &Used) -> bool {
    used.processors.is_some_and(|used| used > PROCESSORS)
        || used.memory.is_some_and(|used| used > MEMORY)
}

/// What a machine takes, if it is one of the kind that can be free.
pub fn need_of(instance: &Instance) -> Option<Need> {
    let config = instance.shape_config.filter(|_| instance.shape == SHAPE)?;
    Some(Need {
        processors: config.ocpus?,
        memory: config.memory?,
        disk: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTHING: Used = Used {
        processors: Some(0.0),
        memory: Some(0.0),
        disk: Some(0.0),
        processor_hours: Some(0.0),
        memory_hours: Some(0.0),
    };
    const ALL: Need = Need {
        processors: 2.0,
        memory: 12.0,
        disk: Some(50.0),
    };

    fn reason(used: &Used, need: Need, hours_left: f64) -> Option<Refused> {
        let pools = pools_with(used, need, Some(hours_left));
        fits_in(&pools)
            .err()
            .map(|failure| failure.refused.expect("certain"))
    }

    #[test]
    fn a_whole_month_of_the_usual_size_is_free_and_nothing_more() {
        assert_eq!(reason(&NOTHING, ALL, 744.0), None);
        let limit = Some(Refused::Limit);
        for used in [
            Used {
                processors: Some(1.0),
                ..NOTHING
            },
            Used {
                memory: Some(1.0),
                ..NOTHING
            },
            Used {
                disk: Some(151.0),
                ..NOTHING
            },
            // More ran earlier in the month.
            Used {
                processor_hours: Some(20.0),
                ..NOTHING
            },
            Used {
                memory_hours: Some(100.0),
                ..NOTHING
            },
        ] {
            assert_eq!(reason(&used, ALL, 744.0), limit, "{used:?}");
        }
        let halfway = Used {
            processor_hours: Some(700.0),
            memory_hours: Some(4200.0),
            ..NOTHING
        };
        assert_eq!(reason(&halfway, ALL, 372.0), None);
        // A disk that is there already takes no more.
        let full = Used {
            disk: Some(200.0),
            ..NOTHING
        };
        assert_eq!(reason(&full, Need { disk: None, ..ALL }, 744.0), None);
    }

    #[test]
    fn what_is_not_known_does_not_pass() {
        for used in [
            Used {
                processors: None,
                ..NOTHING
            },
            Used {
                memory: None,
                ..NOTHING
            },
            Used {
                disk: None,
                ..NOTHING
            },
            Used {
                processor_hours: None,
                ..NOTHING
            },
            Used {
                memory_hours: None,
                ..NOTHING
            },
        ] {
            assert_eq!(
                reason(&used, ALL, 24.0),
                Some(Refused::Impossible),
                "{used:?}"
            );
        }
        assert!(!is_over(&Used::default()));
    }

    #[test]
    fn a_month_ends_with_its_last_hour_in_utc() {
        let at = |text: &str| text.parse::<DateTime<Utc>>().expect("time");
        let month = Month::of(at("2026-12-31T22:30:00Z")).expect("month");
        assert_eq!(month.start, at("2026-12-01T00:00:00Z"));
        assert_eq!(month.until, at("2027-01-01T00:00:00Z"));
        assert!((month.hours_left - 1.5).abs() < 1e-9);
        let leap = Month::of(at("2028-02-01T00:00:00Z")).expect("month");
        assert!((leap.hours_left - 696.0).abs() < 1e-9);
    }
}
