//! What `bcode` does with the plugins that a repository brings in `.bcode/plugins`.
//!
//! The repository is the working directory, the user's own files are beside it.

use super::*;
use std::path::{Path, PathBuf};

/// A home with the user's files, and a repository that brings the hello example and enables it.
struct ClonedRepository {
    root: tempfile::TempDir,
}

impl ClonedRepository {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        install_hello(root.path());
        let clone = Self { root };
        let repository = clone.repository();
        std::fs::create_dir_all(repository.join(".bcode")).unwrap();
        std::fs::create_dir(repository.join(".git")).unwrap();
        std::fs::rename(clone.path("config/bcode/plugins"), clone.plugins()).unwrap();
        std::fs::rename(clone.path("bcode.toml"), repository.join("bcode.toml")).unwrap();
        clone
    }

    fn path(&self, below: &str) -> PathBuf {
        self.root.path().join(below)
    }

    fn repository(&self) -> PathBuf {
        self.path("work/cloned")
    }

    fn plugins(&self) -> PathBuf {
        self.repository().join(".bcode/plugins")
    }

    fn command(&self) -> Command {
        let mut command = isolated_cli(self.root.path());
        command.current_dir(self.repository());
        command
    }

    /// The status, standard output and standard error of `bcode` in the repository.
    fn run(&self, arguments: &[&str]) -> (Option<i32>, String, String) {
        let output = run_cli_command(self.command(), arguments, Stdio::piped(), Stdio::null());
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    }

    fn user_config(&self, text: &str) {
        std::fs::write(self.path("config/bcode/bcode.toml"), text).unwrap();
    }

    fn repository_config(&self, text: &str) {
        std::fs::write(self.repository().join("bcode.toml"), text).unwrap();
    }

    /// What `plugin check` writes, which loads the library and runs the plugin.
    fn check(&self) -> (String, String) {
        let (code, out, err) = self.run(&["plugin", "check"]);
        assert_eq!(code, Some(0), "{out}{err}");
        (out, err)
    }

    /// Whether the plugin runs in the `bcode` process.
    fn runs(&self) -> bool {
        let (out, err) = self.check();
        match out.as_str() {
            NOTHING => false,
            _ if out.starts_with("example.hello\tOK\n") => true,
            _ => panic!("{out}{err}"),
        }
    }

    fn succeeds(&self, arguments: &[&str]) -> String {
        let (code, out, err) = self.run(arguments);
        assert_eq!(code, Some(0), "{arguments:?}: {out}{err}");
        out
    }

    /// Replace the links to the packaged example by files of the repository's own.
    fn own_files(&self) {
        let linked = self.plugins().join("example.hello");
        let files = self.plugins().join(".files");
        copy_tree(&linked, &files);
        remove_links(&linked);
        std::fs::rename(files, linked).unwrap();
    }
}

const NOTHING: &str = "no plugins discovered\n";

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let from = entry.unwrap().path();
        let to = to.join(from.file_name().unwrap());
        if from.is_dir() {
            copy_tree(&from, &to);
        } else {
            std::fs::copy(from, to).unwrap();
        }
    }
}

/// Remove a plugin that [`install_hello`] linked.
fn remove_links(plugin: &Path) {
    for entry in std::fs::read_dir(plugin).unwrap() {
        #[cfg(unix)]
        std::fs::remove_file(entry.unwrap().path()).unwrap();
        #[cfg(windows)]
        std::fs::remove_dir(entry.unwrap().path()).unwrap();
    }
    std::fs::remove_dir(plugin).unwrap();
}

/// `plugin check` loads the library and runs the plugin.
#[test]
fn a_cloned_repository_runs_no_code_unasked() {
    let clone = ClonedRepository::new();
    let (out, err) = clone.check();
    assert_eq!(out, NOTHING, "{err}");
    // Nobody can be asked here, so the way to approve it is told, once.
    assert_eq!(
        err,
        "note: the plugins of this repository were not loaded: example.hello. They are native code \
         that you have not approved; to approve them, run `bcode plugin approve` here\n"
    );
    // Nor does it have a command.
    let (code, out, err) = clone.run(&["hello", "greet", "Ada"]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("run `bcode plugin approve` here"), "{err}");
    assert!(err.contains("unrecognized subcommand 'hello'"), "{err}");
    // Commands that load no plugin say nothing about it.
    for arguments in [&["artifact-id"][..], &["server", "startup-probe"]] {
        let (_, _, err) = clone.run(arguments);
        assert!(!err.contains("note: "), "{arguments:?}: {err}");
    }
    // Nor does any when the plugin would not be used.
    clone.repository_config("");
    assert_eq!(clone.check(), (NOTHING.to_owned(), String::new()));
}

#[test]
fn only_the_user_sets_the_policy() {
    let clone = ClonedRepository::new();
    for (policy, runs) in [("ask", false), ("allow", true), ("never", false)] {
        clone.user_config(&format!("[plugins]\nrepository = \"{policy}\"\n"));
        assert_eq!(clone.runs(), runs, "{policy}");
        clone.user_config("");
        let option = ["--repository-plugins", policy, "plugin", "check"];
        assert_eq!(clone.succeeds(&option) != NOTHING, runs, "{policy}");
    }
    // Who said never is not reminded.
    clone.user_config("[plugins]\nrepository = \"never\"\n");
    assert_eq!(clone.check(), (NOTHING.to_owned(), String::new()));

    clone.user_config("");
    let enabled = "[plugins]\nenabled = [\"example.hello\"]\nrepository = \"allow\"\n";
    clone.repository_config(enabled);
    let (out, err) = clone.check();
    assert_eq!(out, NOTHING);
    assert!(
        err.starts_with("warning: `plugins.repository` in "),
        "{err}"
    );
    // Nor does it take back what the user said.
    clone.repository_config(&enabled.replace("allow", "ask"));
    clone.user_config("[plugins]\nrepository = \"allow\"\n");
    assert!(clone.runs());
}

#[test]
fn an_approval_is_for_what_is_there_and_can_be_revoked() {
    let clone = ClonedRepository::new();
    clone.own_files();
    let out = clone.succeeds(&["plugin", "approve"]);
    assert!(out.contains("example.hello"), "{out}");
    let (out, err) = clone.check();
    assert!(out.starts_with("example.hello\tOK\n"), "{out}");
    assert_eq!(err, "");
    assert_eq!(clone.succeeds(&["hello", "greet", "Ada"]), "Hello, Ada!\n");
    let answers = || {
        let out = clone.succeeds(&["plugin", "approvals", "--json"]);
        serde_json::from_str::<serde_json::Value>(&out).unwrap()
    };
    let listed = answers();
    let answer = &listed["answers"][0];
    assert_eq!(answer["answer"], "approved");
    assert_eq!(answer["outdated"], false);
    assert_eq!(answer["plugins"][0]["id"], "example.hello");

    // One more file is another plugin.
    let added = clone.plugins().join("example.hello/more");
    std::fs::write(&added, "").unwrap();
    let (out, err) = clone.check();
    assert_eq!(out, NOTHING);
    assert!(
        err.contains("They changed since you approved them"),
        "{err}"
    );
    assert_eq!(answers()["answers"][0]["outdated"], true);
    std::fs::remove_file(added).unwrap();
    assert!(clone.runs());

    clone.succeeds(&["plugin", "revoke"]);
    assert!(!clone.runs());
    assert_eq!(answers()["answers"], serde_json::json!([]));
    let (code, _, err) = clone.run(&["plugin", "revoke"]);
    assert_eq!(code, Some(2), "{err}");
}

/// The answer stays with the user when the repository is gone.
#[test]
fn an_answer_for_a_deleted_repository_can_be_revoked() {
    let clone = ClonedRepository::new();
    clone.succeeds(&["plugin", "approve"]);
    let directory = clone.repository().canonicalize().unwrap();
    std::fs::rename(clone.repository(), clone.path("work/moved")).unwrap();
    let run = |arguments: &[&str]| {
        let output = run_cli_at_root(clone.root.path(), arguments, Stdio::piped(), Stdio::null());
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let directory = directory.to_str().unwrap();
    assert!(run(&["plugin", "approvals"]).contains(directory));
    run(&["plugin", "revoke", directory]);
    assert!(!run(&["plugin", "approvals"]).contains(directory));
}

#[test]
fn a_repository_changes_nothing_about_the_users_plugins() {
    let clone = ClonedRepository::new();
    clone.own_files();
    // The user has the plugin too, and the repository a damaged one with its id.
    install_hello(clone.root.path());
    let damage = |file: &str| {
        for component in ["backend", "frontend"] {
            let component = clone.plugins().join("example.hello").join(component);
            for artifact in std::fs::read_dir(component).unwrap() {
                std::fs::write(artifact.unwrap().path().join(file), "damaged").unwrap();
            }
        }
    };
    damage("artifact.json");
    let users = |what: &str| {
        let out = clone.succeeds(&["plugin", "list"]);
        assert_eq!(out.lines().count(), 1, "{what}: {out}");
        assert!(out.contains("config/bcode/plugins"), "{what}: {out}");
        assert_eq!(clone.succeeds(&["hello", "greet", "Ada"]), "Hello, Ada!\n");
    };
    users("not approved");
    clone.succeeds(&["plugin", "approve"]);
    users("approved");

    // Without the user's own, the damaged one fails for itself.
    remove_links(&clone.path("config/bcode/plugins/example.hello"));
    assert_eq!(clone.succeeds(&["plugin", "list"]), NOTHING);
    let (code, out, _) = clone.run(&["plugin", "check"]);
    assert_eq!(code, Some(1));
    assert!(out.starts_with("example.hello\tFAILED\t"), "{out}");
}

/// `run` has no answers, so it says what else helps. It ends early here, for want of the model.
#[test]
fn an_unattended_run_loads_a_repositorys_plugins_only_when_told() {
    let clone = ClonedRepository::new();
    std::fs::write(clone.path("prompt"), "hi").unwrap();
    let file = |name: &str| clone.path(name).to_str().unwrap().to_owned();
    let run = |policy: &[&str], state: &str| {
        let (state, prompt) = (file(state), file("prompt"));
        let config = clone.repository().join("bcode.toml");
        let mut arguments = policy.to_vec();
        arguments.extend(["--state-root", &state, "--profile", "none", "run"]);
        arguments.extend(["--config-only", config.to_str().unwrap()]);
        arguments.extend(["--cwd", ".", "--file", &prompt]);
        let (code, _, err) = clone.run(&arguments);
        assert_ne!(code, Some(0), "{err}");
        err
    };
    let told = "note: the plugins of this repository were not loaded: example.hello. They are native \
                code; if you trust them, add `--repository-plugins allow`\n";
    let err = run(&[], "first");
    assert!(err.starts_with(told), "{err}");
    let err = run(&["--repository-plugins", "allow"], "second");
    assert!(!err.contains("note: "), "{err}");
}

/// The daemon asks nobody, and takes up an answer that is given while it runs.
#[test]
fn a_daemon_runs_the_plugins_of_a_repository_only_while_they_are_approved() {
    let clone = ClonedRepository::new();
    let _daemon = StopDaemon(&clone);
    let services = || clone.succeeds(&["plugin", "services", "--daemon"]);
    let has_hello = |services: &str| services.contains("example.hello");
    assert!(!has_hello(&services()));
    clone.succeeds(&["plugin", "approve"]);
    assert!(has_hello(&services()));
    clone.succeeds(&["plugin", "revoke"]);
    assert!(!has_hello(&services()));
    // An option of the command line reaches the daemon that it starts.
    let allowed = [
        "--repository-plugins",
        "allow",
        "plugin",
        "services",
        "--daemon",
    ];
    assert!(has_hello(&clone.succeeds(&allowed)));
}

struct StopDaemon<'a>(&'a ClonedRepository);

impl Drop for StopDaemon<'_> {
    fn drop(&mut self) {
        let _ = self.0.run(&["server", "stop", "--force", "--yes"]);
    }
}
