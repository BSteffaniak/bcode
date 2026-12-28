//! What Oracle gives for nothing, and how much of it the account uses.
//!
//! The numbers are those of
//! <https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm>.
use crate::{
    cloud::{Cloud, Instance, SHAPE, Thing},
    oci::{Failure, encoded},
};
use bcode_machine_models::{Pool, Refused};
use chrono::{DateTime, Datelike as _, Days, Months, NaiveTime, SecondsFormat, TimeDelta, Utc};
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
/// The bill has everything after so many hours, by
/// <https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/costanalysisoverview.htm>.
const BILLED_AFTER: TimeDelta = TimeDelta::hours(48);
/// How many places of the account are asked at the same time.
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
    /// Of this month until now, as far as it is billed or can be told from what is there.
    pub processor_hours: Option<f64>,
    pub memory_hours: Option<f64>,
    /// A disk may count twice: a machine is just getting one, and it is not told yet which.
    pub is_disk_twice: bool,
}

impl Used {
    /// Whether all of it is known, and nothing counts twice.
    pub fn is_whole(&self) -> bool {
        let all = [
            self.processors,
            self.memory,
            self.disk,
            self.processor_hours,
            self.memory_hours,
        ];
        !self.is_disk_twice && all.iter().all(Option::is_some)
    }
}

/// A month as the bill has it, which is one of UTC.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Month {
    start: DateTime<Utc>,
    /// The end of today, as the service only takes whole days.
    until: DateTime<Utc>,
    hours_left: f64,
    /// From here on, the bill may lack something. It is the start of a day.
    open: DateTime<Utc>,
    now: DateTime<Utc>,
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
            open: at((now - BILLED_AFTER).date_naive()).max(at(first)),
            now,
        })
    }
}

fn is_counted(instance: &Instance) -> bool {
    instance.shape.contains(".A1.")
}

/// The processors and memory of machines that are not off.
///
/// Those that are about to be off or deleted count, because it is not said when they stop to.
fn taken(instances: &[Instance]) -> (Option<f64>, Option<f64>) {
    let on = instances.iter().filter(|one| {
        is_counted(one) && !matches!(&*one.lifecycle_state, "STOPPED" | "TERMINATED")
    });
    let config: Vec<_> = on.map(|one| one.shape_config.unwrap_or_default()).collect();
    // A sum of what is not known is not known.
    (
        config.iter().map(|one| one.ocpus).sum(),
        config.iter().map(|one| one.memory).sum(),
    )
}

/// What is in one compartment in one region. What is absent could not be read.
#[derive(Default)]
struct Part {
    instances: Option<Vec<Instance>>,
    /// Those that count, which are the ones at home.
    disks: Option<Disks>,
}

#[derive(Clone, Copy, Default)]
struct Disks {
    size: f64,
    /// As in [`Used`].
    is_twice: bool,
}

fn part(cloud: &Cloud, region: &str, compartment: &str) -> Part {
    let instances: Option<Vec<Instance>> =
        (cloud.listed_in(region, "instances", compartment, "")).ok();
    let disks = if region == cloud.region {
        instances
            .as_ref()
            .and_then(|instances| disks(cloud, compartment, instances))
    } else {
        Some(Disks::default())
    };
    Part { instances, disks }
}

/// The disks in a compartment, and those that machines there are just getting.
fn disks(cloud: &Cloud, compartment: &str, instances: &[Instance]) -> Option<Disks> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Attachment {
        boot_volume_id: String,
    }
    let mut found: Vec<Thing> = cloud.listed("bootVolumes", compartment, "").ok()?;
    let mut coming = 0.0;
    let mut is_twice = false;
    for one in instances {
        if one.lifecycle_state != "PROVISIONING" {
            continue;
        }
        let filter = format!(
            "&availabilityDomain={}&instanceId={}",
            encoded(&one.availability_domain),
            encoded(&one.id)
        );
        let its: Vec<Attachment> = cloud
            .listed("bootVolumeAttachments", compartment, &filter)
            .ok()?;
        is_twice |= its.is_empty();
        let is_there = |its: &Attachment| found.iter().any(|disk| disk.id == its.boot_volume_id);
        if !its.iter().any(is_there) {
            coming += one
                .source_details
                .and_then(|source| source.disk)
                .unwrap_or(USUAL_DISK);
        }
    }
    found.extend(cloud.listed("volumes", compartment, "").ok()?);
    let there = found.iter().filter(|disk| disk.is_there());
    let there: Option<f64> = there.map(|disk| disk.size).sum();
    Some(Disks {
        size: there? + coming,
        is_twice,
    })
}

/// Look at every compartment in every region of the account, whoever made what is there.
fn parts(cloud: &Cloud) -> Option<Vec<Part>> {
    let (regions, compartments) = (cloud.regions().ok()?, cloud.compartments().ok()?);
    let places: Vec<_> = regions
        .iter()
        .flat_map(|region| compartments.iter().map(move |one| (region, one)))
        .collect();
    let mut parts = Vec::new();
    for some in places.chunks(AT_ONCE) {
        std::thread::scope(|scope| {
            // All of them are asked before the first is waited for.
            let mut asked = Vec::with_capacity(some.len());
            for (region, compartment) in some {
                asked.push(scope.spawn(move || part(cloud, region, compartment)));
            }
            for one in asked {
                parts.push(one.join().unwrap_or_default());
            }
        });
    }
    Some(parts)
}

/// All that counts.
pub fn used(cloud: &Cloud) -> Used {
    let month = Month::of(Utc::now());
    let (parts, bill) = std::thread::scope(|scope| {
        let bill = scope.spawn(|| bill(cloud, month.as_ref()?));
        (parts(cloud), bill.join().ok().flatten())
    });
    let parts = parts.unwrap_or_else(|| vec![Part::default()]);
    let disks: Option<Vec<Disks>> = parts.iter().map(|part| part.disks).collect();
    let is_disk_twice = disks.iter().flatten().any(|disks| disks.is_twice);
    let disk = disks.map(|disks| disks.iter().map(|disks| disks.size).sum());
    let instances: Option<Vec<_>> = parts.into_iter().map(|part| part.instances).collect();
    let instances = instances.map(|instances| instances.concat());
    let on = instances.as_deref().map(taken);
    let hours = month
        .zip(bill)
        .zip(instances)
        .and_then(|((month, bill), instances)| hours(&month, &bill, &instances));
    Used {
        processors: on.and_then(|(processors, _)| processors),
        memory: on.and_then(|(_, memory)| memory),
        disk,
        processor_hours: hours.map(|(processors, _)| processors),
        memory_hours: hours.map(|(_, memory)| memory),
        is_disk_twice,
    }
}

/// One line of the bill: how much of something was used on a day.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    #[serde(default)]
    sku_part_number: Option<String>,
    #[serde(default)]
    computed_quantity: Option<f64>,
    #[serde(default)]
    time_usage_started: Option<String>,
}

/// The bill of this month by days, as far as Oracle has it.
fn bill(cloud: &Cloud, month: &Month) -> Option<Vec<Item>> {
    #[derive(Deserialize)]
    struct Usage {
        items: Vec<Item>,
    }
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
            return Some(items);
        };
        page = format!("{address}?page={}", encoded(&next));
    }
    None
}

/// The hours of processors and of GB in this month until now.
///
/// The bill comes late. For its last days, the machines that are there count as if they had been on all
/// the time, unless the bill has more already. What was deleted in these days is not seen.
fn hours(month: &Month, bill: &[Item], instances: &[Instance]) -> Option<(f64, f64)> {
    let (mut billed, mut late) = ([0.0; 2], [0.0; 2]);
    let mut is_empty = true;
    for item in bill {
        let day: DateTime<Utc> = item.time_usage_started.as_ref()?.parse().ok()?;
        let is_late = day >= month.open;
        is_empty &= is_late;
        // Without the names of what was used, nobody knows whether these are among it.
        let at = match item.sku_part_number.as_deref()? {
            PROCESSOR_PART => 0,
            MEMORY_PART => 1,
            _ => continue,
        };
        // An amount that is not told is not known.
        let sum = if is_late { &mut late } else { &mut billed };
        sum[at] += item.computed_quantity?;
    }
    let mut possible = [0.0; 2];
    for one in instances.iter().filter(|one| is_counted(one)) {
        let made = one.made_at()?;
        if is_empty && made < month.open && month.open > month.start {
            // It was there, and at least its disk was used.
            return None;
        }
        let since = month.now - made.max(month.open);
        #[allow(clippy::cast_precision_loss)] // It is at most a few days.
        let since = since.num_seconds().max(0) as f64 / 3600.0;
        let config = one.shape_config?;
        possible[0] = since.mul_add(config.ocpus?, possible[0]);
        possible[1] = since.mul_add(config.memory?, possible[1]);
    }
    let sum = |at: usize| billed[at] + f64::max(late[at], possible[at]);
    Some((sum(0), sum(1)))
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
        // The bill may lack what is deleted already.
        complete: used.is_some() && unit != "hours" && unit != "GB-hours",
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

/// To see whether all that is there now is free.
pub const NOTHING_MORE: Need = Need {
    processors: 0.0,
    memory: 0.0,
    disk: Some(0.0),
};

/// Whether something is free.
#[derive(Debug)]
pub enum Count {
    Fits,
    /// It is too much, with what to tell of that.
    Over(Failure),
    /// It is not known how much is used of this.
    Unknown(String),
}

/// Whether so much more is free.
pub fn count(used: &Used, need: Need) -> Count {
    count_in(&pools(used, need))
}

/// Whether so much more is free for certain.
pub fn fits(used: &Used, need: Need) -> Result<(), Failure> {
    count(used, need).certain()
}

const PAID: &str = "machines that cost money need `paid = true`";

impl Count {
    fn certain(self) -> Result<(), Failure> {
        match self {
            Self::Fits => Ok(()),
            Self::Over(failure) => Err(failure),
            Self::Unknown(what) => {
                let message = format!(
                    "it is not known how much the account uses of the {what}, so this might cost \
                     money; {PAID}"
                );
                Err(Failure::failed(message).because(Refused::Impossible))
            }
        }
    }
}

fn count_in(pools: &[Pool]) -> Count {
    for pool in pools {
        let (Some(used), Some(most)) = (pool.used, pool.most) else {
            continue;
        };
        if used + pool.takes <= most {
            continue;
        }
        let told = format!("the account uses {used:.0} of {most:.0} {}", pool.title);
        let message = if pool.takes > 0.0 {
            format!(
                "that would not be free: {told}, and this takes {:.0} more; {PAID}",
                pool.takes
            )
        } else {
            format!("not all is free: {told}")
        };
        return Count::Over(Failure::failed(message).because(Refused::Limit));
    }
    let unknown = pools.iter().find(|pool| pool.used.is_none());
    unknown.map_or(Count::Fits, |pool| Count::Unknown(pool.title.clone()))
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
        is_disk_twice: false,
    };
    const ALL: Need = Need {
        processors: 2.0,
        memory: 12.0,
        disk: Some(50.0),
    };

    fn reason(used: &Used, need: Need, hours_left: f64) -> Option<Refused> {
        let pools = pools_with(used, need, Some(hours_left));
        count_in(&pools)
            .certain()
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
    }

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().expect("time")
    }

    fn billed(day: &str, part: &str, amount: f64) -> Item {
        let item = serde_json::json!({
            "skuPartNumber": part, "computedQuantity": amount, "timeUsageStarted": day,
        });
        serde_json::from_value(item).expect("item")
    }

    fn machine(made: &str, state: &str) -> Instance {
        let instance = serde_json::json!({
            "id": "one", "lifecycleState": state, "shape": SHAPE, "timeCreated": made,
            "shapeConfig": { "ocpus": 2.0, "memoryInGBs": 12.0 },
        });
        serde_json::from_value(instance).expect("instance")
    }

    /// The hours of a bill, with these machines there on the 20th at noon.
    fn hours_with(bill: &[Item], instances: &[Instance]) -> Option<(f64, f64)> {
        hours(&Month::of(at("2026-12-20T12:00:00Z"))?, bill, instances)
    }

    #[test]
    fn what_is_not_billed_yet_counts_as_far_as_it_can_be_told() {
        let disk = billed("2026-12-01T00:00:00Z", "B91961", 1.0);
        let old = billed("2026-12-05T00:00:00.000Z", PROCESSOR_PART, 100.0);
        assert_eq!(hours_with(&[], &[]), Some((0.0, 0.0)));
        assert_eq!(
            hours_with(std::slice::from_ref(&old), &[]),
            Some((100.0, 0.0))
        );
        // Machines that are there may have been on for all of the last days, also when they are off.
        for state in ["RUNNING", "STOPPED"] {
            let new = [machine("2026-12-20T02:00:00Z", state)];
            assert_eq!(hours_with(&[], &new), Some((20.0, 120.0)));
            let before = [machine("2026-11-01T00:00:00Z", state)];
            let bill = [disk.clone(), old.clone()];
            assert_eq!(hours_with(&bill, &before), Some((220.0, 720.0)));
        }
        // What is billed of these days already does not count twice.
        let new = [machine("2026-12-20T02:00:00Z", "RUNNING")];
        let late = |amount| {
            [
                old.clone(),
                billed("2026-12-19T00:00:00Z", PROCESSOR_PART, amount),
            ]
        };
        assert_eq!(hours_with(&late(5.0), &new), Some((120.0, 120.0)));
        assert_eq!(hours_with(&late(50.0), &new), Some((150.0, 120.0)));
    }

    #[test]
    fn a_bill_that_cannot_be_right_is_not_known() {
        let before = [machine("2026-12-01T00:00:00Z", "RUNNING")];
        assert_eq!(hours_with(&[], &before), None);
        // Only the last days are not enough either.
        let late = billed("2026-12-19T00:00:00Z", PROCESSOR_PART, 1.0);
        assert_eq!(hours_with(&[late], &before), None);
        // In the first two days of a month, nothing may be billed yet.
        let month = Month::of(at("2026-12-02T12:00:00Z")).expect("month");
        let before = [machine("2026-11-01T00:00:00Z", "RUNNING")];
        assert_eq!(hours(&month, &[], &before), Some((72.0, 432.0)));

        let mut item = billed("2026-12-05T00:00:00Z", PROCESSOR_PART, 1.0);
        item.time_usage_started = None;
        assert_eq!(hours_with(&[item.clone()], &[]), None);
        item = billed("2026-12-05T00:00:00Z", PROCESSOR_PART, 1.0);
        item.computed_quantity = None;
        assert_eq!(hours_with(&[item.clone()], &[]), None);
        item = billed("2026-12-05T00:00:00Z", PROCESSOR_PART, 1.0);
        item.sku_part_number = None;
        assert_eq!(hours_with(&[item], &[]), None);
        let odd: Instance =
            serde_json::from_value(serde_json::json!({ "id": "x", "shape": SHAPE }))
                .expect("instance");
        assert_eq!(hours_with(&[], &[odd]), None);
    }

    #[test]
    fn a_machine_that_runs_all_month_stays_free_on_each_of_its_days() {
        for day in 1..=31 {
            let month = Month::of(at(&format!("2026-12-{day:02}T23:00:00Z"))).expect("month");
            // The bill is two days late.
            let days = (1..=day).filter(|it| it + 2 < day);
            let bill: Vec<_> = days
                .flat_map(|it| {
                    let at = format!("2026-12-{it:02}T00:00:00Z");
                    [
                        billed(&at, PROCESSOR_PART, 48.0),
                        billed(&at, MEMORY_PART, 288.0),
                    ]
                })
                .collect();
            let instances = [machine("2026-11-01T00:00:00Z", "RUNNING")];
            let (processors, memory) = hours(&month, &bill, &instances).expect("known");
            let used = Used {
                processors: Some(2.0),
                memory: Some(12.0),
                disk: Some(50.0),
                processor_hours: Some(processors),
                memory_hours: Some(memory),
                ..NOTHING
            };
            let pools = pools_with(&used, NOTHING_MORE, Some(month.hours_left));
            assert!(
                count_in(&pools).certain().is_ok(),
                "{day}: {processors} {memory}"
            );
        }
    }

    #[test]
    fn a_month_ends_with_its_last_hour_in_utc() {
        let month = Month::of(at("2026-12-31T22:30:00Z")).expect("month");
        assert_eq!(month.start, at("2026-12-01T00:00:00Z"));
        assert_eq!(month.until, at("2027-01-01T00:00:00Z"));
        assert!((month.hours_left - 1.5).abs() < 1e-9);
        assert_eq!(month.open, at("2026-12-29T00:00:00Z"));
        let early = Month::of(at("2026-12-02T12:00:00Z")).expect("month");
        assert_eq!(early.open, early.start);
        let leap = Month::of(at("2028-02-01T00:00:00Z")).expect("month");
        assert!((leap.hours_left - 696.0).abs() < 1e-9);
    }
}
