//! What GitHub Codespaces can do. It is the same for every account.
use crate::codespaces::{LONGEST, size_of};
use crate::spending::actions;
use bcode_machine_models::{Ability, MachineAbility, MachineChoice, Offers};

/// The numbers of processors that GitHub has. Which of them there are depends on the repository.
pub const CORES: [u32; 5] = [2, 4, 8, 16, 32];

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
            MachineAbility {
                longest_seconds: Some(LONGEST),
                ..with(
                    "GitHub stops it when it was not used for the chosen hours, at most 4, and 12 \
                     hours after each start in any case; each use from this computer begins its \
                     hours again. It has the dev container of its repository, else GitHub's image \
                     mcr.microsoft.com/devcontainers/universal",
                )
            },
        ),
        (
            Ability::Start,
            with("it stops without use after the hours that it was created with"),
        ),
        (
            Ability::Stop,
            with("its disk is kept, except /tmp; programs that run there end"),
        ),
        (
            Ability::Extend,
            without(
                "the hours without use are set when a codespace is created; each use begins them again",
            ),
        ),
        (Ability::Copy, without("a codespace cannot be copied")),
        (Ability::Check, can.clone()),
        (
            Ability::SignIn,
            with(
                "gives gh the rights `codespace` and, to read what is left of the free amount, `user`",
            ),
        ),
        (
            Ability::SignOut,
            without("the sign-in is that of the gh command, which your other work uses too"),
        ),
        (Ability::Rename, with("31 characters at most")),
        (
            Ability::Recover,
            without("stop the codespace and start it again; its disk is kept"),
        ),
        (
            Ability::Usage,
            without("GitHub counts the hours of the whole account, not of one codespace"),
        ),
        (Ability::Logs, with("how it was made, while it runs")),
        (
            Ability::Kept,
            with(
                "GitHub deletes a codespace that was off for 7 days; `keep_days` allows up to 30, and \
                 an organization may allow fewer",
            ),
        ),
        (
            Ability::Snapshots,
            without("GitHub keeps no copies of codespaces"),
        ),
    ];
    let sizes = CORES.map(|cores| MachineChoice {
        value: size_of(cores),
        label: None,
        about: Some(format!(
            "{cores} processors; an hour takes {cores} free core-hours, or costs ${}.{:02}",
            cores * 9 / 100,
            cores * 9 % 100
        )),
    });
    Offers {
        abilities: abilities
            .map(|(ability, told)| (ability.id().to_owned(), told))
            .into(),
        sizes: sizes.into(),
        places: Vec::new(),
        actions: actions(),
    }
}
