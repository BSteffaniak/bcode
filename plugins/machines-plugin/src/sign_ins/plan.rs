//! Which sign-ins one machine gets, by the rules, before anything is sent.
use super::{
    found::{All, Found},
    rules::{Choice, Rule, Way, choose, gives_nothing, names_machines, settle, settle_shared},
    shared::Shared,
    there,
};
use crate::{
    config::MachinesConfig,
    credentials::Slot,
    held::{Held, Limits},
};
use bcode_machine_models::CLAUDE_CREDIT;
use bcode_machine_models::agent::{FoundSignIn, SignInOffer, SignInState};
use std::collections::{BTreeMap, BTreeSet};

/// One sign-in for one machine.
#[derive(Clone, Debug)]
pub struct Planned {
    pub found: Found,
    pub way: Way,
    /// The broker's credential, for that way.
    pub broker: Option<String>,
}

/// What the user can do so that a machine has a sign-in.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Fix {
    /// Run a command on this computer.
    Here(String),
    /// Sign in on the machine itself, by the name of the sign-in.
    There(String),
    /// Take a copy, though copies of it end each other. Only the user can want that.
    Copy(String),
}

impl Fix {
    /// The command to run on this computer, for a machine of this name.
    pub fn command(&self, machine: &str) -> String {
        match self {
            Self::Here(command) => command.clone(),
            Self::There(name) => there::command(machine, name),
            Self::Copy(name) => format!("bcode machine setup {machine} --sign-in {name}=copy"),
        }
    }
}

/// One that the machine does not get, though the user may expect it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Left {
    pub name: String,
    pub title: String,
    pub why: String,
    pub fix: Option<Fix>,
}

#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub gets: Vec<Planned>,
    pub left: Vec<Left>,
    /// Those that the rules send and that stay here all the same, by their names.
    pub held: BTreeMap<String, Held>,
}

/// The rules with the ways over them that were chosen for one machine, which are a later level: when
/// they give nothing, what an earlier one names gives nothing either.
pub fn rules_for(
    config: &MachinesConfig,
    chosen: &BTreeMap<String, Vec<Way>>,
) -> BTreeMap<String, Rule> {
    let mut rules = config.sign_ins.clone();
    if gives_nothing(chosen) {
        for rule in rules.values_mut() {
            rule.ways = None;
        }
    }
    for (name, ways) in chosen {
        rules.entry(name.clone()).or_default().ways = Some(ways.clone());
    }
    rules
}

/// Whether a machine that uses a Claude subscription may have the broker's API credit beside it.
pub fn has_credit(config: &MachinesConfig, rules: &BTreeMap<String, Rule>) -> bool {
    let broker = config.broker.as_ref();
    let claude = settle(rules, Slot::Claude.kind(), config.signs_in());
    broker.is_some_and(|broker| broker.credential(CLAUDE_CREDIT).is_some())
        && claude.ways().contains(&Way::Relay)
}

/// Settle what a machine gets on which the agents of these `harnesses` work.
///
/// A copy goes only where it is used: to a machine that runs its agent, or by a rule that names it. The
/// one that private machines share goes to all of them, as the user agreed to.
/// What the broker keeps can go to all of them. Credentials that are made for machines are placed by
/// what keeps them.
pub fn plan(
    all: &All,
    config: &MachinesConfig,
    chosen: &BTreeMap<String, Vec<Way>>,
    limits: &Limits,
    harnesses: &BTreeSet<String>,
) -> Plan {
    let mut plan = Plan::default();
    let kind = limits.kind();
    let rules = rules_for(config, chosen);
    for found in &all.sign_ins {
        let told = &found.told;
        if Slot::of(&told.name).is_some() {
            continue;
        }
        // Nobody misses it: it is there when a broker has it and the rules for Claude allow both.
        if told.name == CLAUDE_CREDIT && !has_credit(config, &rules) {
            continue;
        }
        let is_shared = found.shared == Shared::Kept;
        let rule = if is_shared {
            settle_shared(&rules, &told.name, config.signs_in())
        } else {
            settle(&rules, &told.name, config.signs_in())
        };
        let is_for_agent = told.harnesses.iter().any(|one| harnesses.contains(one));
        let is_used = is_for_agent || is_shared || told.harnesses.is_empty() || rule.is_named();
        let broker = (config.broker.as_ref()).and_then(|broker| broker.credential(&told.name));
        let signed_in = found.can_be_copied();
        let mut offers = told.ways.clone();
        // Without somebody signed in here there is nothing to copy. The broker needs nobody.
        offers.retain(|offer| match Way::from(offer.way) {
            Way::Relay => true,
            Way::Token => false,
            Way::Copy => is_used && signed_in,
        });
        // Nobody can say now whether a machine is private, and a rule for all does not do for this one.
        let is_unsure = is_shared && limits.is_unsure() && !names_machines(&rules, &told.name);
        let lets = |way| limits.lets(&told.name, way) && !(is_unsure && way == Way::Copy);
        let mut choice = choose(&rule, &offers, kind, broker.is_some());
        if let Choice::Use(way) = choice
            && !lets(way)
        {
            let held = limits.hold(&told.name, &told.title, way);
            plan.held.insert(told.name.clone(), held);
            offers.retain(|offer| lets(offer.way.into()));
            choice = choose(&rule, &offers, kind, broker.is_some());
        }
        match choice {
            Choice::Use(way) => plan.gets.push(Planned {
                found: found.clone(),
                way,
                broker: broker.filter(|_| way == Way::Relay).map(str::to_owned),
            }),
            // Why it stays here is told with the others that do.
            Choice::Nothing { .. } if plan.held.contains_key(&told.name) => {}
            // Only what the chosen agent needs, or a rule names, is missed.
            Choice::Nothing { why, fix }
                if rule.allows_any() && (is_for_agent || rule.is_named()) =>
            {
                plan.left.push(Left {
                    name: told.name.clone(),
                    title: told.title.clone(),
                    why: match told.state {
                        _ if is_shared && !rule.copies_to(kind) => {
                            "others may get at this machine, so it does not get the one that your \
                             private machines share"
                                .to_owned()
                        }
                        // Whether somebody is signed in on this computer does not matter.
                        _ if is_shared => why,
                        // It can only be used where it was made.
                        _ if told.ways.is_empty() && told.reason.is_some() => {
                            told.reason.clone().unwrap_or(why)
                        }
                        SignInState::SignedOut => "nobody is signed in on this computer".to_owned(),
                        SignInState::Ended => "the sign-in on this computer has ended".to_owned(),
                        SignInState::SignedIn | SignInState::Unknown => why,
                    },
                    fix: fix_of(told, &offers, fix, rule.copies_to(kind)),
                });
            }
            Choice::Nothing { .. } => {}
        }
    }
    plan
}

/// The one thing to do for a sign-in that a machine does not get. `here` is the command that a way
/// needs, and `may_copy` whether this kind of machine gets copies.
fn fix_of(
    told: &FoundSignIn,
    offers: &[SignInOffer],
    here: Option<String>,
    may_copy: bool,
) -> Option<Fix> {
    if told.sign_in_there.is_some() {
        return Some(Fix::There(told.name.clone()));
    }
    if told.state != SignInState::SignedIn {
        return told.sign_in.clone().or(here).map(Fix::Here);
    }
    let ends_others = |offer: &SignInOffer| {
        Way::from(offer.way) == Way::Copy && offer.exclusive && offer.missing.is_none()
    };
    let copy = may_copy && offers.iter().any(ends_others);
    here.map(Fix::Here)
        .or_else(|| copy.then(|| Fix::Copy(told.name.clone())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Settings, sign_ins::rules::chosen_ways};

    #[test]
    fn credit_stands_beside_a_subscription_only_where_both_are_allowed() {
        let has = |settings: &str, uses: &str, chosen: Option<&str>| {
            let settings = format!(
                "{settings}\n[broker]\nurl = \"https://broker.example\"\nowner_device = \"x\"\n{uses}"
            );
            let config = Settings::of(&settings).unplaced(None).expect("settings");
            let chosen = chosen.map(|text| chosen_ways(text).expect("ways"));
            has_credit(&config, &rules_for(&config, &chosen.into_iter().collect()))
        };
        let key = "claude = \"work\"";
        assert!(has("", key, None));
        assert!(has("", key, Some("claude=subscription,api-credit")));
        assert!(!has("", key, Some("claude=subscription")));
        assert!(!has("", key, Some("*=none")));
        assert!(!has("", "codex = \"work\"", None));
        let only = "sign_ins.claude.ways = [\"subscription\"]";
        assert!(!has(only, key, None));
    }
}
