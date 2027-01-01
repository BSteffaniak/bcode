//! Running the agents of one runner, several at once, each in a checkout of its own.
use crate::{
    agent::{Agents, Outcome, SIGN_INS},
    check::{Checks, shell},
    git::git,
    job::{Job, Part, only_docs_differ},
    only_tests::{is_test_module, only_tests_differ},
    seal::Readers,
};
use globset::GlobSet;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    path::Path,
    sync::{Mutex, PoisonError},
    time::Duration,
};

/// What came of one part.
#[derive(Clone, Debug, Deserialize, Serialize)]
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
    /// Checks that say nothing about the changes, because they fail without them too.
    #[serde(default)]
    pub unchecked: Vec<String>,
    /// Whether it found something unfixed that is in an encrypted file instead.
    #[serde(default)]
    pub withheld: bool,
    /// What the use would cost as an API.
    pub cost: f64,
    /// The changes, also those that are not acceptable.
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
    /// Who may read what a confidential job finds and does not fix, when others see the reports too.
    pub readers: Option<Readers>,
}

/// What the agents of a run take turns with.
struct Shared {
    /// Git's own bookkeeping of checkouts is not made for several at once.
    git: Mutex<()>,
    /// One check at a time uses the whole machine. None if the job has no checks.
    checks: Option<Mutex<Checks>>,
}

/// Changes that the job accepts.
struct Accepted {
    patch: String,
    unchecked: Vec<String>,
}

/// Internal result of running a part before confidential redaction/sealing.
struct PartOutcome {
    report: Report,
    /// True when a `State::Changed` message omitted `<summary>...</summary>` tags, so `report.note`
    /// may mix unfixed findings into free text.
    untagged_changed: bool,
    /// True when `State::Left` holds the raw error string returned by the agent rather than a
    /// pre-sanitized stop reason inherited by subsequent parts.
    raw_stop_reason: bool,
    /// Additional confidential text outside parsed `<elsewhere>` bullets (such as trailing text
    /// after `</summary>`).
    extra_confidential: Vec<String>,
}

impl PartOutcome {
    const fn plain(report: Report) -> Self {
        Self {
            report,
            untagged_changed: false,
            raw_stop_reason: false,
            extra_confidential: Vec::new(),
        }
    }
}

fn build_accepted_outcome(
    part: Part,
    message: &str,
    accepted: Accepted,
    cost: f64,
    unfinished: bool,
    confidential: bool,
) -> PartOutcome {
    let Accepted { patch, unchecked } = accepted;
    let state = if patch.is_empty() && unfinished {
        State::Failed
    } else if patch.is_empty() {
        State::Unchanged
    } else {
        State::Changed
    };
    let parsed_elsewhere = if confidential {
        confidential_elsewhere(message)
    } else {
        elsewhere(message)
    };
    let extra_confidential = if confidential {
        trailing_after_summary(message)
    } else {
        Vec::new()
    };
    PartOutcome {
        report: Report {
            state,
            part,
            note: summary(message).to_owned(),
            elsewhere: parsed_elsewhere,
            unchecked,
            withheld: false,
            cost,
            patch,
            unfinished,
        },
        untagged_changed: state == State::Changed && within(message, "summary").is_none(),
        raw_stop_reason: false,
        extra_confidential,
    }
}

fn build_failed_outcome(
    part: Part,
    checkout: &Path,
    message: &str,
    problem: String,
    cost: f64,
    confidential: bool,
) -> PartOutcome {
    let patch = git(checkout, &["add", "--all"])
        .and_then(|_| git(checkout, &["diff", "--cached", "--binary", "HEAD"]))
        .unwrap_or_default();
    let parsed_elsewhere = if confidential {
        confidential_elsewhere(message)
    } else {
        elsewhere(message)
    };
    let mut extra_confidential = Vec::new();
    if confidential {
        let note = summary(message);
        if !is_clean_no_change_note(note) {
            extra_confidential.push(note.to_owned());
        }
        extra_confidential.extend(trailing_after_summary(message));
    }
    PartOutcome {
        report: Report {
            cost,
            elsewhere: parsed_elsewhere,
            patch: if has_secret(&patch) {
                String::new()
            } else {
                patch
            },
            ..ended(part, State::Failed, problem)
        },
        untagged_changed: false,
        raw_stop_reason: false,
        extra_confidential,
    }
}

impl Work<'_> {
    /// Works on the parts, this many at once, and writes a report on each.
    pub fn run(&self, parts: Vec<Part>, at_once: usize, reports: &Path) -> Result<(), String> {
        self.run_logged(parts, at_once, reports, &|line| println!("{line}"))
    }

    fn run_logged(
        &self,
        parts: Vec<Part>,
        at_once: usize,
        reports: &Path,
        log: &(dyn Fn(&str) + Sync),
    ) -> Result<(), String> {
        if self.readers.is_some() && !self.job.confidential {
            return Err(
                "`--readers` was provided to encrypt unfixed findings, but the job sets \
                 `confidential = false`; set `confidential = true` or omit `--readers`."
                    .to_owned(),
            );
        }
        let editable = self.job.editable()?;
        std::fs::create_dir_all(reports).map_err(|error| error.to_string())?;
        let checkouts = tempfile::tempdir().map_err(|error| error.to_string())?;
        if let Some(readers) = self.confidential_to() {
            // Better now than after the work.
            readers.seal("", &checkouts.path().join("sealed"))?;
        }
        let checked = checkouts.path().join("checks");
        let shared = Shared {
            git: Mutex::new(()),
            checks: if self.job.check.is_empty() {
                None
            } else {
                let time = Duration::from_secs(self.job.check_minutes * 60);
                Some(Mutex::new(Checks::new(self.root, checked.clone(), time)?))
            },
        };
        let queue = Mutex::new(parts.into_iter().enumerate().collect::<VecDeque<_>>());
        let stopped = Mutex::new(None::<String>);
        let next = || lock(&queue).pop_front();
        let done = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..at_once.max(1))
                .map(|_| {
                    scope.spawn(|| {
                        while let Some((index, part)) = next() {
                            let reason = lock(&stopped).clone();
                            let mut outcome = if let Some(reason) = reason {
                                PartOutcome::plain(ended(part, State::Left, reason))
                            } else {
                                log(&format!("{}: begins", part.name));
                                let checkout = checkouts.path().join(index.to_string());
                                self.part(part, &checkout, &editable, &shared, log)
                            };
                            if has_secret(&outcome.report.note) {
                                "(withheld: it has a credential)"
                                    .clone_into(&mut outcome.report.note);
                            }
                            outcome
                                .report
                                .elsewhere
                                .retain(|problem| !has_secret(problem));
                            outcome
                                .extra_confidential
                                .retain(|extra| !has_secret(extra));
                            self.withhold(&mut outcome, reports, log);
                            let report = outcome.report;
                            if report.state == State::Left {
                                lock(&stopped).get_or_insert_with(|| report.note.clone());
                            }
                            log(&format!(
                                "{}: {:?}. {}",
                                report.part.name, report.state, report.note
                            ));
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
        });
        if shared.checks.is_some() {
            let place = checked.display().to_string();
            let _ = git(self.root, &["worktree", "remove", "--force", &place]);
        }
        done
    }

    /// Who alone may read what stays unfixed, if not everyone may.
    fn confidential_to(&self) -> Option<&Readers> {
        self.readers.as_ref().filter(|_| self.job.confidential)
    }

    /// Moves what tells of an unfixed problem (including untagged, malformed, or failed
    /// confidential agent output) from a report that everyone can read into an encrypted file
    /// beside it, leaving only a fixed public status in logs and plaintext JSON.
    fn withhold(&self, outcome: &mut PartOutcome, reports: &Path, log: &(dyn Fn(&str) + Sync)) {
        let Some(readers) = self.confidential_to() else {
            return;
        };
        let report = &mut outcome.report;
        let mut details: String = report
            .elsewhere
            .drain(..)
            .flat_map(|problem| ["* ".to_owned(), problem, "\n".to_owned()])
            .collect();
        for extra in outcome.extra_confidential.drain(..) {
            push_detail(&mut details, &extra);
        }
        match report.state {
            // These changes repair something, which is as bad as before without them.
            State::Failed if !report.patch.is_empty() => {
                details = format!("{details}\n{}\n\n{}", report.note, report.patch);
                "Its changes were not accepted.".clone_into(&mut report.note);
                report.patch.clear();
            }
            State::Failed if !report.unfinished => {
                push_detail(&mut details, &report.note);
                "Failed.".clone_into(&mut report.note);
            }
            State::Unchanged => {
                if !is_clean_no_change_note(&report.note) {
                    push_detail(&mut details, &report.note);
                }
                "No changes.".clone_into(&mut report.note);
            }
            State::Changed if outcome.untagged_changed => {
                push_detail(&mut details, &report.note);
                "Changes applied.".clone_into(&mut report.note);
            }
            State::Left if outcome.raw_stop_reason => {
                push_detail(&mut details, &report.note);
                "Stopped: agent sign-in or usage limit error.".clone_into(&mut report.note);
            }
            _ => {}
        }
        if details.is_empty() {
            return;
        }
        report.withheld = true;
        let file = reports.join(format!("{}.age", report.part.name));
        let text = format!("{}\n\n{details}", report.part.name);
        if let Err(error) = readers.seal(&text, &file) {
            log(&format!(
                "::error::What the agent found cannot be encrypted and is lost. {error}"
            ));
        }
    }

    fn part(
        &self,
        part: Part,
        checkout: &Path,
        editable: &GlobSet,
        shared: &Shared,
        log: &(dyn Fn(&str) + Sync),
    ) -> PartOutcome {
        let place = checkout.display().to_string();
        let made = {
            let _one = lock(&shared.git);
            git(
                self.root,
                &["worktree", "add", "--detach", "--quiet", &place, "HEAD"],
            )
        };
        if let Err(error) = made {
            return PartOutcome::plain(ended(part, State::Failed, error));
        }
        let outcome = self.agent(part, checkout, editable, shared, log);
        let _one = lock(&shared.git);
        let _ = git(self.root, &["worktree", "remove", "--force", &place]);
        outcome
    }

    fn agent(
        &self,
        part: Part,
        checkout: &Path,
        editable: &GlobSet,
        shared: &Shared,
        log: &(dyn Fn(&str) + Sync),
    ) -> PartOutcome {
        // Files that were not tidy before would change beside those of the agent.
        let tidy = self
            .job
            .tidy
            .as_ref()
            .map(|command| part.fill(command))
            .filter(|command| is_tidy(checkout, command));
        let prompt = self.prompt(&part);
        let mut request = prompt.clone();
        let mut spent = 0.0;
        let mut repairs = 1;
        let mut review = self.job.review;
        let confidential = self.confidential_to().is_some();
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
                Outcome::Failed(reason) => {
                    return PartOutcome::plain(ended(part, State::Failed, reason));
                }
                Outcome::Stopped(reason) => {
                    return PartOutcome {
                        raw_stop_reason: true,
                        ..PartOutcome::plain(ended(part, State::Left, reason))
                    };
                }
            };
            let message = if std::mem::take(&mut review) && !unfinished {
                match self.look_through(checkout, &prompt, message, log) {
                    Ok((message, cost)) => {
                        spent += cost;
                        message
                    }
                    Err(reason) => {
                        return PartOutcome {
                            raw_stop_reason: true,
                            ..PartOutcome::plain(ended(part, State::Left, reason))
                        };
                    }
                }
            } else {
                message
            };
            if let Some(command) = &tidy {
                // It can fail for the same reason as a check, which tells the agent.
                let _ = shell(checkout, command, TIDY_TIME);
            }
            match self.accept(&part, checkout, editable, shared, log) {
                Ok(accepted) => {
                    return build_accepted_outcome(
                        part,
                        &message,
                        accepted,
                        spent,
                        unfinished,
                        confidential,
                    );
                }
                Err(problem) if repairs > 0 => {
                    repairs -= 1;
                    // Everyone can read the log.
                    let shown = if confidential { "" } else { &problem };
                    log(&format!("{}: to be repaired. {shown}", part.name));
                    request = format!(
                        "{prompt}\n\nThis was done already, and its changes are in the files. They \
                         cannot be accepted yet. Repair this and keep the rest:\n\n{problem}\n\n\
                         This is what was said about the changes then. End with a complete text in \
                         its place, which keeps what is still true:\n\n{message}\n"
                    );
                }
                Err(problem) => {
                    return build_failed_outcome(
                        part,
                        checkout,
                        &message,
                        problem,
                        spent,
                        confidential,
                    );
                }
            }
        }
    }

    /// Has another agent look through the changes, if there are any. Gives what is said about them
    /// then and what that cost, or why no agent can work any more.
    fn look_through(
        &self,
        checkout: &Path,
        prompt: &str,
        message: String,
        log: &(dyn Fn(&str) + Sync),
    ) -> Result<(String, f64), String> {
        let changes = changes(checkout);
        if changes.is_empty() {
            return Ok((message, 0.0));
        }
        let request = review_request(prompt, &changes, &message);
        match self.agents.run(checkout, &request) {
            Outcome::Done { message, cost } => Ok((message, cost)),
            // The checks still decide whether the changes are accepted.
            Outcome::OutOfTime | Outcome::Failed(_) => {
                log(&format!(
                    "The changes in {} were not looked through",
                    checkout.display()
                ));
                Ok((message, 0.0))
            }
            Outcome::Stopped(reason) => Err(reason),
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
        prompt
            .push_str("\nWork alone: nobody can answer questions, and commands cannot be run.\n\n");
        prompt.push_str(if self.job.confidential {
            "Report at the end the security problems that stay unfixed, and no other defects. Only \
             maintainers can read that part, but everyone can read the summary: name an unfixed \
             problem nowhere else.\n\n"
        } else {
            "You may come across problems that are not for you to change, such as a defect in the \
             code or an outdated document. Report them at the end. Do not work them into what you \
             write, unless its readers need the warning. Everyone may read what you report: of a \
             security hole, say only that the package needs a security review.\n\n"
        });
        prompt.push_str(
            "End with exactly this, which goes into the pull request:\n\n\
             <summary>\nOne to three short sentences on what you changed and why, or `No changes \
             needed.` Say nothing about yourself, how you worked or what you could not run.\n\
             </summary>\n<elsewhere>\n* Each problem to report, on one line that names the file. Leave \
             this empty without any.\n</elsewhere>\n",
        );
        prompt
    }

    /// The agent's changes as a patch, once they are what the job allows.
    fn accept(
        &self,
        part: &Part,
        checkout: &Path,
        editable: &GlobSet,
        shared: &Shared,
        log: &(dyn Fn(&str) + Sync),
    ) -> Result<Accepted, String> {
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
            let new = kind.starts_with("??");
            if !part
                .within(file)
                .is_some_and(|file| editable.is_match(file))
            {
                log(&format!(
                    "{}: {file} is not for this job and stays as it was",
                    part.name
                ));
                if new {
                    std::fs::remove_file(checkout.join(file)).map_err(|error| error.to_string())?;
                } else {
                    git(checkout, &["checkout", "--quiet", "HEAD", "--", file])?;
                }
                continue;
            }
            let after = std::fs::read_to_string(checkout.join(file)).ok();
            let before = if new {
                None
            } else {
                git(checkout, &["show", &format!("HEAD:{file}")]).ok()
            };
            if self.job.only_docs
                && !before
                    .as_ref()
                    .zip(after.as_ref())
                    .is_some_and(|(before, after)| only_docs_differ(checkout, before, after))
            {
                return Err(format!(
                    "{file}: something other than documentation comments changed"
                ));
            }
            if self.job.only_tests && !self.is_test(part, checkout, file, before, after) {
                return Err(format!(
                    "{file}: something other than tests changed. Tests belong below `tests`, or in \
                     `src` into what has `#[cfg(test)]`, such as a module. A new file in `src` needs a \
                     `#[cfg(test)] mod` that declares it"
                ));
            }
        }
        git(checkout, &["add", "--all"])?;
        let patch = git(checkout, &["diff", "--cached", "--binary", "HEAD"])?;
        if patch.is_empty() {
            return Ok(Accepted {
                patch,
                unchecked: Vec::new(),
            });
        }
        // An agent can read its own sign-in, and everyone can read a pull request.
        if has_secret(&patch) {
            return Err("the changes contain a credential".to_owned());
        }
        let commands: Vec<_> = self
            .job
            .check
            .iter()
            .map(|command| part.fill(command))
            .collect();
        let unchecked = match &shared.checks {
            Some(checks) => lock(checks).run(&patch, &commands)?,
            None => Vec::new(),
        };
        Ok(Accepted { patch, unchecked })
    }

    /// Whether nothing but tests differs between these versions of a file.
    fn is_test(
        &self,
        part: &Part,
        checkout: &Path,
        file: &str,
        before: Option<String>,
        after: Option<String>,
    ) -> bool {
        let path = file
            .strip_prefix(&part.path)
            .map_or(file, |file| file.trim_start_matches('/'));
        let new = before.is_none();
        path.starts_with("tests/")
            || only_tests_differ(&before.unwrap_or_default(), &after.unwrap_or_default())
            // What was declared before the agent came cannot be the product by its doing.
            || is_test_module(&self.root.join(&part.path), path)
            || (new && is_test_module(&checkout.join(&part.path), path))
    }
}

/// Everything that differs from the commit, or nothing when that cannot be told.
fn changes(checkout: &Path) -> String {
    let changes = git(checkout, &["add", "--all"])
        .and_then(|_| git(checkout, &["diff", "--cached", "HEAD"]))
        .unwrap_or_default();
    let _ = git(checkout, &["reset", "--quiet"]);
    changes
}

/// Asks somebody who did not make the changes to look through them.
pub fn review_request(prompt: &str, changes: &str, message: &str) -> String {
    format!(
        "{prompt}\n\nAnother agent did this already, and its changes are in the files. You did not \
         make them, so do not defend them. Do not do the task again either: look through these \
         changes only, one after the other.\n\n\
         * Compare what each says or does with the code, not with what the agent says about it. \
         Correct what is wrong, inexact or misleading in it.\n\
         * Then ask what would go wrong for somebody without it, and whether the task above names \
         that as a reason. If you cannot name it, put back exactly what was there before. A true \
         sentence is not a reason by itself, and undoing most or all of the changes can be right.\n\
         * Put back what was true and useful and got lost, such as why something is as it is.\n\
         * Add nothing else.\n\n\
         These are the changes:\n\n{changes}\n\n\
         This is what the agent said about them. End with a complete text in its place, which tells \
         only of the changes that are left and keeps the problems to report that are true:\n\n\
         {message}\n"
    )
}

/// Time for the command that tidies up.
const TIDY_TIME: Duration = Duration::from_secs(300);

/// Whether the command has nothing to change in this checkout.
fn is_tidy(checkout: &Path, command: &str) -> bool {
    let works = matches!(shell(checkout, command, TIDY_TIME), Ok(None));
    let same = git(checkout, &["status", "--porcelain"]).is_ok_and(|status| status.is_empty());
    if !same {
        let _ = git(checkout, &["reset", "--quiet", "--hard"]);
        let _ = git(checkout, &["clean", "--quiet", "--force", "-d"]);
    }
    works && same
}

/// What an agent wrote between these tags.
pub fn within<'text>(message: &'text str, tag: &str) -> Option<&'text str> {
    let (_, rest) = message.rsplit_once(&format!("<{tag}>"))?;
    rest.split_once(&format!("</{tag}>")).map(|(text, _)| text)
}

/// What the message says about the changes. Agents now and then leave the tags out, and then it is what
/// stands before the problems to report.
fn summary(message: &str) -> &str {
    within(message, "summary")
        .unwrap_or_else(|| {
            message
                .split_once("<elsewhere>")
                .map_or(message, |(before, _)| before)
                .trim()
                .trim_start_matches("<summary>")
        })
        .trim()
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

/// Extracts all non-empty lines from `<elsewhere>` on confidential jobs, even when bullets or the
/// closing `</elsewhere>` tag are missing.
fn confidential_elsewhere(message: &str) -> Vec<String> {
    let section = within(message, "elsewhere").or_else(|| {
        let (_, rest) = message.rsplit_once("<elsewhere>")?;
        Some(rest)
    });
    section
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let trimmed = line.trim();
            trimmed.strip_prefix(['*', '-']).map_or(trimmed, str::trim)
        })
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Extracts any non-empty text written after `</summary>` outside `<elsewhere>...</elsewhere>` so
/// malformed trailing findings on confidential jobs are sealed instead of dropped.
fn trailing_after_summary(message: &str) -> Vec<String> {
    let Some((_, after)) = message.rsplit_once("</summary>") else {
        return Vec::new();
    };
    let remainder = if let Some((before_elsewhere, rest)) = after.split_once("<elsewhere>") {
        let after_elsewhere = rest
            .rsplit_once("</elsewhere>")
            .map_or("", |(_, tail)| tail);
        format!("{before_elsewhere}\n{after_elsewhere}")
    } else {
        after.to_owned()
    };
    let trimmed = remainder.trim();
    if trimmed.is_empty() {
        Vec::new()
    } else {
        vec![trimmed.to_owned()]
    }
}

fn is_clean_no_change_note(note: &str) -> bool {
    let normalized = note.trim().trim_end_matches('.').to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "" | "no changes" | "no changes needed" | "nothing to change" | "no issues found"
    )
}

fn push_detail(details: &mut String, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    if !details.is_empty() {
        if !details.ends_with('\n') {
            details.push('\n');
        }
        details.push('\n');
    }
    details.push_str(trimmed);
    details.push('\n');
}

/// Whether the text has a sign-in of the agents in it.
pub fn has_secret(text: &str) -> bool {
    SIGN_INS
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .chain(pretended())
        .any(|value| value.len() > 8 && text.contains(&value))
}

#[cfg(not(test))]
const fn pretended() -> Option<String> {
    None
}

#[cfg(test)]
thread_local! {
    static PRETENDED: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn pretended() -> Option<String> {
    PRETENDED.with_borrow(Clone::clone)
}

/// Does this as if the agents signed in with this secret.
#[cfg(test)]
pub fn with_secret<T>(secret: &str, work: impl FnOnce() -> T) -> T {
    PRETENDED.set(Some(secret.to_owned()));
    let done = work();
    PRETENDED.set(None);
    done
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
        unchecked: Vec::new(),
        withheld: false,
        cost: 0.0,
        patch: String::new(),
        unfinished: false,
    }
}

#[cfg(all(test, unix))]
#[path = "work_tests.rs"]
mod tests;
