//! Which sign-in goes to which kind of machine, and in which way.
use bcode_machine_models::{
    KindOfMachines,
    agent::{SignInOffer, SignInWay},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The entry that is for every sign-in.
pub const ALL: &str = "*";

/// How a machine uses a sign-in.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Way {
    /// Through the broker.
    #[serde(alias = "api-credit")]
    Relay,
    /// With a credential made for machines.
    #[serde(alias = "subscription")]
    Token,
    /// With a copy of the one here.
    Copy,
}

impl Way {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Relay => "relay",
            Self::Token => "token",
            Self::Copy => "copy",
        }
    }
}

/// What the first two are called where a subscription and API credit are meant, as with Claude.
const SUBSCRIPTION: &str = "subscription";
const API_CREDIT: &str = "api-credit";

impl From<SignInWay> for Way {
    fn from(way: SignInWay) -> Self {
        match way {
            SignInWay::Relay => Self::Relay,
            SignInWay::Token => Self::Token,
            SignInWay::Copy => Self::Copy,
        }
    }
}

/// A trait of machines, as their provider declares it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Trait {
    Private,
    Shared,
    Kept,
    Temporary,
}

impl Trait {
    const fn is_of(self, kind: &KindOfMachines) -> bool {
        match self {
            Self::Private => kind.private,
            Self::Shared => !kind.private,
            Self::Kept => kind.kept,
            Self::Temporary => !kind.kept,
        }
    }
}

/// The user's rule for one sign-in, or for all.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Rule {
    /// The allowed ways. The first that works without the user is used.
    pub ways: Option<Vec<Way>>,
    /// Machines that may get a copy: those with any of these traits.
    pub copy_to: Option<Vec<Trait>>,
}

/// Whether the ways that were chosen for one machine give it no sign-in, but for those that they name.
pub fn gives_nothing(chosen: &BTreeMap<String, Vec<Way>>) -> bool {
    chosen.get(ALL).is_some_and(Vec::is_empty)
}

/// The ways that one machine may use a sign-in in, by its name.
pub type ChosenWays = (String, Vec<Way>);

/// The way that somebody means with a word.
fn way(word: &str) -> Option<Way> {
    match word {
        SUBSCRIPTION => Some(Way::Token),
        API_CREDIT => Some(Way::Relay),
        _ => ([Way::Relay, Way::Token, Way::Copy].into_iter()).find(|way| way.name() == word),
    }
}

/// Read `NAME=WAY`, where several ways are separated by commas.
///
/// # Errors
/// When it is not that.
pub fn chosen_ways(text: &str) -> Result<ChosenWays, String> {
    let (name, ways) = text
        .split_once('=')
        .ok_or("say NAME=WAY, as in `codex=copy`")?;
    if ways == "none" {
        return Ok((name.to_owned(), Vec::new()));
    }
    let ways = ways.split(',').map(|word| {
        way(word).ok_or_else(|| {
            format!("{word} is none of subscription, api-credit, relay, token, copy and none")
        })
    });
    Ok((name.to_owned(), ways.collect::<Result<_, _>>()?))
}

/// The rule that holds for one sign-in.
#[derive(Debug, Eq, PartialEq)]
pub struct Settled {
    ways: Vec<Way>,
    copy_to: Vec<Trait>,
    /// Whether the user chose the ways for this sign-in, and not for all.
    is_named: bool,
}

impl Settled {
    /// Whether the user chose the ways for this sign-in.
    pub const fn is_named(&self) -> bool {
        self.is_named
    }

    pub const fn allows_any(&self) -> bool {
        !self.ways.is_empty()
    }

    /// The allowed ways, the preferred one first.
    pub fn ways(&self) -> &[Way] {
        &self.ways
    }

    /// Whether this kind of machine may get a copy.
    pub fn copies_to(&self, kind: &KindOfMachines) -> bool {
        self.copy_to.iter().any(|one| one.is_of(kind))
    }
}

/// Settle the rule for a sign-in: its own over the one for all, over the default. A machine that
/// does not sign in as usual has no default.
pub fn settle(rules: &BTreeMap<String, Rule>, name: &str, as_usual: bool) -> Settled {
    let own = rules.get(name);
    let all = rules.get(ALL);
    let usual = if as_usual {
        vec![Way::Relay, Way::Token, Way::Copy]
    } else {
        Vec::new()
    };
    let own_ways = own.and_then(|rule| rule.ways.clone());
    Settled {
        is_named: own_ways.is_some(),
        ways: own_ways
            .or_else(|| all.and_then(|rule| rule.ways.clone()))
            .unwrap_or(usual),
        copy_to: own
            .and_then(|rule| rule.copy_to.clone())
            .or_else(|| all.and_then(|rule| rule.copy_to.clone()))
            .unwrap_or_else(|| vec![Trait::Private]),
    }
}

/// The rule for a sign-in that was made on a machine and that the user's private machines share. That is
/// what the user agreed to, so that only a rule of its own lets other machines have it.
pub fn settle_shared(rules: &BTreeMap<String, Rule>, name: &str, as_usual: bool) -> Settled {
    let mut settled = settle(rules, name, as_usual);
    if !names_machines(rules, name) {
        settled.copy_to = vec![Trait::Private];
    }
    settled
}

/// Whether the user chose for this sign-in alone which machines get a copy.
pub fn names_machines(rules: &BTreeMap<String, Rule>, name: &str) -> bool {
    rules.get(name).is_some_and(|rule| rule.copy_to.is_some())
}

/// What a machine gets of one sign-in.
#[derive(Debug, Eq, PartialEq)]
pub enum Choice {
    Use(Way),
    /// Why it gets nothing, with the command that changes that, if there is one.
    Nothing {
        why: String,
        fix: Option<String>,
    },
}

/// Choose the first allowed way that works without the user. `has_broker` tells whether the user's
/// broker has a credential for this sign-in.
pub fn choose(
    rule: &Settled,
    offers: &[SignInOffer],
    kind: &KindOfMachines,
    has_broker: bool,
) -> Choice {
    if rule.ways.is_empty() {
        return Choice::Nothing {
            why: "your settings give it to no machine".to_owned(),
            fix: None,
        };
    }
    let mut fix = None;
    let mut reasons = Vec::new();
    for way in &rule.ways {
        let offer = offers.iter().find(|offer| Way::from(offer.way) == *way);
        let Some(offer) = offer else {
            continue;
        };
        let obstacle = if *way == Way::Relay && !has_broker {
            Some("no broker has it".to_owned())
        } else if let Some(missing) = &offer.missing {
            fix = fix.or_else(|| offer.fix.clone());
            Some(missing.clone())
        } else if *way == Way::Copy && !rule.copies_to(kind) {
            Some("this kind of machine gets no copies".to_owned())
        } else if *way == Way::Copy && offer.exclusive && !rule.is_named {
            Some("copies of it end each other".to_owned())
        } else {
            None
        };
        match obstacle {
            None => return Choice::Use(*way),
            Some(obstacle) => reasons.push(format!("{}: {obstacle}", way.name())),
        }
    }
    let why = if reasons.is_empty() {
        "no way that your settings allow exists for it".to_owned()
    } else {
        reasons.join("; ")
    };
    Choice::Nothing { why, fix }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIVATE: KindOfMachines = KindOfMachines {
        private: true,
        kept: true,
        against_credentials: None,
    };
    const RUNNER: KindOfMachines = KindOfMachines {
        private: false,
        kept: false,
        against_credentials: None,
    };

    fn offer(way: SignInWay) -> SignInOffer {
        SignInOffer {
            way,
            risk: None,
            exclusive: false,
            missing: None,
            fix: None,
            credential: None,
        }
    }

    fn rules(text: &str) -> BTreeMap<String, Rule> {
        toml::from_str(text).expect("rules")
    }

    fn all() -> Vec<SignInOffer> {
        [SignInWay::Relay, SignInWay::Token, SignInWay::Copy]
            .map(offer)
            .into()
    }

    #[test]
    fn the_safest_way_that_is_ready_comes_first() {
        let usual = settle(&BTreeMap::new(), "a", true);
        let mut offers = all();
        assert_eq!(
            choose(&usual, &offers, &PRIVATE, true),
            Choice::Use(Way::Relay)
        );
        assert_eq!(
            choose(&usual, &offers, &PRIVATE, false),
            Choice::Use(Way::Token)
        );
        offers[1].missing = Some("none was made".to_owned());
        offers[1].fix = Some("make one".to_owned());
        assert_eq!(
            choose(&usual, &offers, &PRIVATE, false),
            Choice::Use(Way::Copy)
        );
        // What would help is told where no other way is left.
        let Choice::Nothing { why, fix } = choose(&usual, &offers, &RUNNER, false) else {
            panic!("a shared machine got a copy");
        };
        assert!(why.contains("none was made"), "{why}");
        assert_eq!(fix.as_deref(), Some("make one"));
    }

    #[test]
    fn copies_go_to_private_machines_unless_a_rule_says_more() {
        let copy = [offer(SignInWay::Copy)];
        let usual = settle(&BTreeMap::new(), "a", true);
        assert!(matches!(
            choose(&usual, &copy, &RUNNER, false),
            Choice::Nothing { .. }
        ));
        let more = rules("a.copy_to = ['private', 'shared']");
        assert_eq!(
            choose(&settle(&more, "a", true), &copy, &RUNNER, false),
            Choice::Use(Way::Copy)
        );
        // It is for that one alone.
        assert!(matches!(
            choose(&settle(&more, "b", true), &copy, &RUNNER, false),
            Choice::Nothing { .. }
        ));
    }

    #[test]
    fn copies_that_end_each_other_need_a_rule_that_names_the_sign_in() {
        let mut copy = offer(SignInWay::Copy);
        copy.exclusive = true;
        let copy = [copy];
        for text in ["", "'*'.ways = ['copy']"] {
            let rule = settle(&rules(text), "a", true);
            assert!(
                matches!(choose(&rule, &copy, &PRIVATE, true), Choice::Nothing { .. }),
                "{text}"
            );
        }
        let rule = settle(&rules("a.ways = ['copy']"), "a", true);
        assert_eq!(choose(&rule, &copy, &PRIVATE, true), Choice::Use(Way::Copy));
    }

    #[test]
    fn a_named_rule_goes_over_the_one_for_all() {
        let both = rules("'*'.ways = []\na.ways = ['token']");
        assert_eq!(
            choose(&settle(&both, "a", true), &all(), &PRIVATE, true),
            Choice::Use(Way::Token)
        );
        let other = choose(&settle(&both, "b", true), &all(), &PRIVATE, true);
        assert!(matches!(other, Choice::Nothing { .. }));
    }

    #[test]
    fn a_machine_that_inherits_nothing_gets_only_what_is_named() {
        let none = settle(&BTreeMap::new(), "a", false);
        assert!(matches!(
            choose(&none, &all(), &PRIVATE, true),
            Choice::Nothing { .. }
        ));
        let named = settle(&rules("a.ways = ['relay']"), "a", false);
        assert_eq!(
            choose(&named, &all(), &PRIVATE, true),
            Choice::Use(Way::Relay)
        );
    }

    #[test]
    fn a_subscription_and_api_credit_can_be_said_so() {
        let both = ("claude".to_owned(), vec![Way::Token, Way::Relay]);
        for text in ["claude=subscription,api-credit", "claude=token,relay"] {
            assert_eq!(chosen_ways(text), Ok(both.clone()));
        }
        let said = rules("claude.ways = ['subscription', 'api-credit']");
        assert_eq!(said, rules("claude.ways = ['token', 'relay']"));
        assert!(chosen_ways("claude=credit").is_err());
    }

    #[test]
    fn a_word_that_is_no_way_is_refused() {
        assert!(toml::from_str::<BTreeMap<String, Rule>>("a.ways = ['steal']").is_err());
        assert!(toml::from_str::<BTreeMap<String, Rule>>("a.way = ['copy']").is_err());
    }
}
