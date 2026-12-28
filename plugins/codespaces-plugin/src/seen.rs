//! What this computer saw codespaces use.
//!
//! GitHub's report of what was used comes late, also hours after a codespace is gone. An empty one says
//! nothing. So what was seen here counts as long as GitHub tells less.
use crate::{
    account::{remember_json, remembered},
    codespaces::{Codespace, Codespaces},
};
use chrono::{DateTime, Datelike as _, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
}

/// Seconds for which one counts as new.
const NEW: i64 = 1800;

/// By the name of the codespace and its start.
type Runs = BTreeMap<String, Run>;

fn month_begins(now: DateTime<Utc>) -> i64 {
    let first = now.date_naive().with_day(1).unwrap_or_default();
    first.and_time(chrono::NaiveTime::MIN).and_utc().timestamp()
}

impl Codespaces {
    fn runs(&self) -> Runs {
        remembered(&self.home.join("seen.json")).unwrap_or_default()
    }

    /// Note which of these run now.
    pub fn see(&self, all: &[Codespace]) {
        let now = Utc::now();
        let running = all.iter().filter_map(|one| {
            let from = one.runs_since()?.timestamp();
            let payer = one.billable_owner.as_ref().map(|owner| owner.login.clone());
            let is_new = now.timestamp() - from < NEW && from >= month_begins(now);
            let told = is_new.then(|| self.told_last(payer.as_deref(), now));
            let run = Run {
                told: told.flatten().unwrap_or_default(),
                payer,
                cores: one.cores()?,
                from,
                until: now.timestamp(),
            };
            Some((format!("{} {from}", one.name), run))
        });
        let mut running = running.peekable();
        if running.peek().is_none() {
            return;
        }
        let mut runs = self.runs();
        runs.retain(|_, run| run.until >= month_begins(now));
        for (name, run) in running {
            let told = runs.get(&name).map_or(run.told, |before| before.told);
            runs.insert(name, Run { told, ..run });
        }
        remember_json(&self.home.join("seen.json"), &runs);
    }

    /// Core-hours that an account used this month at least, by what was seen here.
    #[allow(clippy::cast_precision_loss)] // They are seconds of a month.
    pub fn seen(&self, login: &str, now: DateTime<Utc>) -> f64 {
        let month = month_begins(now);
        let runs = self.runs();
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
}
