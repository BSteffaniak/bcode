//! Running the agents of one runner, several at once, each in a checkout of its own.
use crate::{
    agent::{Agents, Outcome, SIGN_INS},
    git::git,
    job::{Job, Part, only_docs_differ},
};
use globset::GlobSet;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    path::Path,
    process::Command,
    sync::{Mutex, PoisonError},
};

/// What came of one part.
#[derive(Debug, Deserialize, Serialize)]
pub struct Report {
    /// The part.
    pub part: Part,
    /// How it ended.
    pub state: State,
    /// What the agent says, or why it did not get done.
    pub note: String,
    /// Problems the agent noticed that were not for it to change.
    #[serde(default)]
    pub elsewhere: Vec<String>,
    /// What the use would cost as an API.
    pub cost: f64,
    /// The changes.
    #[serde(default)]
    pub patch: String,
    /// Whether the agent ran out of time, so that the next run looks at the part again.
    #[serde(default)]
    pub unfinished: bool,
}

/// How the work on a part ended.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// There are changes.
    Changed,
    /// Nothing had to change.
    Unchanged,
    /// The agent failed, or its changes are not acceptable.
    Failed,
    /// It was not done: no agent could work any more, or its runner ended early.
    Left,
}

/// Everything the agents of a run share.
pub struct Work<'run> {
    /// The checkout.
    pub root: &'run Path,
    /// What to do.
    pub job: &'run Job,
    /// What does it.
    pub agents: &'run Agents,
    /// What the one who started the run asks for besides.
    pub guidance: &'run str,
}

impl Work<'_> {
    /// Works on the parts, this many at once, and writes a report on each.
    pub fn run(&self, parts: Vec<Part>, at_once: usize, reports: &Path) -> Result<(), String> {
        let editable = self.job.editable()?;
        std::fs::create_dir_all(reports).map_err(|error| error.to_string())?;
        let checkouts = tempfile::tempdir().map_err(|error| error.to_string())?;
        let queue = Mutex::new(parts.into_iter().enumerate().collect::<VecDeque<_>>());
        let stopped = Mutex::new(None::<String>);
        // Git's own bookkeeping of checkouts is not made for several at once.
        let git_lock = Mutex::new(());
        let next = || lock(&queue).pop_front();
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..at_once.max(1))
                .map(|_| {
                    scope.spawn(|| {
                        while let Some((index, part)) = next() {
                            let reason = lock(&stopped).clone();
                            let mut report = if let Some(reason) = reason {
                                ended(part, State::Left, reason)
                            } else {
                                println!("{}: begins", part.name);
                                let checkout = checkouts.path().join(index.to_string());
                                self.part(part, &checkout, &editable, &git_lock)
                            };
                            if has_secret(&report.note) {
                                "(withheld: it has a credential)".clone_into(&mut report.note);
                            }
                            report.elsewhere.retain(|problem| !has_secret(problem));
                            if report.state == State::Left {
                                lock(&stopped).get_or_insert_with(|| report.note.clone());
                            }
                            println!("{}: {:?}. {}", report.part.name, report.state, report.note);
                            let path = reports.join(format!("{}.json", report.part.name));
                            let text = serde_json::to_string(&report)
                                .map_err(|error| error.to_string())?;
                            std::fs::write(path, text).map_err(|error| error.to_string())?;
                        }
                        Ok(())
                    })
                })
                .collect();
            workers
                .into_iter()
                .try_for_each(|worker| worker.join().map_err(|_| "a worker failed".to_owned())?)
        })
    }

    fn part(
        &self,
        part: Part,
        checkout: &Path,
        editable: &GlobSet,
        git_lock: &Mutex<()>,
    ) -> Report {
        let place = checkout.display().to_string();
        let made = {
            let _one = lock(git_lock);
            git(
                self.root,
                &["worktree", "add", "--detach", "--quiet", &place, "HEAD"],
            )
        };
        if let Err(error) = made {
            return ended(part, State::Failed, error);
        }
        let report = self.agent(part, checkout, editable);
        let _one = lock(git_lock);
        let _ = git(self.root, &["worktree", "remove", "--force", &place]);
        report
    }

    fn agent(&self, part: Part, checkout: &Path, editable: &GlobSet) -> Report {
        let prompt = self.prompt(&part);
        let mut request = prompt.clone();
        let mut spent = 0.0;
        let mut repairs = 1;
        loop {
            let mut unfinished = false;
            let message = match self.agents.run(checkout, &request) {
                Outcome::Done { message, cost } => {
                    spent += cost;
                    message
                }
                Outcome::OutOfTime => {
                    unfinished = true;
                    // There is no time for repairs either.
                    repairs = 0;
                    format!("Not finished within {} minutes.", self.job.minutes)
                }
                Outcome::Failed(reason) => return ended(part, State::Failed, reason),
                Outcome::Stopped(reason) => return ended(part, State::Left, reason),
            };
            match self.accept(&part, checkout, editable) {
                Ok(patch) => {
                    return Report {
                        state: if patch.is_empty() && unfinished {
                            State::Failed
                        } else if patch.is_empty() {
                            State::Unchanged
                        } else {
                            State::Changed
                        },
                        part,
                        note: within(&message, "summary")
                            .unwrap_or(&message)
                            .trim()
                            .to_owned(),
                        elsewhere: elsewhere(&message),
                        cost: spent,
                        patch,
                        unfinished,
                    };
                }
                Err(problem) if repairs > 0 => {
                    repairs -= 1;
                    println!("{}: to be repaired. {problem}", part.name);
                    request = format!(
                        "{prompt}\n\nThis was done already, and its changes are in the files. They \
                         cannot be accepted yet. Repair this and keep the rest:\n\n{problem}\n"
                    );
                }
                Err(problem) => {
                    return Report {
                        cost: spent,
                        ..ended(part, State::Failed, problem)
                    };
                }
            }
        }
    }

    fn prompt(&self, part: &Part) -> String {
        use std::fmt::Write as _;
        let mut prompt = part.fill(&self.job.prompt);
        if !self.job.context.is_empty() {
            prompt.push_str("\nRead these files of the repository first, and follow them:\n\n");
            for file in &self.job.context {
                let _ = writeln!(prompt, "* {file}");
            }
        }
        if !self.guidance.trim().is_empty() {
            let _ = write!(
                prompt,
                "\nBesides, for this run:\n\n{}\n",
                self.guidance.trim()
            );
        }
        prompt.push_str(
            "\nWork alone: nobody can answer questions, and commands cannot be run.\n\n\
             You may come across problems that are not for you to change, such as a defect in the \
             code or an outdated document. Report them at the end. Do not work them into what you \
             write, unless its readers need the warning.\n\n\
             End with exactly this, which goes into the pull request:\n\n\
             <summary>\nOne to three short sentences on what you changed and why, or `No changes \
             needed.` Say nothing about yourself, how you worked or what you could not run.\n\
             </summary>\n<elsewhere>\n* Each problem you noticed elsewhere, on one line that names \
             the file. Leave this empty without any.\n</elsewhere>\n",
        );
        prompt
    }

    /// The agent's changes as a patch, once they are what the job allows.
    fn accept(&self, part: &Part, checkout: &Path, editable: &GlobSet) -> Result<String, String> {
        let status = git(
            checkout,
            &[
                "status",
                "--porcelain",
                "-z",
                "--no-renames",
                "--untracked-files=all",
            ],
        )?;
        for entry in status.split('\0').filter(|entry| entry.len() > 3) {
            let (kind, file) = entry.split_at(3);
            let within = if part.path == "." {
                Some(file)
            } else {
                file.strip_prefix(&part.path)
                    .and_then(|file| file.strip_prefix('/'))
            };
            let new = kind.starts_with("??");
            if !within.is_some_and(|file| editable.is_match(file)) {
                println!(
                    "{}: {file} is not for this job and stays as it was",
                    part.name
                );
                if new {
                    std::fs::remove_file(checkout.join(file)).map_err(|error| error.to_string())?;
                } else {
                    git(checkout, &["checkout", "--quiet", "HEAD", "--", file])?;
                }
            } else if self.job.only_docs {
                let after = std::fs::read_to_string(checkout.join(file)).ok();
                let before = if new {
                    None
                } else {
                    git(checkout, &["show", &format!("HEAD:{file}")]).ok()
                };
                if !before
                    .zip(after)
                    .is_some_and(|(before, after)| only_docs_differ(checkout, &before, &after))
                {
                    return Err(format!(
                        "{file}: something other than documentation comments changed"
                    ));
                }
            }
        }
        git(checkout, &["add", "--all"])?;
        let patch = git(checkout, &["diff", "--cached", "--binary", "HEAD"])?;
        if patch.is_empty() {
            return Ok(patch);
        }
        // An agent can read its own sign-in, and everyone can read a pull request.
        if has_secret(&patch) {
            return Err("the changes contain a credential".to_owned());
        }
        if let Some(check) = &self.job.check {
            let mut command = Command::new("bash");
            command
                .args(["-c", &part.fill(check)])
                .current_dir(checkout);
            for name in SIGN_INS {
                command.env_remove(name);
            }
            let output = command.output().map_err(|error| error.to_string())?;
            if !output.status.success() {
                let text = [output.stdout, output.stderr].concat();
                let text = String::from_utf8_lossy(&text);
                let end: String = text.chars().take(4000).collect();
                return Err(format!("`{}` fails:\n{end}", part.fill(check)));
            }
        }
        Ok(patch)
    }
}

/// What an agent wrote between these tags.
fn within<'text>(message: &'text str, tag: &str) -> Option<&'text str> {
    let (_, rest) = message.rsplit_once(&format!("<{tag}>"))?;
    rest.split_once(&format!("</{tag}>")).map(|(text, _)| text)
}

fn elsewhere(message: &str) -> Vec<String> {
    within(message, "elsewhere")
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.trim().strip_prefix(['*', '-']))
        .map(|line| line.trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect()
}

fn has_secret(text: &str) -> bool {
    SIGN_INS
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .any(|value| value.len() > 8 && text.contains(&value))
}

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

const fn ended(part: Part, state: State, note: String) -> Report {
    Report {
        part,
        state,
        note,
        elsewhere: Vec::new(),
        cost: 0.0,
        patch: String::new(),
        unfinished: false,
    }
}

#[cfg(all(test, unix))]
#[path = "work_tests.rs"]
mod tests;
