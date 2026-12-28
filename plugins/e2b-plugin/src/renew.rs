//! The end of a machine that comes while an agent works there: the service would pause it, with the
//! agent in the middle of something. Whoever is connected says so, or asks for more time where the user
//! wants that.
use crate::{
    config::PLUGIN_ID,
    envd::Envd,
    place::{Place, Sandbox, now, seconds},
    service::{Failure, NOT_FOUND},
};
use std::time::Duration;
use tokio::sync::{oneshot, watch};

/// So long before the end it is looked at, in seconds. Bcode looks at each machine every five minutes.
pub const BEFORE: u64 = 15 * 60;
/// So long before the end nothing is asked there any more, in seconds. A question that arrives after a
/// pause wakes the machine at some services.
pub const LEAST: u64 = 90;
/// How much time a machine gets at once, in seconds.
const STEP: u64 = 3600;
/// Between two looks, in seconds.
const AGAIN: u64 = 4 * 60;
/// So long before the end is the last look that asks something there, in seconds. It has to be done
/// before [`LEAST`]. What begins after it is not seen any more.
const FINAL: u64 = LEAST + 30;
/// Before looking again after a look that failed. Nothing may be known of the end yet.
const RETRY: Duration = Duration::from_mins(1);
/// After the end until it is looked at, in seconds. Pausing takes a moment.
const LATER: u64 = 10;
/// The longest time without a look, in seconds. A clock may have stood still, as in a computer that slept.
const LONGEST: u64 = 15 * 60;
const SCRIPT: &str = include_str!("renew.sh");

/// Looks after the end of one machine.
pub struct Renewal {
    pub place: Place,
    pub envd: Envd,
    pub id: String,
    /// How long it waits after a look that failed.
    pub retry: Duration,
}

/// What one look at a machine came to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Look {
    /// It does not run, or is gone.
    Over,
    /// It is about to stop, unless somebody gives it time. Nothing is asked there any more.
    Last { ends: u64 },
    /// Its end is not near.
    Early { ends: u64 },
    /// No agent works there.
    Idle { ends: u64 },
    /// It goes on until then.
    Renewed { ends: u64 },
    /// An agent works there, and it is paused all the same, for the reason that the user is told.
    Ends { ends: u64, says: String },
}

impl Look {
    /// In how many seconds from `now` it is looked at again, if at all.
    fn next(&self, now: u64) -> Option<u64> {
        // By then it is paused, or somebody gave it time.
        let after = |ends: u64| ends.saturating_sub(now) + LATER;
        match *self {
            Self::Over => None,
            Self::Early { ends } | Self::Renewed { ends } => {
                Some(ends.saturating_sub(now + BEFORE).clamp(1, LONGEST))
            }
            Self::Last { ends } => Some(after(ends)),
            Self::Idle { ends } | Self::Ends { ends, .. } => {
                Some(match ends.saturating_sub(now + FINAL) {
                    0 => after(ends),
                    left => left.min(AGAIN),
                })
            }
        }
    }
}

pub fn is_near(ends: u64) -> bool {
    ends <= now() + BEFORE
}

impl Renewal {
    pub const fn new(place: Place, envd: Envd, id: String) -> Self {
        Self {
            place,
            envd,
            id,
            retry: RETRY,
        }
    }

    /// The machine as the service tells of it now, when it runs until some time.
    async fn running(&self) -> Result<Option<(Sandbox, u64)>, Failure> {
        let sandbox = match self.place.sandbox(&self.id).await {
            Err(failure) if failure.code == NOT_FOUND => return Ok(None),
            sandbox => sandbox?,
        };
        let ends = sandbox.ends();
        Ok(ends.map(|ends| (sandbox, ends)))
    }

    /// Look at the machine once, and give it more time if an agent works there and it may have more.
    ///
    /// # Errors
    /// The service or the machine cannot be asked.
    pub async fn look(&self) -> Result<Look, String> {
        let told = |failure: Failure| failure.message;
        // Nothing that is known from before counts: somebody may have paused it or given it time.
        let Some((sandbox, ends)) = self.running().await.map_err(told)? else {
            return Ok(Look::Over);
        };
        if !is_near(ends) {
            return Ok(Look::Early { ends });
        }
        if ends <= now() + LEAST {
            return Ok(Look::Last { ends });
        }
        let most = seconds(self.place.entry.renew_hours);
        let status = self.envd.status(&command(ends, most)).await;
        let status = status.map_err(|broken| broken.to_string())?;
        if !matches!(status, 0 | 3) {
            return Ok(Look::Idle { ends });
        }
        // That took a moment, in which the same may have happened.
        let Some((_, still)) = self.running().await.map_err(told)? else {
            return Ok(Look::Over);
        };
        if still != ends {
            return Ok(Look::Early { ends: still });
        }
        let more = self.place.granted((ends + STEP).saturating_sub(now()));
        // The plan may not let it run for so long at once. An earlier end is never set.
        let renewed = now() + more;
        if status == 3 || renewed <= ends {
            let says = self.ending(&sandbox, ends, None);
            return Ok(Look::Ends { ends, says });
        }
        match self.place.set_time(&self.id, more).await {
            Ok(()) => Ok(Look::Renewed { ends: renewed }),
            Err(failure) => {
                let says = self.ending(&sandbox, ends, Some(&failure));
                Ok(Look::Ends { ends, says })
            }
        }
    }

    fn ending(&self, sandbox: &Sandbox, ends: u64, refused: Option<&Failure>) -> String {
        let (name, entry) = (sandbox.name(), &self.place.entry);
        let minutes = ends.saturating_sub(now()) / 60;
        let id = &entry.id;
        let how = match refused {
            Some(failure) => format!("It gets no more time: {}", failure.message),
            None if entry.renew_hours > 0.0 => {
                "That is all the time that `renew_hours` or your plan lets it have".to_owned()
            }
            None => format!(
                "To let machines go on by themselves while an agent works, set `renew_hours` in \
                 [plugins.config.\"{PLUGIN_ID}\".entries.{id}]"
            ),
        };
        format!(
            "an agent still works on {name}, which is paused within {minutes} minutes. `bcode machine \
             extend {id}/{name}` gives it more time, and after a pause `bcode machine start \
             {id}/{name}` lets the agent go on. {how}."
        )
    }

    /// Look until the machine does not run any more. What failed may work the next time. `looked` hears
    /// of the first look, and `says` has what the user is to know as of the last.
    pub async fn keep(self, looked: oneshot::Sender<()>, says: watch::Sender<Option<String>>) {
        let mut looked = Some(looked);
        loop {
            let found = self.look().await;
            // One that failed, or that asked nothing, tells nothing new.
            if !matches!(found, Err(_) | Ok(Look::Last { .. })) {
                let _ = says.send(match &found {
                    Ok(Look::Ends { says, .. }) => Some(says.clone()),
                    _ => None,
                });
            }
            if let Some(looked) = looked.take() {
                let _ = looked.send(());
            }
            let wait = match found {
                Err(_) => self.retry,
                Ok(look) => match look.next(now()) {
                    Some(wait) => Duration::from_secs(wait),
                    None => return,
                },
            };
            tokio::time::sleep(wait).await;
        }
    }
}

fn command(ends: u64, most: u64) -> String {
    let script = SCRIPT.replace('\'', r"'\''");
    format!("exec sh -c '{script}' bcode-renew {ends} {most} {STEP}")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{os::unix::fs::PermissionsExt as _, path::Path, process::Command};

    const ID: &str = "0191d3a4-0000-7000-8000-000000000001";

    /// Whether a machine with this home and this work gets more time.
    fn renews(home: &Path, doing: &str, ends: u64, most: u64) -> bool {
        answers(home, doing, ends, most) == 0
    }

    fn answers(home: &Path, doing: &str, ends: u64, most: u64) -> i32 {
        let bin = home.join(".local/bin");
        std::fs::create_dir_all(&bin).expect("directory");
        let bcode = bin.join("bcode");
        let text = format!(
            "#!/bin/sh\ncase \"$2\" in\nlist) echo '{{\"id\":\"{ID}\"}}' ;;\n\
             status) printf '%s\\t{doing}\\n' \"$3\" ;;\nesac\n"
        );
        std::fs::write(&bcode, text).expect("written");
        std::fs::set_permissions(&bcode, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let path = std::env::var("PATH").expect("PATH");
        let status = Command::new("sh")
            .args(["-c", &command(ends, most)])
            .env_clear()
            .env("HOME", home)
            // Not the one of whoever tests this.
            .env("PATH", format!("{}:{path}", bin.display()))
            .status();
        status.expect("sh").code().expect("a status")
    }

    #[test]
    fn the_last_look_is_shortly_before_nothing_is_asked_any_more() {
        let ends = 100_000;
        for look in [
            Look::Idle { ends },
            Look::Ends {
                ends,
                says: "it gets no more time".to_owned(),
            },
        ] {
            // Whenever somebody connects.
            for first in LEAST + 1..=BEFORE {
                let mut now = ends - first;
                let mut last = now;
                while now < ends {
                    last = now;
                    let wait = look.next(now).expect("another look");
                    assert!(wait > 0);
                    now += wait;
                }
                let left = ends - last;
                assert!(left > LEAST && left <= first.min(FINAL), "{first}: {left}");
            }
        }
    }

    #[test]
    fn only_work_gets_more_time_and_never_without_an_end() {
        let home = tempfile::tempdir().expect("directory");
        let home = home.path();
        for idle in ["done", "waits for you", "waits for a usage limit"] {
            assert!(!renews(home, idle, 10_000, 7200), "{idle}");
        }
        // Whoever gives nothing still hears that one works.
        assert_eq!(answers(home, "working", 10_000, 0), 3);
        assert_eq!(answers(home, "done", 10_000, 0), 1);
        assert!(renews(home, "working", 10_000, 7200));
        assert!(renews(home, "working", 13_600, 7200));
        assert!(!renews(home, "working", 17_200, 7200), "that is all");
        // Somebody asked for more, from where it counts again.
        assert!(renews(home, "working", 50_000, 7200));
        // What the service did not give does not count.
        assert!(renews(home, "working", 50_000, 7200));
        assert!(!renews(home, "working", 90_000, 1800), "less than one step");
    }
}
