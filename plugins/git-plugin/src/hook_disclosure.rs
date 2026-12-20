//! Disclosure of the user's configured Git hooks in the stable system prompt.
//!
//! Hooks run automatically and may rewrite commits or move refs after a Git command returns,
//! for example a `post-commit` hook that amends, which makes the SHA printed by `git commit`
//! stale. Agents that do not know about such hooks mistake intended automation for bugs. This
//! module contributes one bounded section naming the active hooks directory, the configuration
//! that selects it, and the executable hooks in it. It contributes nothing outside a repository
//! or when no hook is active, and nothing at all when the Git plugin is disabled.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use bcode_plugin_sdk::prelude::{NativeServiceContext, ServiceResponse};
use bcode_plugin_sdk::prompt_contribution::{MAX_SECTION_BYTES, PromptSection};

/// Section heading.
pub const HEADING: &str = "Configured Git hooks";
/// The behavioral guidance that follows the facts.
const GUIDANCE: &str = "These hooks are part of the user's configured environment and run \
automatically. They may change commits or refs after Git commands (for example, a post-commit \
hook that amends supersedes the SHA printed by `git commit`). Treat such changes as intended, \
and check `git rev-parse HEAD` or `git reflog` for the final state.";
/// Total time all Git probes for one contribution may take; the host allows two seconds.
const PROBE_BUDGET: Duration = Duration::from_millis(1_000);
/// Most bytes kept from one probe's output.
const MAX_PROBE_OUTPUT_BYTES: usize = 4_096;
/// Most bytes of a displayed path or configuration origin.
const MAX_DISPLAY_BYTES: usize = 400;
/// Most directory entries examined for hooks.
const MAX_SCANNED_ENTRIES: usize = 512;

/// Answer a `prompt-contribution/v1` request with the hook disclosure, if any.
pub fn invoke(context: &NativeServiceContext) -> ServiceResponse {
    bcode_plugin_sdk::prompt_contribution::respond(&context.request, |request| {
        request
            .working_directory
            .as_deref()
            .map(Path::new)
            .filter(|directory| directory.is_absolute())
            .and_then(|directory| {
                hook_section(
                    directory,
                    &BTreeMap::new(),
                    std::env::var_os("HOME").map(PathBuf::from).as_deref(),
                    Some(PROBE_BUDGET),
                )
            })
            .into_iter()
            .collect()
    })
}

/// The hook disclosure for the repository containing `working_directory`, or `None` when it is
/// not in a repository or no hook is active. `git_env` is added to every Git probe's
/// environment; `home` shortens displayed paths beneath it to `~`. All probes together may
/// take `budget` (without limit when `None`); a probe still running then counts as failed.
pub fn hook_section(
    working_directory: &Path,
    git_env: &BTreeMap<String, String>,
    home: Option<&Path>,
    budget: Option<Duration>,
) -> Option<PromptSection> {
    let deadline = budget.map(|budget| Instant::now() + budget);
    let probe = |args: &[&str]| run_git(working_directory, args, git_env, deadline);
    let hooks_dir = probe(&["rev-parse", "--path-format=absolute", "--git-path", "hooks"])
        .or_else(|| probe(&["rev-parse", "--git-path", "hooks"]))?;
    let hooks_dir = working_directory.join(hooks_dir.trim());
    let hooks = active_hooks(&hooks_dir);
    if hooks.is_empty() {
        return None;
    }
    let origin = probe(&["config", "--show-origin", "--get", "core.hooksPath"]).and_then(|line| {
        line.split_once('\t')
            .map(|(origin, _)| origin.trim().to_owned())
            .filter(|origin| !origin.is_empty())
    });
    let mut facts = format!("Git hooks directory: {}", display_path(&hooks_dir, home));
    if let Some(origin) = origin {
        let origin = origin.strip_prefix("file:").map_or_else(
            || origin.clone(),
            |file| format!("file:{}", display_path(Path::new(file), home)),
        );
        let _ = write!(facts, " (core.hooksPath set in {})", bounded(&origin));
    }
    Some(PromptSection::new(HEADING, compose(&facts, &hooks)))
}

/// Facts, the hook list truncated with a count so the whole text fits one section, and the
/// guidance.
fn compose(facts: &str, hooks: &[String]) -> String {
    let render = |shown: &[String], omitted: usize| {
        let mut list = shown.join(", ");
        if omitted > 0 {
            let _ = write!(list, ", and {omitted} more");
        }
        format!("{facts}\nActive hooks: {list}\n{GUIDANCE}")
    };
    let mut shown = hooks.len();
    loop {
        let text = render(&hooks[..shown], hooks.len() - shown);
        if text.len() <= MAX_SECTION_BYTES || shown == 0 {
            return text;
        }
        shown -= 1;
    }
}

/// Names of executable, non-sample regular files in `hooks_dir`, sorted. Names that are not
/// printable UTF-8 are skipped.
fn active_hooks(hooks_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(hooks_dir) else {
        return Vec::new();
    };
    entries
        .take(MAX_SCANNED_ENTRIES)
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if name.ends_with(".sample")
                || name.starts_with('.')
                || name.chars().any(char::is_control)
                || name.len() > 128
            {
                return None;
            }
            // Follows symlinks: a linked hook runs like a regular one.
            let metadata = std::fs::metadata(entry.path()).ok()?;
            (metadata.is_file() && is_executable(&metadata)).then_some(name)
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[cfg(unix)]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &std::fs::Metadata) -> bool {
    true
}

fn display_path(path: &Path, home: Option<&Path>) -> String {
    let shown = match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(relative) if relative.as_os_str().is_empty() => "~".to_owned(),
        Some(relative) => format!("~/{}", relative.display()),
        None => path.display().to_string(),
    };
    bounded(&shown)
}

/// `text` without control characters, cut at [`MAX_DISPLAY_BYTES`].
fn bounded(text: &str) -> String {
    let clean = text
        .chars()
        .map(|character| {
            if character.is_control() {
                '?'
            } else {
                character
            }
        })
        .collect::<String>();
    if clean.len() <= MAX_DISPLAY_BYTES {
        return clean;
    }
    let end = clean.floor_char_boundary(MAX_DISPLAY_BYTES);
    format!("{}…", &clean[..end])
}

/// Run one read-only Git probe, returning trimmed stdout on success before `deadline` (if
/// any).
fn run_git(
    working_directory: &Path,
    args: &[&str],
    git_env: &BTreeMap<String, String>,
    deadline: Option<Instant>,
) -> Option<String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(working_directory)
        .args(args)
        .envs(git_env)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut stdout = Vec::new();
                std::io::Read::read_to_end(
                    &mut std::io::Read::take(child.stdout.take()?, MAX_PROBE_OUTPUT_BYTES as u64),
                    &mut stdout,
                )
                .ok()?;
                let text = String::from_utf8(stdout).ok()?;
                let text = text.trim();
                return (!text.is_empty()).then(|| text.to_owned());
            }
            Ok(None) if deadline.is_none_or(|deadline| Instant::now() < deadline) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A Git environment isolated from the developer's own configuration.
    struct Sandbox {
        _root: tempfile::TempDir,
        repo: PathBuf,
        home: PathBuf,
        global: PathBuf,
    }

    impl Sandbox {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let repo = root.path().join("repo");
            let home = root.path().join("home");
            fs::create_dir_all(&repo).unwrap();
            fs::create_dir_all(&home).unwrap();
            let global = home.join(".gitconfig");
            fs::write(&global, "").unwrap();
            let sandbox = Self {
                _root: root,
                repo,
                home,
                global,
            };
            sandbox.git(&["init", "--quiet"]);
            sandbox
        }

        fn env(&self) -> BTreeMap<String, String> {
            BTreeMap::from([
                (
                    "GIT_CONFIG_GLOBAL".to_owned(),
                    self.global.display().to_string(),
                ),
                ("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned()),
                ("HOME".to_owned(), self.home.display().to_string()),
                (
                    "XDG_CONFIG_HOME".to_owned(),
                    self.home.join(".config").display().to_string(),
                ),
            ])
        }

        fn git(&self, args: &[&str]) {
            let status = Command::new("git")
                .arg("-C")
                .arg(&self.repo)
                .args(args)
                .envs(self.env())
                .stdout(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }

        /// The section, without the probe budget: how long git takes on a loaded machine
        /// must not decide what a test sees.
        fn section(&self) -> Option<PromptSection> {
            hook_section(&self.repo, &self.env(), Some(&self.home), None)
        }
    }

    fn write_hook(dir: &Path, name: &str, executable: bool) {
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = if executable { 0o755 } else { 0o644 };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        }
    }

    #[test]
    fn repository_hooks_are_disclosed_without_samples_or_non_executables() {
        let sandbox = Sandbox::new();
        let hooks = sandbox.repo.join(".git/hooks");
        write_hook(&hooks, "pre-commit.sample", true);
        assert_eq!(sandbox.section(), None, "only samples");
        write_hook(&hooks, "post-commit", true);
        write_hook(&hooks, "pre-push", false);
        let section = sandbox.section().unwrap();
        assert_eq!(section.heading, HEADING);
        assert!(section.is_within_bounds());
        let canonical_hooks = hooks.canonicalize().unwrap();
        assert!(
            section.text.contains(&format!(
                "Git hooks directory: {}\n",
                canonical_hooks.display()
            )) || section
                .text
                .contains(&format!("Git hooks directory: {}\n", hooks.display())),
            "{}",
            section.text
        );
        assert!(
            section.text.contains("\nActive hooks: post-commit\n"),
            "{}",
            section.text
        );
        assert!(!section.text.contains("core.hooksPath"), "{}", section.text);
        assert!(section.text.ends_with(GUIDANCE));
    }

    #[test]
    fn global_hooks_path_is_disclosed_with_its_configuration_origin() {
        let sandbox = Sandbox::new();
        let hooks = sandbox.home.join(".config/git/hooks");
        write_hook(&hooks, "post-commit", true);
        write_hook(&hooks, "commit-msg", true);
        fs::write(
            &sandbox.global,
            format!("[core]\n\thooksPath = {}\n", hooks.display()),
        )
        .unwrap();
        let section = sandbox.section().unwrap();
        assert!(
            section.text.starts_with(
                "Git hooks directory: ~/.config/git/hooks (core.hooksPath set in file:~/.gitconfig)\nActive hooks: commit-msg, post-commit\n"
            ),
            "{}",
            section.text
        );
    }

    #[test]
    fn repository_local_hooks_path_is_disclosed_with_its_origin() {
        let sandbox = Sandbox::new();
        write_hook(&sandbox.repo.join("tools/hooks"), "pre-commit", true);
        sandbox.git(&["config", "core.hooksPath", "tools/hooks"]);
        let section = sandbox.section().unwrap();
        assert!(
            section
                .text
                .contains("(core.hooksPath set in file:.git/config)"),
            "{}",
            section.text
        );
        assert!(
            section.text.contains("Active hooks: pre-commit\n"),
            "{}",
            section.text
        );
    }

    #[test]
    fn no_repository_or_no_hooks_contributes_nothing() {
        let sandbox = Sandbox::new();
        assert_eq!(sandbox.section(), None, "fresh repository has only samples");
        fs::write(
            &sandbox.global,
            format!(
                "[core]\n\thooksPath = {}\n",
                sandbox.home.join("missing").display()
            ),
        )
        .unwrap();
        assert_eq!(sandbox.section(), None, "missing hooks directory");
        let outside = tempfile::tempdir().unwrap();
        let mut env = sandbox.env();
        env.insert(
            "GIT_CEILING_DIRECTORIES".to_owned(),
            outside.path().parent().unwrap().display().to_string(),
        );
        assert_eq!(hook_section(outside.path(), &env, None, None), None);
    }

    #[test]
    fn many_hooks_are_truncated_with_a_count_within_the_section_bound() {
        let sandbox = Sandbox::new();
        let hooks = sandbox.repo.join(".git/hooks");
        for index in 0..200 {
            write_hook(&hooks, &format!("hook-with-a-long-name-{index:03}"), true);
        }
        let section = sandbox.section().unwrap();
        assert!(section.is_within_bounds());
        assert!(section.text.len() <= MAX_SECTION_BYTES);
        assert!(section.text.contains("hook-with-a-long-name-000"));
        assert!(section.text.contains(" more\n"), "{}", section.text);
        assert!(section.text.ends_with(GUIDANCE));
    }
}
