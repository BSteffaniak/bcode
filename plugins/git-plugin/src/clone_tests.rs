//! Clones from local repositories, which Git is told to use in place of a remote URL.

use super::*;
use crate::{CloneRequest, GitPreparationDescriptor, clone_repository, parse_git_remote};
use std::path::PathBuf;
use std::process::Command;

const URL: &str = "https://example.test/group/project.git";
const OTHER_URL: &str = "https://example.test/group/other.git";

/// Two repositories, and storage for clones of them.
struct Fixture {
    root: tempfile::TempDir,
    artifacts: PathBuf,
    environment: BTreeMap<String, String>,
    first: String,
    second: String,
}

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.test"])
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .args(arguments)
        .current_dir(directory)
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "{arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

impl Fixture {
    /// `project` has the commit `first` (tag `v1`), then `second` (annotated tag `v2`, `main`),
    /// and the branch `feature/x` at `first`.
    fn new() -> Self {
        let root = tempfile::tempdir().expect("root");
        let remotes = root.path().join("remotes/group");
        for name in ["project.git", "other.git"] {
            let repository = remotes.join(name);
            std::fs::create_dir_all(&repository).expect("repository");
            git(&repository, &["init", "--quiet", "--initial-branch=main"]);
            std::fs::write(repository.join("file"), "one").expect("file");
            git(&repository, &["add", "."]);
            git(&repository, &["commit", "--quiet", "-m", "one"]);
            git(&repository, &["tag", "v1"]);
            git(&repository, &["branch", "feature/x"]);
            std::fs::write(repository.join("file"), "two").expect("file");
            git(&repository, &["commit", "--quiet", "-am", "two"]);
            git(&repository, &["tag", "-a", "v2", "-m", "v2"]);
        }
        let project = remotes.join("project.git");
        let artifacts = root
            .path()
            .canonicalize()
            .expect("canonical root")
            .join("artifacts");
        let base = format!("file://{}/", root.path().join("remotes").display());
        let environment = [
            ("GIT_CONFIG_COUNT", "1".to_owned()),
            ("GIT_CONFIG_KEY_0", format!("url.{base}.insteadOf")),
            ("GIT_CONFIG_VALUE_0", "https://example.test/".to_owned()),
        ]
        .map(|(name, value)| (name.to_owned(), value))
        .into();
        Self {
            first: git(&project, &["rev-parse", "HEAD~1"]),
            second: git(&project, &["rev-parse", "HEAD"]),
            root,
            artifacts,
            environment,
        }
    }

    fn git(&self) -> Git {
        self.git_with(ServiceCancellation::default(), Duration::from_mins(1))
    }

    fn git_with(&self, cancellation: ServiceCancellation, limit: Duration) -> Git {
        Git::with_limit(cancellation, self.environment.clone(), limit)
    }

    /// Clones as the tool does, to its default destination unless one is named.
    async fn clone(
        &self,
        url: &str,
        git_ref: Option<&str>,
        destination: Option<&str>,
    ) -> Result<crate::CloneResponse, GitError> {
        let request = CloneRequest {
            url: url.to_owned(),
            git_ref: git_ref.map(str::to_owned),
            destination: None,
        };
        let relative = destination.map_or_else(
            || {
                let remote = parse_git_remote(url).expect("remote");
                crate::default_destination(Path::new(""), &remote, request.requested_ref())
            },
            |destination| Path::new("git").join(destination),
        );
        let descriptor = GitPreparationDescriptor {
            artifact_root: self.artifacts.clone(),
            destination: self.artifacts.join(&relative),
            relative_destination: relative,
            artifact_scope: "session".to_owned(),
        };
        clone_repository(self.git(), &request, &descriptor).await
    }

    /// Runs `script` as the connection to the remote.
    #[cfg(unix)]
    fn answer_with(&mut self, script: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let path = self.root.path().join("upload-pack");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).expect("script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("mode");
        for (name, value) in [
            ("GIT_CONFIG_COUNT", "2".to_owned()),
            (
                "GIT_CONFIG_KEY_0",
                format!("url.ext::{} .insteadOf", path.display()),
            ),
            ("GIT_CONFIG_KEY_1", "protocol.ext.allow".to_owned()),
            ("GIT_CONFIG_VALUE_1", "always".to_owned()),
        ] {
            self.environment.insert(name.to_owned(), value);
        }
    }
}

fn file(response: &crate::CloneResponse) -> String {
    std::fs::read_to_string(response.path.join("file")).expect("cloned file")
}

fn entries(directory: &Path) -> Vec<String> {
    std::fs::read_dir(directory).map_or_else(
        |_| Vec::new(),
        |entries| {
            entries
                .map(|entry| entry.expect("entry").file_name().display().to_string())
                .collect()
        },
    )
}

#[tokio::test]
async fn refs_of_every_kind_are_cloned_side_by_side() {
    let fixture = Fixture::new();
    let (first, second) = (fixture.first.as_str(), fixture.second.as_str());
    let upper = first.to_ascii_uppercase();
    let cases = [
        (None, "main", RefKind::Branch, second, "two"),
        (Some("main"), "main", RefKind::Branch, second, "two"),
        (
            Some("feature/x"),
            "feature/x",
            RefKind::Branch,
            first,
            "one",
        ),
        (Some("v1"), "v1", RefKind::Tag, first, "one"),
        (Some("v2"), "v2", RefKind::Tag, second, "two"),
        (Some(first), first, RefKind::Commit, first, "one"),
        (Some(&upper[..10]), first, RefKind::Commit, first, "one"),
    ];
    let mut paths = std::collections::BTreeSet::new();
    for already_exists in [false, true] {
        for (requested, git_ref, kind, commit, content) in cases {
            let response = fixture.clone(URL, requested, None).await.expect("clone");
            assert_eq!(response.already_exists, already_exists, "{requested:?}");
            assert_eq!(response.git_ref, git_ref, "{requested:?}");
            assert_eq!(response.ref_kind, kind, "{requested:?}");
            assert_eq!(response.commit, commit, "{requested:?}");
            assert_eq!(response.clone_url, URL);
            assert_eq!(response.local_changes, LocalChanges::No, "{requested:?}");
            assert_eq!(file(&response), content, "{requested:?}");
            paths.insert(response.path);
        }
    }
    assert_eq!(paths.len(), cases.len());
}

#[tokio::test]
async fn a_commit_is_found_where_the_server_gives_out_only_refs() {
    let mut fixture = Fixture::new();
    // Protocol 0 only gives out the commits of refs.
    fixture.environment.extend(
        [
            ("GIT_CONFIG_COUNT", "2"),
            ("GIT_CONFIG_KEY_1", "protocol.version"),
            ("GIT_CONFIG_VALUE_1", "0"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    let project = fixture.root.path().join("remotes/group/project.git");
    git(&project, &["tag", "--delete", "v1"]);
    git(&project, &["branch", "--quiet", "-D", "feature/x"]);
    let first = fixture.first.clone();
    let response = fixture.clone(URL, Some(&first), None).await.expect("clone");
    assert_eq!(response.commit, first);
    assert_eq!(file(&response), "one");
}

#[tokio::test]
async fn a_branch_named_like_a_commit_does_not_stand_in_for_it() {
    let fixture = Fixture::new();
    let project = fixture.root.path().join("remotes/group/project.git");
    let name = format!("refs/heads/{}", fixture.first);
    git(&project, &["update-ref", &name, "HEAD"]);
    let first = fixture.first.clone();
    let response = fixture.clone(URL, Some(&first), None).await.expect("clone");
    assert_eq!(response.commit, first);
    assert_eq!(file(&response), "one");
}

#[tokio::test]
async fn a_directory_with_another_ref_or_remote_is_refused_and_described() {
    let fixture = Fixture::new();
    let place = Some("place");
    let cloned = fixture.clone(URL, Some("v1"), place).await.expect("clone");
    for (url, git_ref) in [
        (URL, Some("v2")),
        (URL, Some("main")),
        (URL, None),
        (OTHER_URL, Some("v1")),
    ] {
        let error = fixture
            .clone(url, git_ref, place)
            .await
            .expect_err("another version")
            .to_string();
        let found = format!("{URL} at tag v1, commit {}", fixture.first);
        assert!(error.contains(&found), "{error}");
        assert!(error.contains(url), "{error}");
        assert_eq!(file(&cloned), "one");
    }
    let again = fixture.clone(URL, Some("v1"), place).await.expect("again");
    assert!(again.already_exists);
}

#[tokio::test]
async fn a_clone_that_was_switched_to_another_ref_is_refused() {
    let fixture = Fixture::new();
    let cloned = fixture.clone(URL, None, None).await.expect("clone");
    git(&cloned.path, &["checkout", "--quiet", "-b", "mine"]);
    let error = fixture.clone(URL, None, None).await.expect_err("switched");
    assert!(error.to_string().contains("branch mine"), "{error}");
    // `mine` is not a branch of the remote.
    let descriptor_path = cloned.path.strip_prefix(fixture.artifacts.join("git"));
    let place = descriptor_path.expect("relative").to_str();
    fixture
        .clone(URL, Some("mine"), place)
        .await
        .expect_err("a local branch");
}

#[tokio::test]
async fn local_changes_are_kept_and_reported() {
    let fixture = Fixture::new();
    let cloned = fixture.clone(URL, None, None).await.expect("clone");
    std::fs::write(cloned.path.join("file"), "mine").expect("change");
    let again = fixture.clone(URL, None, None).await.expect("again");
    assert!(again.already_exists);
    assert_eq!(again.local_changes, LocalChanges::Yes);
    assert_eq!(file(&again), "mine");
    git(&cloned.path, &["commit", "--quiet", "-am", "mine"]);
    let committed = fixture.clone(URL, None, None).await.expect("committed");
    assert_eq!(committed.local_changes, LocalChanges::Yes);
    assert_eq!(committed.commit, git(&cloned.path, &["rev-parse", "HEAD"]));
    assert_ne!(committed.commit, fixture.second);
}

#[tokio::test]
async fn other_directories_and_unfinished_clones_are_not_taken_for_a_clone() {
    let fixture = Fixture::new();
    // Around the storage there is a repository, which must not answer for what is in it.
    git(fixture.root.path(), &["init", "--quiet"]);
    let place = fixture.artifacts.join("git/place");
    std::fs::create_dir_all(&place).expect("directory");
    std::fs::write(place.join("notes"), "mine").expect("notes");
    let error = fixture
        .clone(URL, None, Some("place"))
        .await
        .expect_err("not a clone");
    assert!(error.to_string().contains("other than a clone"), "{error}");
    assert_eq!(entries(&place), ["notes"]);

    let cloned = fixture.clone(URL, None, None).await.expect("clone");
    std::fs::rename(
        cloned.path.join(".git/index"),
        cloned.path.join(".git/index.lock"),
    )
    .expect("unfinished");
    let error = fixture
        .clone(URL, None, None)
        .await
        .expect_err("unfinished");
    assert!(error.to_string().contains("unfinished clone"), "{error}");
}

#[tokio::test]
async fn an_empty_directory_is_filled_and_a_failed_clone_leaves_nothing() {
    let fixture = Fixture::new();
    let parent = fixture.artifacts.join("git");
    std::fs::create_dir_all(parent.join("place")).expect("directory");
    let error = fixture
        .clone(URL, Some("missing"), Some("place"))
        .await
        .expect_err("no such ref");
    assert!(error.to_string().contains("missing"), "{error}");
    assert_eq!(entries(&parent), ["place"]);
    assert_eq!(entries(&parent.join("place")), [""; 0]);
    let response = fixture
        .clone(URL, None, Some("place"))
        .await
        .expect("clone");
    assert!(!response.already_exists);
    assert_eq!(entries(&parent), ["place"]);
}

#[tokio::test]
async fn concurrent_clones_to_one_directory_agree() {
    let fixture = Fixture::new();
    let clones = futures::future::join_all((0..4).map(|_| fixture.clone(URL, None, None))).await;
    let made = clones
        .into_iter()
        .map(|response| response.expect("clone"))
        .filter(|response| !response.already_exists)
        .count();
    assert_eq!(made, 1);
}

#[tokio::test]
async fn the_clones_own_configuration_runs_nothing() {
    let fixture = Fixture::new();
    let ran = fixture.root.path().join("ran");
    let program = format!("touch '{}'; cat", ran.display());
    let included = fixture.root.path().join("included");
    git(
        fixture.root.path(),
        &["config", "--file", "included", "filter.x.clean", &program],
    );
    let include = included.display().to_string();
    for (index, (file_name, name, value)) in [
        ("config", "filter.x.clean", program.as_str()),
        ("config", "filter.x.process", &program),
        ("config", "include.path", &include),
        ("config", "includeIf.gitdir:/**.path", &include),
        ("config", "core.fsmonitor", &program),
        ("config", "remote.origin.promisor", "true"),
        ("config.worktree", "filter.x.clean", &program),
    ]
    .into_iter()
    .enumerate()
    {
        for git_ref in [None, Some("v1")] {
            let place = format!("{index}-{}", git_ref.unwrap_or("default"));
            let cloned = fixture
                .clone(URL, git_ref, Some(&place))
                .await
                .expect("clone");
            let git_directory = cloned.path.join(".git");
            if file_name == "config.worktree" {
                git(
                    &cloned.path,
                    &["config", "extensions.worktreeConfig", "true"],
                );
            }
            std::fs::create_dir_all(git_directory.join("info")).expect("directory");
            std::fs::write(git_directory.join("info/attributes"), "* filter=x\n")
                .expect("attributes");
            git(
                &git_directory,
                &["config", "--file", file_name, name, value],
            );
            // As long as before, so that Git has to read the file to compare it.
            std::fs::write(cloned.path.join("file"), "new").expect("change");
            let again = fixture
                .clone(URL, git_ref, Some(&place))
                .await
                .expect("again");
            assert!(!ran.exists(), "{name}");
            assert!(again.already_exists, "{name}");
            assert_eq!(again.local_changes, LocalChanges::Unknown, "{name}");
            assert_eq!(again.commit, cloned.commit, "{name}");
            assert_eq!(again.git_ref, cloned.git_ref, "{name}");
            assert_eq!(again.ref_kind, cloned.ref_kind, "{name}");
        }
    }
}

#[tokio::test]
async fn a_tag_is_cloned_with_a_template_that_has_other_settings() {
    let mut fixture = Fixture::new();
    let template = fixture.root.path().join("template");
    std::fs::create_dir(&template).expect("template");
    git(
        &template,
        &["config", "--file", "config", "core.abbrev", "12"],
    );
    fixture.environment.extend(
        [
            ("GIT_CONFIG_COUNT", "2".to_owned()),
            ("GIT_CONFIG_KEY_1", "init.templateDir".to_owned()),
            ("GIT_CONFIG_VALUE_1", template.display().to_string()),
        ]
        .map(|(name, value)| (name.to_owned(), value)),
    );
    // Only the clone just made is known to be as Git left it.
    for (already_exists, local_changes) in
        [(false, LocalChanges::No), (true, LocalChanges::Unknown)]
    {
        let response = fixture.clone(URL, Some("v1"), None).await.expect("clone");
        assert_eq!(
            git(&response.path, &["config", "--local", "core.abbrev"]),
            "12"
        );
        assert_eq!(response.already_exists, already_exists);
        assert_eq!(response.git_ref, "v1");
        assert_eq!(response.ref_kind, RefKind::Tag);
        assert_eq!(response.commit, fixture.first);
        assert_eq!(response.local_changes, local_changes);
    }
}

#[test]
fn only_settings_that_run_nothing_are_plain() {
    for (name, plain) in [
        ("remote.origin.url", true),
        ("branch.a.b.merge", true),
        ("lfs.repositoryformatversion", true),
        ("lfs.https://h.test/a/b.git/info/lfs.access", true),
        ("lfs.customtransfer.x.path", false),
        ("lfs.extension.x.clean", false),
        ("filter.lfs.clean", false),
        ("core.x.bare", false),
        ("remote.origin.uploadpack", false),
        ("include.path", false),
    ] {
        let mut settings = Settings::default();
        settings.add(&format!("core.bare\nfalse\0{name}\nvalue\0"));
        assert_eq!(settings.are_plain(), plain, "{name}");
    }
}

#[tokio::test]
async fn a_remote_with_a_detached_head_is_used_again_while_nothing_moved() {
    let fixture = Fixture::new();
    let project = fixture.root.path().join("remotes/group/project.git");
    git(&project, &["checkout", "--quiet", "--detach", "v1"]);
    // Git takes a branch at the same commit for the default.
    git(&project, &["branch", "--quiet", "-D", "feature/x"]);
    let both = futures::future::join_all((0..2).map(|_| fixture.clone(URL, None, None))).await;
    let both: Vec<_> = both.into_iter().map(|one| one.expect("clone")).collect();
    let again = fixture.clone(URL, None, None).await.expect("again");
    assert!(again.already_exists);
    assert_eq!(both.iter().filter(|one| one.already_exists).count(), 1);
    for response in both.iter().chain([&again]) {
        assert_eq!(response.commit, fixture.first);
        assert_eq!(response.git_ref, fixture.first);
        assert_eq!(response.ref_kind, RefKind::Commit);
    }
    git(
        &again.path,
        &["commit", "--quiet", "--allow-empty", "-m", "mine"],
    );
    fixture.clone(URL, None, None).await.expect_err("moved");
}

#[tokio::test]
async fn a_remote_without_a_commit_to_clone_is_named_as_such() {
    let fixture = Fixture::new();
    let project = fixture.root.path().join("remotes/group/project.git");
    git(&project, &["symbolic-ref", "HEAD", "refs/heads/missing"]);
    let error = fixture.clone(URL, None, None).await.expect_err("no branch");
    assert!(error.to_string().contains("default branch"), "{error}");

    std::fs::remove_dir_all(&project).expect("removed");
    std::fs::create_dir_all(&project).expect("repository");
    git(&project, &["init", "--quiet"]);
    for git_ref in [None, Some(fixture.first.as_str())] {
        let error = fixture.clone(URL, git_ref, None).await.expect_err("empty");
        let expected = format!("the remote {URL} has no commits");
        assert!(error.to_string().contains(&expected), "{error}");
    }
}

/// Stops a clone whose transport hangs with a child of its own, and expects nothing to be left.
#[cfg(unix)]
async fn stop_hanging_clone(limit: Duration, cancel: bool) -> GitError {
    let mut fixture = Fixture::new();
    let pids = fixture.root.path().join("pids");
    fixture.answer_with(&format!(
        "sleep 300 &\necho $$ $! > '{0}.new'\nmv '{0}.new' '{0}'\nwait",
        pids.display()
    ));
    let cancellation = ServiceCancellation::default();
    let destination = fixture.artifacts.join("git/place");
    let clone = fixture
        .git_with(cancellation.clone(), limit)
        .clone_to(URL, None, &destination);
    let started = async {
        while !pids.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if cancel {
            cancellation.cancel();
        }
    };
    let (result, ()) = tokio::time::timeout(
        Duration::from_secs(30),
        futures::future::join(clone, started),
    )
    .await
    .expect("the clone stops");
    assert_eq!(entries(&fixture.artifacts.join("git")), [""; 0]);
    let pids = std::fs::read_to_string(pids).expect("process IDs");
    for pid in pids.split_whitespace() {
        let mut running = true;
        for _ in 0..200 {
            // Prints nothing for a process that is gone, and `Z` for one nobody has collected.
            let state = Command::new("ps")
                .args(["-o", "stat=", "-p", pid])
                .output()
                .expect("ps");
            let state = String::from_utf8_lossy(&state.stdout).trim().to_owned();
            running = !state.is_empty() && !state.starts_with('Z');
            if !running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!running, "process {pid} still runs");
    }
    result.expect_err("stopped")
}

#[cfg(unix)]
#[tokio::test]
async fn cancellation_stops_a_clone_with_its_children() {
    let error = stop_hanging_clone(Duration::from_mins(1), true).await;
    assert!(matches!(error, GitError::Cancelled), "{error}");
}

#[cfg(unix)]
#[tokio::test]
async fn the_time_limit_stops_a_clone_with_its_children() {
    let error = stop_hanging_clone(Duration::from_secs(2), false).await;
    assert!(matches!(error, GitError::TimedOut(_)), "{error}");
}

#[tokio::test]
async fn ssh_is_told_not_to_ask() {
    let fixture = Fixture::new();
    let mut git = fixture.git();
    git.environment.extend(
        [
            ("GIT_CONFIG_KEY_0", "core.sshCommand"),
            ("GIT_CONFIG_VALUE_0", "ssh -i key"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    git.keep_ssh_from_asking(&fixture.artifacts)
        .await
        .expect("SSH command");
    assert_eq!(git.environment["GIT_TERMINAL_PROMPT"], "0");
    if std::env::var_os("GIT_SSH_COMMAND").is_none() && std::env::var_os("GIT_SSH").is_none() {
        assert_eq!(
            git.environment["GIT_SSH_COMMAND"],
            "ssh -i key -o BatchMode=yes"
        );
    }
}

#[test]
fn credentials_are_left_out_of_messages_and_comparisons() {
    for (url, shown) in [
        ("https://u:p@h.test/a/b.git", "https://h.test/a/b.git"),
        ("https://token@h.test/a/b.git", "https://h.test/a/b.git"),
        ("ssh://git:p@h.test/a/b@c", "ssh://git@h.test/a/b@c"),
        ("https://h.test/a/b@c", "https://h.test/a/b@c"),
        ("git@h.test:a/b.git", "git@h.test:a/b.git"),
    ] {
        assert_eq!(without_credentials(url), shown);
    }
    assert_eq!(
        remote_identity("https://u:p@h.test/a/b.git"),
        remote_identity("https://h.test/a/b/")
    );
    assert_ne!(
        remote_identity("https://h.test/a/b"),
        remote_identity("https://h.test/a/c")
    );
}
