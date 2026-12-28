//! Which size a machine gets that has too little memory or disk, and whether that costs more.
use super::{
    limits::Costs,
    size::{by_cost, most_asleep, most_awake},
};
use crate::short::{Lacks, Short, gigabytes};
use bcode_machine_models::Size;

/// So much more than it really has is worth a restart.
const MORE: f64 = 1.2;
/// Providers round what they tell, and a system keeps some of it.
const ABOUT: f64 = 0.9;

#[allow(clippy::cast_precision_loss)] // No disk is that large.
const fn bytes(amount: u64) -> f64 {
    amount as f64
}

/// The cheapest of these sizes with clearly more of what the machine lacks, and no less of anything else.
/// What it really has counts, as that may be more than its provider says. `now` is the size it has, where
/// that is known.
pub fn larger<'s>(
    sizes: impl Iterator<Item = &'s Size>,
    now: Option<&Size>,
    short: &Short,
    lacks: Lacks,
) -> Option<&'s Size> {
    let has = |lacks: bool, there: Option<f64>, told: Option<f64>, new: Option<f64>| {
        if lacks {
            let most = there.into_iter().chain(told).reduce(f64::max);
            return most.zip(new).is_some_and(|(most, new)| new >= most * MORE);
        }
        let least = told.or_else(|| there.map(|there| there * ABOUT));
        // Where nothing is told of either, nothing speaks against it.
        least.zip(new).is_none_or(|(least, new)| new >= least)
    };
    let told = |of: fn(&Size) -> Option<u64>, size: Option<&Size>| size.and_then(of).map(bytes);
    let fits = |size: &&Size| {
        let memory = |size| told(|size| size.memory_bytes, size);
        let disk = |size| told(|size| size.disk_bytes, size);
        let is_alike = now.is_none_or(|now| {
            now.value != size.value
                && now.system == size.system
                && now.architecture == size.architecture
                && (now.processors.zip(size.processors)).is_none_or(|(old, new)| new >= old)
        });
        is_alike
            && has(lacks.memory, short.memory, memory(now), memory(Some(size)))
            && has(lacks.disk, short.disk, disk(now), disk(Some(size)))
    };
    sizes.filter(fits).min_by(|one, other| {
        by_cost(most_awake(one), most_awake(other))
            .then_with(|| one.memory_bytes.cmp(&other.memory_bytes))
    })
}

/// What a size costs at most.
pub fn costs(size: &Size) -> Costs {
    let price = size.price.as_ref();
    let hour = most_awake(size);
    Costs {
        size: Some(size.value.clone()),
        unit: price.map_or_default(|price| price.unit.clone()),
        hour,
        asleep: most_asleep(size),
        about_an_hour: hour,
        plan_per_hour: price
            .and_then(|price| price.plan_per_hour)
            .unwrap_or_default(),
        ..Costs::default()
    }
}

/// Whether a machine is known to cost no more with the new size than with the old one.
pub fn is_free(old: &Costs, new: &Costs) -> bool {
    let no_more =
        |old: Option<f64>, new: Option<f64>| old.zip(new).is_some_and(|(old, new)| new <= old);
    // Without a price in money, a plan alone may pay for both.
    let asleep = old.asleep.is_none() && new.asleep.is_none() || no_more(old.asleep, new.asleep);
    old.unit == new.unit
        && no_more(old.hour, new.hour)
        && asleep
        && new.plan_per_hour <= old.plan_per_hour
}

/// Whether a yes to one price is also one to this: it is known to be no more, or is the same, also when
/// neither is known.
pub fn is_covered(agreed: &Costs, new: &Costs) -> bool {
    let told = |costs: &Costs| (costs.hour, costs.asleep, costs.plan_per_hour);
    is_free(agreed, new) || agreed.unit == new.unit && told(agreed) == told(new)
}

/// An amount of money with as many digits as tell something.
fn money(amount: f64) -> String {
    let text = format!("{amount:.4}");
    let short = text.trim_end_matches('0');
    // At least two digits, as people write money.
    let digits = short.len() - short.find('.').map_or(short.len(), |at| at + 1);
    format!("{amount:.*}", digits.max(2))
}

/// What an hour costs, for people.
pub fn hourly(costs: &Costs) -> Option<String> {
    let hour = costs.hour?;
    if hour <= 0.0 && costs.plan_per_hour <= 0.0 {
        return Some("nothing".to_owned());
    }
    let unit = &costs.unit;
    let hour = money(hour);
    Some(if costs.plan_per_hour > 0.0 {
        let plan = money(costs.plan_per_hour);
        format!("{plan} of the plan an hour, and {hour} {unit} after that")
    } else {
        format!("at most {hour} {unit} an hour")
    })
}

/// A size with what it has.
pub fn described(size: &Size) -> String {
    let has = [
        (size.processors).map(|count| format!("{count} processors")),
        (size.memory_bytes).map(|has| format!("{} of memory", gigabytes(bytes(has)))),
        (size.disk_bytes).map(|has| format!("{} of disk", gigabytes(bytes(has)))),
    ];
    let has: Vec<_> = has.into_iter().flatten().collect();
    if has.is_empty() {
        return size.value.clone();
    }
    format!("{} ({})", size.value, has.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::placement::{size::unknown, used::Reading};
    use bcode_machine_models::{Price, Rate};

    fn size(value: &str, memory: u64, hour: Option<f64>) -> Size {
        let rate = |amount| Rate {
            what: "time".to_owned(),
            amount,
        };
        Size {
            processors: Some(4),
            memory_bytes: Some(memory * 1_000_000_000),
            price: hour.map(|hour| Price {
                unit: "USD".to_owned(),
                awake: vec![rate(hour)],
                asleep: None,
                plan_per_hour: None,
                not_included: None,
                at_most: None,
                step_seconds: None,
                least_seconds: None,
                holds_until: None,
            }),
            ..unknown(value)
        }
    }

    /// It really has so many GB.
    fn with(memory: u64) -> Short {
        let line = format!("used 100 1 {} 1 1 4 1 1 1 -", memory * 1_000_000_000 / 1024);
        Short::default().after(&Reading::read(&line).expect("told"), 1)
    }

    const MEMORY: Lacks = Lacks {
        memory: true,
        disk: false,
    };

    #[test]
    fn the_cheapest_that_really_has_more_is_taken() {
        let small = size("small", 8, Some(0.1));
        let sizes = [
            size("huge", 64, Some(0.9)),
            size("large", 32, Some(0.4)),
            size("middle", 16, Some(0.2)),
            size("unknown", 16, None),
            small.clone(),
        ];
        let of = |has: u64, now: Option<&Size>| {
            larger(sizes.iter(), now, &with(has), MEMORY).map(|size| &*size.value)
        };
        assert_eq!(of(8, Some(&small)), Some("middle"));
        // It got more than it was promised, so that the next one may be just as large.
        assert_eq!(of(16, Some(&small)), Some("large"));
        assert_eq!(of(16, None), Some("large"));
        assert_eq!(of(64, Some(&small)), None);
    }

    #[test]
    fn nothing_else_gets_less() {
        let mut old = size("old", 8, Some(0.1));
        old.architecture = Some("aarch64".to_owned());
        let mut fewer = size("fewer", 16, Some(0.1));
        fewer.architecture.clone_from(&old.architecture);
        fewer.processors = Some(2);
        let other = size("other", 16, Some(0.1));
        let of = |size: &Size| larger([size].into_iter(), Some(&old), &with(8), MEMORY).is_some();
        assert!(!of(&fewer) && !of(&other));
        fewer.processors = Some(4);
        assert!(of(&fewer));
        // For the disk, memory has to stay.
        let disk = Lacks {
            memory: false,
            disk: true,
        };
        old.disk_bytes = Some(50);
        for (memory, is_one) in [(4, false), (8, true)] {
            let mut new = size("new", memory, None);
            new.architecture.clone_from(&old.architecture);
            new.disk_bytes = Some(200_000);
            let found = larger([&new].into_iter(), Some(&old), &with(8), disk);
            assert_eq!(found.is_some(), is_one);
        }
    }

    #[test]
    fn only_what_is_known_to_cost_no_more_is_free() {
        let of = |hour| costs(&size("one", 8, hour));
        assert!(is_free(&of(Some(0.1)), &of(Some(0.1))));
        assert!(!is_free(&of(Some(0.1)), &of(Some(0.2))));
        assert!(!is_free(&of(None), &of(None)));
        assert!(!is_free(&of(None), &of(Some(0.0))));
        let mut plan = of(Some(0.1));
        plan.plan_per_hour = 2.0;
        assert!(!is_free(&of(Some(0.1)), &plan));
        let mut disk = of(Some(0.1));
        disk.asleep = Some(0.1);
        assert!(!is_free(&of(Some(0.1)), &disk));
        let mut other = of(Some(0.1));
        other.unit = "EUR".to_owned();
        assert!(!is_free(&of(Some(0.1)), &other));
    }

    #[test]
    fn a_yes_is_for_a_price_and_nothing_dearer() {
        let of = |hour| costs(&size("one", 8, hour));
        for (agreed, new, is_one) in [
            (Some(0.3), Some(0.3), true),
            (Some(0.3), Some(0.2), true),
            (Some(0.3), Some(0.31), false),
            (Some(0.3), None, false),
            (None, None, true),
            (None, Some(0.1), false),
        ] {
            assert_eq!(
                is_covered(&of(agreed), &of(new)),
                is_one,
                "{agreed:?} {new:?}"
            );
        }
    }

    #[test]
    fn costs_are_told_with_the_digits_that_matter() {
        let told = |hour| hourly(&costs(&size("one", 8, hour)));
        assert_eq!(told(Some(0.0)).as_deref(), Some("nothing"));
        assert_eq!(told(Some(0.3)).as_deref(), Some("at most 0.30 USD an hour"));
        assert_eq!(
            told(Some(0.0125)).as_deref(),
            Some("at most 0.0125 USD an hour")
        );
        assert_eq!(told(None), None);
    }
}
