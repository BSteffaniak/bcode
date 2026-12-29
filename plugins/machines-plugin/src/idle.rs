//! How long nobody has used a machine. One that Bcode made stops after a while without use, and
//! starts again when it is used. That is up to each provider's abilities, never to its name.
//!
//! The process in the background (see `carry`) looks at each machine now and then, and notes here
//! what it saw. Whatever a look cannot tell counts as use.
use crate::{
    record,
    rest::LOOK,
    work::{InUse, LookedOver},
};
use serde::{Deserialize, Serialize};

/// Minutes without use after which a machine stops, unless it is configured.
pub const USUAL_MINUTES: u64 = 30;
/// Longest time between two looks of which the second still tells what was in between, in seconds.
/// This computer may have slept.
const GAP: u64 = 3 * LOOK;
/// How much of one processor may be in use on a machine where nothing happens, in percent. The
/// services of a provider need some of it always, and a build or a test much more.
const QUIET: u64 = 25;

/// What the looks at a machine came to.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Idle {
    /// UNIX-seconds time since which nobody has used it.
    pub since: u64,
    /// When it was last looked at.
    pub seen: u64,
    /// The time that its processors had worked for then, in hundredths of a second.
    pub worked: Option<u64>,
    /// When a session there had last changed, by the clock there.
    pub changed: u64,
}

impl Idle {
    /// What this look at a machine tells, after an earlier one. This computer used it last at
    /// `used`.
    pub fn after(before: Option<&Self>, looked: &LookedOver, used: u64, now: u64) -> Self {
        let was_quiet = |before: &&Self| {
            let passed = now.checked_sub(before.seen).filter(|passed| *passed <= GAP);
            // Its processors count from the beginning when it started again.
            let worked = (looked.worked_before.zip(before.worked))
                .and_then(|(now, then)| now.checked_sub(then));
            passed
                .zip(worked)
                .is_some_and(|(passed, worked)| worked <= passed.max(1) * QUIET)
                && before.changed == looked.changed
        };
        let since = before
            .filter(|_| is_unused(looked))
            .filter(was_quiet)
            .map_or(now, |before| before.since.max(used).min(now));
        Self {
            since,
            seen: now,
            worked: looked.worked_after,
            changed: looked.changed,
        }
    }

    /// Whether a look that waited for so many seconds still finds a machine without use.
    pub fn goes_on(&self, looked: &LookedOver, pause: u64) -> bool {
        is_unused(looked)
            && self.changed == looked.changed
            && (looked.worked_meanwhile).is_some_and(|worked| worked <= pause.max(1) * QUIET)
    }

    pub fn load(provider: &str, id: &str) -> Option<Self> {
        let text = std::fs::read(record::idle_file(provider, id)).ok()?;
        serde_json::from_slice(&text).ok()
    }

    pub fn save(&self, provider: &str, id: &str) -> Result<(), String> {
        let text = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        std::fs::write(record::idle_file(provider, id), text).map_err(|error| error.to_string())
    }

    /// The time without use begins again.
    pub fn forget(provider: &str, id: &str) {
        let _ = std::fs::remove_file(record::idle_file(provider, id));
    }
}

/// Whether nobody uses a machine at this moment, as far as its sessions, terminals and commands tell.
fn is_unused(looked: &LookedOver) -> bool {
    looked.is_known
        && !looked.has_terminal
        && looked.commands.is_empty()
        && looked.in_use == InUse::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    /// Nothing happens there, and the processors had worked for so long.
    fn quiet(worked: u64) -> LookedOver {
        LookedOver {
            is_known: true,
            worked_before: Some(worked),
            worked_after: Some(worked + 500),
            ..LookedOver::default()
        }
    }

    fn since(looked: &LookedOver, used: u64, passed: u64) -> u64 {
        let before = Idle {
            since: NOW - 1000,
            seen: NOW,
            worked: Some(7000),
            changed: 0,
        };
        let now = NOW + passed;
        let idle = Idle::after(Some(&before), looked, used, now);
        assert_eq!((idle.seen, idle.worked), (now, looked.worked_after));
        idle.since
    }

    #[test]
    fn use_of_any_kind_begins_the_time_again() {
        let now = NOW + LOOK;
        let calm = quiet(7000 + LOOK * QUIET);
        assert_eq!(since(&calm, 0, LOOK), NOW - 1000);
        assert_eq!(Idle::after(None, &calm, 0, now).since, now, "the first");

        let builds = quiet(7000 + LOOK * QUIET + 1);
        assert_eq!(since(&builds, 0, LOOK), now);
        assert_eq!(since(&quiet(6999), 0, LOOK), now, "it started again");
        assert_eq!(since(&calm, 0, GAP + 1), NOW + GAP + 1, "nobody looked");

        // Whatever the clock there says.
        for changed in [7, NOW + 7, NOW * 2] {
            let changed = LookedOver {
                changed,
                ..calm.clone()
            };
            assert_eq!(since(&changed, 0, LOOK), now);
        }
        assert_eq!(since(&calm, NOW + 9, LOOK), NOW + 9, "from this computer");

        let id = "6e1d0c1a-0a55-4a52-8a3c-0d9f6f3b7a10".parse().expect("id");
        let mut works = calm.clone();
        works.in_use.working.push(id);
        let mut shown = calm.clone();
        shown.in_use.shown = Some(id);
        let mut limited = calm.clone();
        limited
            .in_use
            .limited
            .push(crate::work::Limited { id, until: 0 });
        let terminal = LookedOver {
            has_terminal: true,
            ..calm.clone()
        };
        let command = LookedOver {
            commands: vec![9],
            ..calm.clone()
        };
        let unknown = LookedOver {
            is_known: false,
            ..calm.clone()
        };
        let uncounted = LookedOver {
            worked_before: None,
            ..calm
        };
        for used in [works, shown, limited, terminal, command, unknown, uncounted] {
            assert_eq!(since(&used, 0, LOOK), now, "{used:?}");
        }
    }
}
