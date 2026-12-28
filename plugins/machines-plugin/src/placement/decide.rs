//! Which places a start may go to, and in which order. A pure function of what is configured, what
//! providers told and what is promised already, so that tests can repeat a decision.
use super::group::Ranking;
use super::{
    config::{LimitConfig, MACHINES, PlacementConfig, TargetConfig, Way},
    going::{SLEEPS, STOPS},
    limits::{self, Commitment, Later, hours, number},
    size::{self, Need, by_cost},
};
use crate::choose::fits;
use bcode_machine_models::{MachineAllowance, Room, Size, SizeList};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A place that is considered.
#[derive(Clone, Debug, Default)]
pub struct Target {
    /// As it is configured, or its provider's.
    pub name: String,
    /// Whether it is one of the configured targets.
    pub is_configured: bool,
    pub settings: TargetConfig,
    /// The time limit of its machines, where that is not the one of the work.
    pub hours: Option<f64>,
}

impl Target {
    /// All that a provider has.
    pub fn of_provider(id: &str) -> Self {
        Self {
            name: id.to_owned(),
            settings: TargetConfig {
                provider: id.to_owned(),
                ..TargetConfig::default()
            },
            ..Self::default()
        }
    }
}

/// What a provider told about one target.
#[derive(Clone, Debug, Default)]
pub struct Told {
    /// Why it cannot make this machine at all, if it cannot.
    pub cannot: Option<String>,
    /// Its machines keep nothing once they are off.
    pub disposable: bool,
    pub sizes: Option<SizeList>,
    pub allowance: Option<MachineAllowance>,
    pub room: Option<Room>,
    /// When it told that. What was asked for since then takes from it too.
    pub room_at: u64,
    /// When it told the oldest of this, where it does not tell anew.
    pub old_since: Option<u64>,
    /// It tells sizes, but did not in time.
    pub is_late: bool,
    /// It was tried, and there is no machine: whether its service has no place now.
    pub was_full: Option<bool>,
}

/// Who chose the places that are considered.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Chosen {
    /// A person, by naming the target or provider for this start. Then rules only warn.
    Typed,
    /// Nothing else is possible, as before there were rules: only one provider is configured or
    /// ready. Limits and what a target is configured for hold.
    Only,
    /// The rules.
    #[default]
    Rules,
}

/// What a decision is about.
#[derive(Clone, Debug, Default)]
pub struct Question {
    pub need: Need,
    /// Such as `github.com/me/web`.
    pub repository: Option<String>,
    pub now: u64,
    pub urgent: bool,
    pub chosen: Chosen,
    /// Work moves on from a machine that ends, as there is a store.
    pub moves_on: bool,
    /// A size that was named.
    pub size: Option<String>,
}

/// Why a target cannot be used, or a rule that was passed over.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    /// It would not work.
    Cannot,
    /// It does not suit this work.
    Rule,
    /// The user configured it for other work.
    NotFor,
    /// Something that is counted, with what it passes after by itself, if anything.
    Limit { later: Option<Later> },
    /// The service had no place when it was asked for a machine.
    Full,
}

impl Kind {
    /// What a start can wait for.
    pub const fn later(self) -> Option<Later> {
        match self {
            Self::Limit { later } => later,
            Self::Full => Some(Later::Place),
            Self::Cannot | Self::Rule | Self::NotFor => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reason {
    pub kind: Kind,
    pub text: String,
    /// What has no place, for one that can be waited for: a pool of a service, or a limit.
    pub place: Option<String>,
}

impl Reason {
    const fn new(kind: Kind, text: String) -> Self {
        Self {
            kind,
            text,
            place: None,
        }
    }
}

/// A target that is left out.
#[derive(Clone, Debug)]
pub struct Removed {
    pub target: Target,
    pub reason: Reason,
}

/// A target that may be used.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub target: Target,
    pub size: Size,
    /// What earlier tasks changed about the size, or could not.
    pub size_note: Option<String>,
    /// It is the provider's usual one, and nobody named it.
    pub is_usual: bool,
    pub project: Option<String>,
    /// What it will probably cost, and at most, in money.
    pub about: Option<f64>,
    pub at_most: Option<f64>,
    /// How many of its hours the plan pays for.
    pub planned_hours: f64,
    /// Its time limit.
    pub hours: f64,
    pub disposable: bool,
    /// Who ends the machine: the service, or nobody.
    pub ends: Option<String>,
    pub left: Option<String>,
    /// What an hour of it will probably cost, in money.
    pub about_an_hour: Option<f64>,
    /// It is taken because a free place is full.
    pub instead_of_free: bool,
    /// Its provider does not answer, and this is when it told what this goes by.
    pub old_since: Option<u64>,
    /// Rules that do not hold for it.
    pub warnings: Vec<String>,
    /// What is promised with it.
    pub commitment: Commitment,
}

/// Why a target cannot be used yet.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WaitsFor {
    pub target: String,
    pub why: String,
    pub later: Later,
    /// What has no place, where that is what it waits for.
    pub place: Option<String>,
}

/// All of it.
#[derive(Clone, Debug, Default)]
pub struct Decision {
    /// The best first.
    pub ranked: Vec<Candidate>,
    pub removed: Vec<Removed>,
    /// Why the first of them is.
    pub why: String,
}

impl Decision {
    /// What a start can wait for, by the places that could be taken then.
    pub fn waits_for(&self) -> Vec<WaitsFor> {
        let each = self.removed.iter();
        each.filter_map(|one| {
            Some(WaitsFor {
                target: one.target.name.clone(),
                why: one.reason.text.clone(),
                later: one.reason.kind.later()?,
                place: one.reason.place.clone(),
            })
        })
        .collect()
    }

    /// Why there is no place, with what can be done about it.
    pub fn nothing(&self) -> String {
        if let [only] = &self.removed[..] {
            return only.reason.text.clone();
        }
        let each = self.removed.iter();
        let each: Vec<_> = each
            .map(|one| format!("{}: {}", one.target.name, one.reason.text))
            .collect();
        if each.is_empty() {
            return "no provider that is ready can create machines; see `bcode machine providers`"
                .to_owned();
        }
        format!("no place is left:\n{}", each.join("\n"))
    }
}

/// What is known when targets are judged.
pub struct Facts<'f> {
    pub question: &'f Question,
    pub config: &'f PlacementConfig,
    /// What each target's provider told, by the target's name.
    pub told: &'f BTreeMap<String, Told>,
    pub commitments: &'f [Commitment],
    /// Starts of which it is not known what they reserve.
    pub unread: &'f [String],
    /// The places that are kept for a start that has waited for long, with its name.
    pub kept: &'f BTreeMap<String, String>,
}

impl Candidate {
    /// The size to ask the provider for. Where nobody named one and the usual one will do, that is
    /// left to the provider, as a copy has the size of its original.
    pub fn size_to_ask_for(&self, named: Option<&str>) -> Option<String> {
        let is_open = named.is_none() && self.is_usual;
        Some(self.size.value.clone()).filter(|size| !is_open && !size.is_empty())
    }

    /// Whether nobody sees to the end of its machines while this computer is off, so that limits are
    /// estimates.
    pub fn is_estimated(&self) -> bool {
        !matches!(self.ends.as_deref(), Some(STOPS | SLEEPS))
    }

    /// Whether the plan pays for the whole time.
    pub fn is_planned(&self) -> bool {
        self.planned_hours > 0.0 && self.planned_hours >= self.hours
    }
}

/// The size that a target would take, and whether that is one the need asks for.
fn sized(question: &Question, target: &Target, told: &Told) -> (size::Chosen, Option<String>) {
    let sizes = told.sizes.as_ref().map_or(&[][..], |list| &list.sizes);
    let named = question.size.as_ref().map(std::slice::from_ref);
    let allowed = named.unwrap_or_else(|| target.settings.size.list());
    let price = target.settings.price.as_ref();
    match size::choose(sizes, allowed, price, &question.need) {
        Ok(size) => (size, None),
        Err(why) => {
            let any = size::choose(sizes, allowed, price, &Need::default());
            let nothing = |_| size::Chosen {
                size: size::unknown(""),
                note: None,
            };
            (any.unwrap_or_else(nothing), Some(why))
        }
    }
}

/// The size that a target would take, by which its room is asked for.
pub fn size_of(question: &Question, target: &Target, told: &Told) -> String {
    sized(question, target, told).0.size.value
}

/// How places are ranked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum By<'g> {
    /// Without any rules: by what they cost.
    Cost,
    /// As they were given.
    Written,
    /// By the ways of this group and of those in it.
    Group(&'g str),
}

/// Judge every target, in this order, and rank what is left.
pub fn decide(facts: &Facts<'_>, targets: &[Target], by: By<'_>) -> Decision {
    let is_ordered = by != By::Cost;
    let mut decision = Decision::default();
    let count = targets.len();
    // How many were removed before each one, in the order that the user wrote.
    let mut first_removed = None;
    let mut free_is_full = false;
    for target in targets {
        match judge(facts, target) {
            Ok(candidate) => decision.ranked.push(candidate),
            Err((reason, was_full_and_free)) => {
                // In an order, one that comes later would not have been taken.
                free_is_full |= was_full_and_free && (!is_ordered || decision.ranked.is_empty());
                if decision.ranked.is_empty() && first_removed.is_none() {
                    first_removed = Some(format!("not {}: {}", target.name, reason.text));
                }
                let target = target.clone();
                decision.removed.push(Removed { target, reason });
            }
        }
    }
    if !is_ordered {
        let moves_on = facts.question.moves_on;
        decision.ranked.sort_by(|one, other| {
            let keeps_nothing = |it: &Candidate| it.disposable && !moves_on;
            let class = |it: &Candidate| match it.about {
                Some(about) if about <= 0.0 => 0,
                _ if it.is_planned() => 1,
                Some(_) => 2,
                None => 3,
            };
            (keeps_nothing(one).cmp(&keeps_nothing(other)))
                .then_with(|| class(one).cmp(&class(other)))
                .then_with(|| by_cost(one.about, other.about))
        });
    }
    let mut way = None;
    if let By::Group(name) = by {
        let ranking = Ranking::new(facts, std::mem::take(&mut decision.ranked));
        (decision.ranked, way) = ranking.of(name);
    }
    if let Some(first) = decision.ranked.first_mut() {
        let is_free = first.about.is_some_and(|about| about <= 0.0);
        first.instead_of_free = free_is_full && !is_free && !first.is_planned();
    }
    let is_in_order = match by {
        By::Group(name) => (facts.config.groups.get(name)).is_some_and(|it| it.way == Way::Order),
        By::Cost | By::Written => is_ordered,
    };
    let first = decision.ranked.first();
    decision.why = match (first, facts.question.chosen) {
        (None, _) => String::new(),
        (Some(_), Chosen::Typed) => "as you said".to_owned(),
        (Some(_), Chosen::Only) => "the only one that is configured or ready".to_owned(),
        // What came before others only because of the way of its group says that.
        (Some(_), Chosen::Rules) if way.is_some() && !(is_in_order && first_removed.is_some()) => {
            way.unwrap_or_default()
        }
        (Some(_), Chosen::Rules) if is_ordered => {
            first_removed.unwrap_or_else(|| "the first of your order".to_owned())
        }
        (Some(first), Chosen::Rules) if count == decision.removed.len() + 1 => {
            let removed = (decision.removed.first())
                .map(|one| format!(", not {}: {}", one.target.name, one.reason.text));
            format!(
                "only {} is left{}",
                first.target.name,
                removed.unwrap_or_default()
            )
        }
        (Some(first), Chosen::Rules) => {
            let better =
                |it: &&Candidate| it.disposable && !first.disposable && !facts.question.moves_on;
            let passed_over = decision.ranked.iter().find(better);
            match (first.about, passed_over) {
                (_, Some(other)) => {
                    format!(
                        "not {}, which keeps nothing without a store",
                        other.target.name
                    )
                }
                (Some(about), None) if about <= 0.0 => "it is free here".to_owned(),
                (_, None) if first.is_planned() => "the plan pays for it".to_owned(),
                (Some(_), None) => "the cheapest that tells its price".to_owned(),
                (None, None) => "no place tells its price".to_owned(),
            }
        }
    };
    decision
}

/// What a target would be, or the first reason against it, with whether it is free but full.
fn judge(facts: &Facts<'_>, target: &Target) -> Result<Candidate, (Reason, bool)> {
    let nothing = Told {
        cannot: Some("it did not answer".to_owned()),
        ..Told::default()
    };
    let mut question = facts.question.clone();
    question.need.hours = target.hours.unwrap_or(question.need.hours);
    let question = &question;
    let facts = &Facts { question, ..*facts };
    let told = facts.told.get(&target.name).unwrap_or(&nothing);
    let (sized, unfit) = sized(question, target, told);
    let candidate = Candidate {
        size_note: sized.note,
        ..candidate(facts, target, told, sized.size)
    };
    let is_free = candidate.about.is_some_and(|about| about <= 0.0);
    if let Some(cannot) = &told.cannot {
        let reason = if told.was_full == Some(true) {
            Reason {
                place: places_of(facts, target, told).into_iter().next(),
                ..Reason::new(Kind::Full, cannot.clone())
            }
        } else {
            Reason::new(Kind::Cannot, cannot.clone())
        };
        return Err((reason, is_free && told.was_full.is_some()));
    }
    let mut warnings = Vec::new();
    let unfit = unfit.map(|text| Reason::new(Kind::Rule, text));
    let mut reasons: Vec<_> = (unfit.into_iter())
        .chain(rules(question, target, told, &candidate))
        .chain(counted(facts, target, told, &candidate))
        .collect();
    // Nobody waits for something that would not help.
    reasons.sort_by_key(|reason| reason.kind.later().is_some());
    for reason in reasons {
        let is_a_warning = match question.chosen {
            Chosen::Typed => !matches!(reason.kind, Kind::Cannot | Kind::Full),
            Chosen::Only => reason.kind == Kind::Rule,
            Chosen::Rules => false,
        };
        if !is_a_warning {
            let is_full = matches!(reason.kind, Kind::Limit { .. });
            return Err((reason, is_free && is_full));
        }
        warnings.push(reason.text);
    }
    Ok(Candidate {
        warnings,
        ..candidate
    })
}

/// What it would cost and promise.
fn candidate(facts: &Facts<'_>, target: &Target, told: &Told, size: Size) -> Candidate {
    let question = facts.question;
    let (now, lasts) = (question.now, question.need.hours);
    let ends = now.saturating_add(seconds(lasts));
    let price = size.price.as_ref();
    // After that nobody knows it.
    let holds = price.is_none_or(|price| {
        price.at_most.is_some() || price.holds_until.is_none_or(|until| until >= ends)
    });
    let hour = size::most_awake(&size).filter(|_| holds);
    let asleep = size::most_asleep(&size);
    let plan_per_hour = price
        .and_then(|price| price.plan_per_hour)
        .filter(|per| *per > 0.0);
    let left = plan_per_hour.and_then(|_| plan_left(facts, target, told));
    let planned_hours = match (left, plan_per_hour) {
        (Some(left), Some(per)) => (left / per).clamp(0.0, lasts),
        _ => 0.0,
    };
    let about = size::estimate(&size, &question.need);
    let expected = question.need.expected();
    let about_an_hour = about
        .filter(|_| expected > 0.0)
        .map(|about| about / expected);
    let charged = price.map_or(lasts, |price| size::charged(price, lasts));
    let commitment = Commitment {
        target: target.is_configured.then(|| target.name.clone()),
        provider: target.settings.provider.clone(),
        awake: vec![(now, ends)],
        gone: None,
        missing: None,
        keeps_disk: !told.disposable,
        unit: price.map_or_default(|price| price.unit.clone()),
        // Steps and the least time are in the hours.
        hour: hour.map(|hour| {
            if lasts > 0.0 {
                hour * charged / lasts
            } else {
                hour
            }
        }),
        asleep,
        planned: seconds(planned_hours),
        plan_per_hour: plan_per_hour.unwrap_or_default(),
        about_an_hour,
        available: Vec::new(),
        takes: (told.room.iter().flat_map(|room| &room.pools))
            .map(|pool| (pool.id.clone(), pool.takes))
            .collect(),
        is_open: false,
    };
    let list = told.sizes.as_ref();
    Candidate {
        project: (list.and_then(|list| list.project.clone()))
            .or_else(|| target.settings.project.clone()),
        about,
        about_an_hour,
        size_note: None,
        instead_of_free: false,
        old_since: told.old_since,
        at_most: commitment.hour.map(|hour| hour * lasts),
        planned_hours,
        hours: lasts,
        disposable: told.disposable,
        ends: list.and_then(|list| list.ends.clone()),
        left: left_there(facts, target, told, left),
        warnings: Vec::new(),
        is_usual: target.settings.size.list().is_empty()
            && list
                .and_then(|list| list.sizes.first())
                .is_none_or(|usual| usual.value == size.value),
        target: target.clone(),
        commitment,
        size,
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It is no negative time.
fn seconds(hours: f64) -> u64 {
    (hours.max(0.0) * 3600.0).round() as u64
}

/// How much of the plan nobody will take, until it is filled up again.
fn plan_left(facts: &Facts<'_>, target: &Target, told: &Told) -> Option<f64> {
    let allowance = told.allowance.as_ref()?;
    let question = facts.question;
    let now = question.now;
    let renews = allowance.renews_at.filter(|at| *at > now);
    let own = facts
        .commitments
        .iter()
        .filter(|one| one.provider == target.settings.provider);
    let promised: f64 = own.clone().map(|one| one.still_planned(now, renews)).sum();
    let running: f64 = own
        .filter(|one| one.is_awake(now))
        .map(|one| one.plan_per_hour)
        .sum();
    // Those of other computers, for as long as this one runs.
    let others = (allowance.used_per_hour.unwrap_or_default() - running).max(0.0);
    let until = renews.map_or(f64::INFINITY, |at| hours(at - now));
    Some(
        others
            .mul_add(-question.need.hours.min(until), allowance.left - promised)
            .max(0.0),
    )
}

/// What is against a machine that goes on, by the limits it is under and its plan. The commitments are
/// those of all others.
pub fn against_going_on(facts: &Facts<'_>, target: &Target, new: &Commitment) -> Vec<String> {
    let mut against: Vec<_> = within_limits(facts, target, new)
        .into_iter()
        .map(|reason| reason.text)
        .collect();
    if target.settings.within_plan {
        let nothing = Told::default();
        let told = facts.told.get(&target.name).unwrap_or(&nothing);
        let left = plan_left(facts, target, told);
        let needed = facts.question.need.hours * new.plan_per_hour;
        if new.plan_per_hour <= 0.0 || left.is_none_or(|left| left < needed) {
            against.push("the plan does not pay for it, as far as anybody knows".to_owned());
        }
    }
    against
}

/// What is left there, for people.
fn left_there(
    facts: &Facts<'_>,
    target: &Target,
    told: &Told,
    plan: Option<f64>,
) -> Option<String> {
    if let (Some(left), Some(allowance)) = (plan, &told.allowance) {
        return Some(format!("{} {} of the plan", number(left), allowance.unit));
    }
    let limits = limits_of(facts, target);
    limits.into_iter().find_map(|(_, limit, covered)| {
        limits::left(limit, &covered, facts.question.now, facts.question.urgent)
    })
}

/// The limits that a target is under, with whose they are and what else counts for them.
fn limits_of<'f>(
    facts: &'f Facts<'_>,
    target: &'f Target,
) -> Vec<(String, &'f LimitConfig, Vec<&'f Commitment>)> {
    let of = |is_covered: &dyn Fn(&str) -> bool| -> Vec<&'f Commitment> {
        let all = facts.commitments.iter();
        all.filter(|one| one.target.as_deref().is_some_and(is_covered))
            .collect()
    };
    let mut limits = Vec::new();
    if target.is_configured {
        let own = of(&|name| name == target.name);
        limits.extend(
            target
                .settings
                .limits
                .iter()
                .map(|limit| (String::new(), limit, own.clone())),
        );
        for (name, group) in facts.config.groups_of(&target.name) {
            let within = facts.config.targets_of(name);
            let covered = of(&|name| within.iter().any(|(target, _)| *target == name));
            let whose = format!("the group {name}: ");
            limits.extend(
                group
                    .limits
                    .iter()
                    .map(|limit| (whose.clone(), limit, covered.clone())),
            );
        }
    }
    let every: Vec<_> = facts.commitments.iter().collect();
    let all = facts.config.limits.iter();
    limits.extend(all.map(|limit| ("all machines: ".to_owned(), limit, every.clone())));
    limits
}

/// Rules about what a target is for.
fn rules(question: &Question, target: &Target, told: &Told, candidate: &Candidate) -> Vec<Reason> {
    let mut reasons = Vec::new();
    let mut against = |kind: Kind, text: String| reasons.push(Reason::new(kind, text));
    if let Some(why) = &candidate.size.may_end_early
        && !question.moves_on
    {
        against(
            Kind::Rule,
            format!("it may end early ({why}), and work moves on only with a store"),
        );
    }
    let own = &target.settings.repositories;
    match &question.repository {
        None if !own.is_empty() => {
            let text = "it is only for some repositories, and none is known here";
            against(Kind::NotFor, text.to_owned());
        }
        Some(repository) if !own.is_empty() && !own.iter().any(|one| fits(one, repository)) => {
            against(Kind::NotFor, format!("it is not for {repository}"));
        }
        _ => {}
    }
    let bound = told.sizes.as_ref().and_then(|list| list.only_for.as_ref());
    if let (Some(bound), Some(repository)) = (bound, &question.repository)
        && !bound.contains(repository)
    {
        let bound = bound.join(", ");
        against(
            Kind::Rule,
            format!("its machines there are only for {bound}"),
        );
    }
    reasons
}

/// Rules about how much there is.
fn counted(facts: &Facts<'_>, target: &Target, told: &Told, candidate: &Candidate) -> Vec<Reason> {
    let mut reasons = Vec::new();
    let question = facts.question;
    reasons.extend(full(facts, target, told));
    let kept = places_of(facts, target, told).into_iter();
    let kept = kept.filter_map(|place| Some((facts.kept.get(&place)?, place)));
    if let Some((whom, place)) = kept.take(1).next() {
        let later = Some(Later::Place);
        reasons.push(Reason {
            place: Some(place),
            ..Reason::new(
                Kind::Limit { later },
                format!("the next place there is for {whom}, which has waited for it"),
            )
        });
    }
    // What others take of it may be all that seems to be left.
    let allowance = told.allowance.as_ref();
    let known = allowance.is_some_and(|allowance| allowance.used_per_hour.is_some())
        && candidate.commitment.plan_per_hour > 0.0;
    let is_planned = known && candidate.planned_hours >= question.need.hours;
    if target.settings.within_plan && !is_planned {
        let renews = allowance.and_then(|allowance| allowance.renews_at);
        reasons.push(if known {
            Reason::new(
                Kind::Limit {
                    later: renews.map(|until| Later::Plan { until }),
                },
                format!(
                    "the plan pays for {} of {} hours",
                    number(candidate.planned_hours),
                    number(question.need.hours)
                ),
            )
        } else {
            Reason::new(
                Kind::Limit { later: None },
                "it is not known whether the plan pays for it".to_owned(),
            )
        });
    }
    reasons.extend(within_limits(facts, target, &candidate.commitment));
    reasons
}

/// The limits that a machine would pass with this.
fn within_limits(facts: &Facts<'_>, target: &Target, new: &Commitment) -> Vec<Reason> {
    let (mut reasons, question) = (Vec::new(), facts.question);
    let limits = limits_of(facts, target);
    if let ([id, ..], false) = (facts.unread, limits.is_empty()) {
        reasons.push(Reason::new(
            Kind::Limit { later: None },
            format!(
                "it has a limit, and a later Bcode wrote what it reserved, which cannot be read; \
                 `bcode machine queue release {id}` leaves that out"
            ),
        ));
    }
    for (whose, limit, covered) in limits {
        let passes = limits::check(limit, &covered, new, question.now, question.urgent);
        if let Err(over) = passes {
            reasons.push(Reason {
                place: (limit.unit == MACHINES).then(|| limit_place(&whose, target)),
                ..Reason::new(
                    Kind::Limit { later: over.later },
                    format!("{whose}{}", over.why),
                )
            });
        }
    }
    reasons
}

/// How a limit of machines at once is told from others.
fn limit_place(whose: &str, target: &Target) -> String {
    if whose.is_empty() {
        format!("limit of {}", target.name)
    } else {
        format!("limit of {whose}")
    }
}

fn pool_place(target: &Target, pool: &str) -> String {
    format!("pool {}/{pool}", target.settings.provider)
}

/// All that a machine of this target takes a place of. The first is that of its service.
fn places_of(facts: &Facts<'_>, target: &Target, told: &Told) -> Vec<String> {
    let pools = told.room.iter().flat_map(|room| &room.pools);
    let mut places: Vec<_> = pools.map(|pool| pool_place(target, &pool.id)).collect();
    if places.is_empty() {
        places.push(pool_place(target, ""));
    }
    let limits = limits_of(facts, target).into_iter();
    let limits = limits.filter(|(_, limit, _)| limit.unit == MACHINES);
    places.extend(limits.map(|(whose, ..)| limit_place(&whose, target)));
    places
}

/// What one of the pools that a machine takes from lacks room for, if one does.
fn full(facts: &Facts<'_>, target: &Target, told: &Told) -> Option<Reason> {
    for (at, pool) in told.room.as_ref()?.pools.iter().enumerate() {
        // What the user set for the first pool of a target holds for all that take from it.
        let mut places = None::<f64>;
        let mut keep_free = 0.0_f64;
        let mut set = |settings: &TargetConfig| {
            places = match (places, settings.places) {
                (Some(one), Some(other)) => Some(one.min(other)),
                (one, other) => one.or(other),
            };
            keep_free = keep_free.max(settings.keep_free);
        };
        if at == 0 {
            set(&target.settings);
        }
        for (name, settings) in &facts.config.targets {
            let first = facts
                .told
                .get(name)
                .and_then(|told| told.room.as_ref()?.pools.first());
            if settings.provider == target.settings.provider
                && first.is_some_and(|first| first.id == pool.id)
            {
                set(settings);
            }
        }
        let kept = || {
            let whom: Vec<_> = pool.others.iter().map(|other| &*other.what).collect();
            let whom = if whom.is_empty() {
                String::new()
            } else {
                format!(" for {}", whom.join(", "))
            };
            if keep_free > 0.0 {
                format!(", and {} stay free{whom}", number(keep_free))
            } else {
                String::new()
            }
        };
        let most = match (pool.most, places) {
            (Some(most), Some(places)) => Some(most.min(places)),
            (most, places) => most.or(places),
        };
        let what = if pool.unit == "machines" {
            "places"
        } else {
            &*pool.unit
        };
        // One that never has as much is not waited for.
        let fits = most.is_none_or(|most| pool.takes + keep_free <= most);
        let is_full = |text: String| Reason {
            place: Some(pool_place(target, &pool.id)),
            ..Reason::new(
                Kind::Limit {
                    later: fits.then_some(Later::Place),
                },
                text,
            )
        };
        // It told that before these were asked for.
        let since: f64 = (facts.commitments.iter())
            .filter(|one| one.provider == target.settings.provider)
            .filter(|one| one.is_new(told.room_at, facts.question.now))
            .filter_map(|one| one.takes.get(&pool.id))
            .sum();
        if let (Some(most), Some(used)) = (most, pool.used.map(|used| used + since)) {
            if used + pool.takes + keep_free > most {
                let least = if pool.complete { "" } else { "at least " };
                return Some(is_full(format!(
                    "{least}{} of {} {what} are taken ({}){}",
                    number(used),
                    number(most),
                    pool.title,
                    kept()
                )));
            }
        } else if let Some(free) = pool.free.map(|free| (free - since).max(0.0))
            && free < pool.takes + keep_free
        {
            return Some(is_full(format!(
                "{} {what} are free ({}){}",
                number(free),
                pool.title,
                kept()
            )));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            config::{NeedConfig, Period},
            size::tests::{need, size},
        },
        *,
    };
    use bcode_machine_models::{OtherUse, Pool};

    const NOW: u64 = 1_790_000_000;
    const HOUR: u64 = 3600;

    fn told(sizes: Vec<Size>) -> Told {
        Told {
            sizes: Some(SizeList {
                sizes,
                ends: Some("stops".to_owned()),
                project: None,
                only_for: None,
            }),
            ..Told::default()
        }
    }

    fn configured(name: &str, settings: TargetConfig) -> Target {
        Target {
            name: name.to_owned(),
            is_configured: true,
            settings: TargetConfig {
                provider: "any".to_owned(),
                ..settings
            },
            hours: None,
        }
    }

    fn question(hours: f64) -> Question {
        Question {
            need: need(None, hours),
            now: NOW,
            ..Question::default()
        }
    }

    fn decided(
        question: &Question,
        config: &PlacementConfig,
        commitments: &[Commitment],
        places: &[(Target, Told)],
        is_ordered: bool,
    ) -> Decision {
        let by = if is_ordered { By::Written } else { By::Cost };
        decided_by(question, config, commitments, places, by)
    }

    fn decided_by(
        question: &Question,
        config: &PlacementConfig,
        commitments: &[Commitment],
        places: &[(Target, Told)],
        by: By<'_>,
    ) -> Decision {
        let told = places.iter();
        let told = told
            .map(|(target, told)| (target.name.clone(), told.clone()))
            .collect();
        let targets: Vec<_> = places.iter().map(|(target, _)| target.clone()).collect();
        let facts = Facts {
            question,
            config,
            told: &told,
            commitments,
            unread: &[],
            kept: &BTreeMap::new(),
        };
        decide(&facts, &targets, by)
    }

    /// Whether something in the way passes by itself.
    fn may_pass(decision: &Decision) -> bool {
        let mut removed = decision.removed.iter();
        removed.any(|one| one.reason.kind.later().is_some())
    }

    fn names(decision: &Decision) -> Vec<&str> {
        decision
            .ranked
            .iter()
            .map(|one| &*one.target.name)
            .collect()
    }

    /// One that is free, one that a plan pays, two for money and one that does not say.
    fn market() -> Vec<(Target, Told)> {
        let mut planned = told(vec![size("p", 4, 8, Some(0.3))]);
        planned.allowance = Some(MachineAllowance {
            left: 57.5,
            unit: "hours".to_owned(),
            used_per_hour: Some(2.0),
            renews_at: None,
        });
        let sizes = planned.sizes.as_mut().expect("sizes");
        sizes.sizes[0].price.as_mut().expect("price").plan_per_hour = Some(1.0);
        let mut free = told(vec![size("f", 4, 8, Some(0.0))]);
        free.disposable = true;
        [
            ("silent", told(vec![size("s", 4, 8, None)])),
            ("dear", told(vec![size("d", 4, 8, Some(0.2))])),
            ("cheap", told(vec![size("c", 4, 8, Some(0.1))])),
            ("plan", planned),
            ("free", free),
        ]
        .map(|(name, told)| (Target::of_provider(name), told))
        .to_vec()
    }

    #[test]
    fn without_rules_what_is_free_comes_first_unless_it_would_lose_work() {
        let config = PlacementConfig::default();
        let mut asked = question(2.0);
        asked.moves_on = true;
        let decision = decided(&asked, &config, &[], &market(), false);
        assert_eq!(
            names(&decision),
            ["free", "plan", "cheap", "dear", "silent"]
        );
        assert_eq!(decision.why, "it is free here");
        asked.moves_on = false;
        let decision = decided(&asked, &config, &[], &market(), false);
        assert_eq!(
            names(&decision),
            ["plan", "cheap", "dear", "silent", "free"]
        );
        assert_eq!(
            decision.why,
            "not free, which keeps nothing without a store"
        );
    }

    #[test]
    fn an_order_is_kept_and_the_reason_is_what_stopped_the_first() {
        let config = PlacementConfig::default();
        let mut places = market();
        places[0].1.cannot = Some("sign in first".to_owned());
        let decision = decided(&question(2.0), &config, &[], &places, true);
        assert_eq!(names(&decision), ["dear", "cheap", "plan", "free"]);
        assert_eq!(decision.why, "not silent: sign in first");
        assert!(!may_pass(&decision));
    }

    #[test]
    fn a_plan_pays_only_for_what_nobody_else_takes() {
        let within = TargetConfig {
            within_plan: true,
            ..TargetConfig::default()
        };
        let plan = market().remove(3).1;
        // One of its own runs for four more hours, and another computer has one: 57.5 - 4 - 8.
        let own = Commitment {
            provider: "any".to_owned(),
            awake: vec![(NOW - HOUR, NOW + 4 * HOUR)],
            plan_per_hour: 1.0,
            ..Commitment::default()
        };
        let config = PlacementConfig::default();
        let decide = |hours: f64| {
            let places = [(configured("plan", within.clone()), plan.clone())];
            decided(
                &question(hours),
                &config,
                std::slice::from_ref(&own),
                &places,
                true,
            )
        };
        let decision = decide(8.0);
        let first = &decision.ranked[0];
        assert_eq!(first.left.as_deref(), Some("45.50 hours of the plan"));
        assert!(first.is_planned() && first.at_most.is_some());
        let decision = decide(30.0);
        assert!(
            decision
                .nothing()
                .contains("the plan pays for 23.50 of 30 hours"),
            "{}",
            decision.nothing()
        );
    }

    #[test]
    fn what_a_person_types_warns_and_everything_else_obeys() {
        let limited = TargetConfig {
            repositories: vec!["github.com/me/*".to_owned()],
            limits: vec![LimitConfig {
                most: 0.1,
                unit: "USD".to_owned(),
                per: Some(Period::Day),
                urgent: 0.0,
            }],
            ..TargetConfig::default()
        };
        let places = [(
            configured("dear", limited),
            told(vec![size("d", 4, 8, Some(1.0))]),
        )];
        let config = PlacementConfig::default();
        let with = |chosen: Chosen, repository: &str| {
            let asked = Question {
                chosen,
                repository: Some(repository.to_owned()),
                ..question(1.0)
            };
            decided(&asked, &config, &[], &places, true)
        };
        let typed = with(Chosen::Typed, "github.com/you/web");
        assert_eq!(
            typed.ranked[0].warnings.len(),
            2,
            "{:?}",
            typed.ranked[0].warnings
        );
        let only = with(Chosen::Only, "github.com/me/web");
        assert_eq!(only.removed[0].reason.kind, Kind::Limit { later: None });
        let rules = with(Chosen::Rules, "github.com/you/web");
        assert_eq!(rules.removed[0].reason.kind, Kind::NotFor);
    }

    #[test]
    fn the_only_place_is_refused_by_its_own_rules_and_warned_about_by_others() {
        let config = PlacementConfig::default();
        let with = |chosen: Chosen, settings: TargetConfig, told: Told| {
            let asked = Question {
                chosen,
                repository: Some("github.com/you/web".to_owned()),
                ..question(1.0)
            };
            let places = [(configured("only", settings), told)];
            decided(&asked, &config, &[], &places, true)
        };
        let refuses = |settings: &TargetConfig, told: &Told, kind: Kind| {
            let only = with(Chosen::Only, settings.clone(), told.clone());
            assert_eq!(only.removed[0].reason.kind, kind, "{}", only.nothing());
            let typed = with(Chosen::Typed, settings.clone(), told.clone());
            assert_eq!(typed.ranked[0].warnings.len(), 1);
        };
        let mine = TargetConfig {
            repositories: vec!["github.com/me/*".to_owned()],
            ..TargetConfig::default()
        };
        refuses(&mine, &told(vec![size("s", 4, 8, Some(0.1))]), Kind::NotFor);
        // The provider did not answer, or told nothing of what is left.
        let within = TargetConfig {
            within_plan: true,
            ..TargetConfig::default()
        };
        let mut unknown = market().remove(3).1;
        unknown.allowance = None;
        // Others may take all that is left.
        let mut partly = market().remove(3).1;
        partly.allowance.as_mut().expect("plan").used_per_hour = None;
        for silent in [Told::default(), unknown, partly] {
            refuses(&within, &silent, Kind::Limit { later: None });
        }
        // What a provider says of itself only warns.
        let mut bound = told(vec![size("s", 4, 8, None)]);
        let list = bound.sizes.as_mut().expect("sizes");
        list.only_for = Some(vec!["github.com/me/web".to_owned()]);
        list.sizes[0].may_end_early = Some("spot".to_owned());
        let only = with(Chosen::Only, TargetConfig::default(), bound);
        assert_eq!(only.ranked[0].warnings.len(), 2);
    }

    #[test]
    fn what_costs_money_because_a_free_place_is_full_says_so() {
        let config = PlacementConfig::default();
        let mut free = told(vec![size("f", 4, 8, Some(0.0))]);
        free.room = Some(Room {
            pools: vec![Pool {
                id: "all".to_owned(),
                title: "jobs".to_owned(),
                unit: "machines".to_owned(),
                takes: 1.0,
                most: Some(20.0),
                used: Some(20.0),
                complete: true,
                free: None,
                others: Vec::new(),
            }],
            wait_seconds: None,
        });
        let paid = told(vec![size("p", 4, 8, Some(0.04))]);
        let line = |free: &Told, is_free_first: bool, is_ordered: bool| {
            let mut places = [("free", free.clone()), ("paid", paid.clone())]
                .map(|(name, told)| (Target::of_provider(name), told));
            if !is_free_first {
                places.reverse();
            }
            let decision = decided(&question(2.0), &config, &[], &places, is_ordered);
            assert_eq!(names(&decision), ["paid"]);
            super::super::show::line(&decision.ranked[0], &decision.why)
        };
        let says = "it costs money, about 0.04 USD an hour; about 0.08 USD in all";
        for is_ordered in [true, false] {
            let full = line(&free, true, is_ordered);
            assert!(full.ends_with(says), "{full}");
        }
        // The service itself may say so, when it is asked for the machine.
        let refused = Told {
            cannot: Some("it is full".to_owned()),
            was_full: Some(false),
            ..told(vec![size("f", 4, 8, Some(0.0))])
        };
        let full = line(&refused, true, true);
        assert!(full.ends_with(says), "{full}");
        // It was the first of the order anyway.
        let wanted = line(&free, false, true);
        assert!(!wanted.contains("it costs money"), "{wanted}");
    }

    #[test]
    fn a_limit_of_a_group_and_of_all_counts_the_machines_of_its_targets() {
        let config: PlacementConfig = toml::from_str(
            r#"
            limits = [{ most = 3, unit = "machines" }]
            [groups.usual]
            of = ["a", "b"]
            limits = [{ most = 1, unit = "machines" }]
            [targets.a]
            provider = "any"
            [targets.b]
            provider = "any"
            [targets.c]
            provider = "any"
            "#,
        )
        .expect("rules");
        let runs = |target: Option<&str>| Commitment {
            target: target.map(str::to_owned),
            awake: vec![(NOW, NOW + HOUR)],
            ..Commitment::default()
        };
        let places = ["a", "c"].map(|name| {
            let target = configured(name, TargetConfig::default());
            (target, told(vec![size("s", 4, 8, None)]))
        });
        let decide = |commitments: &[Commitment]| {
            decided(&question(1.0), &config, commitments, &places, true)
        };
        assert_eq!(names(&decide(&[runs(Some("c"))])), ["a", "c"]);
        let decision = decide(&[runs(Some("b"))]);
        assert_eq!(names(&decision), ["c"]);
        assert!(decision.why.contains("the group usual"), "{}", decision.why);
        let decision = decide(&[runs(None), runs(None), runs(None)]);
        assert!(decision.ranked.is_empty() && may_pass(&decision));
    }

    #[test]
    fn places_that_are_kept_free_hold_for_all_that_take_from_the_pool() {
        let pool = |id: &str, used: f64| Pool {
            id: id.to_owned(),
            title: format!("jobs {id}"),
            unit: "machines".to_owned(),
            takes: 1.0,
            most: None,
            used: Some(used),
            complete: false,
            free: None,
            others: vec![OtherUse {
                what: "CI".to_owned(),
                used: 1.0,
                waiting: None,
            }],
        };
        let runners = TargetConfig {
            places: Some(20.0),
            keep_free: 5.0,
            ..TargetConfig::default()
        };
        let mac = TargetConfig {
            places: Some(5.0),
            ..TargetConfig::default()
        };
        let config = PlacementConfig {
            targets: [("runners", &runners), ("mac", &mac)]
                .map(|(name, settings)| {
                    (name.to_owned(), configured(name, settings.clone()).settings)
                })
                .into(),
            ..PlacementConfig::default()
        };
        let decide = |used: f64, macs: f64| {
            let with = |pools: Vec<Pool>| Told {
                room: Some(Room {
                    pools,
                    wait_seconds: None,
                }),
                ..told(vec![size("s", 4, 8, None)])
            };
            let places = [
                (
                    configured("runners", runners.clone()),
                    with(vec![pool("all", used)]),
                ),
                (
                    configured("mac", mac.clone()),
                    with(vec![pool("mac", macs), pool("all", used)]),
                ),
            ];
            decided(&question(1.0), &config, &[], &places, true)
        };
        assert_eq!(names(&decide(14.0, 0.0)), ["runners", "mac"]);
        assert_eq!(names(&decide(14.0, 5.0)), ["runners"]);
        let full = decide(15.0, 0.0);
        assert!(
            full.ranked.is_empty() && may_pass(&full),
            "a runner for macOS takes one of all too"
        );
        assert_eq!(
            full.removed[0].reason.text,
            "at least 15 of 20 places are taken (jobs all), and 5 stay free for CI"
        );
    }

    #[test]
    fn what_was_asked_for_since_a_provider_told_its_room_takes_from_it() {
        let room = Room {
            pools: vec![Pool {
                id: "all".to_owned(),
                title: "machines of me".to_owned(),
                unit: "machines".to_owned(),
                takes: 1.0,
                most: Some(4.0),
                used: Some(2.0),
                complete: true,
                free: None,
                others: Vec::new(),
            }],
            wait_seconds: None,
        };
        let places = [(
            Target::of_provider("a"),
            Told {
                room: Some(room),
                room_at: NOW - 10,
                ..told(vec![size("s", 4, 8, None)])
            },
        )];
        let begun = |ago: u64, is_open: bool| Commitment {
            provider: "a".to_owned(),
            awake: vec![(NOW - ago, NOW + HOUR)],
            takes: [("all".to_owned(), 1.0)].into(),
            is_open,
            ..Commitment::default()
        };
        let is_full = |commitments: &[Commitment]| {
            let config = PlacementConfig::default();
            let decision = decided(&question(1.0), &config, commitments, &places, true);
            decision.ranked.is_empty()
        };
        assert!(!is_full(&[]));
        assert!(
            !is_full(&[begun(60, false), begun(5, false)]),
            "it told of the first"
        );
        assert!(is_full(&[begun(6, false), begun(5, false)]));
        assert!(
            is_full(&[begun(60, true), begun(5, false)]),
            "it is not made yet"
        );
    }

    #[test]
    fn a_place_for_other_repositories_or_one_that_ends_early_is_no_place() {
        let mut bound = told(vec![size("s", 4, 8, None)]);
        bound.sizes.as_mut().expect("sizes").only_for = Some(vec!["github.com/me/web".to_owned()]);
        let mut spot = told(vec![size("s", 4, 8, None)]);
        spot.sizes.as_mut().expect("sizes").sizes[0].may_end_early = Some("spot".to_owned());
        let places = [("bound", bound), ("spot", spot)]
            .map(|(name, told)| (Target::of_provider(name), told));
        let config = PlacementConfig::default();
        let mut asked = question(1.0);
        asked.repository = Some("github.com/me/api".to_owned());
        assert!(
            decided(&asked, &config, &[], &places, true)
                .ranked
                .is_empty()
        );
        asked.repository = Some("github.com/me/web".to_owned());
        asked.moves_on = true;
        assert_eq!(
            names(&decided(&asked, &config, &[], &places, true)),
            ["bound", "spot"]
        );
    }

    #[test]
    fn a_limit_stops_what_an_unread_file_could_have_reserved() {
        let limited = TargetConfig {
            limits: vec![LimitConfig {
                most: 9.0,
                unit: "machines".to_owned(),
                per: None,
                urgent: 0.0,
            }],
            ..TargetConfig::default()
        };
        let targets = [configured("a", limited), Target::of_provider("b")];
        let told = targets
            .iter()
            .map(|target| (target.name.clone(), told(Vec::new())))
            .collect();
        let facts = Facts {
            question: &question(1.0),
            config: &PlacementConfig::default(),
            told: &told,
            commitments: &[],
            unread: &["b12".to_owned()],
            kept: &BTreeMap::new(),
        };
        let decision = decide(&facts, &targets, By::Written);
        assert_eq!(names(&decision), ["b"]);
        assert!(
            decision.removed[0]
                .reason
                .text
                .contains("queue release b12")
        );
    }

    #[test]
    fn a_price_that_ends_before_the_machine_is_not_known() {
        let mut spot = told(vec![size("s", 4, 8, Some(0.1))]);
        let price = |told: &mut Told, change: &dyn Fn(&mut bcode_machine_models::Price)| {
            change(
                told.sizes.as_mut().expect("sizes").sizes[0]
                    .price
                    .as_mut()
                    .expect("price"),
            );
        };
        price(&mut spot, &|price| price.holds_until = Some(NOW + HOUR));
        let most = |told: &Told| {
            let places = [(Target::of_provider("s"), told.clone())];
            decided(
                &question(4.0),
                &PlacementConfig::default(),
                &[],
                &places,
                true,
            )
            .ranked[0]
                .at_most
        };
        assert_eq!(most(&spot), None);
        price(&mut spot, &|price| price.at_most = Some(0.5));
        assert_eq!(most(&spot), Some(2.0));
    }

    #[test]
    fn a_need_that_no_size_has_leaves_a_target_out() {
        let asked = Question {
            need: Need::new(
                [(
                    "flag",
                    &NeedConfig {
                        system: Some("macos".to_owned()),
                        ..NeedConfig::default()
                    },
                )],
                1.0,
            ),
            now: NOW,
            ..Question::default()
        };
        let places = [(Target::of_provider("a"), told(vec![size("s", 4, 8, None)]))];
        let decision = decided(&asked, &PlacementConfig::default(), &[], &places, true);
        assert_eq!(decision.nothing(), "none of its sizes has macos");
    }
}
