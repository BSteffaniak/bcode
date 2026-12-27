//! What Fly.io Sprites can do. It is the same for every account.
use crate::sprites::{DISK, DISK_IN_USE, DISK_KEPT, MEMORY, PROCESSOR, SIZES, WRITES};
use bcode_machine_models::{
    Ability, MachineAbility, MachineChoice, Offers, Price, Rate, Size, SizeList,
};

/// As the contract counts them.
const GB: u64 = 1_000_000_000;
/// Thousands of requests that write to the disk in an hour of heavy work. It is a guess, since the
/// service has no bound for them.
const MANY_WRITES: f64 = 20.0;

/// Dollars for an hour with every processor and all memory in use, at the list prices of December
/// 2026.
fn hard_work(processors: u32, memory: u32) -> String {
    // In thousandths of a cent, for whole numbers.
    let price = processors * 3850 + memory * 2188;
    let cents = (price + 500) / 1000;
    format!("{}.{:02}", cents / 100, cents % 100)
}

pub fn offers() -> Offers {
    let can = MachineAbility {
        missing: None,
        limit: None,
        longest_seconds: None,
        loses: None,
    };
    let with = |limit: &str| MachineAbility {
        limit: Some(limit.to_owned()),
        ..can.clone()
    };
    let without = |missing: &str| MachineAbility {
        missing: Some(missing.to_owned()),
        ..can.clone()
    };
    let abilities = [
        (
            Ability::Create,
            with(
                "sleeps when nothing uses it and wakes when you do; an agent keeps it awake for the \
                 chosen hours at most",
            ),
        ),
        (Ability::Copy, with("a copy has the size of its source")),
        (Ability::Start, can.clone()),
        (
            Ability::Stop,
            with(
                "it sleeps at once and wakes when used; its disk is kept, and its running programs \
                 where Fly.io can save their memory, else it says that they ended",
            ),
        ),
        (
            Ability::Extend,
            with("from now on, agents can keep the sprite awake for so long; this wakes it"),
        ),
        (Ability::Check, can.clone()),
        (Ability::SignIn, can.clone()),
        (
            Ability::SignOut,
            MachineAbility {
                loses: Some(
                    "this computer's sign-in; the machines stay, but nothing here reaches them \
                     until you sign in again"
                        .to_owned(),
                ),
                ..can.clone()
            },
        ),
        (
            Ability::Usage,
            with(
                "the money is estimated from the list prices, before credits; what was used in the \
                 last minutes is missing",
            ),
        ),
        (
            Ability::Rename,
            without("a sprite's name is set when it is created"),
        ),
        (
            Ability::Recover,
            without(
                "a sprite that failed cannot be repaired from here; Fly.io's dashboard may help",
            ),
        ),
        (
            Ability::Logs,
            without("read the logs on the machine with `bcode machine run`"),
        ),
        (
            Ability::Kept,
            without("a sprite is kept until you delete it"),
        ),
        (
            Ability::Snapshots,
            without("a snapshot would go with its sprite; use `create --copy-of`"),
        ),
    ];
    let sizes = SIZES.map(|(value, processors, memory)| MachineChoice {
        value: value.to_owned(),
        label: None,
        about: Some(format!(
            "{processors} processors, {memory} GB, up to ${} an hour while it is awake, plus the disk",
            hard_work(processors, memory)
        )),
    });
    Offers {
        abilities: abilities
            .map(|(ability, told)| (ability.id().to_owned(), told))
            .into(),
        sizes: sizes.into(),
        places: Vec::new(),
        actions: Vec::new(),
    }
}

/// What the sizes have and cost. The architecture is not told, as the service does not say it.
pub fn sizes() -> SizeList {
    let rates = |rates: &[(&str, f64)]| {
        let rates = rates.iter().map(|(what, amount)| Rate {
            what: (*what).to_owned(),
            amount: *amount,
        });
        rates.collect::<Vec<_>>()
    };
    let sizes = SIZES.map(|(value, processors, memory)| Size {
        value: value.to_owned(),
        processors: Some(processors),
        memory_bytes: Some(u64::from(memory) * GB),
        disk_bytes: Some(DISK * GB),
        system: Some("linux".to_owned()),
        architecture: None,
        price: Some(Price {
            unit: "USD".to_owned(),
            awake: rates(&[
                ("processor", PROCESSOR),
                ("memory", MEMORY),
                ("disk", DISK_IN_USE + DISK_KEPT),
            ]),
            asleep: Some(rates(&[("disk", DISK_KEPT)])),
            plan_per_hour: None,
            not_included: Some("writing to the disk".to_owned()),
            at_most: Some(most(processors, memory)),
            step_seconds: None,
            least_seconds: None,
            holds_until: None,
        }),
        may_end_early: None,
    });
    SizeList {
        sizes: sizes.into(),
        // `awake.sh` keeps none awake past its end.
        ends: Some("sleeps".to_owned()),
        project: None,
        only_for: None,
    }
}

/// Dollars for an hour with everything in use, a full disk and heavy writing.
fn most(processors: u32, memory: u32) -> f64 {
    #[allow(clippy::cast_precision_loss)] // It is a hundred.
    let disk = DISK as f64;
    let parts = [
        f64::from(processors) * PROCESSOR,
        f64::from(memory) * MEMORY,
        disk * (DISK_IN_USE + DISK_KEPT),
        MANY_WRITES * WRITES,
    ];
    parts.iter().sum()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_most_that_an_hour_costs_has_the_disk_and_heavy_writing() {
        let told = super::sizes().sizes.into_iter().map(|size| {
            let price = size.price.expect("price");
            format!("{} {:.3}", size.value, price.at_most.expect("the most"))
        });
        assert_eq!(
            told.collect::<Vec<_>>(),
            ["default 0.500", "small 0.336", "large 0.829"]
        );
    }

    #[test]
    fn prices_are_rounded_to_cents() {
        assert_eq!(super::hard_work(2, 4), "0.16");
        assert_eq!(super::hard_work(4, 8), "0.33");
        assert_eq!(super::hard_work(8, 16), "0.66");
    }
}
