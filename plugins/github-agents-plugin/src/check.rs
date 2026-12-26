//! Checking what agents changed, one after another in a single checkout.
//!
//! Checks can compile. In one checkout they reuse what those before them built, need its space on the
//! disk only once, and never wait for each other's locks. The checkout also shows whether a check
//! fails without the changes, which is not the fault of an agent then.
use crate::{
    agent::SIGN_INS,
    git::{git, output, run},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read as _, Seek as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// With less than this left on the disk, what was built is removed.
const ROOM_KIB: u64 = 3 * 1024 * 1024;
/// How much of a check's output an agent gets to see.
const SHOWN: usize = 8000;

/// How a command failed.
#[derive(Clone, Debug)]
pub struct Failure {
    /// What it wrote.
    output: String,
    /// Whether it was ended because it took too long.
    late: bool,
}

impl Failure {
    /// What failed, for a pull request: the names of what did, and the end of the output.
    pub fn gist(&self) -> String {
        let lines = useful(&self.output);
        let (begin, end) = lines.split_at(lines.len().saturating_sub(30));
        let mut shown: Vec<_> = begin.iter().copied().filter(tells).take(10).collect();
        if !begin.is_empty() {
            shown.push("[…]");
        }
        shown.extend(end);
        if self.late {
            shown.push("It took too long and was ended.");
        }
        // One line can be long.
        let lines = shown.iter().map(|line| line.chars().take(300).collect());
        lines.collect::<Vec<String>>().join("\n")
    }

    /// All that it wrote.
    pub fn output(&self) -> &str {
        &self.output
    }
}

/// The checkout for checks.
pub struct Checks {
    place: PathBuf,
    time: Duration,
    /// How each command that was needed ends without any changes.
    before: BTreeMap<String, Option<Failure>>,
}

impl Checks {
    /// Makes the checkout, of the repository's current commit.
    pub fn new(root: &Path, place: PathBuf, time: Duration) -> Result<Self, String> {
        let path = place.display().to_string();
        git(
            root,
            &["worktree", "add", "--detach", "--quiet", &path, "HEAD"],
        )?;
        Ok(Self {
            place,
            time,
            before: BTreeMap::new(),
        })
    }

    /// Runs these commands with the changes. Returns those that say nothing about the changes,
    /// because they fail without them too, or what the changes break.
    pub fn run(&mut self, patch: &str, commands: &[String]) -> Result<Vec<String>, String> {
        let mut silent = Vec::new();
        let mut problems = Vec::new();
        for command in commands {
            let Some(mut failure) = self.with(patch, command)? else {
                continue;
            };
            if let Some(before) = self.without(command)? {
                let new = new_failures(&before, &failure);
                if new.is_empty() {
                    silent.push(command.clone());
                } else {
                    problems.push(format!(
                        "`{command}` fails without the changes too, but this is new:\n{}\n\n\
                         All of its output:\n{}",
                        new.join("\n"),
                        excerpt(&failure.output)
                    ));
                }
                continue;
            }
            let mut how = "fails".to_owned();
            if failure.late {
                // The time may have gone into building what every part needs, which is there now.
                let Some(again) = self.with(patch, command)? else {
                    continue;
                };
                failure = again;
                if failure.late {
                    let minutes = self.time.as_secs().div_ceil(60);
                    how = format!("does not end within {minutes} minutes");
                }
            }
            problems.push(format!("`{command}` {how}:\n{}", excerpt(&failure.output)));
        }
        if problems.is_empty() {
            Ok(silent)
        } else {
            Err(problems.join("\n\n"))
        }
    }

    fn with(&self, patch: &str, command: &str) -> Result<Option<Failure>, String> {
        self.reset()?;
        run(&self.place, "git", &["apply", "--index", "-"], Some(patch))?;
        self.execute(command)
    }

    fn without(&mut self, command: &str) -> Result<Option<Failure>, String> {
        if let Some(known) = self.before.get(command) {
            return Ok(known.clone());
        }
        self.reset()?;
        let ended = self.execute(command)?;
        self.before.insert(command.to_owned(), ended.clone());
        Ok(ended)
    }

    /// Back to the commit. Files that Git ignores stay, as what was built is among them.
    fn reset(&self) -> Result<(), String> {
        git(&self.place, &["reset", "--quiet", "--hard"])?;
        // Twice, as tests can leave repositories behind.
        git(
            &self.place,
            &["clean", "--quiet", "--force", "--force", "-d"],
        )
        .map(drop)
    }

    fn execute(&self, command: &str) -> Result<Option<Failure>, String> {
        self.make_room()?;
        let failure = shell(&self.place, command, self.time)?;
        // A full disk is no fault of the changes.
        if failure.is_some() && self.make_room()? {
            return shell(&self.place, command, self.time);
        }
        Ok(failure)
    }

    /// Removes what was built when the disk is nearly full. Returns whether it was.
    fn make_room(&self) -> Result<bool, String> {
        let free = output(&self.place, "df", &["-Pk", "."])
            .ok()
            .and_then(|text| text.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok());
        let full = free.is_some_and(|free: u64| free < ROOM_KIB);
        if full {
            println!("The disk is nearly full, so what was built is removed.");
            git(&self.place, &["clean", "--quiet", "--force", "-d", "-X"])?;
        }
        Ok(full)
    }
}

/// Runs a shell command without the agents' sign-ins. Ends it, with all that it started, when it takes
/// too long. Returns how it failed, if it did.
pub fn shell(directory: &Path, command: &str, time: Duration) -> Result<Option<Failure>, String> {
    execute(directory, command, time).map_err(|error| format!("`{command}`: {error}"))
}

fn execute(directory: &Path, command: &str, time: Duration) -> std::io::Result<Option<Failure>> {
    let mut output = tempfile::tempfile()?;
    let mut bash = Command::new("bash");
    bash.args(["-c", command])
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output.try_clone()?);
    for name in SIGN_INS {
        bash.env_remove(name);
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut bash, 0);
    let mut child = bash.spawn()?;
    let begin = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if begin.elapsed() > time {
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    // Tests can leave processes behind, also when they succeed.
    #[cfg(unix)]
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{}", child.id())])
        .stderr(Stdio::null())
        .status();
    if status.is_none() {
        // It may have ended by now.
        let _ = child.kill();
        child.wait()?;
    }
    if status.is_some_and(|status| status.success()) {
        return Ok(None);
    }
    let mut text = Vec::new();
    output.rewind()?;
    output.read_to_end(&mut text)?;
    Ok(Some(Failure {
        output: String::from_utf8_lossy(&text).into_owned(),
        late: status.is_none(),
    }))
}

/// Whether Cargo or Rust's tests name with this line something that fails.
fn tells(line: &&str) -> bool {
    line.starts_with("error[")
        || line.starts_with("error: could not compile")
        || (line.starts_with("test ") && line.ends_with("... FAILED"))
}

/// What fails now and did not before, by the lines with which Cargo and Rust's tests report it.
pub fn new_failures<'text>(before: &Failure, after: &'text Failure) -> Vec<&'text str> {
    if after.late && !before.late {
        return vec!["It does not end any more."];
    }
    let known: BTreeSet<_> = before.output.lines().filter(tells).collect();
    after
        .output
        .lines()
        .filter(tells)
        .filter(|line| !known.contains(line))
        .collect()
}

/// The lines that do not only tell of progress.
fn useful(output: &str) -> Vec<&str> {
    let progress = [
        "Blocking",
        "Checking",
        "Compiling",
        "Downloaded",
        "Downloading",
        "Locking",
        "Updating",
    ];
    output
        .lines()
        .filter(|line| {
            let first = line.split_whitespace().next().unwrap_or_default();
            let working = line.starts_with(' ') && progress.contains(&first);
            let passed = line.starts_with("test ") && line.ends_with("... ok");
            !(working || passed)
        })
        .collect()
}

/// The output without the lines that tell of progress, and without its middle if it is long.
/// Compilers say what matters first, tests last.
fn excerpt(output: &str) -> String {
    let letters: Vec<char> = useful(output).join("\n").chars().collect();
    if letters.len() <= SHOWN {
        return letters.into_iter().collect();
    }
    let half = SHOWN / 2;
    let begin: String = letters[..half].iter().collect();
    let end: String = letters[letters.len() - half..].iter().collect();
    format!("{begin}\n[…]\n{end}")
}

#[cfg(all(test, unix))]
#[path = "check_tests.rs"]
mod tests;
