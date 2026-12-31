//! What machines cost at most over time, and whether another one passes a limit.
use super::config::{HOURS, LimitConfig, MACHINES, Period};
use chrono::{DateTime, Datelike as _, Days, Months, NaiveDate, NaiveTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Sums of amounts are not exact.
const NEARLY: f64 = 1e-9;

/// A machine or a start that is reserved for, as far as it counts. What it used and what it can still
/// use are counted in the same way, as the most.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Commitment {
    /// The configured target, if it was one.
    pub target: Option<String>,
    pub provider: String,
    /// When it is awake, from and until, in absolute UNIX seconds. The last is what it was given.
    pub awake: Vec<(u64, u64)>,
    /// When it was deleted.
    pub gone: Option<u64>,
    /// When its provider's list lacked it, unless that showed it again since.
    pub missing: Option<u64>,
    /// Its disk costs what `asleep` says until it is deleted.
    pub keeps_disk: bool,
    /// What the amounts are in.
    pub unit: String,
    /// The most of an hour in money, where that is known.
    pub hour: Option<f64>,
    pub asleep: Option<f64>,
    /// So many seconds of its time awake, the first ones, are paid by a plan.
    pub planned: u64,
    /// How much of the plan an hour takes.
    pub plan_per_hour: f64,
    /// What an hour will probably cost in money, where that is known.
    pub about_an_hour: Option<f64>,
    /// The targets that could have been taken when it was chosen, itself among them.
    pub available: Vec<String>,
    /// What it takes of its provider's pools, by their identifiers.
    pub takes: BTreeMap<String, f64>,
    /// Its machine is not made yet, so that no provider tells of it.
    #[serde(skip)]
    pub is_open: bool,
}

/// What a size costs and takes, for a machine that gets another one.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Costs {
    /// The provider's name for the size.
    pub size: Option<String>,
    pub unit: String,
    pub hour: Option<f64>,
    pub asleep: Option<f64>,
    pub about_an_hour: Option<f64>,
    pub plan_per_hour: f64,
    pub takes: BTreeMap<String, f64>,
}

const fn overlap(one: (u64, u64), other: (u64, u64)) -> u64 {
    let from = if one.0 > other.0 { one.0 } else { other.0 };
    let until = if one.1 < other.1 { one.1 } else { other.1 };
    until.saturating_sub(from)
}

#[allow(clippy::cast_precision_loss)] // No time is that long.
pub fn hours(seconds: u64) -> f64 {
    seconds as f64 / 3600.0
}

impl Commitment {
    /// What it has with this size.
    pub fn costs(&self, size: Option<String>) -> Costs {
        Costs {
            size,
            unit: self.unit.clone(),
            hour: self.hour,
            asleep: self.asleep,
            about_an_hour: self.about_an_hour,
            plan_per_hour: self.plan_per_hour,
            takes: self.takes.clone(),
        }
    }

    /// It has another size from now on. With `also_before`, the hours that it had before count too:
    /// there is one amount for all, which is then that of the dearer size.
    pub fn costs_now(&mut self, new: &Costs, also_before: bool) {
        let most = |one: Option<f64>, other: Option<f64>| Some(one?.max(other?));
        if also_before {
            self.hour = most(self.hour, new.hour);
            self.asleep = most(self.asleep, new.asleep);
        } else {
            self.hour = new.hour;
            self.asleep = new.asleep;
        }
        if !new.unit.is_empty() {
            self.unit.clone_from(&new.unit);
        }
        self.about_an_hour = new.about_an_hour;
        self.plan_per_hour = new.plan_per_hour;
        self.takes.clone_from(&new.takes);
    }

    /// Since when it is no longer there, as far as anybody knows.
    pub fn left(&self) -> Option<u64> {
        self.gone.into_iter().chain(self.missing).min()
    }

    /// Its times awake that count, which end when it is deleted.
    fn awake(&self) -> impl Iterator<Item = (u64, u64)> {
        let gone = self.left().unwrap_or(u64::MAX);
        self.awake
            .iter()
            .map(move |&(from, until)| (from, until.min(gone)))
    }

    /// What it takes of what shares are counted in, unless that is not known.
    pub fn share_of(&self, unit: &str) -> Option<f64> {
        let hours = self.hours_in((0, u64::MAX));
        if unit == HOURS {
            return Some(hours);
        }
        let money = hours * self.about_an_hour?;
        (money <= 0.0 || self.unit == unit).then_some(money)
    }

    pub fn ends(&self) -> u64 {
        self.awake()
            .map(|(_, until)| until)
            .max()
            .unwrap_or_default()
    }

    /// Whether it takes a place at this time, or is about to.
    pub fn is_awake(&self, now: u64) -> bool {
        self.ends() > now
    }

    /// Whether it takes a place that was not taken yet at an earlier time.
    pub fn is_new(&self, since: u64, now: u64) -> bool {
        let begun = self.awake.last().is_some_and(|(from, _)| *from >= since);
        self.is_awake(now) && (self.is_open || begun)
    }

    fn hours_in(&self, window: (u64, u64)) -> f64 {
        hours(self.awake().map(|span| overlap(span, window)).sum())
    }

    /// It runs until then, from now on.
    pub fn run(&mut self, now: u64, until: u64) {
        match self.awake.last_mut() {
            Some(last) if last.1 >= now => last.1 = until,
            _ => self.awake.push((now, until)),
        }
    }

    /// It is off from now on.
    pub fn stop(&mut self, now: u64) {
        if let Some(last) = self.awake.last_mut() {
            last.1 = last.1.min(now.max(last.0));
        }
    }

    /// The most that it costs in this time, unless that is not known.
    fn money_in(&self, window: (u64, u64)) -> Option<f64> {
        let mut planned = self.planned;
        let (mut paid, mut awake) = (0, 0);
        for (from, until) in self.awake() {
            let free = planned.min(until.saturating_sub(from));
            planned -= free;
            paid += overlap((from + free, until), window);
            awake += overlap((from, until), window);
        }
        let begun = self.awake.first().map_or(u64::MAX, |(from, _)| *from);
        let there = overlap((begun, self.left().unwrap_or(u64::MAX)), window);
        let asleep = if self.keeps_disk {
            there.saturating_sub(awake)
        } else {
            0
        };
        let of = |seconds: u64, hour: Option<f64>| {
            if seconds == 0 {
                Some(0.0)
            } else {
                Some(hours(seconds) * hour?)
            }
        };
        Some(of(paid, self.hour)? + of(asleep, self.asleep)?)
    }

    fn amount_in(&self, unit: &str, window: (u64, u64)) -> Result<f64, String> {
        if unit == HOURS {
            return Ok(self.hours_in(window));
        }
        match self.money_in(window) {
            Some(money) if money < NEARLY => Ok(0.0),
            Some(money) if self.unit == unit => Ok(money),
            Some(_) => Err(format!(
                "its price is in {}, and the limit in {unit}",
                self.unit
            )),
            None => Err("what it can cost at most is not known".to_owned()),
        }
    }

    /// The hours of the plan that it can still take, until `renews` at the latest.
    pub fn still_planned(&self, now: u64, renews: Option<u64>) -> f64 {
        self.hours_in((now, renews.unwrap_or(u64::MAX))) * self.plan_per_hour
    }
}

/// The calendar's period that a time is in, in UTC.
pub fn period(period: Period, at: u64) -> (u64, u64) {
    let day = i64::try_from(at)
        .ok()
        .and_then(|at| DateTime::<Utc>::from_timestamp(at, 0))
        .map_or(NaiveDate::MIN, |time| time.date_naive());
    let bounds = match period {
        Period::Day => day.checked_add_days(Days::new(1)).map(|end| (day, end)),
        Period::Week => {
            let monday = Days::new(u64::from(day.weekday().num_days_from_monday()));
            let monday = day.checked_sub_days(monday);
            monday.and_then(|day| Some((day, day.checked_add_days(Days::new(7))?)))
        }
        Period::Month => {
            let first = day.with_day(1);
            first.and_then(|day| Some((day, day.checked_add_months(Months::new(1))?)))
        }
    };
    let seconds = |day: NaiveDate| {
        let time = day.and_time(NaiveTime::MIN).and_utc().timestamp();
        u64::try_from(time).unwrap_or_default()
    };
    // A time that no calendar has is one without an end.
    bounds.map_or((0, u64::MAX), |(from, until)| {
        (seconds(from), seconds(until))
    })
}

/// What passes by itself, so that a start can wait for it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "for")]
pub enum Later {
    /// Until a machine ends that takes the place.
    Place,
    /// Until a period of a limit ends, in absolute UNIX seconds.
    Period { until: u64 },
    /// Until a plan is filled up again.
    Plan { until: u64 },
}

/// Why a limit stops a start.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Over {
    pub why: String,
    /// What it would pass after, if anything.
    pub later: Option<Later>,
}

/// How a limit is written in a sentence.
fn named(limit: &LimitConfig, allowed: f64) -> String {
    let per = limit
        .per
        .map_or_else(String::new, |per| format!(" a {}", per.name()));
    let kept = if allowed < limit.most {
        format!(
            ", of which {} are kept for urgent work",
            number(limit.urgent)
        )
    } else {
        String::new()
    };
    format!("{} {}{per}{kept}", number(limit.most), limit.unit)
}

/// An amount with as many digits as it needs, two at most.
pub fn number(amount: f64) -> String {
    let text = format!("{amount:.2}");
    text.strip_suffix(".00")
        .map_or_else(|| text.clone(), str::to_owned)
}

/// Whether a new start stays within a limit, with all that the limit covers already.
///
/// # Errors
/// Why it does not.
pub fn check(
    limit: &LimitConfig,
    covered: &[&Commitment],
    new: &Commitment,
    now: u64,
    urgent: bool,
) -> Result<(), Over> {
    let allowed = if urgent {
        limit.most
    } else {
        limit.most - limit.urgent
    };
    let limit_is = named(limit, allowed);
    if limit.unit == MACHINES {
        let awake = covered.iter().filter(|one| one.is_awake(now)).count();
        let awake = f64::from(u32::try_from(awake).unwrap_or(u32::MAX));
        if awake + 1.0 <= allowed {
            return Ok(());
        }
        return Err(Over {
            why: format!("{} run, and the limit is {limit_is}", number(awake)),
            later: (allowed >= 1.0).then_some(Later::Place),
        });
    }
    let Some(per) = limit.per else {
        return Ok(());
    };
    let unknown = |why: String| Over { why, later: None };
    let mut over = None;
    // Each part of its time has to pass in its own period.
    let mut at = new.awake.first().map_or(now, |(from, _)| *from).max(now);
    while at < new.ends() {
        let window = period(per, at);
        let own = new.amount_in(&limit.unit, window).map_err(unknown)?;
        let mut others = 0.0;
        for one in covered {
            let amount = one.amount_in(&limit.unit, window);
            others += amount.map_err(|why| {
                unknown(format!(
                    "another machine there counts for the limit of {limit_is}, but {why}"
                ))
            })?;
        }
        // Not even alone.
        if own > allowed + NEARLY {
            // Urgent work has to pass in the later periods as well.
            let (mut most, mut later) = (own, window.1);
            while later < new.ends() {
                let window = period(per, later);
                most = most.max(new.amount_in(&limit.unit, window).map_err(unknown)?);
                later = window.1;
            }
            let way = if most > limit.most + NEARLY {
                ""
            } else {
                "; `--urgent` may use those"
            };
            return Err(unknown(format!(
                "it can take {} {} alone, and the limit is {limit_is}{way}",
                number(own),
                limit.unit
            )));
        }
        if own + others > allowed + NEARLY {
            over.get_or_insert_with(|| Over {
                why: format!(
                    "{} {} are taken or promised, it can take {} more, and the limit is {limit_is}",
                    number(others),
                    limit.unit,
                    number(own)
                ),
                later: Some(Later::Period { until: window.1 }),
            });
        }
        at = window.1;
    }
    over.map_or(Ok(()), Err)
}

/// What is left of a limit now, for people.
pub fn left(
    limit: &LimitConfig,
    covered: &[&Commitment],
    now: u64,
    urgent: bool,
) -> Option<String> {
    let kept = if urgent { 0.0 } else { limit.urgent };
    let more = if kept > 0.0 {
        format!(", {} more for urgent work", number(kept))
    } else {
        String::new()
    };
    let allowed = limit.most - kept;
    let (taken, when) = match limit.per {
        None => {
            let awake = covered.iter().filter(|one| one.is_awake(now)).count();
            (f64::from(u32::try_from(awake).ok()?), String::new())
        }
        Some(per) => {
            let window = period(per, now);
            let amounts = covered
                .iter()
                .map(|one| one.amount_in(&limit.unit, window).ok());
            let day = if per == Period::Day {
                "today".to_owned()
            } else {
                format!("this {}", per.name())
            };
            (amounts.sum::<Option<f64>>()?, format!(" {day}"))
        }
    };
    let left = (allowed - taken).max(0.0);
    Some(format!("{} {}{when}{more}", number(left), limit.unit))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 3600;

    fn at(text: &str) -> u64 {
        let time = DateTime::parse_from_rfc3339(text).expect("time");
        u64::try_from(time.timestamp()).expect("after 1970")
    }

    fn usd(most: f64, urgent: f64) -> LimitConfig {
        LimitConfig {
            most,
            unit: "USD".to_owned(),
            per: Some(Period::Month),
            urgent,
        }
    }

    fn sprite(from: u64, lasts: u64) -> Commitment {
        Commitment {
            awake: vec![(from, from + lasts * HOUR)],
            keeps_disk: true,
            unit: "USD".to_owned(),
            hour: Some(0.3973),
            asleep: Some(0.002_74),
            ..Commitment::default()
        }
    }

    /// The numbers of docs/machine-placement.md: 8 USD were used on the 21st of a month of 30 days.
    #[test]
    fn what_was_used_and_what_can_still_be_used_count_together() {
        let now = at("2026-11-21T00:00:00Z");
        let used = Commitment {
            awake: vec![(now - HOUR, now)],
            unit: "USD".to_owned(),
            hour: Some(8.0),
            ..Commitment::default()
        };
        let runs = sprite(now, 4);
        let new = sprite(now, 8);
        let window = period(Period::Month, now);
        assert_eq!(
            format!("{:.2}", runs.money_in(window).expect("known")),
            "2.24"
        );
        assert_eq!(
            format!("{:.2}", new.money_in(window).expect("known")),
            "3.81"
        );
        let limit = usd(20.0, 5.0);
        assert_eq!(check(&limit, &[&used, &runs], &new, now, false), Ok(()));
        let covered = [&used, &runs, &new];
        let over = check(&limit, &covered, &new, now, false).expect_err("once more");
        assert!(
            over.later.is_some() && over.why.contains("kept for urgent work"),
            "{over:?}"
        );
        assert_eq!(check(&limit, &covered, &new, now, true), Ok(()));
        assert_eq!(
            left(&limit, &[&used, &runs], now, false).as_deref(),
            Some("4.76 USD this month, 5 more for urgent work")
        );
    }

    #[test]
    fn a_machine_that_runs_into_the_next_period_has_to_pass_in_both() {
        let now = at("2026-11-30T22:00:00Z");
        let mut new = sprite(now, 8);
        new.keeps_disk = false;
        let (this, next) = (
            period(Period::Month, now),
            period(Period::Month, now + 3 * HOUR),
        );
        assert_eq!(this.1, next.0);
        assert_eq!(format!("{:.2}", new.money_in(this).expect("known")), "0.79");
        assert_eq!(format!("{:.2}", new.money_in(next).expect("known")), "2.38");
        // It is promised already in the period that did not begin.
        let promised = Commitment {
            awake: vec![(next.0, next.0 + HOUR)],
            unit: "USD".to_owned(),
            hour: Some(1.0),
            ..Commitment::default()
        };
        assert!(check(&usd(3.0, 0.0), &[&promised], &new, now, false).is_err());
        assert_eq!(
            check(&usd(3.4, 0.0), &[&promised], &new, now, false),
            Ok(())
        );
    }

    #[test]
    fn urgent_work_is_offered_what_is_kept_only_where_all_of_it_passes() {
        let now = at("2026-11-30T22:00:00Z");
        let why = |lasts| {
            let mut new = sprite(now, lasts);
            new.keeps_disk = false;
            let over = check(&usd(3.0, 2.5), &[], &new, now, false);
            over.expect_err("too dear").why
        };
        // Two hours are of this month, and the others of the next one.
        assert!(why(8).contains("`--urgent` may use those"), "{}", why(8));
        assert!(!why(40).contains("--urgent"), "{}", why(40));
    }

    #[test]
    fn what_can_never_pass_is_told_from_what_passes_by_itself() {
        let now = at("2026-11-21T00:00:00Z");
        let new = sprite(now, 100);
        let over = check(&usd(20.0, 5.0), &[], &new, now, false).expect_err("alone");
        assert!(over.later.is_none(), "{over:?}");
        let unknown = Commitment {
            hour: None,
            ..sprite(now, 1)
        };
        let over = check(&usd(20.0, 0.0), &[], &unknown, now, false).expect_err("not known");
        assert!(
            over.later.is_none() && over.why.contains("not known"),
            "{over:?}"
        );
        // What is free passes in every unit.
        let free = Commitment {
            hour: Some(0.0),
            keeps_disk: false,
            unit: "EUR".to_owned(),
            ..sprite(now, 100)
        };
        assert_eq!(check(&usd(0.0, 0.0), &[], &free, now, false), Ok(()));
    }

    #[test]
    fn those_awake_count_at_once_and_a_plan_costs_no_money() {
        let now = 1_000_000;
        let limit = LimitConfig {
            most: 1.0,
            unit: MACHINES.to_owned(),
            per: None,
            urgent: 0.0,
        };
        let new = sprite(now, 1);
        let ended = sprite(now - 2 * HOUR, 1);
        assert_eq!(check(&limit, &[&ended], &new, now, false), Ok(()));
        let over = check(&limit, &[&new], &new, now, false).expect_err("one runs");
        assert!(over.later.is_some());
        let planned = Commitment {
            planned: 3 * HOUR,
            keeps_disk: false,
            hour: Some(1.0),
            ..sprite(now, 8)
        };
        let whole = (0, u64::MAX);
        assert_eq!(planned.money_in(whole), Some(5.0));
        assert!((planned.hours_in(whole) - 8.0).abs() < NEARLY);
        // One that was deleted early costs no more.
        let gone = Commitment {
            gone: Some(now + 4 * HOUR),
            ..planned
        };
        assert_eq!(gone.money_in(whole), Some(1.0));
    }

    #[test]
    fn periods_are_those_of_the_calendar() {
        let time = at("2026-02-28T23:59:59Z");
        let bounds = |per| period(per, time);
        assert_eq!(bounds(Period::Day).1, at("2026-03-01T00:00:00Z"));
        assert_eq!(
            bounds(Period::Week),
            (at("2026-02-23T00:00:00Z"), at("2026-03-02T00:00:00Z"))
        );
        assert_eq!(
            bounds(Period::Month),
            (at("2026-02-01T00:00:00Z"), at("2026-03-01T00:00:00Z"))
        );
    }
}
