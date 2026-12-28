//! What this computer saw codespaces use.
//!
//! GitHub's report of what was used comes late, also hours after a codespace is gone. An empty one says
//! nothing. So what was seen here counts as long as GitHub tells less.
//!
//! `last_used_at` is when the present run began: each start moves it, and use does not.
use crate::{
    account::{remember_json, remembered},
    codespaces::{Codespace, Codespaces, MOST_ON},
};
use chrono::{DateTime, Datelike as _, Utc};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs::File};

/// A codespace that ran, for as long as it was seen.
#[derive(Deserialize, Serialize)]
struct Run {
    /// Who pays, where GitHub tells it.
    payer: Option<String>,
    cores: u32,
    from: i64,
    until: i64,
    /// Core-hours that GitHub told as it was new, so that what ran since comes on top of them.
    told: f64,
    /// It was seen off after that.
    #[serde(default)]
    ended: bool,
}

/// Seconds for which one counts as new.
const NEW: i64 = 1800;

/// By the name of the codespace and its start.
type Runs = BTreeMap<String, Run>;

impl Run {
    /// It is not on any more. Nobody saw when it went off, so it counts until now, unless it cannot
    /// have run for so long: GitHub stops one that nobody uses, and each after 12 hours.
    fn end(&mut self, now: i64, idle_minutes: u64) {
        if !self.ended {
            let idle = self.until + idle_minutes.cast_signed() * 60;
            self.until = now.min(idle).min(self.last()).max(self.until);
            self.ended = true;
        }
    }

    /// When GitHub stops it at the latest.
    const fn last(&self) -> i64 {
        self.from + MOST_ON.cast_signed() * 60
    }
}

fn month_begins(now: DateTime<Utc>) -> i64 {
    let first = now.date_naive().with_day(1).unwrap_or_default();
    first.and_time(chrono::NaiveTime::MIN).and_utc().timestamp()
}

/// Note whether this codespace runs now. `told` is what GitHub told last of who pays.
fn note(
    runs: &mut Runs,
    one: &mut Codespace,
    now: DateTime<Utc>,
    told: impl Fn(Option<&str>) -> Option<f64>,
) {
    let name = format!("{} ", one.name);
    let own = runs.iter_mut().filter(|(key, _)| key.starts_with(&name));
    let last = own.max_by_key(|(_, run)| run.from).map(|(_, run)| run);
    let at = now.timestamp();
    if one.is_off_or_starts() {
        if let Some(run) = last {
            run.end(at, one.idle_minutes());
        }
        return;
    }
    let started = one.started(now).map(|at| at.timestamp());
    let begins = last
        .as_ref()
        .is_none_or(|last| started.is_some_and(|started| started > last.from));
    let from = match last {
        Some(run) if !run.ended && !begins && at < run.last() => {
            run.until = run.until.max(at);
            run.from
        }
        last => {
            if let Some(run) = last {
                // Nobody saw it off, but it was before it started again.
                let off = started.filter(|_| begins).unwrap_or(at);
                run.end(off, one.idle_minutes());
            }
            // One that is being rebuilt, for example, may not be on.
            if !one.is_on() {
                return;
            }
            // Right after a start, GitHub may still tell the time of the one before.
            let from = started.filter(|_| begins).unwrap_or(at);
            let payer = one.billable_owner.as_ref().map(|owner| owner.login.clone());
            let is_new = at - from < NEW && from >= month_begins(now);
            let run = Run {
                told: is_new
                    .then(|| told(payer.as_deref()))
                    .flatten()
                    .unwrap_or_default(),
                payer,
                // One that does not tell counts as the largest there is.
                cores: one.cores().unwrap_or(32),
                from,
                until: at,
                ended: false,
            };
            runs.insert(format!("{name}{from}"), run);
            from
        }
    };
    one.since = DateTime::from_timestamp(from, 0);
}

impl Codespaces {
    fn runs(&self) -> Runs {
        remembered(&self.home.join("seen.json")).unwrap_or_default()
    }

    /// Note which of these run now, and tell them since when.
    pub fn see(&self, all: &mut [Codespace]) {
        let file = self.home.join("seen.json");
        if !all.iter().any(Codespace::is_on) && !file.exists() {
            return;
        }
        // Another process could write in between, and what it saw would be lost. Without the lock, it
        // is still better to note it.
        let lock = || {
            bcode_confined_fs::create_private_dir_all(&self.home)?;
            let lock = File::create(self.home.join("seen.lock"))?;
            lock.lock()?;
            Ok::<_, std::io::Error>(lock)
        };
        let lock = lock();
        let now = Utc::now();
        let mut runs = self.runs();
        // One that ran as the month began may still do so.
        let oldest = month_begins(now) - MOST_ON.cast_signed() * 60;
        runs.retain(|_, run| run.until >= oldest);
        for one in all {
            note(&mut runs, one, now, |payer| self.told_last(payer, now));
        }
        remember_json(&file, &runs);
        // A program that is just being started may have the file too, and would keep the lock.
        if let Ok(lock) = lock {
            let _ = lock.unlock();
        }
    }

    /// Core-hours that an account used this month at least, by what was seen here.
    pub fn seen(&self, login: &str, now: DateTime<Utc>) -> f64 {
        used(&self.runs(), login, now)
    }
}

#[allow(clippy::cast_precision_loss)] // They are seconds of a month.
fn used(runs: &Runs, login: &str, now: DateTime<Utc>) -> f64 {
    let month = month_begins(now);
    let own = runs.values().filter(|run| {
        let payer = run.payer.as_deref();
        payer.is_none_or(|payer| payer.eq_ignore_ascii_case(login))
    });
    let mut own: Vec<_> = own.filter(|run| run.until >= month).collect();
    own.sort_by_key(|run| std::cmp::Reverse(run.from));
    let (mut since, mut most) = (0.0_f64, 0.0_f64);
    for run in own {
        let seconds = (run.until - run.from.max(month)).max(0);
        since += f64::from(run.cores) * seconds as f64 / 3600.0;
        // What was told in another month is not of this one.
        let told = if run.from >= month { run.told } else { 0.0 };
        most = most.max(told + since);
    }
    most
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minute: i64) -> DateTime<Utc> {
        let begin = DateTime::from_timestamp(1_798_000_000, 0).expect("a time");
        begin + chrono::Duration::minutes(minute)
    }

    fn one(state: &str, used: DateTime<Utc>) -> Codespace {
        let used = used.to_rfc3339();
        let text = format!(
            r#"{{"name":"web-1","state":"{state}","last_used_at":"{used}","machine":{{"name":"a",
                "cpus":2,"memory_in_bytes":1,"storage_in_bytes":1}}}}"#
        );
        serde_json::from_str(&text).expect("codespace")
    }

    /// Hours of its processors that one may still use, and those that it used.
    fn see(runs: &mut Runs, one: &mut Codespace, now: DateTime<Utc>) -> (f64, f64) {
        note(runs, one, now, |_| Some(95.0));
        let minutes = u32::try_from(one.most_minutes(now)).expect("minutes");
        (f64::from(minutes) / 30.0, used(runs, "me", now))
    }

    #[test]
    fn one_that_was_allowed_to_start_stays_within_what_was_left() {
        // Also when GitHub does not tell its start.
        for started in [0, -100_000] {
            let mut runs = Runs::new();
            for minute in (0..720).step_by(5) {
                let mut web = one("Available", at(started));
                let (needs, used) = see(&mut runs, &mut web, at(minute));
                assert!(
                    (needs + used - 119.0).abs() < 0.01,
                    "{minute}: {needs} {used}"
                );
            }
            assert_eq!(runs.len(), 1);
        }
    }

    #[test]
    fn a_start_elsewhere_begins_its_time_again() {
        let mut runs = Runs::new();
        // Made elsewhere.
        let (needs, used) = see(&mut runs, &mut one("Available", at(0)), at(300));
        assert!((needs - 14.0).abs() < 0.01 && (used - 10.0).abs() < 0.01);
        // Nobody here saw that it was off for a moment.
        let (needs, used) = see(&mut runs, &mut one("Available", at(303)), at(305));
        assert!((needs - 24.0 + 4.0 / 60.0).abs() < 0.01, "{needs}");
        assert!((used - 95.0 - 4.0 / 60.0).abs() < 0.01, "{used}");
        assert_eq!(runs.len(), 2);
    }

    #[test]
    fn one_that_was_off_has_all_of_its_time_again() {
        let mut runs = Runs::new();
        see(&mut runs, &mut one("Available", at(0)), at(0));
        see(&mut runs, &mut one("Available", at(0)), at(30));
        see(&mut runs, &mut one("Available", at(0)), at(60));
        see(&mut runs, &mut one("ShuttingDown", at(0)), at(61));
        // GitHub tells the start before for a moment.
        let (needs, _) = see(&mut runs, &mut one("Available", at(0)), at(63));
        assert!((needs - 24.0).abs() < 0.01, "{needs}");
        let (needs, _) = see(&mut runs, &mut one("Available", at(62)), at(93));
        assert!((needs - 23.0).abs() < 0.01, "{needs}");
        // It was off and on again while nobody looked.
        let (needs, used) = see(&mut runs, &mut one("Available", at(300)), at(330));
        assert!((needs - 23.0).abs() < 0.01, "{needs}");
        // 61 minutes, 30 and the 30 after which GitHub stops one that nobody uses, and 30.
        assert!((used - 100.0 - 1.0 / 30.0).abs() < 0.01, "{used}");
        // It cannot run for longer than 12 hours, so this is another start.
        let (needs, _) = see(&mut runs, &mut one("Available", at(300)), at(1030));
        assert!((needs - 24.0).abs() < 0.01, "{needs}");
    }

    #[test]
    fn one_that_is_rebuilt_or_cannot_be_reached_still_runs() {
        for state in ["Rebuilding", "Updating", "Unavailable"] {
            let mut runs = Runs::new();
            let looks = [
                ("Available", 0),
                (state, 50),
                (state, 55),
                ("Available", 60),
            ];
            for (state, minute) in looks {
                let (needs, used) = see(&mut runs, &mut one(state, at(0)), at(minute));
                assert!(
                    (needs + used - 119.0).abs() < 0.01,
                    "{state}, {minute}: {needs} {used}"
                );
            }
            assert_eq!(runs.len(), 1);
            // It started again, and is not on yet.
            see(&mut runs, &mut one(state, at(70)), at(75));
            let (needs, _) = see(&mut runs, &mut one("Available", at(70)), at(80));
            assert!((needs - 24.0 + 1.0 / 3.0).abs() < 0.01, "{needs}");
            assert_eq!(runs.len(), 2);
        }
    }

    #[test]
    fn one_that_is_found_off_ran_for_as_long_as_it_can_have() {
        // The last look at it, when it was found off, and until when it counts.
        for (seen, off, until) in [(60, 75, 75), (60, 600, 90), (700, 1000, 720)] {
            let mut runs = Runs::new();
            for minute in (0..=seen).step_by(20) {
                see(&mut runs, &mut one("Available", at(0)), at(minute));
            }
            for minute in [off, off + 60] {
                let (_, used) = see(&mut runs, &mut one("Shutdown", at(0)), at(minute));
                let hours = f64::from(until) / 30.0;
                assert!((used - 95.0 - hours).abs() < 0.01, "{off}: {used}");
            }
        }
    }
}
