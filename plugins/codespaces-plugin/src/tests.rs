use super::*;
use crate::{
    account::{COST_UNKNOWN, Settings},
    gh::{Gh, NOT_FOUND, NOT_PAID},
    place::BLANK,
};
use bcode_machine_contract_tests::{Given, Lost, Provider, check, check_lost};
use bcode_machine_models::MachineState;
use std::{
    io::Write as _,
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

const GH: &str = include_str!("gh_for_tests.sh");
const GIVEN: Given<'_> = Given {
    running: "runs-1",
    stopped: Some("off-1"),
    gone: "gone-1",
    address: None,
};

/// A stand-in for GitHub, with files that a test can change.
struct Fake {
    directory: tempfile::TempDir,
}

impl Fake {
    /// Two machines and a codespace that the user made. Little of the free amount is used.
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("directory");
        // Another process writes it. A program this one is still writing cannot run, and programs
        // started by other tests meanwhile would keep it open.
        let mut writer = Command::new("sh")
            .args(["-c", r#"cat >"$0" && chmod 755 "$0""#])
            .arg(directory.path().join("gh"))
            .stdin(Stdio::piped())
            .spawn()
            .expect("shell");
        let mut input = writer.stdin.take().expect("input");
        input.write_all(GH.as_bytes()).expect("script");
        drop(input);
        assert!(writer.wait().expect("shell").success());
        std::fs::create_dir(directory.path().join("spaces")).expect("spaces");
        let fake = Self { directory };
        fake.put("scopes", "codespace, gist, repo, user");
        fake.put("plan", r#","plan":{"name":"free"}"#);
        fake.uses(10.0);
        fake.put("spaces/runs-1", "web [bcode]|Available|2|120|me\n");
        fake.put("spaces/off-1", "old [bcode]|Shutdown|4|60|me\n");
        fake.put("spaces/mine-1", "my own|Available|2|30|me\n");
        fake
    }

    fn at(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    fn put(&self, name: &str, text: &str) {
        std::fs::write(self.at(name), text).expect("written");
    }

    /// So many core-hours are used this month.
    fn uses(&self, hours: f64) {
        let money = hours * 0.09;
        self.put(
            "usage",
            &format!(
                r#"{{"usageItems":[{{"product":"Codespaces","sku":"codespaces_compute_d2","quantity":1,"grossAmount":{money}}}]}}"#
            ),
        );
        // It is not asked for again at once otherwise.
        let _ = std::fs::remove_file(self.at("home/account.json"));
    }

    fn codespaces_with(&self, settings: Settings) -> Codespaces {
        Codespaces {
            gh: Gh {
                program: self.at("gh"),
            },
            home: self.at("home"),
            settings: Box::new(move || Ok(settings)),
        }
    }

    fn codespaces(&self) -> Codespaces {
        self.codespaces_with(Settings::default())
    }

    fn plugin(&self) -> Arc<CodespacesPlugin> {
        Arc::new(CodespacesPlugin {
            codespaces: Arc::new(self.codespaces()),
            ..CodespacesPlugin::default()
        })
    }

    fn calls(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.at("log")).unwrap_or_default();
        log.lines().map(str::to_owned).collect()
    }

    /// What was asked for as a new codespace.
    fn asked(&self) -> Vec<(String, serde_json::Value)> {
        let made = |call: &String| {
            let (_, call) = call.split_once("--method POST repos/")?;
            let (path, body) = call.split_once(" --input - ")?;
            let repository = path.strip_suffix("/codespaces")?.to_owned();
            Some((repository, serde_json::from_str(body).expect("json")))
        };
        self.calls().iter().filter_map(made).collect()
    }
}

fn provider(plugin: &Arc<CodespacesPlugin>) -> Provider {
    Provider::new(plugin, PLUGIN_MANIFEST)
        .with_offers(plugin)
        .with_account(plugin)
        .with_sign_in(plugin)
        .with_allowances(plugin)
        .with_care(plugin)
        .with_sizes(plugin)
        .with_room(plugin)
        .with_attempts(plugin)
}

fn wanted() -> MachineCreateRequest {
    MachineCreateRequest {
        name: "work".to_owned(),
        copy_of: None,
        size: None,
        project: None,
        origin: None,
        address: None,
        lifetime_seconds: 7200,
    }
}

fn now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.expect("a clock").as_secs()
}

fn attempt(name: &str) -> AttemptRequest {
    AttemptRequest {
        attempt: "a1".to_owned(),
        create_before: now() + 60,
        machine: MachineCreateRequest {
            name: name.to_owned(),
            ..wanted()
        },
        snapshot: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn it_does_what_it_declares() {
    let fake = Fake::new();
    let plugin = fake.plugin();
    check(&provider(&plugin), GIVEN).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_answer_makes_no_second_machine_and_a_lost_question_none() {
    for (lost, fails) in [(Lost::Answer, "answer"), (Lost::Question, "question")] {
        let fake = Fake::new();
        fake.put("fails", fails);
        let plugin = fake.plugin();
        check_lost(&provider(&plugin), GIVEN, lost).await;
        assert_eq!(fake.asked().len(), 1);
    }
}

#[tokio::test]
async fn codespaces_that_others_made_are_neither_shown_nor_changed() {
    let fake = Fake::new();
    let codespaces = fake.codespaces();
    let mut shown = codespaces.list().await.expect("listed");
    shown.sort_by(|one, other| one.name.cmp(&other.name));
    let shown: Vec<_> = shown.iter().map(|one| (&*one.name, one.state)).collect();
    assert_eq!(
        shown,
        [
            ("old", MachineState::Stopped),
            ("web", MachineState::Running)
        ]
    );
    let id = "mine-1";
    for refused in [
        codespaces.get(id).await.err(),
        codespaces.start(id).await.err(),
        codespaces.stop(id).await.err(),
        codespaces.rename(id, "taken").await.err(),
        codespaces.reach(id, false).await.err(),
        codespaces.logs(id, 1).await.err(),
    ] {
        assert_eq!(refused.expect("refused").code, NOT_FOUND);
    }
    codespaces.delete(id).await.expect("nothing to delete");
    let mine = std::fs::read_to_string(fake.at("spaces/mine-1")).expect("still there");
    assert_eq!(mine, "my own|Available|2|30|me\n");
}

#[tokio::test]
async fn a_new_machine_lasts_as_asked_and_loses_nothing_when_it_stops() {
    let fake = Fake::new();
    let machine = fake.codespaces().create(&wanted()).await.expect("created");
    assert_eq!(
        (&*machine.name, machine.state, machine.size.as_deref()),
        ("work", MachineState::Starting, Some("2-core"))
    );
    let asked = fake.asked();
    let (repository, body) = &asked[0];
    // Outside of a project.
    assert_eq!(repository, BLANK);
    assert_eq!(
        *body,
        serde_json::json!({
            "display_name": "work [bcode]",
            "machine": "kind2",
            "idle_timeout_minutes": 120,
            "retention_period_minutes": 43200,
            "multi_repo_permissions_opt_out": true,
        })
    );
    // GitHub allows no more than four hours without use, and no such size.
    let long = MachineCreateRequest {
        lifetime_seconds: 5 * 3600,
        ..wanted()
    };
    let large = MachineCreateRequest {
        size: Some("64-core".to_owned()),
        ..wanted()
    };
    for request in [long, large] {
        let refused = fake.codespaces().create(&request).await;
        assert_eq!(refused.expect_err("refused").code, UNSUPPORTED);
    }
    assert_eq!(fake.asked().len(), 1);
}

#[tokio::test]
async fn a_machine_is_of_the_repository_that_is_worked_on_when_it_can_be_reached_there() {
    let fake = Fake::new();
    let codespaces = fake.codespaces();
    for (origin, repository) in [
        ("git@github.com:me/plain.git", "me/plain"),
        ("https://github.com/me/ready", "me/ready"),
        // Its image has no SSH server, there is no such repository, or it is elsewhere.
        ("https://github.com/me/bare", BLANK),
        ("https://github.com/me/unknown", BLANK),
        ("https://gitlab.com/me/plain", BLANK),
    ] {
        let request = SizesRequest {
            project: None,
            origin: Some(origin.to_owned()),
        };
        let sizes = codespaces.sizes(&request).await.expect("sizes");
        assert_eq!(sizes.project.as_deref(), Some(repository), "{origin}");
        // So that the choice of a place leaves out what GitHub's terms do not allow.
        assert_eq!(
            sizes.only_for,
            Some(vec![format!("github.com/{repository}")])
        );
        let values: Vec<_> = sizes.sizes.iter().map(|size| &*size.value).collect();
        assert_eq!(values, ["2-core", "4-core", "8-core"]);
    }
    // One that was named is not replaced by another.
    let project = |name: &str| MachineCreateRequest {
        project: Some(name.to_owned()),
        ..wanted()
    };
    let refused = codespaces.create(&project("me/bare")).await;
    let message = refused.expect_err("refused").message;
    assert!(
        message.contains("no SSH server") && message.contains(BLANK),
        "{message}"
    );
    codespaces
        .create(&project("me/ready"))
        .await
        .expect("created");
    let asked = fake.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].0, "me/ready");
    assert_eq!(
        asked[0].1["devcontainer_path"],
        ".devcontainer/devcontainer.json"
    );
}

#[tokio::test]
async fn nothing_goes_beyond_the_free_amount_unless_the_user_allows_it() {
    let fake = Fake::new();
    // The two that run may use 2 x 3 and 2 x 1.5 more, and the new one 2 x 3.
    fake.uses(120.0 - 15.1);
    let made = fake.codespaces().create(&wanted()).await.expect("enough");
    // What could be made can be used, with nothing counted yet.
    fake.codespaces().get(&made.id).await.expect("made");
    let used = fake.codespaces().reach(&made.id, false).await;
    used.expect("still enough");
    fake.codespaces().delete(&made.id).await.expect("deleted");
    let made = fake.asked().len();
    fake.uses(120.0 - 14.9);
    let codespaces = fake.codespaces();
    let refused = codespaces.create(&wanted()).await.expect_err("too little");
    assert_eq!(refused.code, NOT_PAID);
    assert!(
        refused.message.contains("allow_paid"),
        "{}",
        refused.message
    );
    let refused = codespaces.create_once(&attempt("work")).await;
    let refused = refused.expect("certain").refused.expect("refused");
    assert_eq!(refused.reason, "limit");

    // Nor is one started or used, which would keep it on.
    fake.uses(118.0);
    for refused in [
        codespaces.start("off-1").await.err(),
        codespaces.reach("runs-1", false).await.err(),
    ] {
        assert_eq!(refused.expect("refused").code, NOT_PAID);
    }
    // It can still be stopped and deleted.
    codespaces.stop("runs-1").await.expect("stopped");
    codespaces.delete("off-1").await.expect("deleted");
    assert_eq!(fake.asked().len(), made);

    let paid = Settings {
        allow_paid: true,
        ..Settings::default()
    };
    let codespaces = fake.codespaces_with(paid);
    codespaces.create(&wanted()).await.expect("allowed");
}

#[tokio::test]
async fn used_up_storage_and_what_others_pay_are_refused() {
    let fake = Fake::new();
    fake.put(
        "usage",
        r#"{"usageItems":[{"product":"Codespaces","sku":"codespaces_storage","quantity":15,"grossAmount":1.05}]}"#,
    );
    let refused = fake.codespaces().create(&wanted()).await;
    assert!(refused.expect_err("full").message.contains("storage"));

    let fake = Fake::new();
    let request = MachineCreateRequest {
        origin: Some("https://github.com/org/app".to_owned()),
        ..wanted()
    };
    let refused = fake.codespaces().create(&request).await;
    let refused = refused.expect_err("not free");
    assert_eq!(refused.code, NOT_PAID);
    assert!(
        refused.message.contains("org would pay"),
        "{}",
        refused.message
    );
    assert_eq!(fake.asked().len(), 0);
}

#[tokio::test]
async fn what_github_does_not_tell_is_not_known_rather_than_free() {
    for unknown in ["no-usage", "no-plan"] {
        let fake = Fake::new();
        match unknown {
            "no-plan" => fake.put("plan", ""),
            file => fake.put(file, ""),
        }
        let codespaces = fake.codespaces();
        codespaces.allowance().await.expect_err("not known");
        let refused = codespaces.create(&wanted()).await.expect_err("not known");
        assert_eq!(refused.code, COST_UNKNOWN);
        let room = codespaces.room(&RoomRequest {
            size: None,
            project: None,
            origin: None,
        });
        let pools = room.await.expect("told").pools;
        let told: Vec<_> = pools.iter().map(|it| (it.used, it.most)).collect();
        assert_eq!(told, [(Some(2.0), None), (None, None)]);
        // A machine that was allowed is not cut off by that.
        codespaces.reach("runs-1", false).await.expect("reached");
        assert_eq!(fake.asked().len(), 0);
    }
}

#[tokio::test]
async fn what_is_left_and_its_rate_are_those_of_the_whole_account() {
    let fake = Fake::new();
    let left = fake.codespaces().allowance().await.expect("told");
    assert_eq!(left.unit, "core-hours");
    assert!((left.left - 110.0).abs() < 1e-6);
    assert_eq!(left.used_per_hour, Some(4.0));
    assert!(left.renews_at.expect("next month") > now());
    // Pro includes more.
    fake.put("plan", r#","plan":{"name":"pro"}"#);
    fake.uses(10.0);
    let left = fake.codespaces().allowance().await.expect("told");
    assert!((left.left - 170.0).abs() < 1e-6);
}

#[tokio::test]
async fn commands_run_there_and_no_secret_is_in_an_argument() {
    let fake = Fake::new();
    let codespaces = fake.codespaces();
    let reach = codespaces.reach("runs-1", false).await.expect("reached");
    assert!(reach.args.iter().all(|word| !word.contains("gho_secret")));
    let run = |command: &str| {
        let mut run = Command::new(&reach.program);
        run.args(&reach.args).arg(command).stdin(Stdio::null());
        run.output().expect("ran")
    };
    let output = run("echo 'a  b' | tr a c");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"c  b\n");
    assert!(!run("exit 3").status.success());
    assert_eq!(codespaces.logs("runs-1", 3).await.expect("log").len(), 3);
    // `gh` would turn it on, and nobody would know.
    codespaces.reach("off-1", false).await.expect_err("off");
    codespaces.logs("off-1", 3).await.expect_err("off");
    // The key is private, and stays.
    let again = codespaces.reach("runs-1", false).await.expect("reached");
    assert_eq!(again.args, reach.args);
    let key = std::fs::metadata(fake.at("home/ssh/key")).expect("key");
    assert_eq!(key.permissions().mode() & 0o077, 0);
}

#[tokio::test]
async fn a_missing_right_is_seen_without_asking_github_each_time() {
    let fake = Fake::new();
    let codespaces = fake.codespaces();
    fake.put("scopes", "gist, repo");
    for _ in 0..3 {
        let info = codespaces.describe().await;
        assert!(info.not_set_up, "nobody asked for codespaces yet");
        assert!(info.problem.expect("a problem").contains("`codespace`"));
    }
    let asked = |fake: &Fake| {
        let calls = fake.calls();
        let users = calls.iter().filter(|call| call.contains("--include user"));
        users.count()
    };
    assert_eq!(asked(&fake), 1);
    // After the sign-in it is as it should be.
    fake.put("scopes", "codespace, repo, user");
    codespaces.ready(true).await.expect("ready");
    assert_eq!(codespaces.describe().await.problem, None);
    assert_eq!(asked(&fake), 2);
    // The sign-in that there is gets the rights that it lacks.
    let command = codespaces.sign_in(false).await;
    assert_eq!(command.args[..2], ["auth", "refresh"]);
    fake.put("signed-out", "");
    let command = codespaces.sign_in(false).await;
    assert_eq!(command.args[..2], ["auth", "login"]);
    let failure = codespaces.ready(false).await.expect_err("signed out");
    assert_eq!(failure.code, NOT_SIGNED_IN);

    // `user` is only for what is free. When GitHub is not there, nothing is known to be missing.
    let fake = Fake::new();
    fake.put("scopes", "codespace");
    let failure = fake.codespaces().ready(false).await.expect_err("missing");
    assert!(failure.message.contains("`user`"), "{}", failure.message);
    let paid = Settings {
        allow_paid: true,
        ..Settings::default()
    };
    fake.codespaces_with(paid)
        .ready(false)
        .await
        .expect("enough");
    let fake = Fake::new();
    fake.put("offline", "");
    fake.codespaces().ready(false).await.expect("not known");
}

#[tokio::test]
async fn only_what_github_refuses_is_certain() {
    for (says, reason) in [
        (
            "You have reached the maximum number of codespaces (HTTP 400)",
            Some("limit"),
        ),
        ("Payment required (HTTP 402)", Some("limit")),
        ("Validation Failed (HTTP 422)", Some("impossible")),
        ("Service Unavailable (HTTP 503)", None),
        ("Conflict (HTTP 409)", None),
        ("connection reset", None),
    ] {
        let fake = Fake::new();
        fake.put("fails", says);
        let result = fake.codespaces().create_once(&attempt("work")).await;
        let told = result.ok().map(|it| it.refused.expect("refused").reason);
        assert_eq!(told.as_deref(), reason, "{says}");
        assert_eq!(fake.asked().len(), 1);
    }
}

#[tokio::test]
async fn an_attempt_is_found_after_its_machine_was_renamed() {
    let fake = Fake::new();
    let codespaces = fake.codespaces();
    let long = "a-very-long-name-of-a-project-of-mine-1";
    let made = codespaces.create_once(&attempt(long)).await.expect("made");
    let made = made.made.expect("machine");
    assert!(made.name.ends_with("-1") && made.name.len() < long.len());
    codespaces.rename(&made.id, "other").await.expect("renamed");
    let name = AttemptName {
        attempt: "a1".to_owned(),
        create_before: now() + 60,
        name: long.to_owned(),
        project: None,
    };
    let found = codespaces.find_attempt(&name).await.expect("asked");
    let found = found.made.expect("found");
    assert_eq!((found.id, &*found.name), (made.id, "other"));
}

#[tokio::test]
async fn a_machine_tells_when_github_stops_and_deletes_it() {
    let fake = Fake::new();
    let codespaces = fake.codespaces();
    let runs = codespaces.get("runs-1").await.expect("found");
    // Its end moves with each use.
    assert_eq!(runs.stops_at, None);
    let detail = runs.detail.expect("detail");
    assert!(
        detail.contains("2 hours after its last use") && detail.contains("12 hours"),
        "{detail}"
    );
    let kept = codespaces.kept().await.expect("kept");
    let kept: Vec<_> = kept.iter().map(|one| (&*one.id, one.until)).collect();
    assert_eq!(kept, [("off-1", 1_800_403_200)]);
}
