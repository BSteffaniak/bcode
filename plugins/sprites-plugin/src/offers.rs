//! What Fly.io Sprites can do. It is the same for every account.
use crate::sprites::SIZES;
use bcode_machine_models::{Ability, MachineAbility, MachineChoice, Offers};

/// Dollars for an hour with every processor and all memory in use, at the list prices of December
/// 2026.
fn hard_work(processors: u64, memory: u64) -> String {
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
                "it has no end: for the given hours, an agent that works keeps it awake; else it \
                 sleeps, with its work kept and only its disk to pay, until you use it",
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

#[cfg(test)]
mod tests {
    #[test]
    fn prices_are_rounded_to_cents() {
        assert_eq!(super::hard_work(2, 4), "0.16");
        assert_eq!(super::hard_work(4, 8), "0.33");
        assert_eq!(super::hard_work(8, 16), "0.66");
    }
}
