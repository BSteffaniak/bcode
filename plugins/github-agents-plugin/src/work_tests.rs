use super::*;
use crate::finish;
use std::{os::unix::fs::PermissionsExt as _, time::Duration};

/// A repository with four packages, and an agent that does something else in each.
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
        },
        root,
    }
}

fn job() -> Job {
    toml::from_str(
        "title = 'T'\ncommit = 'docs({package}): x'\nprompt = 'work on {package} in {path}'\n\
         edits = ['src/**']\nonly_docs = true\n",
    )
    .expect("job")
}

fn work(fake: &Fake, names: &[&str], at_once: usize) -> Vec<Report> {
    let reports = tempfile::tempdir().expect("reports");
    let parts = names
        .iter()
        .map(|name| Part {
            name: (*name).to_owned(),
            path: (*name).to_owned(),
        })
        .collect();
    Work {
        root: fake.root.path(),
        job: &job(),
        agents: &fake.agents,
        guidance: "",
    }
    .run(parts, at_once, reports.path())
    .expect("work");
    finish::reports(reports.path()).expect("reports")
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
    let (commits, _) = finish::commit(root, "docs", &job(), &mut reports, false).expect("commits");
    assert_eq!(commits, 1);
    let message = git(root, &["log", "-1", "--format=%B"]).expect("message");
    assert!(message.starts_with("docs(good): x\n"), "{message}");
    assert!(message.contains("\nAgent-Job: docs\n"), "{message}");
    assert!(message.contains("\nAgent-Left: code\n"), "{message}");
    let files = git(root, &["show", "--name-only", "--format="]).expect("files");
    assert_eq!(files.trim(), "good/src/lib.rs");
    let text = finish::describe(&reports, Some(true));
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
fn a_limit_leaves_the_rest_for_later() {
    let fake = fake();
    let reports = work(&fake, &["limit", "good"], 1);
    assert!(
        reports.iter().all(|report| report.state == State::Left),
        "{reports:?}"
    );
    let text = finish::describe(&reports, None);
    assert!(text.contains("session limit"), "{text}");
}

#[test]
fn what_an_agent_did_before_its_time_was_over_is_kept() {
    let mut fake = fake();
    fake.agents.time = Duration::from_secs(60);
    let mut reports = work(&fake, &["slow"], 1);
    assert_eq!(reports[0].state, State::Changed, "{reports:?}");
    let root = fake.root.path();
    finish::commit(root, "docs", &job(), &mut reports, false).expect("commits");
    let message = git(root, &["log", "-1", "--format=%B"]).expect("message");
    assert!(message.contains("\nAgent-Left: slow\n"), "{message}");
}

#[test]
fn a_picked_part_does_not_count_for_the_others() {
    let fake = fake();
    let mut reports = work(&fake, &["good"], 1);
    let root = fake.root.path();
    finish::commit(root, "docs", &job(), &mut reports, true).expect("commits");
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
