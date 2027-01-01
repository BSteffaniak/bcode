//! What a provider can do, as its description and its declarations tell together.

use crate::{MachineAbility, MachineProviderInfo, Offers};

/// Something that a provider may be able to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Ability {
    /// Create machines.
    Create,
    /// Turn a stopped machine on.
    Start,
    /// Turn a machine off and keep its disk.
    Stop,
    /// Set when a machine stops by itself.
    Extend,
    /// Create a machine with the disk of another one.
    Copy,
    /// Ask the service whether everything works.
    Check,
    /// Sign in.
    SignIn,
    /// End the sign-in.
    SignOut,
    /// Rename a machine.
    Rename,
    /// Bring back a machine that does not answer.
    Recover,
    /// Tell what a machine used up.
    Usage,
    /// Tell what the service wrote down about a machine.
    Logs,
    /// Tell until when the disks of stopped machines are kept.
    Kept,
    /// Keep copies of disks apart from their machines.
    Snapshots,
    /// Keep a list of the user's computers, which they add to and take from.
    Add,
    /// Give a command a terminal, for a shell and for programs with a screen.
    Terminal,
    /// Probe Linux command storage and the layer arrival lock before handing off work.
    SetupDiskProbe,
}

impl Ability {
    /// Every one, in the order in which a user meets them.
    pub const ALL: [Self; 17] = [
        Self::SignIn,
        Self::SignOut,
        Self::Check,
        Self::Create,
        Self::Add,
        Self::Terminal,
        Self::SetupDiskProbe,
        Self::Copy,
        Self::Rename,
        Self::Extend,
        Self::Stop,
        Self::Start,
        Self::Recover,
        Self::Kept,
        Self::Snapshots,
        Self::Usage,
        Self::Logs,
    ];

    /// Whether it only tells something, so that nothing can be lost by it.
    #[must_use]
    pub const fn only_tells(self) -> bool {
        matches!(
            self,
            Self::Check | Self::Usage | Self::Logs | Self::Kept | Self::SetupDiskProbe
        )
    }

    /// Its name in [`Offers::abilities`].
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Extend => "extend",
            Self::Copy => "copy",
            Self::Check => "check",
            Self::SignIn => "sign-in",
            Self::SignOut => "sign-out",
            Self::Rename => "rename",
            Self::Recover => "recover",
            Self::Usage => "usage",
            Self::Logs => "logs",
            Self::Kept => "kept",
            Self::Snapshots => "snapshots",
            Self::Add => "add",
            Self::Terminal => "terminal",
            Self::SetupDiskProbe => "setup-disk-probe",
        }
    }

    /// What it is, to follow "can" or "cannot".
    #[must_use]
    pub const fn does(self) -> &'static str {
        match self {
            Self::Create => "create machines",
            Self::Start => "start machines",
            Self::Stop => "stop machines",
            Self::Extend => "change how long machines stay on",
            Self::Copy => "copy machines",
            Self::Check => "check the connection to the service",
            Self::SignIn => "sign in",
            Self::SignOut => "sign out",
            Self::Rename => "rename machines",
            Self::Recover => "bring back machines that do not answer",
            Self::Usage => "tell what a machine used up",
            Self::Logs => "show what the service wrote down about a machine",
            Self::Kept => "tell how long stopped machines are kept",
            Self::Snapshots => "keep snapshots",
            Self::Add => "add computers and take them off the list",
            Self::Terminal => "open Bcode or a shell on machines",
            Self::SetupDiskProbe => "check disk space before handing off work",
        }
    }
}

/// What a provider tells about itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offered<'a> {
    /// Its description.
    pub info: &'a MachineProviderInfo,
    /// Its declarations. Without any for a plugin that serves only `machine-provider`.
    pub offers: &'a Offers,
}

impl<'a> Offered<'a> {
    /// Why something cannot be done, in a sentence for the user. Absent when it can.
    #[must_use]
    pub fn missing(self, ability: Ability) -> Option<String> {
        if let Some(told) = self.told(ability) {
            return told.missing.clone();
        }
        let info = self.info;
        let own = "these are your own computers, which are neither made nor turned off";
        let reason = match ability {
            Ability::Create | Ability::Start | Ability::Stop | Ability::Extend if info.existing => {
                own
            }
            Ability::Copy if info.existing => own,
            Ability::Start | Ability::Stop if info.disposable => {
                "a machine keeps nothing once it is off"
            }
            Ability::Add if !info.existing => "it makes its own machines",
            Ability::Copy if info.no_copies => "it does not copy machines",
            // The last two came later: plugins of before can do them without a word about it.
            Ability::Create
            | Ability::Start
            | Ability::Stop
            | Ability::Extend
            | Ability::Copy
            | Ability::Add
            | Ability::Terminal => {
                return None;
            }
            _ => return Some(format!("its plugin does not offer to {}", ability.does())),
        };
        Some(reason.to_owned())
    }

    /// Whether something can be done.
    #[must_use]
    pub fn can(self, ability: Ability) -> bool {
        self.missing(ability).is_none()
    }

    /// What was declared about something, with its limits.
    #[must_use]
    pub fn told(self, ability: Ability) -> Option<&'a MachineAbility> {
        self.offers.abilities.get(ability.id())
    }

    /// Fails when something cannot be done, or not for so long.
    ///
    /// # Errors
    ///
    /// * The reason, when the provider cannot do it.
    /// * The limit, when `seconds` is more than the provider can set.
    pub fn check(self, ability: Ability, seconds: Option<u64>) -> Result<(), String> {
        if let Some(reason) = self.missing(ability) {
            return Err(reason);
        }
        let told = self.told(ability);
        let longest = told.and_then(|told| told.longest_seconds);
        match (seconds, longest) {
            (Some(wanted), Some(longest)) if wanted > longest => {
                let hours = longest / 3600;
                Err(told.and_then(|told| told.limit.clone()).map_or_else(
                    || format!("a machine lasts at most {hours} hours"),
                    |limit| format!("{limit} (at most {hours} hours)"),
                ))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told_of(abilities: &[(&str, MachineAbility)]) -> (MachineProviderInfo, Offers) {
        let abilities = abilities.iter().cloned();
        (
            MachineProviderInfo {
                provider_id: "one".to_owned(),
                display_name: "One".to_owned(),
                problem: None,
                not_set_up: false,
                existing: false,
                no_copies: false,
                disposable: false,
            },
            Offers {
                abilities: abilities.map(|(id, told)| (id.to_owned(), told)).collect(),
                sizes: Vec::new(),
                places: Vec::new(),
                actions: Vec::new(),
            },
        )
    }

    fn told() -> MachineAbility {
        MachineAbility {
            missing: None,
            limit: None,
            longest_seconds: None,
            loses: None,
        }
    }

    #[test]
    fn a_plugin_of_the_first_contract_can_do_what_its_flags_say() {
        let (mut info, offers) = told_of(&[]);
        let can = |info: &MachineProviderInfo| {
            let one = Offered {
                info,
                offers: &offers,
            };
            let all = Ability::ALL.into_iter();
            all.filter(|ability| one.can(*ability)).collect::<Vec<_>>()
        };
        let first = [
            Ability::Create,
            Ability::Terminal,
            Ability::Copy,
            Ability::Extend,
            Ability::Stop,
            Ability::Start,
        ];
        assert_eq!(can(&info), first);
        info.disposable = true;
        info.no_copies = true;
        assert_eq!(
            can(&info),
            [Ability::Create, Ability::Terminal, Ability::Extend]
        );
        info.existing = true;
        assert_eq!(can(&info), [Ability::Add, Ability::Terminal]);
    }

    #[test]
    fn what_is_declared_counts_with_its_reasons_and_limits() {
        let short = MachineAbility {
            limit: Some("a machine lasts a working day".to_owned()),
            longest_seconds: Some(6 * 3600),
            ..told()
        };
        let never = MachineAbility {
            missing: Some("the time is fixed".to_owned()),
            ..told()
        };
        let (info, offers) = told_of(&[
            ("create", short),
            ("extend", never),
            ("recover", told()),
            ("teleport", told()),
        ]);
        let one = Offered {
            info: &info,
            offers: &offers,
        };
        assert_eq!(one.check(Ability::Create, Some(6 * 3600)), Ok(()));
        let error = one.check(Ability::Create, Some(6 * 3600 + 1));
        let limit = "a machine lasts a working day (at most 6 hours)";
        assert_eq!(error, Err(limit.to_owned()));
        let error = one.check(Ability::Extend, None);
        assert_eq!(error, Err("the time is fixed".to_owned()));
        assert!(one.can(Ability::Recover) && !one.can(Ability::Logs));
    }
}
