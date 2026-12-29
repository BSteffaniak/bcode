//! What earlier tasks of a project used of their machines, which tells the size for the next one.
use super::starts::{Start, State};
use serde::{Deserialize, Serialize};

/// The script that tells what is in use on a machine. It defines `used`.
pub const SCRIPT: &str = include_str!("../used.sh");

const GB: f64 = 1e9;
/// How many of the last tasks count.
const LAST: u32 = 6;
/// How many of them have to be known before a smaller size is thought of.
const ENOUGH: u32 = 3;
/// How often memory has to be looked at before it is known how much a task needs. Nothing counts its
/// highest use, as it does for the processors.
const LOOKS: u32 = 3;
/// Whoever uses more of its memory than this may need more.
const NEARLY_ALL: f64 = 0.9;

/// What one look at a machine told. What it did not tell is absent.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Reading {
    /// How large its disk is.
    pub disk_of: Option<f64>,
    pub disk: Option<f64>,
    /// How much memory it has, and how much is in use. Files that are only kept there do not count.
    pub memory: Option<(f64, f64)>,
    load: Option<f64>,
    processors: Option<f64>,
    /// How many processors worked since it started, on average.
    average: Option<f64>,
    /// How many programs were killed for lack of memory since it started.
    pub killed: Option<f64>,
    /// For how many seconds it has run.
    pub seconds: Option<f64>,
    /// The part of the last five minutes in which everything waited for memory, in percent.
    pub waited: Option<f64>,
}

impl Reading {
    /// Find it among what a look printed.
    pub fn read(output: &str) -> Option<Self> {
        let mut lines = output.lines().rev();
        let line = lines.find_map(|line| {
            let line = line.trim();
            line.strip_prefix("--- ")
                .unwrap_or(line)
                .strip_prefix("used ")
        })?;
        let mut numbers = line.split_whitespace().map(|word| {
            let number = word.parse::<f64>().ok();
            number.filter(|number| number.is_finite() && *number >= 0.0)
        });
        let mut next = || numbers.next().flatten();
        let bytes = |kilobytes: f64| kilobytes * 1024.0;
        let (disk_of, disk) = (next().map(bytes), next().map(bytes));
        let (memory, in_use) = (next().map(bytes), next().map(bytes));
        let (load, processors) = (next(), next().filter(|count| *count > 0.0));
        let (worked, seconds) = (next(), next().filter(|seconds| *seconds > 0.0));
        let (killed, waited) = (next(), next());
        Some(Self {
            disk_of,
            disk,
            memory: memory.zip(in_use),
            load,
            processors,
            average: worked
                .zip(seconds)
                .map(|(worked, all)| worked / 100.0 / all),
            killed,
            seconds,
            waited,
        })
    }
}

/// What the tasks on one machine used at most, as far as looks told it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Used {
    /// How many looks told of its memory.
    pub looks: u32,
    pub processors: Option<f64>,
    /// How many processors worked, on average since it started.
    pub average: Option<f64>,
    pub memory_bytes: Option<f64>,
    /// How much there is.
    pub memory_of: Option<f64>,
    pub ran_out: bool,
    pub disk_bytes: Option<f64>,
    /// So much memory did at last, as a task had too little before.
    pub wished: Option<f64>,
    /// How many tasks came after that one.
    pub since: u32,
}

fn most(one: Option<f64>, other: Option<f64>) -> Option<f64> {
    one.into_iter().chain(other).reduce(f64::max)
}

impl Used {
    pub fn add(&mut self, reading: Reading) {
        // Programs that want to run do not take more processors than there are.
        let load = reading.load.zip(reading.processors);
        let load = load.map(|(load, all)| load.min(all));
        self.processors = most(self.processors, most(load, reading.average));
        self.average = reading.average.or(self.average);
        self.disk_bytes = most(self.disk_bytes, reading.disk);
        if let Some((all, used)) = reading.memory {
            self.looks += 1;
            self.memory_bytes = most(self.memory_bytes, Some(used));
            self.memory_of = Some(all);
        }
        self.ran_out |= reading.killed.is_some_and(|killed| killed > 0.0);
    }

    /// The memory that would have done, where this was too little.
    fn wishes(&self) -> Option<f64> {
        let more = self.memory_bytes.zip(self.memory_of);
        let more = more.filter(|(used, all)| self.ran_out || *used > *all * NEARLY_ALL);
        most(more.map(|(_, all)| all * 2.0), self.wished)
    }

    /// What was used of a machine that has another size now says little about this one. It got so much
    /// memory, if that was what a task lacked.
    #[must_use]
    pub fn with_another_size(&self, wished: Option<f64>) -> Self {
        Self {
            wished: most(self.wished.filter(|_| wished.is_some()), wished),
            disk_bytes: self.disk_bytes,
            ..Self::default()
        }
    }

    /// Another task begins. What one task lacked is no reason forever, if those after it did with half
    /// of that.
    pub fn next_task(&mut self) {
        self.since += 1;
        let half = self.wished.map(|wished| wished / 2.0);
        let is_enough = self.memory_bytes.zip(half);
        if self.since > ENOUGH && is_enough.is_some_and(|(used, half)| used <= half) {
            self.wished = None;
        }
    }
}

/// What a project's last tasks used, for the next one.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Earlier {
    pub tasks: u32,
    /// The most that any of them used, unless that is not known of one.
    pub processors: Option<f64>,
    pub memory_gb: Option<f64>,
    pub disk_gb: Option<f64>,
    /// How many processors worked, on average.
    pub average: Option<f64>,
    /// So much memory is wished for, as one of them had too little.
    pub wants_memory_gb: Option<f64>,
}

impl Earlier {
    /// Of the last tasks of this project with this profile. Without any that is known, nothing.
    pub fn of(starts: &[Start], repository: Option<&str>, profile: Option<&str>) -> Option<Self> {
        let repository = repository?;
        let is_one = |start: &&Start| {
            start.state == State::Done
                && start.repository.as_deref() == Some(repository)
                && start.profile.as_deref() == profile
                && start.tasks > 0
        };
        let mut tasks = 0;
        let mut last = Vec::new();
        for start in starts.iter().rev().filter(is_one) {
            // Nobody looked at it.
            let Some(used) = &start.used else {
                continue;
            };
            if tasks >= LAST {
                break;
            }
            tasks += start.tasks;
            last.push(used);
        }
        if last.is_empty() {
            return None;
        }
        // One of which it is not known may have used all.
        let all = |of: &dyn Fn(&Used) -> Option<f64>| {
            let each = last.iter().map(|used| of(used));
            each.reduce(|one, other| Some(one?.max(other?))).flatten()
        };
        let averages: Vec<_> = last.iter().filter_map(|used| used.average).collect();
        let count = u32::try_from(averages.len()).unwrap_or(u32::MAX);
        Some(Self {
            tasks,
            processors: all(&|used| used.processors),
            memory_gb: all(&|used| {
                let known = used.memory_bytes.filter(|_| used.looks >= LOOKS);
                known.map(|bytes| bytes / GB)
            }),
            disk_gb: all(&|used| used.disk_bytes.map(|bytes| bytes / GB)),
            average: (count > 0).then(|| averages.iter().sum::<f64>() / f64::from(count)),
            wants_memory_gb: last
                .iter()
                .filter_map(|used| used.wishes())
                .reduce(f64::max)
                .map(|bytes| bytes / GB),
        })
    }

    /// Whether so much is more than enough, by a clear margin.
    pub fn is_ample(
        &self,
        processors: Option<f64>,
        memory_gb: Option<f64>,
        disk_gb: Option<f64>,
    ) -> bool {
        let half = |used: Option<f64>, there: Option<f64>| {
            used.zip(there)
                .is_some_and(|(used, there)| used <= there / 2.0)
        };
        self.tasks >= ENOUGH
            && self.wants_memory_gb.is_none()
            && half(self.processors, processors)
            && half(self.memory_gb, memory_gb)
            && half(self.disk_gb, disk_gb)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(memory: u64, load: &str) -> Reading {
        // 100 GB and 8 GB in KB.
        let line = format!("--- used 97656250 9765625 7812500 {memory} {load} 4 36000 3600 0");
        Reading::read(&line).expect("told")
    }

    fn done(repository: &str, used: Option<Used>) -> Start {
        Start {
            state: State::Done,
            repository: Some(repository.to_owned()),
            tasks: 1,
            used,
            ..Start::new("web", 1000)
        }
    }

    #[test]
    fn what_a_machine_does_not_tell_is_not_known() {
        let read = Reading::read("welcome\nused - - - - - - - - -\n").expect("told");
        assert_eq!(read, Reading::default());
        assert_eq!(Reading::read("in use 3 4"), None);
        let mut used = Used::default();
        used.add(read);
        assert_eq!(used, Used::default());
    }

    #[test]
    fn the_most_that_was_seen_counts() {
        let mut used = Used::default();
        for (memory, load) in [
            (1_000_000, "0.50"),
            (3_000_000, "9.75"),
            (2_000_000, "1.00"),
        ] {
            used.add(reading(memory, load));
        }
        assert_eq!(used.memory_bytes, Some(3_072_000_000.0));
        assert_eq!(used.processors, Some(4.0), "there are no more");
        assert_eq!((used.average, used.looks), (Some(0.1), 3));
    }

    #[test]
    fn only_tasks_of_the_project_with_the_profile_count_and_an_unknown_one_hides_the_most() {
        let used = |memory: u64, looks: u32| {
            let mut used = Used::default();
            for _ in 0..looks {
                used.add(reading(memory, "1.0"));
            }
            Some(used)
        };
        let web = "github.com/me/web";
        let mut starts = vec![
            done(web, used(1_000_000, 3)),
            done(web, used(2_000_000, 4)),
            done("github.com/me/api", used(7_800_000, 3)),
            done(web, None),
        ];
        let of = |starts: &[Start]| Earlier::of(starts, Some(web), None);
        let earlier = of(&starts).expect("known");
        assert_eq!((earlier.tasks, earlier.memory_gb), (2, Some(2.048)));
        assert_eq!(earlier.wants_memory_gb, None);
        assert_eq!(Earlier::of(&starts, Some(web), Some("docs")), None);
        assert_eq!(Earlier::of(&starts, None, None), None);
        // Seen once, which does not tell the most.
        starts.push(done(web, used(1_000_000, 1)));
        let earlier = of(&starts).expect("known");
        assert_eq!((earlier.tasks, earlier.memory_gb), (3, None));
        assert!(!earlier.is_ample(Some(64.0), Some(256.0), Some(1000.0)));
        starts.push(done(web, used(7_700_000, 1)));
        assert_eq!(of(&starts).expect("known").wants_memory_gb, Some(16.0));
    }

    #[test]
    fn what_did_at_last_is_wished_for_until_later_tasks_need_less() {
        let mut used = Used::default();
        let line = "used 97656250 9765625 7812500 3000000 1 4 36000 3600 2";
        used.add(Reading::read(line).expect("told"));
        assert_eq!(used.wishes(), Some(16e9));
        // It has 16 GB now, and nothing speaks for more.
        let mut used = used.with_another_size(Some(16e9));
        used.add(reading(3_000_000, "1.0"));
        assert_eq!(used.wishes(), Some(16e9));
        for _ in 0..ENOUGH {
            used.next_task();
            assert_eq!(used.wishes(), Some(16e9));
        }
        used.next_task();
        assert_eq!(used.wishes(), None);
        // It was made smaller, as nobody needs more.
        assert_eq!(used.with_another_size(None).wishes(), None);
    }

    #[test]
    fn half_of_everything_has_to_be_enough() {
        let earlier = Earlier {
            tasks: 3,
            processors: Some(1.0),
            memory_gb: Some(2.0),
            disk_gb: Some(10.0),
            ..Earlier::default()
        };
        assert!(earlier.is_ample(Some(2.0), Some(4.0), Some(20.0)));
        assert!(!earlier.is_ample(Some(2.0), Some(3.9), Some(20.0)));
        assert!(!earlier.is_ample(None, Some(4.0), Some(20.0)));
        let few = Earlier {
            tasks: 2,
            ..earlier
        };
        assert!(!few.is_ample(Some(2.0), Some(4.0), Some(20.0)));
    }
}
