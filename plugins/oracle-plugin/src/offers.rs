//! What Oracle Cloud can do, as far as it is known without asking.
use crate::{
    oracle::{Oracle, SIZES, Sized},
    placing::{NOT_INCLUDED, list_price},
    settings::Settings,
};
use bcode_machine_models::{Ability, MachineAbility, MachineChoice, Offers, ReclaimRule};

/// What its documentation says of free machines that do too little.
const RECLAIM: &str = "Oracle may take back a free machine that did nearly nothing for 7 days: less \
     than 20% of processors, network and memory";
const WEEK: u64 = 7 * 86_400;

pub fn reclaim() -> ReclaimRule {
    ReclaimRule {
        rule: RECLAIM.to_owned(),
        after_seconds: Some(WEEK),
    }
}

fn about(size: &Sized, settings: &Settings) -> String {
    let (processors, memory) = (size.processors, size.memory);
    let has = format!("{processors} ARM processors, {memory} GB");
    let has = has.replace("1 ARM processors", "1 ARM processor");
    if !settings.paid {
        return format!("{has}, free");
    }
    let (machine, disk) = list_price(size, settings);
    let price = format!("{:.3} USD an hour", machine + disk);
    if size.is_paid {
        format!("{has}, up to {price}")
    } else {
        format!("{has}, free while the account has room for it, otherwise {price}")
    }
}

impl Oracle {
    pub fn offers(&self) -> Offers {
        // Settings that cannot be read are told by `describe`, and allow nothing.
        let settings = self.settings().unwrap_or_default();
        let can = MachineAbility {
            missing: None,
            limit: None,
            longest_seconds: None,
            loses: None,
        };
        let not = |missing: &str| MachineAbility {
            missing: Some(missing.to_owned()),
            ..can.clone()
        };
        let with = |limit: String| MachineAbility {
            limit: Some(limit),
            ..can.clone()
        };
        let money = if settings.paid {
            format!("it may cost money, and so may {NOT_INCLUDED}")
        } else {
            format!(
                "only what is always free is made, and {NOT_INCLUDED} would cost money. Oracle's bill \
                 is up to two days late: the hours of machines that were deleted in that time are not \
                 counted, and may cost money. For one with 2 processors and 12 GB that ran for two \
                 whole days that is about 1.82 USD, and more for more or larger ones"
            )
        };
        let create = format!("{money}. It runs until you stop it. {RECLAIM}");
        let abilities = [
            (Ability::Create, with(create)),
            (
                Ability::Start,
                with("it runs until you stop it, and is only started while that is free, or when you agree".into()),
            ),
            (
                Ability::Stop,
                with("its disk is kept, and counts as before".into()),
            ),
            (
                Ability::Extend,
                not("Oracle Cloud has no time limit; a machine runs until you stop it"),
            ),
            (
                Ability::Copy,
                not("a copy of a disk needs more room than is always free"),
            ),
            (Ability::Check, can.clone()),
            (
                Ability::SignIn,
                with("in the browser of this computer, unless `oci` is signed in already".into()),
            ),
            (
                Ability::SignOut,
                not(
                    "the sign-in is that of the `oci` command; delete its profile in ~/.oci/config",
                ),
            ),
            (Ability::Rename, can.clone()),
            (
                Ability::Recover,
                MachineAbility {
                    loses: Some(
                        "programs that run there, and what they did not write to the disk yet"
                            .to_owned(),
                    ),
                    ..can.clone()
                },
            ),
            (
                Ability::Usage,
                not("Oracle Cloud only tells days later what a machine used"),
            ),
            (Ability::Logs, not("Oracle Cloud keeps no log of a machine")),
            (
                Ability::Kept,
                not("the disk of a stopped machine is kept until you delete it"),
            ),
            (
                Ability::Snapshots,
                not("copies of disks are not offered here, as few of them are free"),
            ),
        ];
        let sizes = SIZES.iter().filter(|size| settings.paid || !size.is_paid);
        let sizes = sizes.map(|size| MachineChoice {
            value: size.name.to_owned(),
            label: None,
            about: Some(about(size, &settings)),
        });
        Offers {
            abilities: abilities
                .into_iter()
                .map(|(ability, told)| (ability.id().to_owned(), told))
                .collect(),
            sizes: sizes.collect(),
            places: Vec::new(),
            actions: Vec::new(),
        }
    }
}
