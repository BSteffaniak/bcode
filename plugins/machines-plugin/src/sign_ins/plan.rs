//! Which sign-ins one machine gets, by the rules, before anything is sent.
use super::{
    found::{All, Found},
    rules::{Choice, Rule, Way, choose, settle},
};
use crate::{config::MachinesConfig, credentials::Slot};
use bcode_machine_models::{KindOfMachines, agent::SignInState};
use std::collections::{BTreeMap, BTreeSet};

/// One sign-in for one machine.
#[derive(Clone, Debug)]
pub struct Planned {
    pub found: Found,
    pub way: Way,
    /// The broker's credential, for that way.
    pub broker: Option<String>,
}

/// One that the machine does not get, though the user may expect it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Left {
    pub name: String,
    pub title: String,
    pub why: String,
    /// A command on this computer.
    pub fix: Option<String>,
    /// A command on the machine.
    pub there: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub gets: Vec<Planned>,
    pub left: Vec<Left>,
}

/// The rules with the ways over them that were chosen for one machine.
pub fn rules_for(
    config: &MachinesConfig,
    chosen: &BTreeMap<String, Vec<Way>>,
) -> BTreeMap<String, Rule> {
    let mut rules = config.sign_ins.clone();
    for (name, ways) in chosen {
        rules.entry(name.clone()).or_default().ways = Some(ways.clone());
    }
    rules
}

/// Settle what a machine gets on which the agents of these `harnesses` work.
///
/// A copy goes only where it is used: to a machine that runs its agent, or by a rule that names it.
/// What the broker keeps can go to all of them. Credentials that are made for machines are placed by
/// what keeps them.
pub fn plan(
    all: &All,
    config: &MachinesConfig,
    chosen: &BTreeMap<String, Vec<Way>>,
    kind: &KindOfMachines,
    harnesses: &BTreeSet<String>,
) -> Plan {
    let mut plan = Plan::default();
    let rules = rules_for(config, chosen);
    for found in &all.sign_ins {
        let told = &found.told;
        if Slot::of(&told.name).is_some() {
            continue;
        }
        let rule = settle(&rules, &told.name, config.inherits());
        let is_for_agent = told.harnesses.iter().any(|one| harnesses.contains(one));
        let is_used = is_for_agent || told.harnesses.is_empty() || rule.is_named();
        let broker = (config.broker.as_ref()).and_then(|broker| broker.credential(&told.name));
        let signed_in = told.state == SignInState::SignedIn;
        let mut offers = told.ways.clone();
        // Without somebody signed in here there is nothing to copy. The broker needs nobody.
        offers.retain(|offer| match Way::from(offer.way) {
            Way::Relay => true,
            Way::Token => false,
            Way::Copy => is_used && signed_in,
        });
        match choose(&rule, &offers, kind, broker.is_some()) {
            Choice::Use(way) => plan.gets.push(Planned {
                found: found.clone(),
                way,
                broker: broker.filter(|_| way == Way::Relay).map(str::to_owned),
            }),
            // Only what the chosen agent needs, or a rule names, is missed.
            Choice::Nothing { why, fix }
                if rule.allows_any() && (is_for_agent || rule.is_named()) =>
            {
                plan.left.push(Left {
                    name: told.name.clone(),
                    title: told.title.clone(),
                    why: match told.state {
                        // It can only be used where it was made.
                        _ if told.ways.is_empty() && told.reason.is_some() => {
                            told.reason.clone().unwrap_or(why)
                        }
                        SignInState::SignedOut => "nobody is signed in on this computer".to_owned(),
                        SignInState::Ended => "the sign-in on this computer has ended".to_owned(),
                        SignInState::SignedIn | SignInState::Unknown => why,
                    },
                    fix: if signed_in || told.sign_in_there.is_some() {
                        fix
                    } else {
                        told.sign_in.clone().or(fix)
                    },
                    there: told.sign_in_there.clone(),
                });
            }
            Choice::Nothing { .. } => {}
        }
    }
    plan
}
