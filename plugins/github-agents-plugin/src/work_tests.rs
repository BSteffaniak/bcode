use super::*;
use crate::finish::{self, Verified};
use std::{os::unix::fs::PermissionsExt as _, time::Duration};

/// A repository with five packages, and an agent that does something else in each.
struct Fake {
    root: tempfile::TempDir,
    agents: Agents,
}

fn fake() -> Fake {
    let root = tempfile::tempdir().expect("root");
    let path = root.path();
    for name in ["good", "code", "stray", "same", "slow"] {
        std::fs::create_dir_all(path.join(name).join("src")).expect("directory");
        std::fs::write(path.join(name).join("src/lib.rs"), "fn a() {}\n").expect("file");
    }
    let program = path.join("agent");
    std::fs::write(
        &program,
        r#"#!/bin/sh
request=$(cat)
say() { printf '{"is_error":%s,"result":"%s","total_cost_usd":0.25}' "$1" "$2"; }
case $request in
*"work on good"*) echo '/// A.' >good/src/new; cat good/src/lib.rs >>good/src/new; mv good/src/new good/src/lib.rs; say false "Now I sum up.<summary>Said @what it does.</summary><elsewhere>\\n* \`b.md\` is @old.\\n</elsewhere>" ;;
*"work on code"*) echo 'fn b() {}' >>code/src/lib.rs; say false "Did more." ;;
*"work on stray"*) echo x >stray/other; echo x >>good/src/lib.rs; say false "Strayed." ;;
*"work on same"*) say false "No changes needed." ;;
*"tests of good"*) printf '\n#[cfg(test)]\nmod tests {}\n' >>good/src/lib.rs; echo x >good/tests; say false "Tested." ;;
*"tests of code"*) echo 'fn b() {}' >>code/src/lib.rs; say false "Did more." ;;
*"fix in good, broken"*"said about the changes then"*"half of it"*) echo '// whole' >good/src/lib.rs; say false "<summary>All of it.</summary>" ;;
*"fix in good, broken"*) echo '// half' >good/src/lib.rs; say false "<summary>Only half of it.</summary>" ;;
*"fix in good"*) echo '// fixed' >>good/src/lib.rs; say false "<summary>Fixed one.</summary><elsewhere>\\n* Hole in x.rs.\\n</elsewhere>" ;;
*"fix in code"*) echo '// refused' >>code/src/lib.rs; say false "<summary>Hole.</summary>" ;;
*"fix in same"*) say false "<summary>Left the hole.</summary><elsewhere>\\n* Hole in y.rs.\\n</elsewhere>" ;;
*"look at good"*"look through these changes only"*"+/// Vain."*"Two changes."*) printf '/// Right.\nfn a() {}\n' >good/src/lib.rs; say false "<summary>One change.</summary>" ;;
*"look at good"*) printf '/// Wrong.\n/// Vain.\nfn a() {}\n' >good/src/lib.rs; say false "<summary>Two changes.</summary>" ;;
*"look at code"*"look through these changes only"*) printf 'fn a() {}\n' >code/src/lib.rs; say false "<summary>No changes needed.</summary>" ;;
*"look at code"*) printf '/// Vain.\nfn a() {}\n' >code/src/lib.rs; say false "<summary>Vain.</summary>" ;;
*"look at same"*"look through these changes only"*) say true "Overloaded" ;;
*"look at same"*) printf '/// A.\nfn a() {}\n' >same/src/lib.rs; say false "<summary>One.</summary>" ;;
*"work on slow"*) printf '/// A.\nfn a() {}\n' >slow/src/lib.rs; exec sleep 100000 ;;
*"work on limit"*) say true "You've hit your session limit" ;;
esac
"#,
    )
    .expect("agent");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("mode");
    std::fs::write(path.join(".gitignore"), "agent\n").expect("file");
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
        git(path, arguments).expect("git");
    }
    Fake {
        agents: Agents {
            program,
            model: None,
            time: Duration::from_secs(600),
            writes: true,
        },
        root,
    }
}

fn job() -> Job {
    toml::from_str(
        "title = 'T'\ncommit = 'docs({package}): x'\nprompt = 'work on {package} in {path}'\n\
         edits = ['src/**']\nonly_docs = true\nreview = false\n",
    )
    .expect("job")
}

fn work(fake: &Fake, names: &[&str], at_once: usize) -> Vec<Report> {
    let reports = tempfile::tempdir().expect("reports");
    work_on(fake, &job(), names, at_once, None, reports.path())
}

fn work_on(
    fake: &Fake,
    job: &Job,
    names: &[&str],
    at_once: usize,
    readers: Option<Readers>,
    reports: &Path,
) -> Vec<Report> {
    let parts = names
        .iter()
        .map(|name| Part {
            name: (*name).to_owned(),
            path: (*name).to_owned(),
        })
        .collect();
    Work {
        root: fake.root.path(),
        job,
        agents: &fake.agents,
        guidance: "",
        readers,
    }
    .run(parts, at_once, reports)
    .expect("work");
    finish::reports(reports).expect("reports")
}

#[test]
fn only_what_the_job_allows_gets_into_the_commits() {
    let fake = fake();
    let mut reports = work(&fake, &["good", "code", "stray", "same"], 3);
    let states: Vec<_> = reports
        .iter()
        .map(|report| (report.part.name.as_str(), report.state))
        .collect();
    assert_eq!(
        states,
        [
            ("code", State::Failed),
            ("good", State::Changed),
            ("same", State::Unchanged),
            ("stray", State::Unchanged),
        ],
        "{reports:?}"
    );
    let root = fake.root.path();
    let own = git(root, &["status", "--porcelain"]).expect("status");
    assert_eq!(own, "", "the agents work elsewhere");
    let (commits, _) =
        finish::commit(root, "docs", &job(), &mut reports, false, &[]).expect("commits");
    assert_eq!(commits, 1);
    let message = git(root, &["log", "-1", "--format=%B"]).expect("message");
    assert!(message.starts_with("docs(good): x\n"), "{message}");
    assert!(message.contains("\nAgent-Job: docs\n"), "{message}");
    assert!(message.contains("\nAgent-Left: code\n"), "{message}");
    let files = git(root, &["show", "--name-only", "--format="]).expect("files");
    assert_eq!(files.trim(), "good/src/lib.rs");
    let text = finish::describe(&reports, Some(&Verified::Passed), "get", &[], &[]);
    assert!(
        text.starts_with("1 changed, 2 needed no change, 1 failed, 0 left"),
        "{text}"
    );
    assert!(!text.contains("@what"), "nobody is notified: {text}");
    assert!(!text.contains("sum up"), "{text}");
    let (_, noticed) = text.split_once("### Noticed elsewhere").expect("section");
    assert!(noticed.contains("* `b.md` is @\u{200b}old.\n"), "{text}");
}

#[test]
fn changes_that_do_not_apply_are_left_for_the_next_run() {
    let fake = fake();
    let mut reports = work(&fake, &["good", "same", "stray"], 3);
    let patch = reports[0].patch.clone();
    for report in &mut reports[1..] {
        report.state = State::Changed;
        report.patch = patch.replace("good/", &format!("{}/", report.part.name));
    }
    // The last one, so that the commits before it have to know.
    reports[2].patch = reports[2].patch.replace("fn a()", "fn other()");
    let root = fake.root.path();
    let (commits, record) =
        finish::commit(root, "docs", &job(), &mut reports, false, &[]).expect("commits");
    assert_eq!((commits, reports[2].state), (2, State::Failed));
    assert!(record.contains("Agent-Left: stray\n"), "{record}");
    for (commit, file) in [("HEAD^", "good/src/lib.rs"), ("HEAD", "same/src/lib.rs")] {
        let message = git(root, &["log", "-1", "--format=%B", commit]).expect("message");
        assert!(message.contains("\nAgent-Left: stray\n"), "{message}");
        let files = git(root, &["show", "--name-only", "--format=", commit]).expect("files");
        assert_eq!(files.trim(), file);
    }
    let own = git(root, &["status", "--porcelain"]).expect("status");
    assert_eq!(own, "");
}

#[test]
fn a_report_cannot_change_what_the_job_does_not_allow() {
    let fake = fake();
    let root = fake.root.path();
    let good = work(&fake, &["good"], 1).remove(0);
    let new = |file: &str, mode: &str| {
        format!(
            "diff --git a/{file} b/{file}\nnew file mode {mode}\n--- /dev/null\n+++ b/{file}\n@@ -0,0 +1 \
             @@\n+x\n\\ No newline at end of file\n"
        )
    };
    // With this, Git does not list the submodule by itself.
    let modules = "[submodule \"m\"]\n\tpath = good/src/m\n\turl = ./m\n\tignore = all\n";
    std::fs::write(root.join(".gitmodules"), modules).expect("file");
    let name = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    git(root, &["add", ".gitmodules"]).expect("add");
    git(root, &[&name[..], &["commit", "-qm", "m"]].concat()).expect("commit");
    let begin = git(root, &["rev-parse", "HEAD"]).expect("commit");
    let submodule = format!(
        "diff --git a/good/src/m b/good/src/m\nnew file mode 160000\n--- /dev/null\n+++ b/good/src/m\n@@ \
         -0,0 +1 @@\n+Subproject commit {begin}"
    );
    for patch in [
        submodule,
        new("good/Cargo.toml", "100644"),
        new("same/src/x.rs", "100644"),
        new("goods/src/x.rs", "100644"),
        new(".github/workflows/x.yml", "100644"),
        new("good/src/link", "120000"),
        new("good/src/../../x", "100644"),
        // One file that may change does not cover for another one.
        good.patch.clone() + &new("x", "100644"),
    ] {
        let mut reports = [good.clone()];
        reports[0].patch.clone_from(&patch);
        let (commits, _) =
            finish::commit(root, "docs", &job(), &mut reports, false, &[]).expect("commits");
        assert_eq!((commits, reports[0].state), (0, State::Failed), "{patch}");
        let own = git(root, &["status", "--porcelain"]).expect("status");
        assert_eq!(own, "", "no file is written");
        assert_eq!(git(root, &["rev-parse", "HEAD"]).expect("commit"), begin);
    }
    let allowed = new("good/src/x.rs", "100755");
    let mut reports = [good.clone(), good];
    reports[0].patch = new("x", "100644");
    reports[1].patch = allowed;
    let (commits, _) =
        finish::commit(root, "docs", &job(), &mut reports, false, &[]).expect("commits");
    assert_eq!(commits, 1, "the others are not held up");
}

#[test]
fn a_report_cannot_name_another_part_than_was_planned() {
    let fake = fake();
    let mut reports = work(&fake, &["good"], 1);
    let planned = [vec![reports[0].part.clone()]];
    reports.push(reports[0].clone());
    reports[1].part.path = ".".to_owned();
    finish::add_missing(&mut reports, &planned);
    let states: Vec<_> = reports.iter().map(|report| report.state).collect();
    assert_eq!(states, [State::Changed, State::Failed]);
}

#[test]
fn a_limit_leaves_the_rest_for_later() {
    let fake = fake();
    let reports = work(&fake, &["limit", "good"], 1);
    assert!(
        reports.iter().all(|report| report.state == State::Left),
        "{reports:?}"
    );
    let text = finish::describe(&reports, None, "get", &[], &[]);
    assert!(text.contains("session limit"), "{text}");
}

#[test]
fn what_an_agent_did_before_its_time_was_over_is_kept() {
    let mut fake = fake();
    fake.agents.time = Duration::from_secs(60);
    let mut reports = work(&fake, &["slow"], 1);
    assert_eq!(reports[0].state, State::Changed, "{reports:?}");
    let root = fake.root.path();
    finish::commit(root, "docs", &job(), &mut reports, false, &[]).expect("commits");
    let message = git(root, &["log", "-1", "--format=%B"]).expect("message");
    assert!(message.contains("\nAgent-Left: slow\n"), "{message}");
}

#[test]
fn a_picked_part_does_not_count_for_the_others() {
    let fake = fake();
    let mut reports = work(&fake, &["good"], 1);
    let root = fake.root.path();
    finish::commit(root, "docs", &job(), &mut reports, true, &[]).expect("commits");
    let message = git(root, &["log", "-1", "--format=%B"]).expect("message");
    assert!(message.contains("\nAgent-Job: docs\n"), "{message}");
    assert!(!message.contains("Agent-Base"), "{message}");
}

#[test]
fn the_parts_of_a_runner_that_ended_early_are_left() {
    let part = |name: &str| Part {
        name: name.to_owned(),
        path: name.to_owned(),
    };
    let fake = fake();
    let mut reports = work(&fake, &["good"], 1);
    finish::add_missing(&mut reports, &[vec![part("good")], vec![part("same")]]);
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[1].part, part("same"));
    assert_eq!(reports[1].state, State::Left);
}

#[test]
fn a_job_for_tests_leaves_the_product_alone() {
    let fake = fake();
    let job = toml::from_str(
        "title = 'T'\ncommit = 'x'\nprompt = 'tests of {package}'\nedits = ['src/**', 'tests/**']\n\
         only_tests = true\nreview = false\n",
    )
    .expect("job");
    let place = tempfile::tempdir().expect("reports");
    let reports = work_on(&fake, &job, &["good", "code"], 2, None, place.path());
    assert_eq!(reports[0].state, State::Failed, "{reports:?}");
    assert!(reports[0].note.contains("other than tests"), "{reports:?}");
    assert_eq!(reports[1].state, State::Changed, "{reports:?}");
}

fn fixes(check: &str, prompt: &str) -> Job {
    toml::from_str(&format!(
        "title = 'T'\ncommit = 'x'\nprompt = 'fix in {{package}}{prompt}'\nedits = ['src/**']\n\
         check = {check}\nconfidential = true\nreview = false\n"
    ))
    .expect("job")
}

#[test]
fn a_repair_gets_one_chance_and_is_told_what_was_done() {
    let fake = fake();
    let place = tempfile::tempdir().expect("reports");
    let job = fixes("['true', '! grep half {path}/src/lib.rs']", ", broken");
    let reports = work_on(&fake, &job, &["good"], 1, None, place.path());
    assert_eq!(reports[0].state, State::Changed, "{reports:?}");
    assert_eq!(reports[0].note, "All of it.");
}

/// What the bundled checks make of real packages. The agent adds a wrong test to two of them, of which
/// one has a failing test already, and a right one to the third.
#[test]
fn the_bundled_checks_find_what_is_new() {
    let mut fake = fake();
    let root = fake.root.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['good', 'code', 'same']\nresolver = '2'\n",
    )
    .expect("workspace");
    for (name, tests) in [
        ("good", ""),
        ("code", "#[test]\nfn old() {\n    panic!();\n}\n"),
        ("same", "#[test]\nfn old() {\n    panic!();\n}\n"),
    ] {
        let place = root.join(name);
        std::fs::write(
            place.join("Cargo.toml"),
            format!("[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2024'\n"),
        )
        .expect("manifest");
        std::fs::write(place.join("src/lib.rs"), "//! Has nothing.\n").expect("file");
        std::fs::create_dir(place.join("tests")).expect("directory");
        std::fs::write(place.join("tests/old.rs"), tests).expect("file");
    }
    std::fs::write(root.join(".gitignore"), "agent\ntarget\n").expect("file");
    git(root, &["add", "-A"]).expect("add");
    git(
        root,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "packages",
        ],
    )
    .expect("commit");
    let program = root.join("agent");
    std::fs::write(
        &program,
        r#"#!/bin/sh
case $(cat) in
*'package `same`'*) echo '#[test] fn new() { }' >same/tests/new.rs ;;
*'package `code`'*) echo '#[test] fn new() { panic!() }' >code/tests/new.rs ;;
*) echo '#[test] fn new() { panic!() }' >good/tests/new.rs ;;
esac
echo '{"result":"Done."}'
"#,
    )
    .expect("agent");
    fake.agents.program = program;
    let mut job = Job::load(fake.root.path(), "tests").expect("job");
    job.prompt = "the package `{package}`".to_owned();
    job.review = false;
    let place = tempfile::tempdir().expect("reports");
    let reports = work_on(
        &fake,
        &job,
        &["good", "code", "same"],
        3,
        None,
        place.path(),
    );
    let [code, good, same] = reports.as_slice() else {
        panic!("{reports:?}");
    };
    assert_eq!(code.state, State::Failed, "{code:?}");
    assert!(
        code.note.contains("this is new:\ntest new ... FAILED\n"),
        "{code:?}"
    );
    assert_eq!(good.state, State::Failed, "{good:?}");
    assert_eq!(same.state, State::Changed, "{same:?}");
    assert_eq!(same.unchecked, ["cargo test -p same --no-fail-fast"]);
    assert!(
        same.patch.contains("+fn new() {}"),
        "it is tidied: {same:?}"
    );
}

#[test]
fn another_agent_looks_through_the_changes() {
    let fake = fake();
    let mut job = job();
    job.prompt = "look at {package}".to_owned();
    job.review = true;
    let place = tempfile::tempdir().expect("reports");
    let names = ["good", "code", "same"];
    let reports = work_on(&fake, &job, &names, 3, None, place.path());
    let [code, good, same] = reports.as_slice() else {
        panic!("{reports:?}");
    };
    assert_eq!(code.state, State::Unchanged, "all is undone: {code:?}");
    assert_eq!(good.state, State::Changed, "{good:?}");
    assert!(good.patch.contains("+/// Right.\n"), "{good:?}");
    assert!(!good.patch.contains("Vain"), "{good:?}");
    assert_eq!(good.note, "One change.");
    assert!(
        (good.cost - 0.5).abs() < f64::EPSILON,
        "both count: {good:?}"
    );
    assert_eq!(same.state, State::Changed, "nobody could look: {same:?}");
    assert_eq!(same.note, "One.");
}

#[test]
fn a_check_that_failed_before_discards_nothing_and_is_named() {
    let fake = fake();
    let place = tempfile::tempdir().expect("reports");
    let reports = work_on(
        &fake,
        &fixes("'false'", ""),
        &["good"],
        1,
        None,
        place.path(),
    );
    assert_eq!(reports[0].state, State::Changed, "{reports:?}");
    let text = finish::describe(
        &reports,
        Some(&Verified::FailedBefore(String::new())),
        "get",
        &[],
        &[],
    );
    assert!(text.contains("**Not checked by `false`**"), "{text}");
    assert!(text.contains("* Hole in x.rs."), "all can be said: {text}");
    let own = git(fake.root.path(), &["worktree", "list"]).expect("list");
    assert_eq!(own.lines().count(), 1, "no checkout is left: {own}");
}

#[test]
fn what_stays_unfixed_is_told_only_to_those_who_may_read_it() {
    let fake = fake();
    let place = tempfile::tempdir().expect("reports");
    let program = fake.root.path().join("age");
    // Stands for encryption: it moves each letter to the next.
    std::fs::write(
        &program,
        "#!/bin/sh\n[ -s \"$3\" ] || exit 1\ntr 'a-z' 'b-za' >\"$5\"\n",
    )
    .expect("age");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("mode");
    std::fs::write(fake.root.path().join(".git/info/exclude"), "age\nkeys\n").expect("file");
    let keys = fake.root.path().join("keys");
    std::fs::write(&keys, "ssh-ed25519 A\n").expect("keys");
    let job = fixes("'! grep -r refused .'", "");
    let readers = Some(Readers { program, keys });
    let reports = work_on(
        &fake,
        &job,
        &["good", "code", "same"],
        1,
        readers,
        place.path(),
    );
    let states: Vec<_> = reports.iter().map(|report| report.state).collect();
    assert_eq!(states, [State::Failed, State::Changed, State::Unchanged]);
    let open: String = ["good", "code", "same"]
        .iter()
        .map(|name| {
            std::fs::read_to_string(place.path().join(format!("{name}.json"))).expect("report")
        })
        .collect();
    assert!(open.contains("Fixed one."), "{open}");
    for hidden in ["Hole", "hole", "refused"] {
        assert!(!open.contains(hidden), "{hidden}: {open}");
    }
    for (name, hidden) in [
        ("good", "Hole in x.rs."),
        ("code", "+// refused"),
        ("same", "Hole in y.rs."),
    ] {
        let sealed =
            std::fs::read_to_string(place.path().join(format!("{name}.age"))).expect("sealed");
        let back: String = sealed
            .chars()
            .map(|letter| match letter {
                'a' => 'z',
                'b'..='z' => char::from(letter as u8 - 1),
                _ => letter,
            })
            .collect();
        assert!(back.contains(hidden), "{back}");
    }
    let text = finish::describe(&reports, None, "gh run download 7 --repo a/b", &[], &[]);
    assert!(text.contains("### Found and not fixed"), "{text}");
    assert!(
        text.contains("gh run download 7 --repo a/b --pattern"),
        "{text}"
    );
}

#[test]
fn only_a_part_that_was_tidy_is_tidied() {
    let fake = fake();
    let patch = |tidy: &str| {
        let mut job = fixes("[]", "");
        job.tidy = Some(tidy.to_owned());
        let place = tempfile::tempdir().expect("reports");
        work_on(&fake, &job, &["good"], 1, None, place.path())
            .remove(0)
            .patch
    };
    let tidied = patch("sed -i.b 's/fixed/tidied/' good/src/lib.rs; rm good/src/lib.rs.b");
    assert!(tidied.contains("+// tidied"), "{tidied}");
    let untidy = patch("echo x >>good/src/lib.rs");
    assert!(untidy.contains("+// fixed"), "{untidy}");
    assert!(!untidy.contains("+x"), "{untidy}");
}

#[test]
fn a_check_of_everything_that_failed_before_blames_nobody() {
    let fake = fake();
    let root = fake.root.path();
    let mut reports = work(&fake, &["good"], 1);
    let before = git(root, &["rev-parse", "HEAD"]).expect("commit");
    let apply = |reports: &mut [Report]| {
        git(root, &["checkout", "--quiet", "--detach", before.trim()]).expect("checkout");
        finish::commit(root, "docs", &job(), reports, false, &[]).expect("commits");
    };
    let new = "for word in $(cat good/src/lib.rs); do echo \"test $word ... FAILED\"; done; false";
    for (command, found, said) in [
        (
            "grep -q A. good/src/lib.rs",
            Verified::Passed,
            "was checked with these changes",
        ),
        (
            "seq 90; ! grep A. good/src/lib.rs",
            Verified::Failed(format!(
                "[…]\n{}\n/// A.",
                (62..=90)
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join("\n")
            )),
            "because of these changes.** Without them it succeeds.\n\n~~~text\n[…]\n62\n",
        ),
        (
            "false",
            Verified::FailedBefore(String::new()),
            "fails without these changes too",
        ),
        (
            new,
            Verified::FailedBefore("test /// ... FAILED\ntest A. ... FAILED".to_owned()),
            "Only with them it also says:\n\n~~~text\ntest /// ... FAILED\n",
        ),
    ] {
        apply(&mut reports);
        assert_eq!(
            finish::verify(root, command, before.trim()).as_ref(),
            Ok(&found)
        );
        let text = finish::describe(&reports, Some(&found), "get", &[], &[]);
        assert!(text.contains(said), "{text}");
    }
}

#[test]
fn a_summary_is_found_without_its_tags() {
    let rest = "<elsewhere>\n* `b.md` is old.\n</elsewhere>";
    for before in [
        "Talk.<summary>\nDone.\n</summary>\n",
        "Done.\n\n",
        "<summary>\nDone.\n",
    ] {
        let message = format!("{before}{rest}");
        assert_eq!(summary(&message), "Done.");
        assert_eq!(elsewhere(&message), ["`b.md` is old."]);
    }
    assert_eq!(summary("Done."), "Done.");
}

#[test]
fn deferred_parts_are_recorded_as_left_and_readers_are_named_for_withheld_findings() {
    let fake = fake();
    let mut reports = work(&fake, &["good"], 1);
    reports[0].withheld = true;
    let deferred = vec!["pkg_a".to_owned(), "pkg_b".to_owned()];
    let readers = vec!["alice".to_owned(), "bob".to_owned()];
    let root = fake.root.path();
    let (commits, record) =
        finish::commit(root, "security", &job(), &mut reports, false, &deferred).expect("commits");
    assert_eq!(commits, 1);
    assert!(record.contains("Agent-Left: pkg_a\n"), "{record}");
    assert!(record.contains("Agent-Left: pkg_b\n"), "{record}");
    let message = git(root, &["log", "-1", "--format=%B"]).expect("message");
    assert!(message.contains("\nAgent-Left: pkg_a\n"), "{message}");
    assert!(message.contains("\nAgent-Left: pkg_b\n"), "{message}");

    let text = finish::describe(
        &reports,
        None,
        "gh run download 7 --repo a/b",
        &deferred,
        &readers,
    );
    assert!(
        text.starts_with("1 changed, 0 needed no change, 0 failed, 2 left for the next run."),
        "{text}"
    );
    assert!(text.contains("### Left for the next run"), "{text}");
    assert!(text.contains("`pkg_a`, `pkg_b`"), "{text}");
    assert!(
        text.contains("Those named as readers (`alice`, `bob`) can read it"),
        "{text}"
    );
}

fn write_test_script(path: &Path, content: &str) {
    let dir = path.parent().expect("parent");
    let path_str = path.to_str().expect("utf8");
    crate::git::run(
        dir,
        "sh",
        &["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh", path_str],
        Some(content),
    )
    .expect("write test script");
}

fn decrypt_shift(sealed: &str) -> String {
    sealed
        .chars()
        .map(|letter| match letter {
            'a' => 'z',
            'A' => 'Z',
            'b'..='z' | 'B'..='Z' => char::from(letter as u8 - 1),
            _ => letter,
        })
        .collect()
}

fn setup_confidential_fixture(
    packages: &[&str],
) -> (tempfile::TempDir, std::path::PathBuf, Readers) {
    let root = tempfile::tempdir().expect("root");
    let path = root.path();
    for name in packages {
        std::fs::create_dir_all(path.join(name).join("src")).expect("dir");
        std::fs::write(path.join(name).join("src/lib.rs"), "fn a() {}\n").expect("file");
    }
    let agent = path.join("agent");
    write_test_script(
        &agent,
        r#"#!/bin/sh
request=$(cat)
say() { printf '{"is_error":%s,"result":"%s","total_cost_usd":0.1}' "$1" "$2"; }
case $request in
*"fix in untagged"*) say false "Unfixed finding in example.rs MARKER_UNTAGGED_NO_EDIT" ;;
*"fix in nobullet"*) say false "<summary>No changes needed.</summary><elsewhere>\nMARKER_NOBULLET_FINDING\n</elsewhere>" ;;
*"fix in unclosed"*) say false "<summary>No changes needed.</summary><elsewhere>\n* MARKER_UNCLOSED_TAG" ;;
*"fix in trailing"*) say false "<summary>No changes needed.</summary>\nMARKER_TRAILING_PROSE" ;;
*"fix in changed_raw"*) echo '// patched' >>changed_raw/src/lib.rs; say false "Fixed one bug, left MARKER_CHANGED_UNTAGGED" ;;
*"fix in clean"*) say false "<summary>No changes needed.</summary><elsewhere>\n</elsewhere>" ;;
*"fix in failed_raw"*) say true "Crashed inspecting MARKER_FAILED_ERROR" ;;
*"fix in stopped_auth"*) say true "authentication bypass MARKER_STOPPED_AUTH" ;;
esac
"#,
    );
    let age = path.join("age");
    write_test_script(
        &age,
        "#!/bin/sh\n[ -s \"$3\" ] || exit 1\ntr 'a-zA-Z' 'b-zaB-ZA' >\"$5\"\n",
    );
    let keys = path.join("keys");
    std::fs::write(&keys, "ssh-ed25519 A\n").expect("keys");
    std::fs::write(path.join(".gitignore"), "agent\nage\nkeys\n").expect("gitignore");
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
        git(path, arguments).expect("git");
    }
    (root, agent, Readers { program: age, keys })
}

#[test]
fn confidential_untagged_malformed_and_error_outputs_are_sealed_and_omitted_from_logs_and_json() {
    let packages = [
        "untagged",
        "nobullet",
        "unclosed",
        "trailing",
        "changed_raw",
        "clean",
        "failed_raw",
        "stopped_auth",
        "skipped_after",
    ];
    let (root, agent, readers) = setup_confidential_fixture(&packages);
    let reports_dir = tempfile::tempdir().expect("reports");
    let job = fixes("[]", "");
    assert!(job.confidential);
    let parts: Vec<Part> = packages
        .iter()
        .map(|&name| Part {
            name: name.to_owned(),
            path: name.to_owned(),
        })
        .collect();
    let log_lines = Mutex::new(Vec::<String>::new());
    Work {
        root: root.path(),
        job: &job,
        agents: &Agents {
            program: agent,
            model: None,
            time: Duration::from_secs(60),
            writes: true,
        },
        guidance: "",
        readers: Some(readers),
    }
    .run_logged(parts, 1, reports_dir.path(), &|line| {
        lock(&log_lines).push(line.to_owned());
    })
    .expect("work run");

    let logs = lock(&log_lines).join("\n");
    let all_json: String = packages
        .iter()
        .map(|name| {
            std::fs::read_to_string(reports_dir.path().join(format!("{name}.json"))).expect("json")
        })
        .collect();

    for (name, marker, public_note) in [
        ("untagged", "MARKER_UNTAGGED_NO_EDIT", "No changes."),
        ("nobullet", "MARKER_NOBULLET_FINDING", "No changes."),
        ("unclosed", "MARKER_UNCLOSED_TAG", "No changes."),
        ("trailing", "MARKER_TRAILING_PROSE", "No changes."),
        ("changed_raw", "MARKER_CHANGED_UNTAGGED", "Changes applied."),
        ("failed_raw", "MARKER_FAILED_ERROR", "Failed."),
        (
            "stopped_auth",
            "MARKER_STOPPED_AUTH",
            "Stopped: agent sign-in or usage limit error.",
        ),
    ] {
        assert!(!logs.contains(marker), "log leaked {marker}: {logs}");
        assert!(
            !all_json.contains(marker),
            "json leaked {marker}: {all_json}"
        );
        let raw_json =
            std::fs::read_to_string(reports_dir.path().join(format!("{name}.json"))).expect("json");
        let parsed: Report = serde_json::from_str(&raw_json).expect("parse report");
        assert_eq!(parsed.note, public_note, "unexpected note for {name}");
        assert!(parsed.withheld, "{name} should be marked withheld");

        let sealed =
            std::fs::read_to_string(reports_dir.path().join(format!("{name}.age"))).expect("age");
        assert!(!sealed.contains(marker), "{name}.age must be encrypted");
        assert!(
            decrypt_shift(&sealed).contains(marker),
            "decrypted {name}.age missing {marker}"
        );
    }

    let clean_json: Report = serde_json::from_str(
        &std::fs::read_to_string(reports_dir.path().join("clean.json")).expect("clean json"),
    )
    .expect("clean report");
    assert_eq!(clean_json.state, State::Unchanged);
    assert_eq!(clean_json.note, "No changes.");
    assert!(!clean_json.withheld);
    assert!(!reports_dir.path().join("clean.age").exists());

    let skipped_json: Report = serde_json::from_str(
        &std::fs::read_to_string(reports_dir.path().join("skipped_after.json")).expect("skip json"),
    )
    .expect("skip report");
    assert_eq!(skipped_json.state, State::Left);
    assert_eq!(
        skipped_json.note,
        "Stopped: agent sign-in or usage limit error."
    );
    assert!(!skipped_json.withheld);
    assert!(!reports_dir.path().join("skipped_after.age").exists());
}

fn setup_ambiguous_changed_fixture(
    packages: &[&str],
) -> (tempfile::TempDir, std::path::PathBuf, Readers) {
    let root = tempfile::tempdir().expect("root");
    let path = root.path();
    for name in packages {
        std::fs::create_dir_all(path.join(name).join("src")).expect("dir");
        std::fs::write(path.join(name).join("src/lib.rs"), "fn a() {}\n").expect("file");
    }
    let agent = path.join("agent");
    write_test_script(
        &agent,
        r#"#!/bin/sh
request=$(cat)
say() { printf '{"is_error":false,"result":"%s","total_cost_usd":0.1}' "$1"; }
case $request in
*"fix in nested"*) echo '// fixed nested' >>nested/src/lib.rs; say "<summary>Fixed A.<elsewhere>* MARKER_NESTED_ELSEWHERE</elsewhere></summary>" ;;
*"fix in casenested"*) echo '// fixed case' >>casenested/src/lib.rs; say "<summary>Fixed A.<ELSEWHERE>* MARKER_CASE_NESTED</ELSEWHERE></summary>" ;;
*"fix in reverse"*) echo '// fixed rev' >>reverse/src/lib.rs; say "<elsewhere><summary>Fixed A. MARKER_REVERSE_NESTED</summary></elsewhere>" ;;
*"fix in dupsummary"*) echo '// fixed dup s' >>dupsummary/src/lib.rs; say "<summary>Fixed A. MARKER_DUP_SUM_1</summary><summary>Fixed A. MARKER_DUP_SUM_2</summary>" ;;
*"fix in dupelse"*) echo '// fixed dup e' >>dupelse/src/lib.rs; say "<summary>Fixed A.</summary><elsewhere>* MARKER_DUP_ELSE_1</elsewhere><elsewhere>* MARKER_DUP_ELSE_2</elsewhere>" ;;
*"fix in unclosedin"*) echo '// fixed unc' >>unclosedin/src/lib.rs; say "<summary>Fixed A.<elsewhere>* MARKER_UNCLOSED_IN_SUM</summary>" ;;
*"fix in disjoint"*) echo '// fixed ok' >>disjoint/src/lib.rs; say "<summary>Fixed clean summary.</summary><elsewhere>\n* MARKER_DISJOINT_SEALED\n</elsewhere>" ;;
esac
"#,
    );
    let age = path.join("age");
    write_test_script(
        &age,
        "#!/bin/sh\n[ -s \"$3\" ] || exit 1\ntr 'a-zA-Z' 'b-zaB-ZA' >\"$5\"\n",
    );
    let keys = path.join("keys");
    std::fs::write(&keys, "ssh-ed25519 A\n").expect("keys");
    std::fs::write(path.join(".gitignore"), "agent\nage\nkeys\n").expect("gitignore");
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
        git(path, arguments).expect("git");
    }
    (root, agent, Readers { program: age, keys })
}

fn run_logged_confidential(
    root: &Path,
    agent: std::path::PathBuf,
    readers: Readers,
    packages: &[&str],
    reports_dir: &Path,
) -> (Job, String, String) {
    let job = fixes("[]", "");
    assert!(job.confidential);
    let parts: Vec<Part> = packages
        .iter()
        .map(|&name| Part {
            name: name.to_owned(),
            path: name.to_owned(),
        })
        .collect();
    let log_lines = Mutex::new(Vec::<String>::new());
    Work {
        root,
        job: &job,
        agents: &Agents {
            program: agent,
            model: None,
            time: Duration::from_secs(60),
            writes: true,
        },
        guidance: "",
        readers: Some(readers),
    }
    .run_logged(parts, 1, reports_dir, &|line| {
        lock(&log_lines).push(line.to_owned());
    })
    .expect("work run");
    let logs = lock(&log_lines).join("\n");
    let all_json: String = packages
        .iter()
        .map(|name| {
            std::fs::read_to_string(reports_dir.join(format!("{name}.json"))).expect("json")
        })
        .collect();
    (job, logs, all_json)
}

#[test]
fn confidential_ambiguous_changed_tags_are_sealed_and_omitted_from_published_text() {
    let packages = [
        "nested",
        "casenested",
        "reverse",
        "dupsummary",
        "dupelse",
        "unclosedin",
        "disjoint",
    ];
    let (root, agent, readers) = setup_ambiguous_changed_fixture(&packages);
    let reports_dir = tempfile::tempdir().expect("reports");
    let (job, logs, all_json) =
        run_logged_confidential(root.path(), agent, readers, &packages, reports_dir.path());
    let mut reports = finish::reports(reports_dir.path()).expect("reports");
    let (commits, _) =
        finish::commit(root.path(), "security", &job, &mut reports, false, &[]).expect("commit");
    assert_eq!(commits, packages.len());
    let commit_messages = git(root.path(), &["log", "--format=%B"]).expect("git log");
    let pr_body = finish::describe(
        &reports,
        None,
        "gh run download 9 --repo o/r",
        &[],
        &["alice".to_owned()],
    );

    let cases: [(&str, &[&str], &str); 7] = [
        ("nested", &["MARKER_NESTED_ELSEWHERE"], "Changes applied."),
        ("casenested", &["MARKER_CASE_NESTED"], "Changes applied."),
        ("reverse", &["MARKER_REVERSE_NESTED"], "Changes applied."),
        (
            "dupsummary",
            &["MARKER_DUP_SUM_1", "MARKER_DUP_SUM_2"],
            "Changes applied.",
        ),
        (
            "dupelse",
            &["MARKER_DUP_ELSE_1", "MARKER_DUP_ELSE_2"],
            "Changes applied.",
        ),
        (
            "unclosedin",
            &["MARKER_UNCLOSED_IN_SUM"],
            "Changes applied.",
        ),
        (
            "disjoint",
            &["MARKER_DISJOINT_SEALED"],
            "Fixed clean summary.",
        ),
    ];
    for (name, markers, public_note) in cases {
        let parsed: Report = serde_json::from_str(
            &std::fs::read_to_string(reports_dir.path().join(format!("{name}.json")))
                .expect("json"),
        )
        .expect("report");
        assert_eq!(parsed.state, State::Changed, "{name}");
        assert_eq!(parsed.note, public_note, "{name}");
        assert!(parsed.withheld, "{name}");

        let sealed =
            std::fs::read_to_string(reports_dir.path().join(format!("{name}.age"))).expect("age");
        let decrypted = decrypt_shift(&sealed);
        for &marker in markers {
            for (surface, text) in [
                ("log", logs.as_str()),
                ("json", all_json.as_str()),
                ("commit", commit_messages.as_str()),
                ("PR", pr_body.as_str()),
                ("ciphertext", sealed.as_str()),
            ] {
                assert!(!text.contains(marker), "{surface} leaked {marker}: {text}");
            }
            assert!(
                decrypted.contains(marker),
                "decrypted {name}.age missing {marker}: {decrypted}"
            );
        }
    }
    assert!(
        commit_messages.contains("Fixed clean summary.")
            && pr_body.contains("Fixed clean summary."),
        "unambiguous disjoint summary should remain published"
    );
}

fn seed_two_package_workspace_with_origin(
    place: &Path,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let origin = place.join("origin.git");
    let origin_url = origin.display().to_string();
    git(place, &["init", "--bare", "-q", &origin_url]).expect("bare");
    let repo = place.join("repo");
    std::fs::create_dir_all(repo.join("one/src")).expect("one");
    std::fs::create_dir_all(repo.join("two/src")).expect("two");
    std::fs::write(
        repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"one\", \"two\"]\nresolver = \"2\"\n",
    )
    .expect("workspace");
    for name in ["one", "two"] {
        std::fs::write(
            repo.join(name).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        )
        .expect("pkg");
        std::fs::write(repo.join(name).join("src/lib.rs"), "pub fn f() {}\n").expect("lib");
    }
    std::fs::write(repo.join(".gitignore"), "agent\nage\nkeys\n").expect("gitignore");
    git(&repo, &["init", "-q", "-b", "main"]).expect("init");
    git(&repo, &["config", "user.name", "Test"]).expect("name");
    git(&repo, &["config", "user.email", "t@example.invalid"]).expect("email");
    git(&repo, &["add", "."]).expect("add");
    git(&repo, &["commit", "-q", "-m", "initial"]).expect("commit");
    git(&repo, &["remote", "add", "origin", &origin_url]).expect("remote");
    git(&repo, &["push", "-q", "origin", "main"]).expect("push");
    (origin, repo)
}

fn setup_failing_sealer_fixture(place: &Path) -> (std::path::PathBuf, std::path::PathBuf, Readers) {
    let (_origin, repo) = seed_two_package_workspace_with_origin(place);
    let agent = repo.join("agent");
    write_test_script(
        &agent,
        r#"#!/bin/sh
request=$(cat)
say() { printf '{"is_error":false,"result":"%s","total_cost_usd":0.1}' "$1"; }
case $request in
*"fix in one"*) say "<summary>Unchanged.</summary><elsewhere>\n* MARKER_UNSEALABLE_FINDING\n</elsewhere>" ;;
*"fix in two"*) say "<summary>No changes needed.</summary><elsewhere>\n</elsewhere>" ;;
esac
"#,
    );
    // Sealer passes empty preflight probe (`""`) then fails on non-empty findings, leaving a
    // partial file behind to verify cleanup.
    let age = repo.join("age");
    write_test_script(
        &age,
        "#!/bin/sh\n\
         body=$(cat)\n\
         if [ -z \"$body\" ]; then printf 'ok' >\"$5\"; exit 0; fi\n\
         printf 'corrupt-partial' >\"$5\"\n\
         echo 'age: simulated encryption failure' >&2\n\
         exit 1\n",
    );
    let keys = repo.join("keys");
    std::fs::write(&keys, "ssh-ed25519 A\n").expect("keys");
    (repo, agent, Readers { program: age, keys })
}

#[test]
fn failed_encryption_redacts_finding_fails_package_and_retries_on_next_unchanged_run() {
    use crate::{
        finish::{ProgressLease, ProgressPublish, publish_progress_for_branch},
        plan::{PlanOutcome, PlanRequest, Selection, plan},
    };

    let place = tempfile::tempdir().expect("place");
    let (repo, agent, readers) = setup_failing_sealer_fixture(place.path());
    let reports_dir = tempfile::tempdir().expect("reports");
    let (job, logs, all_json) =
        run_logged_confidential(&repo, agent, readers, &["one", "two"], reports_dir.path());

    // 1. Finding is redacted from logs and JSON, failed part is marked Failed without `withheld`,
    //    and any partial `.age` file is removed.
    assert!(!logs.contains("MARKER_UNSEALABLE_FINDING"), "{logs}");
    assert!(
        !all_json.contains("MARKER_UNSEALABLE_FINDING"),
        "{all_json}"
    );
    assert!(!reports_dir.path().join("one.age").exists());
    let mut reports = finish::reports(reports_dir.path()).expect("reports");
    let one = reports.iter().find(|r| r.part.name == "one").expect("one");
    let two = reports.iter().find(|r| r.part.name == "two").expect("two");
    assert_eq!(one.state, State::Failed);
    assert!(!one.withheld);
    assert!(one.note.contains("could not encrypt"), "{}", one.note);
    assert_eq!(two.state, State::Unchanged);
    assert!(!two.withheld);

    // 2. Finish reports failure, omits invalid `.age` download claim, records `Agent-Failed: one`,
    //    and publishes the checkpoint on `main`.
    let (commits, record) =
        finish::commit(&repo, "security", &job, &mut reports, false, &[]).expect("commit");
    assert_eq!(commits, 0);
    assert!(record.contains("Agent-Failed: one\n"), "{record}");
    let pr_body = finish::describe(
        &reports,
        None,
        "gh run download 11 --repo o/r",
        &[],
        &["alice".to_owned()],
    );
    assert!(!pr_body.contains("MARKER_UNSEALABLE_FINDING"), "{pr_body}");
    assert!(!pr_body.contains("Found and not fixed"), "{pr_body}");
    assert!(!pr_body.contains("gh run download 11"), "{pr_body}");
    assert!(
        pr_body.contains("### Failed") && pr_body.contains("`one`"),
        "{pr_body}"
    );
    assert_eq!(
        publish_progress_for_branch(
            &repo,
            "security",
            &record,
            Some("refs/heads/main"),
            "main",
            Some(&ProgressLease::Absent),
        )
        .expect("publish checkpoint"),
        ProgressPublish::Published
    );

    // 3. Next scheduled run on unchanged HEAD still selects `one` for retry (and skips `two`).
    let github = crate::reply::fake::Fake::default();
    let named = vec!["alice".to_owned()];
    let next = plan(
        &PlanRequest {
            root: &repo,
            name: "security",
            job: &job,
            selection: Selection::Changed,
            runners: 10,
            per_runner: 8,
            max_parts: 0,
            scheduled: true,
            private: false,
            readers: &named,
            actor: Some("starter"),
            repository: Some(crate::reply::fake::REPOSITORY),
            checkpoint_error: None,
        },
        Some(&github),
    )
    .expect("next scheduled plan");
    let PlanOutcome::Run { groups, .. } = next else {
        panic!("expected retry run for failed encryption package, got {next:?}");
    };
    let selected: Vec<&str> = groups
        .iter()
        .flatten()
        .map(|part| part.name.as_str())
        .collect();
    assert_eq!(selected, ["one"]);
}
