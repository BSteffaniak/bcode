use super::*;
use bcode_machine_contract_tests::{Given, Provider, check};
use bcode_machine_models::ActionRequest;

/// A `gh` that logs its arguments and input. Run 1 is waiting, 2 is ready, 3 has failed, 4 is
/// another workflow's, 5 is being prepared.
const GH: &str = r#"#!/bin/sh
input=$(cat)
echo "$* $input" >>"$0.log"
run() {
    printf '{"id":%s,"status":"%s","conclusion":%s,"display_title":"%s","path":"%s","html_url":"https://run/%s","created_at":"%s"}' \
        "$1" "$2" "$3" "$4" "$5" "$1" "$6"
}
ours=.github/workflows/machine.yml
one() { run 1 queued null "machine a (60 min)" "$ours@main"; }
two() { run 2 in_progress null "machine b (60 min)" "$ours"; }
three() { run 3 completed '"failure"' "machine c (60 min)" "$ours"; }
four() { run 4 in_progress null "machine d (60 min)" ".github/workflows/ci.yml"; }
five() { run 5 in_progress null "machine e (60 min)" "$ours"; }
missing() { echo "gh: Not Found (HTTP 404)" >&2; exit 1; }
[ -z "$GH_TOKEN" ] || echo "as $GH_TOKEN" >>"$0.log"
case "$1 $2" in
"auth token")
    [ ! -e "$0.out" ] || exit 1
    case "$4" in "" | worker) echo secret ;; *) exit 1 ;; esac ;;
"run download")
    while [ "$1" != --dir ]; do shift; done
    printf 'endpointabc123\n' >"$2/ticket"
    printf 'ssh-ed25519 AAAAkey+/=\n' >"$2/host_key"
    echo runner >"$2/user"
    echo 1798071266 >"$2/ends" ;;
"api repos/me/work/actions/workflows/machine.yml/runs"*)
    printf '{"workflow_runs":[%s,%s,%s,%s]}' "$(one)" "$(two)" "$(three)" "$(five)" ;;
"api repos/me/work/actions/workflows/machine.yml/dispatches") echo '{"workflow_run_id":1}' ;;
"api repos/me/work/actions/runs/1") one ;;
"api repos/me/work/actions/runs/2") two ;;
"api repos/me/work/actions/runs/3") three ;;
"api repos/me/work/actions/runs/4") four ;;
"api repos/me/work/actions/runs/2/jobs") echo '{"jobs":[{"name":"machine","started_at":"2026-12-23T22:44:26Z"}]}' ;;
"api repos/me/busy/actions/workflows/machine.yml/runs?"*)
    # A hundred runs of today have ended. Before them, more than fit on a page still run. The
    # rest is old. A run that started meanwhile moved one to the second page.
    now=$(date -u +%Y-%m-%dT%H:%M:%SZ)
    created=$now
    case "$2" in
    *"&page=1") first=1099 last=1000 status=completed ;;
    *"&page=2") first=1000 last=901 status=in_progress ;;
    *"&page=3") first=900 last=801 status=in_progress ;;
    *) missing ;;
    esac
    printf '{"workflow_runs":['
    comma=
    while [ "$first" -ge "$last" ]; do
        printf %s "$comma"
        run "$first" "$status" null "machine m$first (60 min)" "$ours" "$created"
        [ "$first" -gt 900 ] || created=2020-01-01T00:00:00Z status=completed
        comma=, first=$((first - 1))
    done
    printf ']}' ;;
"api repos/me/idle/actions/workflows/machine.yml/runs?"*)
    # A full page, of which none can still run.
    printf '{"workflow_runs":['
    left=100 comma=
    while [ "$left" -gt 0 ]; do
        printf %s "$comma"
        run "$left" completed null "machine m$left (60 min)" "$ours" 2020-01-01T00:00:00Z
        comma=, left=$((left - 1))
    done
    printf ']}' ;;
"api repos/me/idle/contents/"*) echo '{}' ;;
"api repos/me/busy/actions/runs/"*/artifacts) echo '{"artifacts":[]}' ;;
"api repos/me/busy/contents/"* | "api repos/me/new" | "api repos/me/locked") echo '{}' ;;
"api repos/me/work/actions/runs/2/artifacts") echo '{"artifacts":[{"name":"machine"}]}' ;;
"api repos/me/work/actions/runs/5/artifacts") echo '{"artifacts":[]}' ;;
"api repos/me/work/actions/runs/3/jobs") echo '{"jobs":[{"name":"machine","started_at":null,"steps":[{"name":"Lend","status":"completed","conclusion":"failure"}]}]}' ;;
"api user") echo '{"login":"worker"}' ;;
"run view") printf 'one\ntwo\nthree\n' ;;
"api repos/me/work/actions/runs/"*/cancel) echo '{}' ;;
"api repos/me/other/actions/workflows/machine.yml/runs"*)
    printf '{"workflow_runs":[%s]}' "$(run 7 queued null "machine z (60 min)" "$ours")" ;;
"api repos/me/other/actions/workflows/machine.yml/dispatches") echo '{"workflow_run_id":7}' ;;
"api repos/me/other/actions/runs/7") run 7 queued null "machine z (60 min)" "$ours" ;;
"api repos/me/other/actions/runs/7/cancel") echo '{}' ;;
"api repos/me/other/contents/"*) echo '{}' ;;
"api repos/me/other") echo '{"default_branch":"main"}' ;;
"api repos/me/work/contents/"*) echo '{}' ;;
"api repos/me/new/contents/"*) [ "$4" = PUT ] || missing; echo '{}' ;;
"api repos/me/work") echo '{"default_branch":"trunk"}' ;;
*) missing ;;
esac
"#;

fn fake() -> (Github, tempfile::TempDir) {
    let directory = tempfile::tempdir().expect("directory");
    let gh = directory.path().join("gh");
    // Another process writes it. A program this one is still writing cannot run, and programs
    // started by other tests meanwhile would keep it open.
    let mut writer = Command::new("sh")
        .args(["-c", r#"cat >"$0" && chmod 755 "$0""#])
        .arg(&gh)
        .stdin(Stdio::piped())
        .spawn()
        .expect("shell");
    let mut input = writer.stdin.take().expect("input");
    input.write_all(GH.as_bytes()).expect("script");
    drop(input);
    assert!(writer.wait().expect("shell").success());
    let home = directory.path().join("home");
    std::fs::create_dir(&home).expect("home");
    std::fs::write(home.join("repository"), "me/work\n").expect("repository");
    // Nothing is downloaded in tests.
    std::fs::write(home.join("dumbpipe-0.40.4"), "").expect("pipe");
    let github = Github {
        gh,
        home: Some(home),
    };
    (github, directory)
}

fn calls(directory: &tempfile::TempDir) -> Vec<String> {
    std::fs::read_to_string(directory.path().join("gh.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn request(hours: u64) -> MachineCreateRequest {
    MachineCreateRequest {
        name: "work".into(),
        copy_of: None,
        size: None,
        project: None,
        origin: None,
        address: None,
        lifetime_seconds: hours * 3600,
    }
}

#[test]
fn a_new_machine_is_told_which_key_may_connect() {
    let (github, directory) = fake();
    let mut wanted = request(2);
    wanted.size = Some("macos-15".into());
    let machine = github.create(&wanted).expect("created");
    assert_eq!(
        (&*machine.id, machine.state),
        ("gh-1", MachineState::Starting)
    );
    let calls = calls(&directory);
    let (_, body) = calls[1].split_once("--input - ").expect("body");
    let body: serde_json::Value = serde_json::from_str(body).expect("json");
    assert_eq!(body["ref"], "trunk");
    assert_eq!(body["inputs"]["minutes"], "120");
    assert_eq!(body["inputs"]["runner"], "macos-15");
    let key = body["inputs"]["key"].as_str().expect("key");
    assert!(key.starts_with("ssh-ed25519 "));
    let again = github.key().expect("key");
    assert_eq!(key, again, "every machine is opened by the same key");
}

#[test]
fn what_a_runner_cannot_do_is_refused_before_anything_starts() {
    let (github, directory) = fake();
    assert_eq!(
        github.create(&request(7)).expect_err("long").code,
        UNSUPPORTED
    );
    let mut copy = request(1);
    copy.copy_of = Some("gh-2".into());
    assert_eq!(github.create(&copy).expect_err("copy").code, UNSUPPORTED);
    assert_eq!(calls(&directory), Vec::<String>::new());
}

#[test]
fn only_machines_that_have_not_ended_are_listed() {
    let (github, directory) = fake();
    let machines = github.list().expect("machines").machines;
    let shown: Vec<_> = machines
        .iter()
        .map(|machine| (&*machine.name, machine.state, machine.stops_at))
        .collect();
    assert_eq!(
        shown,
        [
            ("a", MachineState::Starting, None),
            ("b", MachineState::Running, Some(1_798_069_466)),
            ("e", MachineState::Starting, None),
        ]
    );
    assert!(
        machines[0]
            .detail
            .as_deref()
            .expect("detail")
            .contains("free runner")
    );
    github.delete("gh-2").expect("deleted");
    assert_eq!(github.list().expect("machines").machines.len(), 2);
    assert_eq!(github.get("gh-2").expect_err("ending").code, NOT_FOUND);
    let asked = calls(&directory);
    let downloads = asked.iter().filter(|call| call.starts_with("run download"));
    assert_eq!(downloads.count(), 1, "a runner's address is asked for once");
}

#[test]
fn a_runner_can_be_asked_for_by_several_at_once() {
    let (github, directory) = fake();
    std::thread::scope(|scope| {
        let asked: Vec<_> = (0..8).map(|_| scope.spawn(|| github.get("gh-2"))).collect();
        for asked in asked {
            let machine = asked.join().expect("thread").expect("machine");
            assert_eq!(machine.state, MachineState::Running);
        }
    });
    let left = std::fs::read_dir(directory.path().join("home/runs/2")).expect("folder");
    assert_eq!(left.count(), 1, "nothing is left behind");
}

#[test]
fn an_ended_run_explains_itself_and_other_runs_are_never_touched() {
    let (github, directory) = fake();
    let ended = github.get("gh-3").expect("ended");
    assert_eq!(ended.state, MachineState::Failed);
    assert!(
        ended
            .detail
            .expect("detail")
            .contains("failure, see https://run/3")
    );
    for id in ["gh-4", "gh-9", "4", "gh-x", "bx_a"] {
        assert_eq!(github.get(id).expect_err("refused").code, NOT_FOUND);
        github.delete(id).expect("nothing to delete");
    }
    github.delete("gh-3").expect("already ended");
    assert!(!calls(&directory).iter().any(|call| call.contains("cancel")));
}

#[test]
fn a_machine_is_reached_with_its_own_key_and_the_host_key_it_named() {
    let (github, directory) = fake();
    let command = github.reach("gh-2", true).expect("command");
    assert_eq!(command.program, "ssh");
    assert_eq!(command.args[..3], ["-F", "none", "-t"]);
    assert_eq!(
        command.args.last().map(String::as_str),
        Some("runner@machine")
    );
    let proxy = command
        .args
        .iter()
        .find(|arg| arg.starts_with("ProxyCommand="));
    assert!(
        proxy
            .expect("proxy")
            .ends_with("dumbpipe-0.40.4\" connect endpointabc123 2>/dev/null")
    );
    assert!(
        command
            .args
            .contains(&"StrictHostKeyChecking=yes".to_owned())
    );
    let known = directory.path().join("home/runs/2/known_hosts");
    let known = std::fs::read_to_string(known).expect("known");
    assert_eq!(known, "machine ssh-ed25519 AAAAkey+/=\n");
    assert!(github.reach("gh-5", false).is_err());

    let share = directory.path().join("home/runs/2/share");
    for (file, text) in [
        ("ticket", "a; reboot"),
        ("user", "-oProxyCommand=x"),
        ("host_key", "x"),
    ] {
        let before = std::fs::read_to_string(share.join(file)).expect("file");
        std::fs::write(share.join(file), text).expect("changed");
        assert!(github.reach("gh-2", false).is_err(), "{file}");
        std::fs::write(share.join(file), before).expect("restored");
    }
}

#[test]
fn a_repository_gets_the_workflow_only_when_it_has_none() {
    let (github, directory) = fake();
    assert!(!github.init("me/work", None).expect("has one"));
    assert!(github.init("me/new", None).expect("added"));
    assert_eq!(github.repository(None, None).expect("chosen"), "me/new");
    let puts = calls(&directory);
    let puts: Vec<_> = puts.iter().filter(|call| call.contains("PUT")).collect();
    assert_eq!(puts.len(), 1);
    assert!(puts[0].contains(&encoded(WORKFLOW.as_bytes())));
    for repository in ["me", "me/", "../x", "me/a b", "me/a/b", "-x/y"] {
        assert!(github.init(repository, None).is_err(), "{repository}");
    }
    // The chosen repository lost its workflow, which hides no other's machines.
    let list = github.list().expect("machines");
    assert_eq!(list.machines.len(), 3);
    assert!(list.problems[0].contains("bcode github-machines init me/new"));
    github.forget("me/work").expect("forgotten");
    let failure = github.list().expect_err("nothing else is left");
    assert!(
        failure
            .message
            .contains("bcode github-machines init me/new")
    );
}

#[test]
fn each_machine_belongs_to_one_of_several_repositories() {
    let (github, directory) = fake();
    let mut wanted = request(1);
    wanted.project = Some("me/other".into());
    let refused = github.create(&wanted).expect_err("not chosen").message;
    assert!(refused.contains("github-machines init me/other"));
    github.init("me/other", None).expect("chosen");
    github.init("me/work", None).expect("chosen again");
    assert_eq!(
        github.saved().expect("both").repositories,
        ["me/work", "me/other"]
    );
    assert_eq!(github.list().expect("machines").machines.len(), 4);
    // Found by asking, as when another computer made it.
    assert_eq!(github.get("gh-7").expect("found").name, "z");
    wanted.project = Some("Me/Other".into());
    let machine = github.create(&wanted).expect("created");
    assert_eq!(machine.id, "gh-7");
    let before = calls(&directory).len();
    github.get("gh-7").expect("remembered");
    assert_eq!(calls(&directory).len(), before + 1, "only its own is asked");
    github.delete("gh-7").expect("deleted");
    assert!(
        calls(&directory)
            .iter()
            .any(|call| call.contains("me/other/actions/runs/7/cancel"))
    );
    let usual = github.forget("me/work").expect("forgotten");
    assert_eq!(usual.as_deref(), Some("me/other"));
    assert!(github.forget("me/work").is_err());
    assert_eq!(github.forget("me/other").expect("last"), None);
    assert!(github.describe().not_set_up);
}

#[test]
fn a_new_machine_uses_the_runners_of_the_repository_that_is_worked_on() {
    let (github, _directory) = fake();
    github.init("me/other", None).expect("chosen");
    github.init("me/work", None).expect("usual");
    for (origin, expected) in [
        ("https://github.com/me/other.git", "me/other"),
        ("git@github.com:Me/Other", "me/other"),
        ("ssh://git@github.com/me/other/", "me/other"),
        ("https://github.com/me/third", "me/work"),
        ("https://example.com/me/other", "me/work"),
    ] {
        let chosen = github.repository(None, Some(origin)).expect("chosen");
        assert_eq!(chosen, expected, "{origin}");
    }
    let named = github.repository(Some("me/work"), Some("https://github.com/me/other"));
    assert_eq!(named.expect("named"), "me/work");
}

#[test]
fn a_repository_can_have_its_own_account() {
    let (github, directory) = fake();
    github.init("me/other", Some("worker")).expect("chosen");
    assert!(calls(&directory).contains(&"as secret".to_owned()));
    let before = calls(&directory).len();
    github
        .run("me/work", "gh-1")
        .expect("of the active account");
    assert!(!calls(&directory)[before..].contains(&"as secret".to_owned()));
    github.init("me/other", None).expect("keeps its account");
    assert_eq!(github.account("me/other").as_deref(), Some("worker"));
    github
        .init("me/other", Some("gone"))
        .expect_err("not signed in");
    assert!(github.init("me/other", Some("-x")).is_err());
}

#[test]
fn a_missing_command_or_repository_explains_itself() {
    let (mut github, directory) = fake();
    assert_eq!(github.describe().problem, None);
    github.gh = "/nonexistent/gh".into();
    assert!(
        github
            .describe()
            .problem
            .expect("problem")
            .contains("machine login github")
    );
    assert!(!github.describe().not_set_up);
    std::fs::remove_file(directory.path().join("home/repository")).expect("removed");
    assert!(github.describe().not_set_up);
    assert!(
        github
            .describe()
            .problem
            .expect("problem")
            .contains("github-machines init")
    );
}

#[test]
fn every_machine_of_a_busy_repository_is_listed() {
    let (github, directory) = fake();
    github.init("me/busy", None).expect("chosen");
    github.forget("me/work").expect("forgotten");
    let before = calls(&directory).len();
    let list = github.list().expect("machines");
    let ids: std::collections::BTreeSet<_> =
        list.machines.iter().map(|machine| &*machine.id).collect();
    assert_eq!(ids.len(), 100);
    assert_eq!(list.machines.len(), 100, "none is there twice");
    assert!(ids.contains("gh-999") && ids.contains("gh-900"));
    let asked = calls(&directory);
    let pages = asked[before..]
        .iter()
        .filter(|call| call.contains("/runs?"));
    assert_eq!(pages.count(), 3, "older ones cannot run any more");
}

#[test]
fn few_requests_are_sent_to_github() {
    let (github, directory) = fake();
    for repository in ["me/idle", "me/other", "me/work"] {
        github.init(repository, None).expect("chosen");
    }
    let created = github.create(&request(1)).expect("created");
    let requests = |work: &dyn Fn()| {
        let before = calls(&directory).len();
        work();
        let calls = calls(&directory);
        let calls = calls[before..].iter();
        calls.filter(|call| call.starts_with("api ")).count()
    };
    let describe = || assert_eq!(github.describe().problem, None);
    assert_eq!(requests(&describe), 0);
    let get = || {
        describe();
        github.get(&created.id).expect("machine");
    };
    assert_eq!(requests(&get), 1, "a machine that is known");
    github.forget("me/work").expect("forgotten");
    let list = || {
        describe();
        assert_eq!(github.list().expect("machines").machines.len(), 1);
    };
    assert_eq!(requests(&list), 2, "one for each repository");
}

#[test]
fn a_missing_sign_in_is_told_without_asking_github() {
    let (github, directory) = fake();
    std::fs::write(directory.path().join("gh.out"), "").expect("signed out");
    let info = github.describe();
    assert!(!info.not_set_up);
    assert!(github.lacks_sign_in());
    assert!(
        info.problem
            .expect("problem")
            .contains("machine login github")
    );
    // One account is enough.
    std::fs::remove_file(directory.path().join("gh.out")).expect("signed in");
    std::fs::write(
        directory.path().join("home/accounts"),
        "me/work nobody\nme/other worker\n",
    )
    .expect("accounts");
    let problem = github.describe().problem.expect("not signed in");
    assert!(problem.contains("nobody"));
    std::fs::write(
        directory.path().join("home/repositories"),
        "me/work\nme/other\n",
    )
    .expect("list");
    assert_eq!(github.describe().problem, None);
    assert!(!github.lacks_sign_in());
    let calls = calls(&directory);
    assert!(calls.iter().all(|call| !call.starts_with("api ")));
}

#[test]
fn an_entry_that_is_not_understood_is_reported_and_kept() {
    let (github, directory) = fake();
    let home = directory.path().join("home");
    let file = || std::fs::read_to_string(home.join("repositories")).expect("file");
    std::fs::write(
        home.join("repositories"),
        "me/work\nhttps://x/y/z\nme/other\n",
    )
    .expect("list");
    let list = github.list().expect("machines");
    assert_eq!(list.machines.len(), 4);
    assert_eq!(list.problems.len(), 1);
    assert!(list.problems[0].contains("https://x/y/z"));
    github.init("me/new", None).expect("chosen");
    assert_eq!(file(), "me/new\nme/work\nme/other\nhttps://x/y/z\n");
    github.forget("me/work").expect("forgotten");
    assert_eq!(file(), "me/new\nme/other\nhttps://x/y/z\n");

    // The same where the usual one is not understood, and for what is chosen for accounts.
    std::fs::write(home.join("repository"), "odd").expect("usual");
    std::fs::write(home.join("accounts"), "what\nMe/New worker\n").expect("accounts");
    github.init("me/other", None).expect("chosen");
    assert_eq!(file(), "me/other\nme/new\nodd\nhttps://x/y/z\n");
    github.init("me/new", Some("worker")).expect("chosen");
    let accounts = std::fs::read_to_string(home.join("accounts")).expect("accounts");
    assert_eq!(accounts, "what\nme/new worker\n");
    github.forget("me/new").expect("forgotten");
    assert_eq!(github.forget("me/other").expect("last"), None);
    assert_eq!(file(), "odd\nhttps://x/y/z\n");
    let info = github.describe();
    assert!(!info.not_set_up && info.problem.expect("problem").contains("odd"));

    // What cannot be read is not replaced.
    std::fs::write(home.join("repositories"), [0xff]).expect("list");
    assert!(github.init("me/new", None).is_err());
    assert_eq!(
        std::fs::read(home.join("repositories")).expect("list"),
        [0xff]
    );
}

#[test]
fn names_of_repositories_do_not_differ_in_case_alone() {
    let (github, _directory) = fake();
    github.init("me/other", None).expect("chosen");
    std::fs::write(
        github.home().expect("home").join("repositories"),
        "Me/Other\nme/WORK\nme/work",
    )
    .expect("list");
    let chosen = || github.saved().expect("saved").repositories;
    assert_eq!(chosen(), ["me/other", "me/WORK"]);
    github.init("me/work", None).expect("chosen");
    assert_eq!(chosen(), ["me/work", "me/other"]);
    github.forget("ME/other").expect("in use");
    assert_eq!(chosen(), ["me/work"]);
}

#[test]
fn an_error_names_what_was_not_found() {
    let (github, directory) = fake();
    let mistyped = github.init("me/wrok", None).expect_err("mistyped");
    assert!(mistyped.message.contains("no repository me/wrok"));
    let locked = github.init("me/locked", None).expect_err("read only");
    assert!(locked.message.contains("`workflow` scope"));

    // One that is gone cannot tell that a machine is.
    let home = directory.path().join("home");
    std::fs::write(home.join("repository"), "me/wrok").expect("usual");
    for failure in [
        github.get("gh-2").expect_err("not asked"),
        github.delete("gh-2").expect_err("not asked"),
        github.create(&request(1)).expect_err("not made"),
        github.list().map(drop).expect_err("not listed"),
    ] {
        assert_ne!(failure.code, NOT_FOUND);
        assert!(failure.message.contains("no repository me/wrok"));
    }
}

#[test]
fn a_run_that_ended_tells_what_it_did() {
    let (github, directory) = fake();
    let lines = github.logs("gh-3", 3).expect("log");
    assert_eq!(lines, ["one", "two", "three"]);
    let all = github.logs("gh-3", 9).expect("log");
    assert_eq!(all[0], "Lend: completed, failure");
    assert_eq!(all[all.len() - 3..], lines);
    // The last ones count, whatever they are.
    assert_eq!(github.logs("gh-3", 1).expect("log"), ["three"]);
    // Nothing can be read of one that still runs but its steps.
    assert_eq!(github.logs("gh-2", 3).expect("log"), [""; 0]);
    let logs = calls(&directory).into_iter();
    assert_eq!(logs.filter(|call| call.starts_with("run view")).count(), 3);
    assert_eq!(
        github.logs("gh-4", 3).expect_err("not ours").code,
        NOT_FOUND
    );
}

#[test]
fn the_account_and_every_repository_are_checked() {
    let (github, _directory) = fake();
    let check = github.check().expect("check");
    assert_eq!(check.account.as_deref(), Some("worker"));
    assert_eq!(check.problems, [""; 0]);
    let home = github.home.clone().expect("home");
    std::fs::write(home.join("repositories"), "me/new\n").expect("repositories");
    let problems = github.check().expect("check").problems;
    assert_eq!(problems.len(), 1);
    assert!(problems[0].contains("me/new has no machine workflow"));
}

#[test]
fn repositories_are_places_and_are_added_and_forgotten_as_actions() {
    let (github, directory) = fake();
    let places = |github: &Github| {
        let places = github.offers().places.into_iter();
        places.map(|place| place.value).collect::<Vec<_>>()
    };
    let act = |action: &str, repository: &str| {
        let name = "repository".to_owned();
        github.act(&ActionRequest {
            action: action.to_owned(),
            id: None,
            arguments: [(name, repository.to_owned())].into(),
        })
    };
    assert_eq!(places(&github), ["me/work"]);
    act("add-repository", "me/new").expect("added");
    assert_eq!(places(&github), ["me/new", "me/work"]);
    act("forget-repository", "me/new").expect("forgotten");
    assert_eq!(places(&github), ["me/work"]);
    assert!(act("add-repository", "--all").is_err());
    assert!(act("explode", "me/work").is_err());
    let asked = calls(&directory).len();
    github.offers();
    // What it can do is asked often, and GitHub counts requests.
    let quiet = calls(&directory).split_off(asked);
    assert!(quiet.iter().all(|call| !call.starts_with("api")));
}

#[tokio::test]
async fn it_does_what_every_provider_has_to() {
    let (github, _directory) = fake();
    let plugin = std::sync::Arc::new(crate::GithubMachinesPlugin {
        github,
        ..crate::GithubMachinesPlugin::default()
    });
    let provider = Provider::new(&plugin, crate::PLUGIN_MANIFEST)
        .with_offers(&plugin)
        .with_account(&plugin)
        .with_care(&plugin)
        .with_actions(&plugin)
        .with_sign_in(&plugin);
    let given = Given {
        running: "gh-2",
        stopped: None,
        gone: "gh-99",
        address: None,
    };
    check(&provider, given).await;
}
