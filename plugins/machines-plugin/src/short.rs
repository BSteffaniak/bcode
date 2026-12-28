//! What a machine has too little of: memory or disk.
//!
//! Each look at a machine tells what is in use there (see `used.sh`), whoever looks and why, so that
//! this asks for nothing more. A machine is short of memory when programs were killed for lack of it
//! again and again, or when everything there waited for it for minutes. What was killed at one time may
//! have been one test that takes all there is, so that is only told. Memory that is only in use, or that
//! holds files, is no reason: Linux uses all there is.
use crate::{placement::used::Reading, record};
use serde::{Deserialize, Serialize};

/// For how long a killed program counts, in seconds. The work that needs so much may come again.
const REMEMBERED: u64 = 24 * 60 * 60;
/// The same for memory that everything waited for.
const WAITED: u64 = 60 * 60;
/// One that was killed before the first look counts when the machine has run for no longer than this,
/// in seconds. Otherwise nobody knows when that was.
const NEW: f64 = 60.0 * 60.0;
/// So many times programs have to be killed.
const OFTEN: u32 = 2;
/// What was killed within so many seconds counts once, however many looks saw it. The looks of the
/// background are a little further apart.
const APART: u64 = 4 * 60;
/// Everything there waited for memory for so much of five minutes, in percent.
const LONG: f64 = 10.0;
/// And so much of it was in use, without what only holds files.
const NEARLY_ALL: f64 = 0.9;
/// A disk with less than this free is full, unless that is still a tenth of it.
const LITTLE_DISK: f64 = 3e9;

/// What the looks at a machine told about this.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Short {
    /// How much memory it really has, in bytes, and how large its disk is.
    pub memory: Option<f64>,
    pub disk: Option<f64>,
    /// How many programs it counted as killed for lack of memory at the last look.
    counted: Option<f64>,
    /// How many were killed since this counts, and when the last one was seen.
    killed: f64,
    killed_at: Option<u64>,
    /// How many times that was, each some minutes after the one before.
    times: u32,
    /// When the last of these was seen, and whether a look since then was so late that whatever is killed
    /// after it is another time.
    counted_at: Option<u64>,
    is_over: bool,
    /// When everything there was last seen to wait for memory.
    waited_at: Option<u64>,
    is_full: bool,
}

/// What it needs more of.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Lacks {
    pub memory: bool,
    pub disk: bool,
}

impl Lacks {
    pub const fn any(self) -> bool {
        self.memory || self.disk
    }
}

/// An amount of memory or disk for people.
pub fn gigabytes(bytes: f64) -> String {
    let told = format!("{:.1}", bytes / 1e9);
    format!("{} GB", told.strip_suffix(".0").unwrap_or(&told))
}

impl Short {
    /// What a look adds to what earlier ones told.
    #[must_use]
    pub fn after(mut self, reading: &Reading, now: u64) -> Self {
        if let Some(killed) = reading.killed {
            let is_new = reading.seconds.is_some_and(|seconds| seconds <= NEW);
            let new = match self.counted {
                // It counts from the beginning when it started again.
                Some(before) if killed < before => killed,
                Some(before) => killed - before,
                None if is_new => killed,
                None => 0.0,
            };
            if new > 0.0 {
                if !self.was_killed(now) {
                    self.killed = 0.0;
                    self.times = 0;
                }
                if self.times == 0 || self.is_over {
                    self.times += 1;
                    self.counted_at = Some(now);
                    self.is_over = false;
                }
                self.killed += new;
                self.killed_at = Some(now);
            }
            self.is_over |= self.counted_at.is_some_and(|at| now >= at + APART);
            self.counted = Some(killed);
        }
        if let Some((all, used)) = reading.memory {
            self.memory = Some(all);
            if used >= all * NEARLY_ALL && reading.waited.is_some_and(|waited| waited >= LONG) {
                self.waited_at = Some(now);
            }
        }
        if let Some((all, used)) = reading.disk_of.zip(reading.disk) {
            self.disk = Some(all);
            let free = all - used;
            self.is_full = free < LITTLE_DISK && free < all / 10.0;
        }
        self
    }

    fn was_killed(&self, now: u64) -> bool {
        self.killed_at.is_some_and(|at| now < at + REMEMBERED)
    }

    pub fn lacks(&self, now: u64) -> Lacks {
        let waited = self.waited_at.is_some_and(|at| now < at + WAITED);
        Lacks {
            memory: self.was_killed(now) && self.times >= OFTEN || waited,
            disk: self.is_full,
        }
    }

    /// What was seen, in one sentence without its end, with how much there really is. That may not be
    /// enough for another size.
    pub fn told(&self, now: u64) -> Option<String> {
        let lacks = self.lacks(now);
        let of = |bytes: Option<f64>| bytes.map_or_else(String::new, gigabytes);
        let memory = if self.was_killed(now) {
            let programs = if self.killed > 1.0 {
                format!("{} programs were", self.killed)
            } else {
                "a program was".to_owned()
            };
            Some(format!(
                "{programs} killed for lack of memory, of which it has {}",
                of(self.memory)
            ))
        } else {
            (lacks.memory).then(|| {
                format!(
                    "everything there waits for memory, of which it has {}",
                    of(self.memory)
                )
            })
        };
        let disk = (lacks.disk).then(|| format!("its disk of {} is full", of(self.disk)));
        let told: Vec<_> = memory.into_iter().chain(disk).collect();
        (!told.is_empty()).then(|| told.join(", and "))
    }

    pub fn load(provider: &str, id: &str) -> Self {
        let text = std::fs::read(record::short_file(provider, id));
        (text.ok())
            .and_then(|text| serde_json::from_slice(&text).ok())
            .unwrap_or_default()
    }

    fn save(&self, provider: &str, id: &str) -> Result<(), String> {
        let text = serde_json::to_vec(self).map_err(|error| error.to_string())?;
        std::fs::write(record::short_file(provider, id), text).map_err(|error| error.to_string())
    }
}

#[cfg(not(test))]
pub fn now() -> u64 {
    crate::cli::now()
}

#[cfg(test)]
thread_local! {
    /// The time in this test, where it has its own.
    pub static CLOCK: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub fn now() -> u64 {
    CLOCK.get().unwrap_or_else(crate::cli::now)
}

/// Note what a look at a machine told. One that this computer does not know leaves nothing here.
pub fn note(provider: &str, id: &str, reading: &Reading, now: u64) {
    let before = Short::load(provider, id);
    let after = before.clone().after(reading, now);
    if before != after && record::is_known(provider, id) {
        // Without it, a later look tells the same.
        let _ = after.save(provider, id);
    }
}

/// It has another size now, so that what was seen before says nothing about it.
pub fn forget(provider: &str, id: &str) {
    let _ = std::fs::remove_file(record::short_file(provider, id));
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    /// 100 GB of disk and 8 GB of memory, in KB.
    fn reading(disk: u64, memory: u64, up: u64, killed: &str, waited: &str) -> Reading {
        let line =
            format!("used 97656250 {disk} 7812500 {memory} 3 4 36000 {up} {killed} {waited}");
        Reading::read(&line).expect("told")
    }

    fn killed(count: u64, up: u64) -> Reading {
        reading(1, 1000, up, &count.to_string(), "0.00")
    }

    #[test]
    fn a_program_that_is_killed_for_lack_of_memory_is_noticed() {
        let first = Short::default().after(&killed(0, 50_000), NOW);
        assert_eq!(
            (first.lacks(NOW), first.told(NOW)),
            (Lacks::default(), None)
        );
        let one = first.after(&killed(1, 50_300), NOW + 300);
        let told = "a program was killed for lack of memory, of which it has 8 GB";
        assert_eq!(one.told(NOW + 300).as_deref(), Some(told));
        assert!(!one.lacks(NOW + 300).any(), "it may have been one test");
        // The number stays the same, and so does what is known.
        let same = one.after(&killed(1, 50_600), NOW + 600);
        assert_eq!(same.told(NOW + 600).as_deref(), Some(told));
        let more = same.after(&killed(3, 50_900), NOW + 900);
        assert!(
            more.told(NOW + 900)
                .is_some_and(|it| it.starts_with("3 programs were"))
        );
        assert!(more.lacks(NOW + 900).memory, "it happens again and again");
        assert!(!more.lacks(NOW + 900 + REMEMBERED).any());
        // It started again, and counts from the beginning.
        let later = NOW + 2 * REMEMBERED;
        let again = more.clone().after(&killed(2, 100), later);
        assert!(
            again
                .told(later)
                .is_some_and(|it| it.starts_with("2 programs"))
        );
        assert!(!again.lacks(later).any(), "what was before does not count");
        assert!(!more.after(&killed(0, 100), later).lacks(later).any());
    }

    #[test]
    fn one_run_is_one_time_however_often_anybody_looks() {
        // The panel looks every few seconds while a test has its programs killed.
        let mut short = Short::default().after(&killed(0, 50_000), NOW);
        for look in 1..=20 {
            short = short.after(&killed(look, 50_000 + look * 5), NOW + look * 5);
        }
        assert!(!short.lacks(NOW + 100).any());
        // It ends right after a look, and nobody knows how long after that the last one was killed.
        short = short.after(&killed(21, 50_400), NOW + 400);
        assert!(!short.lacks(NOW + 400).any());
        // The same comes again later.
        short = short.after(&killed(21, 50_700), NOW + 700);
        short = short.after(&killed(22, 50_705), NOW + 705);
        assert!(short.lacks(NOW + 705).memory);
        let told = short.told(NOW + 705).expect("told");
        assert!(told.starts_with("22 programs were killed"), "{told}");
    }

    #[test]
    fn what_was_killed_long_ago_is_no_news() {
        let old = Short::default().after(&killed(5, 500_000), NOW);
        assert_eq!(old.told(NOW), None);
        let new = Short::default().after(&killed(1, 600), NOW);
        assert!(new.told(NOW).is_some());
    }

    #[test]
    fn memory_that_is_only_in_use_is_enough() {
        // Nearly all is in use, but nothing waits.
        let full = Short::default().after(&reading(1, 7_800_000, 9000, "0", "0.40"), NOW);
        assert!(!full.lacks(NOW).any());
        // Something waits, as files are read again and again, but memory is free.
        let files = Short::default().after(&reading(1, 2_000_000, 9000, "0", "50.00"), NOW);
        assert!(!files.lacks(NOW).any());
        let short = Short::default().after(&reading(1, 7_500_000, 9000, "0", "31.50"), NOW);
        assert_eq!(
            short.told(NOW).as_deref(),
            Some("everything there waits for memory, of which it has 8 GB")
        );
        assert!(!short.lacks(NOW + WAITED).any());
        // What a machine does not tell is no reason either.
        let nothing = Reading::read("used - - - - - - - - - -").expect("told");
        assert_eq!(Short::default().after(&nothing, NOW), Short::default());
    }

    #[test]
    fn a_full_disk_is_noticed_until_there_is_room() {
        let full = Short::default().after(&reading(96_000_000, 1, 1, "0", "-"), NOW);
        assert_eq!(
            full.told(NOW).as_deref(),
            Some("its disk of 100 GB is full")
        );
        let free = full.after(&reading(90_000_000, 1, 1, "0", "-"), NOW);
        assert!(!free.lacks(NOW).any());
    }
}
