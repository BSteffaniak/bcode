//! Reviewing pull requests and answering those who write to the bot.
//!
//! Each run has stages, each a job of the workflow with no more rights than it needs. `admit` decides
//! whether there is something to do. `collect` and `answer` run where the agent is: first the thread
//! and the files are fetched, then the agent works on them without any token of GitHub. `post` takes
//! the result as text of a stranger, checks it and does the rest.
//!
//! No stage beside a secret runs code of a pull request: its files are written down and read.
use crate::{
    agent::{Agents, Outcome},
    git::{self, git},
    work::{has_secret, within},
};
use chrono::{DateTime, Utc};
use github::{GitHub, Refusal, id, text};
use mark::{Mark, State};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub mod cli;
pub mod github;
pub mod harmless;
pub mod mark;
pub mod mention;
pub mod review;

#[cfg(test)]
pub mod fake;

/// Pages of a hundred comments that are read at most.
const PAGES: usize = 20;
/// The longest answer that is posted. GitHub refuses more than 65,536 characters.
pub const LONGEST: usize = 20_000;

/// The run and where it is.
pub struct Here<'run> {
    /// GitHub as the account that answers.
    pub github: &'run dyn GitHub,
    /// GitHub as the workflow itself, which may see its runs.
    pub runs: &'run dyn GitHub,
    /// The repository, as OWNER/REPOSITORY.
    pub repository: String,
    /// The login of the account that answers.
    pub bot: String,
    /// The number of the run.
    pub run: u64,
    /// The page of the run.
    pub page: String,
    /// The time.
    pub now: DateTime<Utc>,
}

/// Which comments these are, because GitHub keeps them apart.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Where {
    /// In the conversation of an issue or a pull request.
    Conversation,
    /// At a line of a pull request.
    Line,
}

impl Where {
    const fn path(self) -> &'static str {
        match self {
            Self::Conversation => "issues/comments",
            Self::Line => "pulls/comments",
        }
    }
}

impl Here<'_> {
    /// The path of something in the repository.
    pub fn path(&self, rest: &str) -> String {
        format!("repos/{}/{rest}", self.repository)
    }

    /// The comments in the conversation of this issue or pull request.
    pub fn conversation(&self, number: u64) -> Result<Vec<Value>, Refusal> {
        let path = self.path(&format!("issues/{number}/comments"));
        self.github.list(&path, None, PAGES)
    }

    /// The comments at lines of this pull request.
    pub fn at_lines(&self, number: u64) -> Result<Vec<Value>, Refusal> {
        let path = self.path(&format!("pulls/{number}/comments"));
        self.github.list(&path, None, PAGES)
    }

    /// Writes a new comment into the conversation and returns its number.
    pub fn say(&self, number: u64, mark: &Mark, words: &str) -> Result<u64, Refusal> {
        let path = self.path(&format!("issues/{number}/comments"));
        let body = json!({ "body": format!("{mark}\n{words}") });
        self.github
            .call("POST", &path, Some(&body))
            .map(|it| id(&it))
    }

    /// Replaces what a comment of the bot says.
    pub fn edit(
        &self,
        place: Where,
        comment: u64,
        mark: &Mark,
        words: &str,
    ) -> Result<(), Refusal> {
        let path = self.path(&format!("{}/{comment}", place.path()));
        let body = json!({ "body": format!("{mark}\n{words}") });
        self.github.call("PATCH", &path, Some(&body)).map(drop)
    }

    /// This comment, if it is still there.
    pub fn comment(&self, place: Where, comment: u64) -> Result<Option<Value>, Refusal> {
        present(
            self.github
                .get(&self.path(&format!("{}/{comment}", place.path()))),
        )
    }

    /// Whether this run is still under way, and not this one.
    pub fn is_running(&self, run: u64) -> Result<bool, Refusal> {
        if run == self.run {
            return Ok(false);
        }
        let run = present(self.runs.get(&self.path(&format!("actions/runs/{run}"))))?;
        Ok(run.is_some_and(|run| text(&run, "status") != "completed"))
    }

    /// Whether so many runs before this one began within a day, only counting those with a number
    /// below `before`. Each leaves an artifact of this name, and other workflows cannot leave one that
    /// counts. Far more artifacts than that are taken for a used-up day too: somebody else leaves them,
    /// and to look at each would use up what GitHub answers within an hour.
    pub fn is_used_up(&self, artifact: &str, limit: usize, before: u64) -> Result<bool, Refusal> {
        const OTHERS: usize = 100;
        let most = limit.saturating_add(OTHERS);
        let own = self.workflow(self.run)?;
        let path = self.path(&format!("actions/artifacts?name={artifact}"));
        let artifacts = self.runs.list(&path, Some("artifacts"), most / 100 + 1)?;
        // GitHub lists the newest first, so what is not on these pages is older still.
        let of_today = artifacts
            .iter()
            .filter(|artifact| self.is_of_today(text(artifact, "created_at")));
        let mut count = 0;
        for (seen, artifact) in of_today.enumerate() {
            if seen >= most {
                return Ok(true);
            }
            let run = id(&artifact["workflow_run"]);
            if run != self.run && run < before && self.workflow(run)? == own {
                count += 1;
            }
            if count >= limit {
                return Ok(true);
            }
        }
        Ok(count >= limit)
    }

    /// Whether this time is less than a day ago.
    pub fn is_of_today(&self, time: &str) -> bool {
        moment(time).is_some_and(|time| self.now - time < chrono::Duration::days(1))
    }

    /// The workflow of a run, if that was the repository's own. A pull request from a fork can bring
    /// another workflow under the same path, which GitHub takes for the same one.
    fn workflow(&self, run: u64) -> Result<Option<u64>, Refusal> {
        let run = present(self.runs.get(&self.path(&format!("actions/runs/{run}"))))?;
        let is_own = |run: &Value| match text(run, "event") {
            // From the default branch, whoever caused it.
            "issues" | "issue_comment" | "pull_request_target" | "workflow_dispatch" => true,
            "pull_request_review" | "pull_request_review_comment" => {
                text(&run["head_repository"], "full_name") == self.repository
            }
            _ => false,
        };
        Ok(run
            .filter(is_own)
            .and_then(|run| run["workflow_id"].as_u64()))
    }

    /// What a comment says about work that ended without a result.
    pub fn regrets(&self, ended: &Ended, again: &str) -> String {
        let run = format!("[The run]({})", self.page);
        match ended {
            Ended::Limit(why) => harmless::line(why, 500),
            Ended::Spent(why) => format!(
                "Claude does no more work with this repository's sign-in now: {}\n\nNothing is \
                 repeated by itself. When there is usage again, write `{again}`. {run} has the log.",
                harmless::line(why, 300)
            ),
            Ended::Failed(why) => format!(
                "This failed: {}\n\n{run} has the log. To try again, write `{again}`.",
                harmless::line(why, 300)
            ),
        }
    }
}

/// Nothing to do. The log says why.
fn no<T>(why: &str) -> Option<T> {
    println!("Nothing to do: {why}.");
    None
}

/// What is there, or nothing if it is not there any more.
pub fn present(answer: Result<Value, Refusal>) -> Result<Option<Value>, Refusal> {
    match answer {
        Ok(value) => Ok(Some(value)),
        Err(refusal) if refusal.is_gone() => Ok(None),
        Err(refusal) => Err(refusal),
    }
}

/// The time that GitHub wrote like this.
pub fn moment(time: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(time)
        .ok()
        .map(|time| time.to_utc())
}

/// The name of a commit as people write it.
pub fn short(commit: &str) -> &str {
    commit.get(..9).unwrap_or(commit)
}

/// Why there is no result.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Ended {
    /// Something failed.
    Failed(String),
    /// The sign-in is refused or its limit is reached.
    Spent(String),
    /// The runs of the day are used up.
    Limit(String),
}

impl Ended {
    /// What a mark says about it.
    pub const fn state(&self) -> State {
        match self {
            Self::Failed(_) => State::Failed,
            Self::Spent(_) => State::Spent,
            Self::Limit(_) => State::Limit,
        }
    }
}

/// Has an agent answer with JSON between `<result>` and `</result>`. It gets a second chance when that
/// cannot be read. Returns it with what the use would cost as an API.
pub fn ask<T: DeserializeOwned>(
    agents: &Agents,
    directory: &Path,
    prompt: &str,
) -> Result<(T, f64), Ended> {
    let mut spent = 0.0;
    let mut request = prompt.to_owned();
    let mut problem = String::new();
    for _ in 0..2 {
        let message = match agents.run(directory, &request) {
            Outcome::Done { message, cost } => {
                spent += cost;
                message
            }
            Outcome::OutOfTime => {
                let minutes = agents.time.as_secs() / 60;
                return Err(Ended::Failed(format!(
                    "not finished within {minutes} minutes"
                )));
            }
            Outcome::Failed(why) => return Err(Ended::Failed(without_secret(why))),
            Outcome::Stopped(why) => return Err(Ended::Spent(without_secret(why))),
        };
        // The one secret in its reach. Nothing of such an answer can be trusted.
        if has_secret(&message) {
            return Err(Ended::Failed(
                "the answer had a credential in it".to_owned(),
            ));
        }
        match serde_json::from_str(within(&message, "result").unwrap_or(&message).trim()) {
            Ok(answer) => return Ok((answer, spent)),
            Err(error) => problem = error.to_string(),
        }
        request = format!(
            "{prompt}\n\nThis was done already, but the answer could not be read: {problem}. Give it \
             again, complete and in the form that is asked for:\n\n{message}\n"
        );
    }
    Err(Ended::Failed(format!(
        "the answer could not be read: {problem}"
    )))
}

fn without_secret(why: String) -> String {
    if has_secret(&why) {
        "the reason had a credential in it".to_owned()
    } else {
        why
    }
}

/// A commit's files, written down for an agent.
#[derive(Debug, Deserialize, Serialize)]
pub struct Files {
    /// Where they are.
    pub place: PathBuf,
    /// Git's data on them. It is not beside the files, so an agent cannot change what Git does.
    data: PathBuf,
}

/// Settings with which Git runs nothing that a repository names, and writes links as plain files, so
/// that none leads out of the directory.
const CAREFUL: [&str; 12] = [
    "-c",
    "core.symlinks=false",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "filter.lfs.smudge=",
    "-c",
    "filter.lfs.clean=",
    "-c",
    "filter.lfs.process=",
    "-c",
    "filter.lfs.required=false",
];

/// Runs Git so that it runs nothing else.
pub fn careful_git(root: &Path, arguments: &[&str]) -> Result<String, String> {
    git(root, &[&CAREFUL[..], arguments].concat())
}

impl Files {
    /// Writes them down.
    pub fn of(root: &Path, commit: &str, place: PathBuf) -> Result<Self, String> {
        let path = place.display().to_string();
        careful_git(
            root,
            &["worktree", "add", "--detach", "--quiet", &path, commit],
        )?;
        let link = place.join(".git");
        let data = std::fs::read_to_string(&link).map_err(|error| error.to_string())?;
        std::fs::remove_file(&link).map_err(|error| error.to_string())?;
        let data = data.trim().trim_start_matches("gitdir:").trim().into();
        Ok(Self { place, data })
    }

    /// Runs Git on them.
    pub fn git(&self, arguments: &[&str]) -> Result<String, String> {
        let data = self.data.display().to_string();
        let place = self.place.display().to_string();
        let on = ["--git-dir", &data, "--work-tree", &place];
        careful_git(&self.place, &[&on[..], arguments].concat())
    }
}

/// Fetches these commits, with this token.
pub fn fetch(root: &Path, token: &str, depth: Option<u32>, commits: &[&str]) -> Result<(), String> {
    let depth = depth.map(|depth| format!("--depth={depth}"));
    let mut arguments = vec!["fetch", "--quiet", "--no-tags"];
    arguments.extend(depth.as_deref());
    arguments.push("origin");
    arguments.extend(commits);
    remote(root, token, &arguments)
}

/// Runs Git with what the other side has to know, which gets into no file.
/// Runs git against `origin` using `token`, returning stdout.
pub fn remote_output(root: &Path, token: &str, arguments: &[&str]) -> Result<String, String> {
    let helper = [
        "-c",
        "credential.helper=",
        "-c",
        "credential.helper=!gh auth git-credential",
    ];
    let arguments = [&CAREFUL[..], &helper, arguments].concat();
    git::run_with(root, "git", &arguments, None, &[("GH_TOKEN", token)])
}

/// Runs git against `origin` using `token`, discarding stdout.
pub fn remote(root: &Path, token: &str, arguments: &[&str]) -> Result<(), String> {
    remote_output(root, token, arguments).map(drop)
}

/// Puts the files that every agent reads first beside its own, from the checkout of the default
/// branch, and returns the words that name them.
pub fn give_context(root: &Path, context: &[String], place: &Path) -> Result<String, String> {
    let mut words = String::new();
    for file in context {
        let Ok(rules) = std::fs::read(root.join(file)) else {
            println!("::warning::There is no {}", harmless::line(file, 200));
            continue;
        };
        let to = place.join("rules").join(file);
        let directory = to.parent().unwrap_or(place);
        std::fs::create_dir_all(directory)
            .and_then(|()| std::fs::write(&to, rules))
            .map_err(|error| format!("{file}: {error}"))?;
        words.push_str("* rules/");
        words.push_str(file);
        words.push('\n');
    }
    if !words.is_empty() {
        words = format!("\nRead these files of the repository first, and follow them:\n\n{words}");
    }
    Ok(words)
}

/// Writes something for another stage or an agent.
pub fn write(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
    std::fs::write(path, text).map_err(|error| format!("{}: {error}", path.display()))
}

/// Reads what another stage wrote.
pub fn read<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
    let text =
        std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))
}
