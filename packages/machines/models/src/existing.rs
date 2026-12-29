//! What is alike for every provider of computers that the user already has.
use crate::{Ability, MachineAbility, Offers};

/// Why nobody turns such a computer on or off, or ends it at a time.
pub const OWN_COMPUTER: &str = "it is not Bcode's computer, which neither turns it on nor off";

/// What cannot be done with any of them.
const NEVER: [(Ability, &str); 10] = [
    (Ability::Start, OWN_COMPUTER),
    (Ability::Stop, OWN_COMPUTER),
    (Ability::Recover, OWN_COMPUTER),
    (
        Ability::Extend,
        "such a computer stays on for as long as its owner lets it",
    ),
    (Ability::Copy, "computers that exist already are not copied"),
    (
        Ability::Create,
        "these are computers that exist already, and Bcode makes none",
    ),
    (Ability::Usage, "nobody counts what these computers use"),
    (
        Ability::Logs,
        "no service writes about it; read its own logs with `bcode machine run`",
    ),
    (Ability::Kept, "nobody deletes these computers"),
    (
        Ability::Snapshots,
        "only its owner can make copies of such a computer",
    ),
];

/// The declarations of a provider whose computers exist already. `told` has what this one can do, and
/// its own reasons where it cannot, which go before the usual ones.
#[must_use]
pub fn existing_offers(told: &[(Ability, Option<&str>)]) -> Offers {
    let usual = NEVER.map(|(ability, why)| (ability, Some(why)));
    let abilities = usual.iter().chain(told).map(|(ability, missing)| {
        let told = MachineAbility {
            missing: missing.map(str::to_owned),
            limit: None,
            longest_seconds: None,
            loses: None,
        };
        (ability.id().to_owned(), told)
    });
    Offers {
        abilities: abilities.collect(),
        sizes: Vec::new(),
        places: Vec::new(),
        actions: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_provider_says_itself_goes_before_the_usual() {
        let offers = existing_offers(&[
            (Ability::Rename, None),
            (Ability::Create, Some("add them instead")),
        ]);
        let missing = |ability: Ability| offers.abilities[ability.id()].missing.as_deref();
        assert_eq!(missing(Ability::Rename), None);
        assert_eq!(missing(Ability::Create), Some("add them instead"));
        assert_eq!(missing(Ability::Stop), Some(OWN_COMPUTER));
    }
}
