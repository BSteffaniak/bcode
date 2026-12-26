//! The `cron` trigger: a durable schedule.
//!
//! Configuration:
//!
//! * `schedule` (required): a cron expression with five fields (minute, hour, day of month,
//!   month, day of week) or six (seconds first), as `croner` reads it: `*/15 * * * *`,
//!   `0 9 * * MON-FRI`, `0 0 L * *`.
//! * `timezone`: an IANA zone such as `Europe/Berlin` the schedule is read in; UTC by default.
//! * `missed`: what happens to ticks that passed while no engine ran the binding:
//!   * `skip`: they are dropped;
//!   * `latest` (default): the newest of them fires once;
//!   * `all`: each fires, oldest first, up to `max_catch_up`.
//! * `max_catch_up`: the most missed ticks `all` fires (default 10, at most 1000); older ones
//!   are dropped.
//! * `grace_ms`: how late a tick may fire and still count as on time (default 60 000).
//!
//! The cursor is the last tick handled, as `{"last_tick_ms": <epoch ms>}`. A binding's first
//! start records the current time, so ticks before a binding existed are never missed ticks.
//! Each tick is one event whose identity is the tick's UTC time, such as
//! `2026-01-01T09:00:00Z`; its payload holds `scheduled_at`, `scheduled_at_ms`, `fired_at_ms`,
//! `missed` and `schedule`. Time is read and waited for only through the engine's clock.

use std::str::FromStr;

use async_trait::async_trait;
use bcode_workflow_models::Timestamp;
use chrono::{DateTime, SecondsFormat, TimeZone as _, Utc};
use chrono_tz::Tz;
use croner::Cron;
use croner::parser::CronParser;
use serde_json::{Value, json};

use super::{BoundTrigger, StopSignal, TriggerError, TriggerHandle, TriggerKind, TriggerSink};

/// Missed ticks `all` fires unless `max_catch_up` says otherwise.
const DEFAULT_MAX_CATCH_UP: u64 = 10;

/// How late a tick may fire and still be on time, unless `grace_ms` says otherwise.
const DEFAULT_GRACE_MS: u64 = 60_000;

/// What happens to ticks that passed while the binding was not running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissedPolicy {
    /// Drop them.
    Skip,
    /// Fire the newest once.
    Latest,
    /// Fire each, oldest first, up to the catch-up bound.
    All,
}

/// A parsed `cron` configuration.
#[derive(Debug, Clone)]
pub struct CronSchedule {
    pattern: String,
    cron: Cron,
    timezone: Tz,
    missed: MissedPolicy,
    max_catch_up: usize,
    grace_ms: u64,
}

/// One tick to fire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fire {
    /// When the tick was scheduled.
    pub tick: Timestamp,
    /// Whether it fires late, under the missed-tick policy.
    pub missed: bool,
}

/// The ticks to fire at one moment, and how far the cursor moves.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// Ticks to fire, oldest first.
    pub fires: Vec<Fire>,
    /// The newest tick that is due, fired or not.
    pub newest: Option<Timestamp>,
}

fn to_datetime(at: Timestamp, timezone: Tz) -> Option<DateTime<Tz>> {
    let millis = i64::try_from(at.0).ok()?;
    Utc.timestamp_millis_opt(millis)
        .single()
        .map(|utc| utc.with_timezone(&timezone))
}

fn to_timestamp(at: &DateTime<Tz>) -> Option<Timestamp> {
    u64::try_from(at.timestamp_millis()).ok().map(Timestamp)
}

impl CronSchedule {
    /// Parse a binding's configuration.
    ///
    /// # Errors
    ///
    /// * The schedule, timezone, policy or bounds are invalid.
    pub fn parse(config: &Value) -> Result<Self, String> {
        let pattern = config
            .get("schedule")
            .and_then(Value::as_str)
            .ok_or("a cron binding needs a schedule")?
            .to_owned();
        let cron = CronParser::new()
            .parse(&pattern)
            .map_err(|error| format!("invalid schedule {pattern:?}: {error}"))?;
        let timezone = match config.get("timezone").and_then(Value::as_str) {
            Some(name) => Tz::from_str(name).map_err(|_| format!("unknown timezone {name:?}"))?,
            None => Tz::UTC,
        };
        let missed = match config.get("missed").and_then(Value::as_str) {
            None | Some("latest") => MissedPolicy::Latest,
            Some("skip") => MissedPolicy::Skip,
            Some("all") => MissedPolicy::All,
            Some(other) => return Err(format!("unknown missed-tick policy {other:?}")),
        };
        let max_catch_up = config
            .get("max_catch_up")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_MAX_CATCH_UP);
        let max_catch_up = usize::try_from(max_catch_up)
            .ok()
            .filter(|bound| *bound >= 1)
            .ok_or("max_catch_up must be at least 1")?;
        let grace_ms = config
            .get("grace_ms")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_GRACE_MS);
        Ok(Self {
            pattern,
            cron,
            timezone,
            missed,
            max_catch_up,
            grace_ms,
        })
    }

    /// The first tick strictly after `at`, if the schedule has one.
    #[must_use]
    pub fn next_after(&self, at: Timestamp) -> Option<Timestamp> {
        let start = to_datetime(at, self.timezone)?;
        self.cron
            .find_next_occurrence(&start, false)
            .ok()
            .and_then(|next| to_timestamp(&next))
    }

    /// The newest `limit` ticks in `(after, now]`, oldest first.
    fn due(&self, after: Timestamp, now: Timestamp, limit: usize) -> Vec<Timestamp> {
        let mut ticks = Vec::new();
        let Some(mut cursor) = to_datetime(now, self.timezone) else {
            return ticks;
        };
        let mut inclusive = true;
        while ticks.len() < limit {
            let Ok(previous) = self.cron.find_previous_occurrence(&cursor, inclusive) else {
                break;
            };
            match to_timestamp(&previous) {
                Some(tick) if tick > after => ticks.push(tick),
                _ => break,
            }
            cursor = previous;
            inclusive = false;
        }
        ticks.reverse();
        ticks
    }

    /// What to fire at `now` when the last handled tick is `last`.
    #[must_use]
    pub fn plan(&self, last: Timestamp, now: Timestamp) -> Plan {
        let due = self.due(last, now, self.max_catch_up + 1);
        let Some(&newest) = due.last() else {
            return Plan::default();
        };
        let on_time = now.since(newest) <= self.grace_ms;
        let fires = match self.missed {
            MissedPolicy::Skip => on_time
                .then_some(Fire {
                    tick: newest,
                    missed: false,
                })
                .into_iter()
                .collect(),
            MissedPolicy::Latest => vec![Fire {
                tick: newest,
                missed: !on_time,
            }],
            MissedPolicy::All => {
                let missed_count = if on_time { due.len() - 1 } else { due.len() };
                let first = missed_count.saturating_sub(self.max_catch_up);
                due[first..]
                    .iter()
                    .map(|&tick| Fire {
                        tick,
                        missed: !(on_time && tick == newest),
                    })
                    .collect()
            }
        };
        Plan {
            fires,
            newest: Some(newest),
        }
    }

    fn event(&self, fire: Fire, now: Timestamp) -> Option<super::TriggerEvent> {
        let at = to_datetime(fire.tick, self.timezone)?;
        let id = at
            .with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Secs, true);
        Some(super::TriggerEvent::new(
            id,
            cursor(fire.tick),
            json!({
                "scheduled_at": at.to_rfc3339_opts(SecondsFormat::Secs, true),
                "scheduled_at_ms": fire.tick,
                "fired_at_ms": now,
                "missed": fire.missed,
                "schedule": self.pattern,
            }),
        ))
    }
}

fn cursor(tick: Timestamp) -> Value {
    json!({ "last_tick_ms": tick.0 })
}

fn last_tick(cursor: Option<&Value>) -> Option<Timestamp> {
    cursor
        .and_then(|cursor| cursor.get("last_tick_ms"))
        .and_then(Value::as_u64)
        .map(Timestamp)
}

/// The `cron` kind.
#[derive(Debug, Clone, Copy, Default)]
pub struct CronTrigger;

#[async_trait]
impl TriggerKind for CronTrigger {
    fn kind(&self) -> &'static str {
        "cron"
    }

    fn config_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["schedule"],
            "additionalProperties": false,
            "properties": {
                "schedule": {"type": "string", "minLength": 1},
                "timezone": {"type": "string", "minLength": 1},
                "missed": {"enum": ["skip", "latest", "all"]},
                "max_catch_up": {"type": "integer", "minimum": 1, "maximum": 1000},
                "grace_ms": {"type": "integer", "minimum": 0}
            }
        })
    }

    fn check_config(&self, config: &Value) -> Result<(), String> {
        CronSchedule::parse(config).map(|_| ())
    }

    async fn start(
        &self,
        binding: &BoundTrigger,
        cursor: Option<Value>,
        sink: TriggerSink,
    ) -> Result<TriggerHandle, TriggerError> {
        let schedule = CronSchedule::parse(&super::effective_config(&binding.binding))
            .map_err(TriggerError::Config)?;
        let last = last_tick(cursor.as_ref());
        Ok(TriggerHandle::spawn(move |stop| {
            run(schedule, last, sink, stop)
        }))
    }
}

async fn run(
    schedule: CronSchedule,
    last: Option<Timestamp>,
    sink: TriggerSink,
    mut stop: StopSignal,
) -> Result<(), TriggerError> {
    let mut last = if let Some(last) = last {
        last
    } else {
        let now = sink.now();
        sink.advance(cursor(now)).await?;
        now
    };
    loop {
        if stop.is_stopped() {
            return Ok(());
        }
        let now = sink.now();
        let plan = schedule.plan(last, now);
        for fire in &plan.fires {
            if stop.is_stopped() {
                return Ok(());
            }
            if let Some(event) = schedule.event(*fire, now) {
                sink.emit(event).await?;
                last = fire.tick;
            }
        }
        if let Some(newest) = plan.newest
            && newest > last
        {
            sink.advance(cursor(newest)).await?;
            last = newest;
        }
        let Some(next) = schedule.next_after(last.max(now)) else {
            return Ok(());
        };
        let clock = std::sync::Arc::clone(sink.clock());
        tokio::select! {
            () = stop.stopped() => return Ok(()),
            () = clock.sleep_until(next) => {}
        }
    }
}
