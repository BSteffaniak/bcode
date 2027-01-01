//! What agents do: a job of the repository, or one that comes with Bcode.
use crate::git::run;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Deserializer};
use std::path::Path;

/// Where a repository describes its jobs.
pub const DIRECTORY: &str = ".github/agents";

const BUNDLED: [(&str, &str); 4] = [
    ("readme", include_str!("jobs/readme.toml")),
    ("rustdoc", include_str!("jobs/rustdoc.toml")),
    ("security", include_str!("jobs/security.toml")),
    ("tests", include_str!("jobs/tests.toml")),
];

/// Jobs that answer to what happens in the repository, instead of going through its parts.
const REPLIES: [(&str, &str); 2] = [
    ("review", include_str!("jobs/review.toml")),
    ("mention", include_str!("jobs/mention.toml")),
];

/// The names of the jobs that come with Bcode.
pub fn bundled_names() -> impl Iterator<Item = &'static str> {
    BUNDLED.iter().map(|(name, _)| *name)
}

/// One job, done for each part of a repository by an agent of its own.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)] // Each is a setting that says something of its own.
pub struct Job {
    /// Title of the pull request.
    pub title: String,
    /// What to do. `{package}` and `{path}` stand for the part's name and directory.
    pub prompt: String,
    /// Files of the repository that every agent is told to read first.
    #[serde(default)]
    pub context: Vec<String>,
    /// Only packages that have this file.
    pub needs: Option<String>,
    /// Whether the repository as a whole is a part too, beside its packages.
    #[serde(default)]
    pub root: bool,
    /// The files an agent may change, below the part's directory. Other changes are dropped.
    pub edits: Vec<String>,
    /// Whether nothing but Rust's documentation comments may change.
    #[serde(default)]
    pub only_docs: bool,
    /// Whether nothing but tests may change: files below `tests`, and in `src` what is only compiled
    /// for tests.
    #[serde(default)]
    pub only_tests: bool,
    /// Command that puts files into their usual layout after each agent, such as a formatter. It is
    /// not used on a part that it would change already before the agent begins.
    pub tidy: Option<String>,
    /// Commands that have to succeed after each agent, unless they fail the same way without its
    /// changes. It gets one chance to repair what fails.
    #[serde(default, deserialize_with = "one_or_more")]
    pub check: Vec<String>,
    /// Minutes that one of these commands may take.
    #[serde(default = "default_check_minutes")]
    pub check_minutes: u64,
    /// Whether a second agent looks through the changes of each, corrects what is wrong in them and
    /// undoes what the prompt gives no reason for. The one who made a change defends it.
    #[serde(default = "yes")]
    pub review: bool,
    /// Whether what the agents find and do not fix is kept from the public.
    #[serde(default)]
    pub confidential: bool,
    /// Command that checks the whole repository once, with everyone's changes.
    pub verify: Option<String>,
    /// First line of each commit.
    pub commit: String,
    /// Model to use, unless the run names one.
    pub model: Option<String>,
    /// Minutes one agent may take, and as many again if it has to repair something.
    #[serde(default = "default_minutes")]
    pub minutes: u64,
}

const fn yes() -> bool {
    true
}

const fn default_minutes() -> u64 {
    20
}

const fn default_check_minutes() -> u64 {
    30
}

/// Reads one command or a list of them.
pub fn one_or_more<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Commands {
        One(String),
        More(Vec<String>),
    }
    Ok(match Commands::deserialize(deserializer)? {
        Commands::One(command) => vec![command],
        Commands::More(commands) => commands,
    })
}

/// One part of the repository.
#[derive(Clone, Debug, Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct Part {
    /// Name of the package.
    pub name: String,
    /// Directory in the repository, `.` for all of it.
    pub path: String,
}

impl Part {
    /// This file's path in the repository.
    pub fn file(&self, file: &str) -> String {
        if self.path == "." {
            file.to_owned()
        } else {
            format!("{}/{file}", self.path)
        }
    }

    /// This file's path below the part's directory, if it is there.
    pub fn within<'file>(&self, file: &'file str) -> Option<&'file str> {
        if self.path == "." {
            return Some(file);
        }
        file.strip_prefix(&self.path)
            .and_then(|file| file.strip_prefix('/'))
    }

    /// The text with this part's name and directory put in.
    pub fn fill(&self, text: &str) -> String {
        text.replace("{package}", &self.name)
            .replace("{path}", &self.path)
    }
}

impl Job {
    /// The repository's job of this name, else the bundled one. A repository's job that names a
    /// bundled one in `extends` only has to say what differs.
    pub fn load(root: &Path, name: &str) -> Result<Self, String> {
        let table = table(root, name)?;
        let job: Self = table
            .try_into()
            .map_err(|error| format!("job `{name}`: {error}"))?;
        job.editable()?;
        Ok(job)
    }

    /// Whether it may change what the code does, so that other jobs have to look at it again.
    pub fn changes_code(&self) -> bool {
        !self.only_docs
            && !self.only_tests
            && self
                .editable()
                .is_ok_and(|editable| editable.is_match("src/lib.rs"))
    }

    /// The files an agent may change.
    pub fn editable(&self) -> Result<GlobSet, String> {
        globs(&self.edits)
    }
}

/// Matches files that one of these patterns fits. `*` stays within a directory.
pub fn globs(patterns: &[String]) -> Result<GlobSet, String> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        set.add(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map_err(|error| error.to_string())?,
        );
    }
    set.build().map_err(|error| error.to_string())
}

/// What the repository says about the job of this name, else what the bundled one says. A repository's
/// job that names a bundled one in `extends` only has to say what differs.
pub fn table(root: &Path, name: &str) -> Result<toml::Table, String> {
    if !is_name(name) {
        return Err(format!("`{name}` cannot be the name of a job"));
    }
    let path = root.join(DIRECTORY).join(format!("{name}.toml"));
    let table = match std::fs::read_to_string(&path) {
        Ok(text) => {
            let mut own: toml::Table =
                toml::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
            match own.remove("extends") {
                Some(base) => {
                    let base = base.as_str().and_then(bundled).ok_or_else(|| {
                        format!("{}: `extends` names no bundled job", path.display())
                    })??;
                    base.into_iter().chain(own).collect()
                }
                None => own,
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => bundled(name)
            .ok_or_else(|| format!("there is no job `{name}`: {} is missing", path.display()))??,
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    Ok(table)
}

fn bundled(name: &str) -> Option<Result<toml::Table, String>> {
    let (_, text) = BUNDLED
        .iter()
        .chain(&REPLIES)
        .find(|(bundled, _)| *bundled == name)?;
    Some(toml::from_str(text).map_err(|error| error.to_string()))
}

/// Whether a job is the bundled `security` job or extends it, so scheduled runs must keep
/// `confidential = true` and encrypt unfixed findings for `readers`.
#[must_use]
pub fn requires_scheduled_confidentiality(root: &Path, name: &str) -> bool {
    if name == "security" {
        return true;
    }
    if !is_name(name) {
        return false;
    }
    let path = root.join(DIRECTORY).join(format!("{name}.toml"));
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str::<toml::Table>(&text).ok())
        .and_then(|table| {
            table
                .get("extends")
                .and_then(toml::Value::as_str)
                .map(|base| base == "security")
        })
        .unwrap_or(false)
}

/// Rejects scheduling `security` (or any job extending `security`) when its effective definition
/// sets `confidential = false` or omits `confidential` in a replacement file.
pub fn ensure_scheduled_confidentiality(root: &Path, name: &str, job: &Job) -> Result<(), String> {
    if !job.confidential && requires_scheduled_confidentiality(root, name) {
        return Err(format!(
            "Job `{name}` cannot run on a schedule with `confidential = false`; set \
             `confidential = true` in `.github/agents/{name}.toml` so unfixed findings are \
             encrypted for `readers`."
        ));
    }
    Ok(())
}

/// Whether a job can have this name.
pub fn is_name(text: &str) -> bool {
    text.chars()
        .all(|letter| letter.is_ascii_alphanumeric() || "-_".contains(letter))
}

/// Whether two versions of a Rust file differ in documentation comments and layout alone. A comment
/// on a part of a declaration can make rustfmt spread that over several lines, so versions that look
/// different are compared once more as rustfmt, set up as in the directory, writes them without
/// their documentation.
pub fn only_docs_differ(directory: &Path, before: &str, after: &str) -> bool {
    let (before, after) = (code(before), code(after));
    let formatted = |text: &str| {
        let arguments = ["--edition", "2024", "--emit", "stdout"];
        run(directory, "rustfmt", &arguments, Some(text)).ok()
    };
    before == after
        || formatted(&before)
            .zip(formatted(&after))
            .is_some_and(|(before, after)| before == after)
}

/// The lines that are neither blank nor documentation.
fn code(text: &str) -> String {
    text.lines()
        .map(str::trim_end)
        .filter(|line| {
            let line = line.trim_start();
            let doc =
                line.starts_with("//!") || (line.starts_with("///") && !line.starts_with("////"));
            !doc && !line.is_empty()
        })
        .flat_map(|line| [line, "\n"])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_jobs_can_be_used_and_adapted() {
        let root = tempfile::tempdir().expect("root");
        for (name, _) in BUNDLED {
            Job::load(root.path(), name).expect(name);
        }
        let directory = root.path().join(DIRECTORY);
        std::fs::create_dir_all(&directory).expect("directory");
        std::fs::write(
            directory.join("docs.toml"),
            "extends = 'rustdoc'\ntitle = 'Ours'\n",
        )
        .expect("job");
        let job = Job::load(root.path(), "docs").expect("job");
        assert_eq!(job.title, "Ours");
        assert!(job.only_docs, "the rest is the bundled one's");
        std::fs::write(directory.join("odd.toml"), "extends = 'rustdoc'\nwat = 1\n").expect("job");
        assert!(Job::load(root.path(), "odd").is_err());
        assert!(Job::load(root.path(), "none").is_err());
        assert!(Job::load(root.path(), "../rustdoc").is_err());
    }

    #[test]
    fn a_job_edits_only_its_files() {
        let root = tempfile::tempdir().expect("root");
        let editable = Job::load(root.path(), "rustdoc")
            .and_then(|job| job.editable())
            .expect("patterns");
        assert!(editable.is_match("src/lib.rs"));
        assert!(editable.is_match("src/deep/er/mod.rs"));
        assert!(!editable.is_match("models/src/lib.rs"), "another package");
        assert!(!editable.is_match("Cargo.toml"));
    }

    #[test]
    fn code_and_ordinary_comments_are_not_documentation() {
        let here = Path::new(".");
        let before = "// why\nfn a() {}\n";
        assert!(only_docs_differ(
            here,
            before,
            "//! Mod.\n\n// why\n/// Does.\nfn a() {}\n"
        ));
        assert!(!only_docs_differ(here, before, "/// Does.\nfn a() {}\n"));
        assert!(!only_docs_differ(here, before, "// why\nfn a() { b() }\n"));
        assert!(!only_docs_differ(
            here,
            before,
            "// why\n//// not docs\nfn a() {}\n"
        ));
    }

    #[test]
    fn documentation_may_need_another_layout() {
        let here = Path::new(".");
        let before = "enum E {\n    A { x: &'static str },\n}\nconst B: &str = \"a b\";\n";
        let after = "enum E {\n    A {\n        /// X.\n        x: &'static str,\n    },\n}\n\
                     const B: &str = \"a b\";\n";
        assert!(only_docs_differ(here, before, after));
        let other = after.replace("a b", "a  b");
        assert!(
            !only_docs_differ(here, before, &other),
            "text is not layout"
        );
    }
}
