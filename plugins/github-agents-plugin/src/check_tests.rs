use super::*;

/// A repository with one file, and checks with a time of three seconds.
fn checks(text: &str) -> (tempfile::TempDir, Checks) {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("repository");
    std::fs::create_dir(&path).expect("directory");
    std::fs::write(path.join("file"), text).expect("file");
    std::fs::write(path.join(".gitignore"), "built\n").expect("file");
    for arguments in [
        &["init", "-q"][..],
        &["add", "-A"],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "begin",
        ],
    ] {
        git(&path, arguments).expect("git");
    }
    let checks =
        Checks::new(&path, root.path().join("checks"), Duration::from_secs(3)).expect("checkout");
    (root, checks)
}

fn patch(before: &str, after: &str) -> String {
    format!("--- a/file\n+++ b/file\n@@ -1 +1 @@\n-{before}\n+{after}\n")
}

fn commands(commands: &[&str]) -> Vec<String> {
    commands.iter().map(|&command| command.to_owned()).collect()
}

#[test]
fn what_the_changes_break_is_told_all_at_once() {
    let (_root, mut checks) = checks("good\n");
    let commands = commands(&[
        "cat file; grep -q good file",
        "true",
        "echo two; ! grep bad file",
    ]);
    let problem = checks
        .run(&patch("good", "bad"), &commands)
        .expect_err("fails");
    assert!(
        problem.contains("`cat file; grep -q good file` fails:\nbad"),
        "{problem}"
    );
    assert!(problem.contains("fails:\ntwo"), "{problem}");
    let silent = checks.run(&patch("good", "good one"), &commands);
    assert_eq!(
        silent,
        Ok(Vec::new()),
        "nothing is left of the changes before"
    );
}

#[test]
fn what_failed_before_is_no_fault_of_the_changes() {
    let (_root, mut checks) = checks("one\n");
    // Fails always, and names what is in the file as failed tests.
    let command = "for test in $(cat file); do echo \"test $test ... FAILED\"; done; false";
    let commands = commands(&[command]);
    assert_eq!(
        checks.run(&patch("one", "one one"), &commands),
        Ok(commands.clone())
    );
    let problem = checks
        .run(&patch("one", "one two"), &commands)
        .expect_err("another one fails");
    assert!(
        problem.contains("this is new:\ntest two ... FAILED\n"),
        "{problem}"
    );
}

#[test]
fn a_check_that_hangs_ends_with_all_it_started() {
    let (root, mut checks) = checks("good\n");
    let mark = root.path().join("mark");
    let command = format!(
        "if grep -q bad file; then (sleep 8; touch {}) & sleep 100; fi",
        mark.display()
    );
    let problem = checks
        .run(&patch("good", "bad"), &commands(&[&command]))
        .expect_err("hangs");
    assert!(problem.contains("does not end within"), "{problem}");
    std::thread::sleep(Duration::from_secs(9));
    assert!(!mark.exists());
}

#[test]
fn time_for_building_does_not_count_against_the_changes() {
    let (_root, mut checks) = checks("good\n");
    // What is built once stays, as Git ignores it.
    let command = "[ -e built ] || { touch built; sleep 100; }";
    assert_eq!(
        checks.run(&patch("good", "better"), &commands(&[command])),
        Ok(Vec::new())
    );
}

#[test]
fn an_agent_sees_the_begin_and_the_end_of_a_long_output() {
    let output = format!(
        "   Compiling a v0.1.0\nerror[E0001]: first\ntest a ... ok\n{}last\n",
        "x\n".repeat(SHOWN)
    );
    let shown = excerpt(&output);
    assert!(shown.starts_with("error[E0001]: first\nx\n"), "{shown}");
    assert!(shown.ends_with("x\nlast"), "{shown}");
    assert!(shown.len() < SHOWN + 20);
}

#[test]
fn checks_never_see_any_agent_sign_in() {
    let dir = tempfile::tempdir().expect("dir");
    let check_vars: String = SIGN_INS
        .iter()
        .map(|name| format!("test -z \"${{{name}:-}}\""))
        .collect::<Vec<_>>()
        .join(" && ");
    let failure = shell(dir.path(), &check_vars, Duration::from_secs(5)).expect("shell");
    assert!(failure.is_none(), "{failure:?}");
}
