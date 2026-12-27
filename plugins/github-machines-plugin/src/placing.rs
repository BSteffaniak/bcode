//! What Bcode needs to choose where a machine runs, and to make it at most once.
use super::{Failure, Github, PAGE, Run, UNSUPPORTED, checked_repository, described, is_same};
use bcode_machine_models::{
    AttemptName, AttemptRequest, AttemptResult, MachineState, OtherUse, Pool, Price, Refused, Room,
    RoomRequest, Size, SizeList, SizesRequest, is_attempt,
};
use serde::Deserialize;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// GitHub's, and the contract's.
const GB: u64 = 1_000_000_000;
/// An attempt can only be found again in the repository that it was made in.
const NO_REPOSITORY: &str = "an attempt needs the repository that its machine is to run in";
/// How many runs are asked for their jobs. Each takes a request, and GitHub counts them.
const MOST_RUNS: usize = 24;
/// How many are asked for at once.
const AT_ONCE: usize = 8;

/// One of GitHub's own runners, with processors and GB of memory.
pub struct Runner {
    pub label: &'static str,
    pub about: &'static str,
    system: &'static str,
    architecture: &'static str,
    in_public: (u32, u64),
    in_private: (u32, u64),
}

/// The usual one first.
pub const RUNNERS: [Runner; 3] = [
    Runner {
        label: "ubuntu-24.04",
        about: "Linux, the usual one",
        system: "linux",
        architecture: "x86_64",
        in_public: (4, 16),
        in_private: (2, 8),
    },
    Runner {
        label: "ubuntu-24.04-arm",
        about: "Linux on ARM",
        system: "linux",
        architecture: "aarch64",
        in_public: (4, 16),
        in_private: (2, 8),
    },
    Runner {
        label: "macos-15",
        about: "macOS on Apple silicon",
        system: "macos",
        architecture: "aarch64",
        in_public: (3, 7),
        in_private: (3, 7),
    },
];
/// The disk of every one of them, in GB.
const DISK: u64 = 14;

/// Jobs of one kind.
#[derive(Clone, Copy, Default)]
struct Count {
    running: u32,
    waiting: u32,
}

impl Count {
    const fn add(&mut self, other: Self) {
        self.running += other.running;
        self.waiting += other.waiting;
    }
}

/// Jobs that run or wait for GitHub's runners.
#[derive(Clone, Copy, Default)]
struct Jobs {
    machines: Count,
    others: Count,
}

impl Jobs {
    const fn add(&mut self, other: Self) {
        self.machines.add(other.machines);
        self.others.add(other.others);
    }

    /// What takes from the limit, as one of its pools.
    fn pool(self, id: String, title: String) -> Pool {
        // A machine that waits gets the next place, so nobody else can count on that.
        let machines = self.machines.running + self.machines.waiting;
        let others = self.others;
        Pool {
            id,
            title,
            unit: "machines".to_owned(),
            takes: 1.0,
            most: None,
            used: Some(f64::from(machines + others.running)),
            complete: false,
            free: None,
            others: vec![OtherUse {
                what: "CI".to_owned(),
                used: f64::from(others.running),
                waiting: Some(f64::from(others.waiting)),
            }],
        }
    }
}

fn is_macos(label: &str) -> bool {
    ["macos", "xcode"]
        .iter()
        .any(|system| label.to_ascii_lowercase().starts_with(system))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Github {
    /// What the usual runners have in the repository that a machine would be in. They cost nothing
    /// in a public one. Elsewhere that depends on the plan and on what was used, which GitHub does
    /// not tell here.
    pub fn sizes(&self, request: &SizesRequest) -> Result<SizeList, Failure> {
        #[derive(Deserialize)]
        struct Repository {
            private: bool,
        }
        let repository = self.repository(request.project.as_deref(), request.origin.as_deref())?;
        let found: Repository = self
            .get_json(&repository, "")
            .map_err(|failure| self.without_workflow(&repository, failure))?;
        let sizes = RUNNERS.iter().map(|runner| {
            let (processors, memory) = if found.private {
                runner.in_private
            } else {
                runner.in_public
            };
            Size {
                value: runner.label.to_owned(),
                processors: Some(processors),
                memory_bytes: Some(memory * GB),
                disk_bytes: Some(DISK * GB),
                system: Some(runner.system.to_owned()),
                architecture: Some(runner.architecture.to_owned()),
                price: (!found.private).then(|| Price {
                    unit: "USD".to_owned(),
                    awake: Vec::new(),
                    asleep: Some(Vec::new()),
                    plan_per_hour: None,
                    not_included: None,
                    at_most: None,
                    step_seconds: None,
                    least_seconds: None,
                    holds_until: None,
                }),
                may_end_early: None,
            }
        });
        Ok(SizeList {
            sizes: sizes.collect(),
            ends: Some("stops".to_owned()),
            only_for: Some(vec![format!(
                "github.com/{}",
                repository.to_ascii_lowercase()
            )]),
            project: Some(repository),
        })
    }

    /// GitHub limits the jobs that an owner has at once, and those on macOS further. It tells neither
    /// the limits nor the jobs of an owner, so those of the chosen repositories are counted.
    pub fn room(&self, request: &RoomRequest) -> Result<Room, Failure> {
        let repository = self.repository(request.project.as_deref(), request.origin.as_deref())?;
        let owner = owner(&repository);
        let saved = self.saved()?;
        let (mut all, mut on_macos) = (Jobs::default(), Jobs::default());
        let mut problem = None;
        let mut is_known = false;
        let repositories = saved.usable()?.iter();
        let answers = std::thread::scope(|scope| {
            // All are asked before the first answer is awaited.
            let mut asked = Vec::new();
            for repository in repositories.filter(|other| is_same(self::owner(other), owner)) {
                asked.push(scope.spawn(|| self.jobs(repository)));
            }
            let mut answers = Vec::new();
            for asked in asked {
                let answer = asked.join();
                answers
                    .push(answer.unwrap_or_else(|_| Err(Failure::failed("could not ask GitHub"))));
            }
            answers
        });
        for answer in answers {
            match answer {
                Ok((some, some_on_macos)) => {
                    is_known = true;
                    all.add(some);
                    on_macos.add(some_on_macos);
                }
                // The others still tell the least there is.
                Err(failure) => problem = Some(failure),
            }
        }
        if let Some(problem) = problem.filter(|_| !is_known) {
            return Err(problem);
        }
        let id = owner.to_ascii_lowercase();
        let every = all.pool(format!("jobs-of-{id}"), format!("jobs of {owner}"));
        let macos = request.size.as_deref().is_some_and(is_macos).then(|| {
            on_macos.pool(
                format!("macos-jobs-of-{id}"),
                format!("macOS jobs of {owner}"),
            )
        });
        Ok(Room {
            pools: macos.into_iter().chain([every]).collect(),
            wait_seconds: None,
        })
    }

    /// The jobs of a repository on GitHub's runners, and those of them on macOS. Those of a run that
    /// cannot be asked are missing.
    fn jobs(&self, repository: &str) -> Result<(Jobs, Jobs), Failure> {
        #[derive(Deserialize)]
        struct Runs {
            workflow_runs: Vec<Run>,
        }
        let with_status = |status: &str| {
            let path = format!("/actions/runs?status={status}&per_page={PAGE}");
            self.get_json::<Runs>(repository, &path)
        };
        // In this order, one that begins to run meanwhile is in both and not in neither.
        let queued = with_status("queued")?.workflow_runs;
        let mut runs = with_status("in_progress")?.workflow_runs;
        for run in queued {
            if !runs.iter().any(|known| known.id == run.id) {
                runs.push(run);
            }
        }
        runs.truncate(MOST_RUNS);
        let (mut all, mut on_macos) = (Jobs::default(), Jobs::default());
        let (mut is_known, mut problem) = (false, None);
        for some in runs.chunks(AT_ONCE) {
            let answers = std::thread::scope(|scope| {
                // All are asked before the first answer is awaited.
                let mut asked = Vec::new();
                for run in some {
                    asked.push(scope.spawn(|| self.jobs_of(repository, run)));
                }
                let answers = asked.into_iter().map(|asked| {
                    let answer = asked.join();
                    answer.unwrap_or_else(|_| Err(Failure::failed("could not ask GitHub")))
                });
                answers.collect::<Vec<_>>()
            });
            for answer in answers {
                match answer {
                    Ok((some, some_on_macos)) => {
                        is_known = true;
                        all.add(some);
                        on_macos.add(some_on_macos);
                    }
                    Err(failure) => problem = Some(failure),
                }
            }
        }
        match problem {
            Some(problem) if !is_known => Err(problem),
            _ => Ok((all, on_macos)),
        }
    }

    fn jobs_of(&self, repository: &str, run: &Run) -> Result<(Jobs, Jobs), Failure> {
        #[derive(Deserialize)]
        struct Answer {
            jobs: Vec<Job>,
        }
        #[derive(Deserialize)]
        struct Job {
            status: String,
            #[serde(default)]
            labels: Vec<String>,
        }
        let path = format!("/actions/runs/{}/jobs?per_page={PAGE}", run.id);
        let answer: Answer = self.get_json(repository, &path)?;
        let (mut all, mut on_macos) = (Jobs::default(), Jobs::default());
        for job in answer.jobs {
            // Those of the user's own computers take none of GitHub's.
            if job.labels.iter().any(|label| label == "self-hosted") {
                continue;
            }
            let count = match &*job.status {
                "in_progress" => Count {
                    running: 1,
                    waiting: 0,
                },
                "queued" => Count {
                    running: 0,
                    waiting: 1,
                },
                _ => continue,
            };
            let mut one = Jobs::default();
            if run.is_machine() {
                one.machines = count;
            } else {
                one.others = count;
            }
            all.add(one);
            if job.labels.iter().any(|label| is_macos(label)) {
                on_macos.add(one);
            }
        }
        Ok((all, on_macos))
    }

    /// Create a machine that `find_attempt` finds. Every error leaves open whether it was made.
    pub fn create_once(&self, request: &AttemptRequest) -> Result<AttemptResult, Failure> {
        let refuse = |reason, message: &str| Ok(AttemptResult::refused(reason, message));
        if !is_attempt(&request.attempt) {
            return refuse(Refused::Impossible, "an attempt cannot be called that");
        }
        if request.snapshot.is_some() {
            return refuse(Refused::Impossible, "a GitHub runner has no snapshots");
        }
        let wanted = &request.machine;
        let Some(project) = wanted.project.as_deref() else {
            return refuse(Refused::Impossible, NO_REPOSITORY);
        };
        if let Err(failure) = self.repository(Some(project), None) {
            return refuse(Refused::Impossible, &failure.message);
        }
        let start = match self.prepared(wanted, Some(&request.attempt)) {
            Ok(start) => start,
            // Nothing was asked for yet.
            Err(failure) => {
                // Only the user can change that, so it does not pass by itself.
                let account = self.account(project);
                if let Err(signed_out) = self.token(project, account.as_deref()) {
                    return refuse(Refused::Impossible, &signed_out.message);
                }
                let reason = refused(&failure).unwrap_or(match failure.code {
                    UNSUPPORTED => Refused::Impossible,
                    _ => Refused::Down,
                });
                return refuse(reason, &failure.message);
            }
        };
        if now() >= request.create_before {
            return refuse(Refused::None, "it was too late to make a machine");
        }
        let end = UNIX_EPOCH.checked_add(Duration::from_secs(request.create_before));
        let failure = match self.start(&start, end) {
            Ok(machine) => return Ok(AttemptResult::made(machine)),
            Err(failure) => failure,
        };
        let repository = &start.repository;
        if failure.status == Some(422) && failure.message.contains("attempt") {
            let message = format!(
                "the machine workflow of {repository} is of before and does not know attempts; \
                 `bcode github-machines workflow` shows the new one"
            );
            return refuse(Refused::Unsupported, &message);
        }
        let Some(reason) = refused(&failure) else {
            return Err(failure);
        };
        refuse(reason, &self.without_workflow(repository, failure).message)
    }

    /// The machine of an attempt, by the name of its run.
    pub fn find_attempt(&self, request: &AttemptName) -> Result<AttemptResult, Failure> {
        if !is_attempt(&request.attempt) {
            let message = "no attempt is called that";
            return Ok(AttemptResult::refused(Refused::None, message));
        }
        // It may be in one that is not in use any more, so searching the others tells nothing.
        let project = request.project.as_deref();
        let repository =
            checked_repository(project.ok_or_else(|| Failure::failed(NO_REPOSITORY))?)?;
        let runs = self
            .runs(repository)
            .map_err(|failure| self.without_workflow(repository, failure))?;
        let found = runs
            .iter()
            .find(|run| run.attempt() == Some(&*request.attempt));
        let Some(run) = found else {
            return Ok(AttemptResult::not_found(request.create_before, now()));
        };
        if run.status == "completed" || self.is_ending(run.id) {
            let message = "the machine was made, and its run has ended";
            return Ok(AttemptResult::refused(Refused::None, message));
        }
        let _ = self.note(run.id, repository);
        // It is there, also when it cannot be told now how to reach it.
        let machine = self.machine(repository, run).unwrap_or_else(|failure| {
            described(run, MachineState::Starting, Some(failure.message))
        });
        Ok(AttemptResult::made(machine))
    }
}

fn owner(repository: &str) -> &str {
    repository
        .split_once('/')
        .map_or(repository, |(owner, _)| owner)
}

/// Why GitHub started nothing, if that is certain: it said no. When it broke or could not be
/// reached, a run may still come.
fn refused(failure: &Failure) -> Option<Refused> {
    let is_limit = || failure.message.to_ascii_lowercase().contains("rate limit");
    match failure.status? {
        429 => Some(Refused::Limit),
        403 if is_limit() => Some(Refused::Limit),
        408 | 409 => None,
        400..=499 => Some(Refused::Impossible),
        _ => None,
    }
}
