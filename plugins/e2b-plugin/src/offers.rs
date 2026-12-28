//! What a service can do, with its sizes and prices.
use crate::{
    config::{Entry, Network, PLUGIN_ID, Size as Known},
    place::seconds,
};
use bcode_machine_models::{
    Ability, MachineAbility, MachineChoice, Offers, Price, Rate, Size, SizeList,
};
use serde::Deserialize;

pub const NO_COPIES: &str =
    "a machine cannot be copied; make a template at the service, and name that as the size";
const GIB: f64 = 1_073_741_824.0;
/// As services count a month.
const MONTH_HOURS: f64 = 730.0;

pub fn no_new_name(entry: &Entry) -> String {
    format!("{} takes a name only when a machine is created", entry.name)
}

pub fn no_reboot(entry: &Entry) -> String {
    format!(
        "{} starts a machine only as it was; create another one instead",
        entry.name
    )
}

pub fn no_usage(entry: &Entry) -> String {
    format!("{} does not tell what one machine used up", entry.name)
}

/// What machines there may reach, for the user.
pub fn network(entry: &Entry) -> String {
    match entry.network {
        Network::Open => {
            let needs = entry.open_needs.as_ref();
            let needs = needs.map_or_else(String::new, |needs| format!(", for which {needs}"));
            format!("it may reach every address{needs}")
        }
        Network::Closed => "it may reach no address outside".to_owned(),
        Network::Listed if entry.allow.is_empty() => {
            "it may reach only what its template allows".to_owned()
        }
        Network::Listed => {
            let more = if entry.network_lists {
                " and what its template allows"
            } else {
                ""
            };
            format!("it may only reach {}{more}", entry.allow.join(", "))
        }
    }
}

/// What happens at the end of a machine's time.
pub fn end(entry: &Entry) -> String {
    let ends = "at its end it is paused, with its disk and memory";
    let hours = entry.renew_hours;
    if hours <= 0.0 {
        return format!(
            "{ends}, also while an agent works; `renew_hours` in [plugins.config.\"{PLUGIN_ID}\".entries.{}] \
             lets it go on then",
            entry.id
        );
    }
    let plan = if entry.at_once_hours < entry.longest_hours {
        ", as far as your plan lets it run at once"
    } else {
        ""
    };
    format!(
        "{ends}; while an agent works there and Bcode is connected, it goes on for up to {hours} hours \
         more{plan}"
    )
}

fn kept(entry: &Entry) -> String {
    entry.kept_days.map_or_else(
        || "a paused machine is kept until you delete it".to_owned(),
        |days| format!("a paused machine is deleted after {days} days, with everything on it"),
    )
}

pub fn offers(entry: &Entry) -> Offers {
    let can = MachineAbility {
        missing: None,
        limit: None,
        longest_seconds: None,
        loses: None,
    };
    let limited = |limit: String| MachineAbility {
        limit: Some(limit),
        ..can.clone()
    };
    let missing = |missing: String| MachineAbility {
        missing: Some(missing),
        ..can.clone()
    };
    let timed = |limit: String| MachineAbility {
        longest_seconds: Some(seconds(entry.longest_hours)),
        ..limited(limit)
    };
    let when = |has: bool, without: fn(&Entry) -> String| {
        if has {
            can.clone()
        } else {
            missing(without(entry))
        }
    };
    let at_once = (entry.at_once_hours < entry.longest_hours).then(|| {
        format!(
            "it runs for at most {} hours at once, unless your plan allows more; ",
            entry.at_once_hours
        )
    });
    let at_once = at_once.unwrap_or_default();
    let note = entry
        .note
        .as_ref()
        .map_or_else(String::new, |note| format!(". {note}"));
    let abilities = [
        (
            Ability::Create,
            timed(format!("{at_once}{}; {}{note}", end(entry), network(entry))),
        ),
        (Ability::Start, timed(format!("{at_once}it goes on where it was paused"))),
        (Ability::Extend, timed(format!("{at_once}{}", end(entry)))),
        (Ability::Stop, limited(format!("it is paused; {}", kept(entry)))),
        (Ability::Copy, missing(NO_COPIES.to_owned())),
        (Ability::Check, can.clone()),
        (Ability::SignIn, can.clone()),
        (
            Ability::SignOut,
            MachineAbility {
                loses: Some(
                    "Bcode no longer shows, pauses or deletes the machines there, which may cost money"
                        .to_owned(),
                ),
                ..can.clone()
            },
        ),
        (Ability::Rename, when(entry.renames, no_new_name)),
        (
            Ability::Recover,
            MachineAbility {
                loses: entry.reboots.then(|| {
                    "every program there ends, and what was not yet written to the disk is lost".to_owned()
                }),
                ..when(entry.reboots, no_reboot)
            },
        ),
        (Ability::Usage, when(entry.tells_usage, no_usage)),
        (
            Ability::Logs,
            missing("the service does not keep what machines print".to_owned()),
        ),
        (Ability::Kept, limited(kept(entry))),
    ];
    Offers {
        abilities: abilities
            .map(|(ability, told)| (ability.id().to_owned(), told))
            .into(),
        sizes: known(entry)
            .into_iter()
            .map(|(name, size)| MachineChoice {
                value: name.to_owned(),
                label: None,
                about: about(size),
            })
            .collect(),
        places: Vec::new(),
        actions: Vec::new(),
    }
}

/// The templates by name, the usual one first.
fn known(entry: &Entry) -> Vec<(&str, Known)> {
    let usual = &*entry.template;
    let first = entry.sizes.get(usual).copied().unwrap_or_default();
    let others = entry.sizes.iter().filter(|(name, _)| *name != usual);
    std::iter::once((usual, first))
        .chain(others.map(|(name, size)| (&**name, *size)))
        .collect()
}

fn about(size: Known) -> Option<String> {
    let parts: Vec<_> = [
        size.processors.map(|count| format!("{count} processors")),
        size.memory_gib
            .map(|memory| format!("{memory} GB of memory")),
        size.disk_gib.map(|disk| format!("{disk} GB of disk")),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// A price list for programs, of which only machines matter here.
#[derive(Clone, Debug, Deserialize)]
pub struct List {
    credit_eur: f64,
    sandboxes: ListedPrices,
}

#[derive(Clone, Debug, Deserialize)]
struct ListedPrices {
    vcpu_hour: f64,
    gib_ram_hour: f64,
    #[serde(default)]
    paused_storage_gb_month: Option<f64>,
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "sizes in settings are small, and nothing is below 0"
)]
fn bytes(gib: f64) -> Option<u64> {
    (gib > 0.0).then_some((gib * GIB) as u64)
}

fn rate(what: &str, amount: f64) -> Rate {
    Rate {
        what: what.to_owned(),
        amount,
    }
}

/// What a machine costs. Both services charge for its full size, whatever it does.
fn price(entry: &Entry, list: Option<&List>, size: Known) -> Option<Price> {
    let (processors, memory) = (f64::from(size.processors?), size.memory_gib?);
    let price = |unit: &str, hour, asleep, plan, not_included: Option<&str>| Price {
        unit: unit.to_owned(),
        awake: vec![rate("time", hour)],
        asleep,
        plan_per_hour: plan,
        not_included: not_included.map(str::to_owned),
        at_most: not_included.is_none().then_some(hour),
        step_seconds: None,
        least_seconds: None,
        holds_until: None,
    };
    if entry.price_list.is_some() {
        let List {
            credit_eur,
            sandboxes,
        } = list?;
        let credits = processors.mul_add(sandboxes.vcpu_hour, memory * sandboxes.gib_ram_hour);
        let paused = sandboxes.paused_storage_gb_month.map(|month| {
            // The snapshot has both, as far as they were used.
            let hour = month * credit_eur / MONTH_HOURS;
            vec![rate("memory", hour), rate("disk", hour)]
        });
        let traffic = Some("traffic above what is included");
        return Some(price(
            "EUR",
            credits * credit_eur,
            paused,
            Some(credits),
            traffic,
        ));
    }
    let known = entry.price.as_ref()?;
    let hour = processors.mul_add(known.processor_hour, memory * known.memory_gib_hour);
    Some(price(&known.unit, hour, Some(Vec::new()), None, None))
}

pub fn sizes(entry: &Entry, list: Option<&List>) -> SizeList {
    let sizes = known(entry).into_iter().map(|(name, size)| Size {
        value: name.to_owned(),
        processors: size.processors.filter(|count| *count > 0),
        memory_bytes: size.memory_gib.and_then(bytes),
        disk_bytes: size.disk_gib.and_then(bytes),
        system: Some("linux".to_owned()),
        architecture: Some("x86_64".to_owned()),
        price: price(entry, list, size),
        may_end_early: None,
    });
    SizeList {
        sizes: sizes.collect(),
        // A machine whose time is renewed ends later than was asked for, so nothing is promised.
        ends: (entry.renew_hours <= 0.0).then(|| "stops".to_owned()),
        project: None,
        only_for: None,
    }
}

/// What the usual machine costs, for a person.
pub fn cost(entry: &Entry, sizes: &SizeList) -> String {
    let told = sizes.sizes.first().and_then(|size| {
        let price = size.price.as_ref()?;
        let hour: f64 = price.awake.iter().map(|rate| rate.amount).sum();
        let paused = match price.asleep.as_deref() {
            None => String::new(),
            Some([]) => ", and nothing while it is paused".to_owned(),
            Some(rates) => {
                let month: f64 = rates.iter().map(|rate| rate.amount).fold(0.0, f64::max);
                format!(
                    ", and {:.3} {} a month for each GB that it keeps while it is paused",
                    month * MONTH_HOURS,
                    price.unit
                )
            }
        };
        let besides = price.not_included.as_ref();
        let besides = besides.map_or_else(String::new, |what| format!("; not included: {what}"));
        Some(format!(
            "A machine of the usual size `{}` costs {hour:.4} {} an hour while it runs{paused}{besides}",
            size.value, price.unit
        ))
    });
    let told = told.unwrap_or_else(|| "What a machine costs is not known now".to_owned());
    let note = entry
        .note
        .as_ref()
        .map_or_else(String::new, |note| format!(" {note}."));
    format!("{told}.{note}")
}
