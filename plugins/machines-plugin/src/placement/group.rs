//! How a group ranks its members, which may be groups themselves. The list of each stays together.
use super::{
    config::{GroupConfig, Way},
    decide::{Candidate, Facts},
    limits::{Commitment, number},
};
use std::{cmp::Ordering, collections::BTreeMap};

/// The targets that are left, and what is known to rank them.
pub struct Ranking<'f> {
    facts: &'f Facts<'f>,
    /// Those that no group has taken yet, by name.
    left: BTreeMap<String, Candidate>,
}

/// One member of a group with what is left of it, never empty.
struct Member<'c> {
    /// Its place in the group.
    at: usize,
    name: &'c str,
    ranked: Vec<Candidate>,
    /// Why the first is the first in it.
    why: Option<String>,
}

impl Member<'_> {
    fn first(&self) -> &Candidate {
        &self.ranked[0]
    }
}

impl<'f> Ranking<'f> {
    pub fn new(facts: &'f Facts<'f>, candidates: Vec<Candidate>) -> Self {
        let left = candidates.into_iter();
        Self {
            facts,
            left: left.map(|one| (one.target.name.clone(), one)).collect(),
        }
    }

    /// The list of a target or group, and why its first is that, unless it is only as written.
    pub fn of(mut self, name: &str) -> (Vec<Candidate>, Option<String>) {
        self.rank(name)
    }

    fn rank(&mut self, name: &str) -> (Vec<Candidate>, Option<String>) {
        let config = self.facts.config;
        let Some(group) = config.groups.get(name) else {
            return (self.left.remove(name).into_iter().collect(), None);
        };
        let mut members = Vec::new();
        for (at, name) in group.of.iter().enumerate() {
            let (ranked, why) = self.rank(name);
            if !ranked.is_empty() {
                members.push(Member {
                    at,
                    name,
                    ranked,
                    why,
                });
            }
        }
        let why = match group.way {
            Way::Order => None,
            _ if members.len() == 1 && group.of.len() > 1 => {
                Some(format!("only {} of {name} is left", members[0].name))
            }
            Way::Cheapest => by_cost(&mut members),
            Way::Shares => self.by_shares(name, group, &mut members),
        };
        let why = why.or_else(|| members.first_mut().and_then(|first| first.why.take()));
        let ranked = members.into_iter().flat_map(|member| member.ranked);
        (ranked.collect(), why)
    }

    /// The most credit first. Every earlier start gave its cost to the members that could have been
    /// taken then, by their shares, and took it from the one that was.
    fn by_shares(
        &self,
        name: &str,
        group: &GroupConfig,
        members: &mut [Member<'_>],
    ) -> Option<String> {
        let unit = group.counted_in();
        let credits = credits(self.facts, group);
        // Nobody could tell whether one whose cost is not known keeps to its share.
        let is_unknown = |member: &Member<'_>| member.first().commitment.share_of(unit).is_none();
        // Sums of amounts are not exact.
        let of = |member: &Member<'_>| (credits.left[member.at] * 1e6).round();
        members.sort_by(|one, other| {
            (is_unknown(one).cmp(&is_unknown(other))).then_with(|| of(other).total_cmp(&of(one)))
        });
        let [first, _, ..] = members else {
            return None;
        };
        if is_unknown(first) {
            return None;
        }
        Some(format!(
            "{} has the most left of its share of {name}, with {} {unit} in {} days",
            first.name,
            number(credits.used[first.at]),
            group.counts_for() / 86_400,
        ))
    }
}

/// What each member of a group has, in the order of the group.
struct Credits {
    left: Vec<f64>,
    used: Vec<f64>,
}

fn credits(facts: &Facts<'_>, group: &GroupConfig) -> Credits {
    let count = group.of.len();
    let (mut left, mut used) = (vec![0.0; count], vec![0.0; count]);
    let targets: Vec<Vec<&str>> = (group.of.iter())
        .map(|member| {
            let targets = facts.config.targets_of(member).into_iter();
            targets.map(|(name, _)| name).collect()
        })
        .collect();
    let member_of = |target: &str| targets.iter().position(|names| names.contains(&target));
    let since = facts.question.now.saturating_sub(group.counts_for());
    let counts = |one: &&Commitment| one.awake.first().is_some_and(|(from, _)| *from >= since);
    for start in facts.commitments.iter().filter(counts) {
        let Some(taken) = start.target.as_deref().and_then(member_of) else {
            continue;
        };
        // What nobody knows cannot be shared out.
        let Some(cost) = start.share_of(group.counted_in()) else {
            continue;
        };
        used[taken] += cost;
        let could = |at: &usize| {
            *at == taken || (start.available.iter()).any(|name| member_of(name) == Some(*at))
        };
        let could: Vec<_> = (0..count).filter(could).collect();
        let shares = || could.iter().map(|at| group.share(&group.of[*at]));
        let all: f64 = shares().sum();
        for (at, share) in could.iter().zip(shares()) {
            left[*at] += cost * share / all;
        }
        left[taken] -= cost;
    }
    Credits { left, used }
}

/// By what the first of each would cost. What is not known comes last. Money of different units is
/// not compared: what is in the unit of an earlier member comes before the others.
fn by_cost(members: &mut [Member<'_>]) -> Option<String> {
    let mut units = Vec::<String>::new();
    for member in &*members {
        let first = member.first();
        let unit = &first.commitment.unit;
        if first.about.is_some_and(|about| about > 0.0) && !units.contains(unit) {
            units.push(unit.clone());
        }
    }
    let rank = |member: &Member<'_>| {
        let first = member.first();
        let unit = units.iter().position(|unit| *unit == first.commitment.unit);
        match first.about {
            Some(about) if about <= 0.0 => (0, 0.0),
            Some(about) => (1 + unit.unwrap_or_default(), about),
            None => (usize::MAX, 0.0),
        }
    };
    members.sort_by(|one, other| {
        let ((one, about), (other, more)) = (rank(one), rank(other));
        one.cmp(&other).then_with(|| about.total_cmp(&more))
    });
    let [first, second, ..] = members else {
        return None;
    };
    let is_first = |other: &Member<'_>| {
        let ((one, about), (other, more)) = (rank(first), rank(other));
        one.cmp(&other).then_with(|| about.total_cmp(&more)) == Ordering::Less
    };
    match first.first().about {
        Some(about) if about <= 0.0 => Some("it is free here".to_owned()),
        Some(_) if is_first(second) => Some("the cheapest that tells its price".to_owned()),
        Some(_) => Some("no other is cheaper".to_owned()),
        None => Some("no place tells its price".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        config::PlacementConfig,
        decide::{By, Question, Target, Told, decide},
        size::{
            Need,
            tests::{need, size},
        },
    };
    use super::*;
    use bcode_machine_models::SizeList;
    use std::fmt::Write as _;

    const NOW: u64 = 1_790_000_000;
    const HOUR: u64 = 3600;

    /// Targets with what an hour costs there. The price of the last is in another unit.
    fn market(prices: &[(&str, Option<f64>)]) -> BTreeMap<String, Told> {
        let told = |hour: Option<f64>| Told {
            sizes: Some(SizeList {
                sizes: vec![size("s", 4, 8, hour)],
                ends: Some("stops".to_owned()),
                project: None,
                only_for: None,
            }),
            ..Told::default()
        };
        let prices = prices.iter();
        prices
            .map(|(name, hour)| ((*name).to_owned(), told(*hour)))
            .collect()
    }

    fn rules(groups: &str, targets: &[&str]) -> PlacementConfig {
        let mut text = groups.to_owned();
        for target in targets {
            let _ = write!(text, "\n[targets.{target}]\nprovider = \"any\"\n");
        }
        let config: PlacementConfig = toml::from_str(&text).expect("rules");
        config.check().expect("no mistakes");
        config
    }

    struct Case {
        config: PlacementConfig,
        told: BTreeMap<String, Told>,
        starts: Vec<Commitment>,
        now: u64,
    }

    impl Case {
        fn new(groups: &str, prices: &[(&str, Option<f64>)]) -> Self {
            let names: Vec<_> = prices.iter().map(|(name, _)| *name).collect();
            Self {
                config: rules(groups, &names),
                told: market(prices),
                starts: Vec::new(),
                now: NOW,
            }
        }

        fn decide(&self, group: &str, need: &Need) -> (Vec<String>, String, Option<Commitment>) {
            let question = Question {
                need: need.clone(),
                now: self.now,
                ..Question::default()
            };
            let facts = Facts {
                question: &question,
                config: &self.config,
                told: &self.told,
                commitments: &self.starts,
                unread: &[],
                kept: &BTreeMap::new(),
            };
            let targets: Vec<_> = (self.config.targets_of(group).into_iter())
                .map(|(name, settings)| Target {
                    name: name.to_owned(),
                    is_configured: true,
                    settings: settings.clone(),
                    hours: None,
                })
                .collect();
            let decision = decide(&facts, &targets, By::Group(group));
            let names = decision.ranked.iter().map(|one| one.target.name.clone());
            let names: Vec<_> = names.collect();
            let first = decision.ranked.first().map(|one| Commitment {
                available: names.clone(),
                ..one.commitment.clone()
            });
            (names, decision.why, first)
        }

        fn ranked(&self, group: &str) -> Vec<String> {
            self.decide(group, &need(None, 2.0)).0
        }

        /// Start work for so many hours, and return where it went.
        fn start(&mut self, group: &str, hours: f64) -> String {
            let (names, _, first) = self.decide(group, &need(None, hours));
            self.starts.extend(first);
            names[0].clone()
        }

        fn say(&mut self, target: &str, cannot: Option<&str>) {
            let told = self.told.get_mut(target).expect("target");
            told.cannot = cannot.map(str::to_owned);
        }
    }

    #[test]
    fn the_cheapest_comes_first_and_an_unknown_price_last() {
        let mut case = Case::new(
            "[groups.g]\nway = \"cheapest\"\nof = [\"silent\", \"dear\", \"same\", \"cheap\"]",
            &[
                ("silent", None),
                ("dear", Some(0.5)),
                ("same", Some(0.5)),
                ("cheap", Some(0.1)),
            ],
        );
        assert_eq!(case.ranked("g"), ["cheap", "dear", "same", "silent"]);
        // Euros are no dollars.
        let sizes = case
            .told
            .get_mut("cheap")
            .and_then(|told| told.sizes.as_mut());
        let price = sizes.and_then(|sizes| sizes.sizes[0].price.as_mut());
        price.expect("price").unit = "EUR".to_owned();
        assert_eq!(case.ranked("g"), ["dear", "same", "cheap", "silent"]);
        case.say("dear", Some("it is full"));
        case.say("same", Some("it is full"));
        case.say("cheap", Some("it is full"));
        let (names, why, _) = case.decide("g", &need(None, 2.0));
        assert_eq!(
            (&*names, why.contains("only silent of g is left")),
            (&["silent".to_owned()][..], true),
            "{why}"
        );
    }

    #[test]
    fn the_list_of_a_group_in_a_group_stays_together() {
        let case = Case::new(
            "[groups.all]\nway = \"cheapest\"\nof = [\"middle\", \"both\"]\n\
             [groups.both]\nof = [\"cheap\", \"dear\"]",
            &[
                ("middle", Some(0.3)),
                ("cheap", Some(0.1)),
                ("dear", Some(0.9)),
            ],
        );
        assert_eq!(case.ranked("all"), ["cheap", "dear", "middle"]);
    }

    const HEAVY: &str = "[groups.heavy]\nway = \"shares\"\nof = [\"plan\", \"large\"]\n\
                         shares = { plan = 3, large = 1 }\n";

    fn count(places: &[String], name: &str) -> usize {
        places.iter().filter(|place| *place == name).count()
    }

    #[test]
    fn over_time_each_gets_its_share() {
        let mut case = Case::new(HEAVY, &[("plan", None), ("large", None)]);
        let mut places = Vec::new();
        for _ in 0..200 {
            places.push(case.start("heavy", 2.0));
            case.now += HOUR;
        }
        assert_eq!((count(&places, "plan"), count(&places, "large")), (150, 50));
        // By the hours that were used, not by the number of starts.
        let mut case = Case::new(HEAVY, &[("plan", None), ("large", None)]);
        let mut used = BTreeMap::new();
        for at in 0..400_u32 {
            let hours = f64::from(1 + at * 7 % 5);
            *used.entry(case.start("heavy", hours)).or_insert(0.0) += hours;
            case.now += HOUR;
        }
        let share = used["plan"] / (used["plan"] + used["large"]);
        assert!((share - 0.75).abs() < 0.01, "{share}");
    }

    #[test]
    fn the_share_of_a_full_one_passes_on_and_is_not_made_up_for() {
        let mut case = Case::new(HEAVY, &[("plan", None), ("large", None)]);
        case.say("plan", Some("it is full"));
        for _ in 0..20 {
            assert_eq!(case.start("heavy", 1.0), "large");
        }
        case.say("plan", None);
        let places: Vec<_> = (0..40).map(|_| case.start("heavy", 1.0)).collect();
        assert_eq!(
            count(&places, "plan"),
            30,
            "as if nothing had been: {places:?}"
        );
        // A target that was typed had no other beside it.
        let mut typed = case.starts[0].clone();
        typed.target = Some("plan".to_owned());
        typed.available = vec!["plan".to_owned()];
        let before = case.ranked("heavy");
        case.starts.extend(std::iter::repeat_n(typed, 50));
        assert_eq!(case.ranked("heavy"), before);
    }

    #[test]
    fn what_is_long_past_does_not_count() {
        let mut case = Case::new(
            &format!("{HEAVY}over_days = 2"),
            &[("plan", None), ("large", None)],
        );
        assert_eq!(case.start("heavy", 1.0), "plan");
        assert_eq!(case.ranked("heavy")[0], "large");
        case.now += 47 * HOUR;
        assert_eq!(case.ranked("heavy")[0], "large");
        case.now += 2 * HOUR;
        assert_eq!(case.ranked("heavy")[0], "plan");
    }

    #[test]
    fn shares_may_be_of_money_and_one_without_a_price_comes_last() {
        let mut case = Case::new(
            "[groups.g]\nway = \"shares\"\ncounted_in = \"USD\"\nof = [\"silent\", \"dear\", \"cheap\"]",
            &[("silent", None), ("dear", Some(1.0)), ("cheap", Some(0.25))],
        );
        let places: Vec<_> = (0..100).map(|_| case.start("g", 1.0)).collect();
        assert_eq!(
            (count(&places, "dear"), count(&places, "cheap")),
            (20, 80),
            "as much money for both"
        );
        case.say("dear", Some("it is full"));
        case.say("cheap", Some("it is full"));
        assert_eq!(case.ranked("g"), ["silent"]);
    }

    #[test]
    fn shares_may_stand_in_another_group() {
        let mut case = Case::new(
            &format!("{HEAVY}[groups.all]\nof = [\"free\", \"heavy\"]"),
            &[("plan", None), ("large", None), ("free", Some(0.0))],
        );
        for _ in 0..5 {
            assert_eq!(case.start("all", 1.0), "free");
        }
        case.say("free", Some("it is full"));
        let places: Vec<_> = (0..40).map(|_| case.start("all", 1.0)).collect();
        assert_eq!((count(&places, "plan"), count(&places, "large")), (30, 10));
        let (_, why, _) = case.decide("all", &need(None, 1.0));
        assert_eq!(why, "not free: it is full");
        let (_, why, _) = case.decide("heavy", &need(None, 1.0));
        assert!(why.contains("of its share of heavy"), "{why}");
    }
}
