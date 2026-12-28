//! Beginning on a machine that nobody named: with the project that the user is in.
use crate::{
    layers::checkout_name,
    placement::repository,
    providers::Provider,
    setup::{login, quote, remote},
};
use bcode_machine_models::Machine;
use futures_util::future::join4;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// The checkout that a command runs in.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Here {
    /// Address of its remote, without any sign-in that it holds.
    pub origin: Option<String>,
    branch: Option<String>,
    /// Commits that no branch of the remote is known to have, and files that were changed.
    unsent: (usize, usize),
}

/// What Git prints, unless it fails.
async fn git(directory: &Path, arguments: &[&str]) -> Option<String> {
    let output = tokio::process::Command::new("git")
        .current_dir(directory)
        .args(arguments)
        .stderr(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned();
    (output.status.success() && !text.is_empty()).then_some(text)
}

impl Here {
    pub async fn read(directory: &Path) -> Self {
        let commits = ["rev-list", "--count", "HEAD", "--not", "--remotes=origin"];
        let (origin, branch, commits, changed) = join4(
            git(directory, &["remote", "get-url", "origin"]),
            git(directory, &["symbolic-ref", "--quiet", "--short", "HEAD"]),
            git(directory, &commits),
            git(directory, &["status", "--porcelain"]),
        )
        .await;
        Self {
            origin: origin.map(|address| crate::cli::without_sign_in(&address)),
            branch,
            unsent: (
                commits.and_then(|count| count.parse().ok()).unwrap_or(0),
                changed.map_or(0, |changed| changed.lines().count()),
            ),
        }
    }

    /// What stays behind, for people.
    fn left_behind(&self) -> Option<String> {
        let count = |count: usize, one: &str, many: &str| match count {
            0 => None,
            1 => Some(format!("1 {one}")),
            count => Some(format!("{count} {many}")),
        };
        let (commits, files) = self.unsent;
        let each = [
            count(commits, "commit", "commits"),
            count(files, "changed file", "changed files"),
        ];
        let each: Vec<_> = each.into_iter().flatten().collect();
        (!each.is_empty()).then(|| each.join(" and "))
    }

    /// Have the project on a machine, on the same branch. Returns its directory there, relative to
    /// the home directory, or nothing outside of a project.
    ///
    /// # Errors
    /// When it is not there afterwards.
    pub async fn bring(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
    ) -> Result<Option<String>, String> {
        self.bring_with(provider, machine, bring_command).await
    }

    /// The same on a machine that was used before and has nothing of its own: the project is then as
    /// on a new one, but for files that Git ignores.
    ///
    /// # Errors
    /// When it is not there afterwards.
    pub async fn bring_afresh(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
    ) -> Result<Option<String>, String> {
        self.bring_with(provider, machine, afresh_command).await
    }

    async fn bring_with(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
        command: fn(&str, &str, Option<&str>) -> String,
    ) -> Result<Option<String>, String> {
        let Some(address) = &self.origin else {
            return Ok(None);
        };
        let Some(project) = repository(address) else {
            eprintln!(
                "{}: this checkout is not from a server that it can reach, so it is not there",
                machine.name
            );
            return Ok(None);
        };
        let directory = checkout_name(address)
            .ok_or_else(|| format!("no directory can be named after {address}"))?;
        // A layer or the provider may have brought it.
        let there = format!(
            "git -C {} remote get-url origin 2>/dev/null || :",
            quote(&directory)
        );
        let there = remote(provider, machine, &login(&there), &[]).await?;
        let there = there.lines().filter_map(repository).next_back();
        if let Some(other) = there.filter(|other| *other != project) {
            return Err(format!("~/{directory} there is {other}, and not {project}"));
        }
        let command = login(&command(address, &directory, self.branch.as_deref()));
        let output = remote(provider, machine, &command, &[]).await?;
        if let Some(branch) = &self.branch
            && output.lines().any(|line| line == NO_BRANCH)
        {
            eprintln!(
                "{}: the server does not have the branch {branch}, so it begins on the usual one",
                machine.name
            );
        }
        if let Some(left) = self.left_behind() {
            eprintln!(
                "{}: it does not have {left}, which are only on this computer",
                machine.name
            );
        }
        Ok(Some(directory))
    }
}

/// Use the projects that the service itself put on a new machine, wherever they are. Everything else
/// looks for them in the home directory, so there is a link. Without it, they are cloned as elsewhere.
pub async fn link_projects(provider: &Provider<'_>, machine: &Machine) {
    let said = |error: String| {
        eprintln!(
            "{}: a project that may be there already is not used: {error}",
            machine.name
        );
    };
    let projects = match provider.projects(&machine.id).await {
        Ok(projects) => projects,
        Err(error) => return said(error),
    };
    for project in projects {
        let Some(name) = checkout_name(&project.repository) else {
            continue;
        };
        if !project.directory.starts_with('/') || project.directory.contains(char::is_control) {
            continue;
        }
        let command = login(&link_command(&project.directory, &name));
        if let Err(error) = remote(provider, machine, &command, &[]).await {
            said(error);
        }
    }
}

/// Links to a checkout from the home directory, unless something is there, and notes that for
/// whoever looks for checkouts.
fn link_command(directory: &str, name: &str) -> String {
    let (directory, name) = (quote(directory), quote(name));
    format!(
        "cd && [ -e {directory}/.git ] && [ ! -e {name} ] && [ ! -L {name} ] || exit 0\n\
         notes=${{XDG_STATE_HOME:-$HOME/.local/state}}/bcode\n\
         ln -s {directory} {name} && mkdir -p \"$notes\" &&\n\
         printf '%s\\n' {name} >>\"$notes/linked-projects\""
    )
}

const NO_BRANCH: &str = "BCODE_NO_BRANCH";

/// Clones the repository unless it is there, and goes to the branch. Whatever is there already stays:
/// a machine that was copied may have work on it.
fn bring_command(address: &str, directory: &str, branch: Option<&str>) -> String {
    let (address, directory) = (quote(address), quote(directory));
    let to_branch = branch.map_or_else(String::new, |branch| {
        let remote = quote(&format!("origin/{branch}"));
        let spec = quote(&format!(
            "+refs/heads/{branch}:refs/remotes/origin/{branch}"
        ));
        let branch = quote(branch);
        format!(
            "if git fetch -q origin {spec} </dev/null >&2; then\n\
             git checkout -q {branch} -- 2>/dev/null || \
             git checkout -q -b {branch} {remote} >&2 || exit 1\n\
             git merge -q --ff-only {remote} >&2 || :\n\
             else echo {NO_BRANCH}; fi\n"
        )
    });
    format!(
        "export GIT_TERMINAL_PROMPT=0\n\
         [ -e {directory}/.git ] || git clone -q -- {address} {directory} </dev/null >&2 || exit 1\n\
         cd {directory} || exit 1\n{to_branch}"
    )
}

/// Goes to where the server is, on the branch that is wanted or else on the usual one, wherever the
/// last task left the checkout. Git refuses it where that would replace a file.
fn afresh_command(address: &str, directory: &str, branch: Option<&str>) -> String {
    let to_usual = "git remote set-head origin --auto </dev/null >&2 || :\n\
         usual=$(git symbolic-ref -q --short refs/remotes/origin/HEAD) || exit 1\n\
         git fetch -q origin \"+refs/heads/${usual#origin/}:refs/remotes/$usual\" </dev/null >&2 || exit 1\n\
         git checkout -q -B \"${usual#origin/}\" \"$usual\" -- >&2 || exit 1\n";
    let to_branch = branch.map_or_else(
        || to_usual.to_owned(),
        |branch| {
            let remote = quote(&format!("origin/{branch}"));
            let spec = quote(&format!(
                "+refs/heads/{branch}:refs/remotes/origin/{branch}"
            ));
            let branch = quote(branch);
            format!(
                "if git fetch -q origin {spec} </dev/null >&2; then\n\
                 git checkout -q -B {branch} {remote} -- >&2 || exit 1\n\
                 else echo {NO_BRANCH}\n{to_usual}fi\n"
            )
        },
    );
    format!("{}{to_branch}", bring_command(address, directory, None))
}

/// What a new machine is called when nobody says it: after the project, with a number.
pub fn free_name(origin: Option<&str>, is_taken: impl Fn(&str) -> bool) -> String {
    let base = origin.and_then(checkout_name).unwrap_or_default();
    // The number needs some room, and providers may allow less than Bcode does.
    let base: String = base
        .to_lowercase()
        .replace(['.', '_'], "-")
        .chars()
        .take(40)
        .collect();
    let base = base.trim_matches('-');
    let base = if base.is_empty() { "machine" } else { base };
    let mut number = 1_u64;
    loop {
        let name = format!("{base}-{number}");
        if !is_taken(&name) {
            return name;
        }
        number += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn run(directory: &Path, words: &[&str]) {
        let done = Command::new("git")
            .current_dir(directory)
            .args([
                "-c",
                "user.name=a",
                "-c",
                "user.email=a@b.c",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(words)
            .output()
            .expect("git");
        assert!(
            done.status.success(),
            "{words:?}: {}",
            String::from_utf8_lossy(&done.stderr)
        );
    }

    /// Does what a machine would, in this directory.
    fn bring(home: &Path, address: &str, branch: Option<&str>) -> (bool, String) {
        let done = Command::new("sh")
            .current_dir(home)
            .args(["-c", &bring_command(address, "web", branch)])
            .output()
            .expect("sh");
        (
            done.status.success(),
            String::from_utf8_lossy(&done.stdout).into_owned(),
        )
    }

    #[tokio::test]
    async fn the_project_is_cloned_on_the_branch_that_the_user_is_on() {
        let directory = tempfile::tempdir().expect("directory");
        let at = |name: &str| directory.path().join(name);
        std::fs::create_dir_all(at("web")).expect("directory");
        std::fs::create_dir_all(at("home")).expect("directory");
        run(&at("web"), &["init", "-q"]);
        run(&at("web"), &["commit", "-q", "--allow-empty", "-m", "one"]);
        run(&at("web"), &["checkout", "-q", "-b", "fix/tabs"]);
        std::fs::write(at("web").join("a"), "1").expect("written");
        run(&at("web"), &["add", "a"]);
        run(&at("web"), &["commit", "-q", "-m", "two"]);
        run(&at("web"), &["checkout", "-q", "main"]);
        let address = at("web").display().to_string();
        assert_eq!(
            bring(&at("home"), &address, Some("fix/tabs")),
            (true, String::new())
        );
        assert!(at("home/web/a").exists());
        // Again, as where a layer brought it, and to a branch that only exists here.
        assert_eq!(
            bring(&at("home"), &address, Some("fix/tabs")),
            (true, String::new())
        );
        // A machine that is used again goes where a new one would be.
        let web = at("home/web");
        std::fs::write(web.join("a"), "left by the last task").expect("written");
        run(&web, &["checkout", "-q", "-b", "last-task"]);
        run(&web, &["commit", "-q", "-a", "-m", "pushed since"]);
        std::fs::write(web.join("ignored"), "built").expect("written");
        let afresh = |branch| {
            let done = Command::new("sh")
                .current_dir(at("home"))
                .args(["-c", &afresh_command(&address, "web", branch)])
                .output()
                .expect("sh");
            assert!(done.status.success(), "{done:?}");
            String::from_utf8_lossy(&done.stdout).into_owned()
        };
        assert_eq!(afresh(Some("fix/tabs")), "");
        assert_eq!(std::fs::read_to_string(web.join("a")).expect("file"), "1");
        assert!(web.join("ignored").exists());
        assert_eq!(afresh(Some("mine")).trim(), NO_BRANCH);
        assert_eq!(
            git(&web, &["branch", "--show-current"]).await.as_deref(),
            Some("main")
        );
        assert!(!web.join("a").exists(), "the usual branch does not have it");
        let (done, said) = bring(&at("home"), &address, Some("mine"));
        assert!(done && said.trim() == NO_BRANCH, "{said}");

        run(directory.path(), &["clone", "-q", &address, "here"]);
        run(
            &at("here"),
            &["commit", "-q", "--allow-empty", "-m", "three"],
        );
        std::fs::write(at("here").join("b"), "1").expect("written");
        let here = Here::read(&at("here")).await;
        assert_eq!(here.branch.as_deref(), Some("main"));
        assert_eq!(
            here.left_behind().as_deref(),
            Some("1 commit and 1 changed file")
        );
        assert_eq!(Here::default().left_behind(), None);
    }

    #[test]
    fn a_project_that_is_there_already_is_not_cloned_again() {
        let directory = tempfile::tempdir().expect("directory");
        let at = |name: &str| directory.path().join(name);
        for name in ["origin", "home"] {
            std::fs::create_dir(at(name)).expect("directory");
        }
        run(&at("origin"), &["init", "-q"]);
        run(
            &at("origin"),
            &["commit", "-q", "--allow-empty", "-m", "one"],
        );
        let address = at("origin").display().to_string();
        run(directory.path(), &["clone", "-q", &address, "it's there"]);
        let link = |place: &str| {
            let done = Command::new("sh")
                .env("HOME", at("home"))
                .env_remove("XDG_STATE_HOME")
                .args(["-c", &link_command(&at(place).display().to_string(), "web")])
                .status();
            assert!(done.expect("sh").success());
        };
        // It is cloned when there is none after all.
        link("nowhere");
        assert!(!at("home/web").is_symlink());
        for _ in 0..2 {
            link("it's there");
            assert_eq!(
                std::fs::read_link(at("home/web")).expect("a link"),
                at("it's there")
            );
        }
        let branch = Some("main");
        assert_eq!(
            bring(&at("home"), "/nowhere", branch),
            (true, String::new())
        );
        let notes = std::fs::read_to_string(at("home/.local/state/bcode/linked-projects"));
        assert_eq!(notes.expect("noted"), "web\n");
    }

    #[test]
    fn a_machine_is_named_after_its_project() {
        let free = |origin, taken: &[&str]| free_name(origin, |name| taken.contains(&name));
        assert_eq!(
            free(Some("git@github.com:me/Web.App.git"), &[]),
            "web-app-1"
        );
        assert_eq!(
            free(Some("https://github.com/me/web"), &["web-1", "web-2"]),
            "web-3"
        );
        assert_eq!(free(None, &["machine-1"]), "machine-2");
        let long = free(Some(&format!("https://a.b/me/{}", "x".repeat(90))), &[]);
        assert!(crate::cli::check_name(&long).is_ok(), "{long}");
    }
}
