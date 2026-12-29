use super::*;
use crate::{
    account::{COST_UNKNOWN, Settings},
    codespaces::Codespace,
    gh::{Gh, NOT_FOUND, NOT_PAID},
    place::BLANK,
};
use bcode_machine_contract_tests::{Given, Lost, Provider, check, check_lost};
use bcode_machine_models::{LimitFound, MachineState};
use chrono::{Datelike as _, Utc};
use std::{
    io::Write as _,
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

const GH: &str = include_str!("gh_for_tests.sh");
const SSH: &str = include_str!("ssh_for_tests.sh");
const GIVEN: Given<'_> = Given {
    running: "runs-1",
    stopped: Some("off-1"),
    gone: "gone-1",
    may_be_hidden: false,
    address: None,
};

/// A stand-in for GitHub, with files that a test can change.
struct Fake {
    directory: tempfile::TempDir,
}

impl Fake {
    /// Two machines and a codespace that the user made. Little of the free amount is used.
    fn new() -> Self {
        // As a home directory can be called.
        let directory = tempfile::Builder::new().prefix("it's 100%d ").tempdir();
        let directory = directory.expect("directory");
        for (name, text) in [("gh", GH), ("ssh", SSH)] {
            // Another process writes it. A program this one is still writing cannot run, and
            // programs started by other tests meanwhile would keep it open.
            let mut writer = Command::new("sh")
                .args(["-c", r#"cat >"$0" && chmod 755 "$0""#])
                .arg(directory.path().join(name))
                .stdin(Stdio::piped())
                .spawn()
                .expect("shell");
            let mut input = writer.stdin.take().expect("input");
            input.write_all(text.as_bytes()).expect("script");
            drop(input);
            assert!(writer.wait().expect("shell").success());
        }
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
            ssh: self.at("ssh"),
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
        .with_resize(plugin)
        .with_room(plugin)
        .with_attempts(plugin)
        .with_notices(plugin)
        .with_looks(plugin)
        .with_actions(plugin)
        .with_spending_limit(plugin)
        .with_projects(plugin)
        .with_sign_in_page(plugin)
        .with_kind(plugin)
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
    // Several machines may run there at once.
    fake.put("plan", r#","plan":{"name":"pro"}"#);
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
    // It is still there, so it is not said to be deleted.
    let kept = codespaces.delete(id).await.expect_err("not Bcode's");
    assert!(kept.message.contains("still there"), "{}", kept.message);
    codespaces
        .delete("gone-1")
        .await
        .expect("nothing to delete");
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
            "retention_period_minutes": 7 * 24 * 60,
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
    // Somebody may stay connected to each of the three, until GitHub stops them after 12 hours.
    fake.uses(120.0 - 72.1);
    let made = fake.codespaces().create(&wanted()).await.expect("enough");
    // What could be made can be used, with nothing counted yet.
    fake.codespaces().get(&made.id).await.expect("made");
    let used = fake.codespaces().reach(&made.id, false).await;
    used.expect("still enough");
    fake.codespaces().delete(&made.id).await.expect("deleted");
    let made = fake.asked().len();
    fake.uses(120.0 - 71.9);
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
    // The room says the same.
    let nothing = RoomRequest {
        size: None,
        project: None,
        origin: None,
    };
    let room = codespaces.room(&nothing).await.expect("told");
    let pool = room.pools.iter().find(|pool| pool.id == "core-hours");
    let pool = pool.expect("core-hours");
    let left = pool.most.expect("known") - pool.used.expect("known");
    assert!(left < pool.takes && left + 0.2 > pool.takes, "{left}");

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
async fn a_machine_that_ran_for_long_takes_less_of_what_is_left() {
    let fake = Fake::new();
    let started = |hours: u64| {
        let at = chrono::DateTime::from_timestamp((now() - hours * 3600).cast_signed(), 0);
        let at = at.expect("time").to_rfc3339();
        fake.put("spaces/mine-1", &format!("my own|Available|2|30|me|{at}\n"));
    };
    std::fs::remove_file(fake.at("spaces/runs-1")).expect("removed");
    // The new one takes 24. The other has 2 of its 12 hours left.
    fake.uses(120.0 - 30.5);
    let codespaces = fake.codespaces();
    started(1);
    codespaces.create(&wanted()).await.expect_err("too little");
    // As if this computer had not seen it before.
    let unseen = || std::fs::remove_file(fake.at("home/seen.json")).expect("removed");
    unseen();
    started(10);
    codespaces.create(&wanted()).await.expect("enough");
    // GitHub stops all of them after 12 hours, so this was not its start.
    unseen();
    std::fs::remove_dir_all(fake.at("spaces")).expect("removed");
    std::fs::create_dir(fake.at("spaces")).expect("made");
    fake.put(
        "spaces/mine-1",
        "my own|Available|2|30|me|2020-01-01T00:00:00Z\n",
    );
    let refused = codespaces.create(&wanted()).await;
    assert_eq!(refused.expect_err("too little").code, NOT_PAID);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_at_once_do_not_count_on_the_same_hours() {
    let fake = Fake::new();
    fake.put("slow", "");
    fake.put("spaces/off-1", "old [bcode]|Shutdown|2|60|me\n");
    // Enough for the two that run and for one more.
    fake.uses(120.0 - 80.0);
    let (one, other) = (fake.codespaces(), fake.codespaces());
    let new = wanted();
    let (one, other) = tokio::join!(one.create(&new), other.create(&new));
    assert_ne!(one.is_ok(), other.is_ok());
    assert_eq!(fake.asked().len(), 1);
    let refused = one.err().or_else(|| other.err()).expect("refused");
    assert_eq!(refused.code, NOT_PAID);

    // Starting one is the same.
    let fake = Fake::new();
    fake.put("slow", "");
    fake.put("spaces/off-1", "old [bcode]|Shutdown|2|60|me\n");
    fake.uses(120.0 - 80.0);
    let (one, other) = (fake.codespaces(), fake.codespaces());
    let (made, started) = tokio::join!(one.create(&new), other.start("off-1"));
    assert_ne!(made.is_ok(), started.is_ok());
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

    // What is kept goes on taking as much as yesterday.
    let fake = Fake::new();
    fake.put(
        "usage-day",
        r#"{"usageItems":[{"product":"Codespaces","sku":"codespaces_storage","quantity":9,"grossAmount":70000}]}"#,
    );
    let codespaces = fake.codespaces();
    let refused = codespaces.create(&wanted()).await.expect_err("too much");
    assert!(refused.message.contains("GB-months"), "{}", refused.message);
    codespaces.start("off-1").await.expect_err("too much");
    // That takes no more storage.
    codespaces.reach("runs-1", false).await.expect("reached");
    std::fs::remove_dir_all(fake.at("spaces")).expect("deleted");
    codespaces.create(&wanted()).await.expect("nothing is kept");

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
    // Nobody knows who pays for this one.
    let request = MachineCreateRequest {
        project: Some("me/unpaid".to_owned()),
        ..wanted()
    };
    let refused = fake.codespaces().create(&request).await;
    assert_eq!(refused.expect_err("not known").code, COST_UNKNOWN);
    assert_eq!(fake.asked().len(), 0);
    let paid = Settings {
        allow_paid: true,
        ..Settings::default()
    };
    let made = fake.codespaces_with(paid).create(&request).await;
    made.expect("allowed");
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
        // Nor is it guessed what a size takes that there is not.
        let huge = RoomRequest {
            size: Some("huge".to_owned()),
            project: None,
            origin: None,
        };
        let room = codespaces.room(&huge);
        assert_eq!(room.await.expect_err("no such size").code, UNSUPPORTED);
        // A machine that was allowed is not cut off by that.
        codespaces.reach("runs-1", false).await.expect("reached");
        assert_eq!(fake.asked().len(), 0);
        // But only the user keeps it on.
        let left = codespaces.left_alone("runs-1").await.expect("told");
        assert!(left.expect("left alone").contains("not known"));
        let paid = Settings {
            allow_paid: true,
            ..Settings::default()
        };
        let left = fake.codespaces_with(paid).left_alone("runs-1").await;
        assert_eq!(left.expect("told"), None);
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
    // The rate is printed, and nobody wants to read "-0.0".
    for name in std::fs::read_dir(fake.at("spaces")).expect("machines") {
        std::fs::remove_file(name.expect("machine").path()).expect("removed");
    }
    let left = fake.codespaces().allowance().await.expect("told");
    assert_eq!(left.used_per_hour.map(f64::to_bits), Some(0));
}

#[tokio::test]
async fn the_user_hears_which_secrets_a_machine_gets() {
    let fake = Fake::new();
    let codespaces = fake.codespaces();
    let told = |project: &str| {
        let request = NoticeRequest {
            project: Some(project.to_owned()),
            origin: None,
        };
        let codespaces = &codespaces;
        async move { codespaces.notices(&request).await.expect("told") }
    };
    assert_eq!(told("me/ready").await, [""; 0]);
    let secret = |name: &str, visibility: &str| {
        format!(r#"{{"name":"{name}","visibility":"{visibility}"}}"#)
    };
    let secrets = [
        secret("OURS", "selected"),
        secret("OTHERS", "selected"),
        secret("SECLUDED", "private"),
        secret("COMMON", "all"),
    ];
    let secrets = secrets.join(",");
    fake.put(
        "secrets",
        &format!(r#"{{"total_count":4,"secrets":[{secrets}]}}"#),
    );
    for (project, names) in [
        ("me/ready", "OURS, SECLUDED, COMMON;"),
        ("me/plain", ": COMMON;"),
        (BLANK, ": COMMON;"),
    ] {
        let lines = told(project).await;
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains(names), "{project}: {}", lines[0]);
    }
    fake.put("no-secrets", "");
    assert!(told("me/ready").await[0].contains("not known"));
}

fn says(account: Option<&str>, answer: &str) -> LimitAnswer {
    LimitAnswer {
        account: account.map(str::to_owned),
        answer: answer.to_owned(),
    }
}

fn action(id: &str, argument: Option<(&str, &str)>) -> ActionRequest {
    let arguments = argument.into_iter();
    ActionRequest {
        action: id.to_owned(),
        id: None,
        arguments: (arguments.map(|(name, value)| (name.to_owned(), value.to_owned()))).collect(),
    }
}

#[tokio::test]
async fn what_the_user_said_about_a_budget_is_told_as_that() {
    let fake = Fake::new();
    let codespaces = fake.codespaces();
    let state = codespaces
        .spending_limit(&LimitRequest::default())
        .await
        .expect("told");
    assert!(state.told.contains("not known"), "{}", state.told);
    let ask = state.ask.expect("nobody answered");
    assert!(ask.about[0].contains("only what is used after"));
    codespaces
        .answer_limit(&says(None, "yes"))
        .await
        .expect("noted");
    let state = fake
        .codespaces()
        .spending_limit(&LimitRequest::default())
        .await
        .expect("told");
    assert_eq!(state.ask, None);
    assert!(
        state.told.contains("you said it is set") && state.told.contains("cannot see"),
        "{}",
        state.told
    );
    // It can still be looked at again, and nothing pretends that Bcode sees it.
    let asked = LimitRequest {
        account: None,
        asked: true,
    };
    let state = codespaces.spending_limit(&asked).await.expect("told");
    assert!(state.ask.is_some());
    let check = codespaces.check_limit(&asked).await.expect("looked");
    assert_eq!(check.found, LimitFound::Unknown);
    let shows = check.lines.join(" ");
    assert!(
        ["Codespaces", "$0", "Stop usage"]
            .iter()
            .all(|it| shows.contains(it)),
        "{shows}"
    );
    // Bcode's own check does not rely on it.
    fake.uses(118.0);
    let refused = codespaces.create(&wanted()).await.expect_err("too little");
    assert_eq!(refused.code, NOT_PAID);
    // The action does the same at any time.
    let how = codespaces.act(&action("stop-at-free", None)).await;
    let how = how.expect("told");
    assert!(
        how.lines()
            .any(|line| line == "https://github.com/settings/billing/budgets")
            && how.contains("Budget: 0")
    );
    let undone = action("stop-at-free", Some(("answer", "undone")));
    codespaces.act(&undone).await.expect("noted");
    let state = codespaces
        .spending_limit(&LimitRequest::default())
        .await
        .expect("told");
    assert!(state.ask.is_some());
    // "Not now" is over some time.
    codespaces
        .answer_limit(&says(None, "later"))
        .await
        .expect("noted");
    let state = codespaces
        .spending_limit(&LimitRequest::default())
        .await
        .expect("told");
    assert_eq!(state.ask, None);
    fake.put("home/spending.json", r#"{"me":{"said":"later","at":1000}}"#);
    let state = codespaces
        .spending_limit(&LimitRequest::default())
        .await
        .expect("told");
    assert!(state.ask.is_some());
    // Whoever allows costs is not asked to end them.
    let paid = Settings {
        allow_paid: true,
        ..Settings::default()
    };
    let state = fake
        .codespaces_with(paid)
        .spending_limit(&LimitRequest::default())
        .await;
    assert_eq!(state.expect("told").ask, None);
}

#[tokio::test]
async fn an_organization_gets_a_budget_only_where_it_has_none() {
    let block = action("block-for-organization", Some(("organization", "org")));
    let made = |fake: &Fake| {
        let calls = fake.calls();
        let calls = calls
            .iter()
            .filter(|call| call.contains("POST organizations/"));
        calls.cloned().collect::<Vec<_>>()
    };
    // What is there afterwards counts, also when the answer is lost.
    for lost in [false, true] {
        let fake = Fake::new();
        if lost {
            fake.put("no-answer", "");
        }
        let told = fake.codespaces().act(&block).await.expect("made");
        assert!(told.contains("GitHub shows a budget"), "{told}");
        let made = made(&fake);
        assert_eq!(made.len(), 1);
        let (_, body) = made[0].split_once(" --input - ").expect("body");
        let body: serde_json::Value = serde_json::from_str(body).expect("json");
        assert_eq!(
            (&body["budget_amount"], &body["prevent_further_usage"]),
            (&0.into(), &true.into())
        );
        // It is not made twice.
        let told = fake.codespaces().act(&block).await.expect("told");
        assert!(told.contains("GitHub shows a budget"), "{told}");
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.contains("POST organizations/"))
                .count(),
            1
        );
    }
    let fake = Fake::new();
    fake.put(
        "budgets",
        r#"{"budgets":[{"budget_scope":"organization","budget_product_sku":"actions","budget_amount":5,"prevent_further_usage":true},
        {"budget_scope":"repository","budget_product_sku":"codespaces_storage","budget_amount":50,"prevent_further_usage":false}]}"#,
    );
    let told = fake.codespaces().act(&block).await.expect("told");
    assert!(
        [
            "part of",
            "one repository",
            "$50",
            "\"Stop usage\" is off",
            "leaves as it is"
        ]
        .iter()
        .all(|it| told.contains(it))
            && !told.contains("actions"),
        "{told}"
    );
    assert_eq!(made(&fake).len(), 0);
    for (file, says) in [
        ("not-admin", "administrators"),
        ("loses-budget", "does not show"),
    ] {
        let fake = Fake::new();
        fake.put(file, "");
        let failure = fake.codespaces().act(&block).await.expect_err("not made");
        assert!(failure.message.contains(says), "{}", failure.message);
    }
    for name in ["", "../me", "a/b", "-x"] {
        let odd = action("block-for-organization", Some(("organization", name)));
        fake.codespaces().act(&odd).await.expect_err("no name");
    }
}

#[tokio::test]
async fn what_github_shows_of_an_organization_is_looked_at() {
    let org = LimitRequest {
        account: Some("org".to_owned()),
        asked: true,
    };
    let fake = Fake::new();
    let codespaces = fake.codespaces();
    let check = codespaces.check_limit(&org).await.expect("looked");
    assert_eq!(check.found, LimitFound::NotSet);
    let state = codespaces.spending_limit(&org).await.expect("told");
    let ask = state.ask.expect("there is none");
    assert!(ask.page.is_none() && ask.about[0].contains("nobody can use Codespaces"));
    for word in ["later", "never"] {
        let answered = codespaces.answer_limit(&says(Some("org"), word)).await;
        assert_eq!(answered.expect("noted").lines, Vec::<String>::new());
    }
    let done = codespaces.answer_limit(&says(Some("org"), "yes")).await;
    assert!(done.expect("made").lines[0].starts_with("Made."));
    let check = codespaces.check_limit(&org).await.expect("looked");
    assert_eq!(check.found, LimitFound::Set);
    let state = codespaces.spending_limit(&org).await.expect("told");
    assert_eq!(state.ask, None);

    // One that is wrong is for the user to change, on its page.
    for (product, amount, stops, wrong) in [
        ("codespaces", 0, false, "\"Stop usage\" is off"),
        ("codespaces", 7, true, "$7"),
        ("codespaces_storage", 0, true, "part of"),
    ] {
        fake.put(
            "budgets",
            &format!(
                r#"{{"budgets":[{{"budget_scope":"organization","budget_product_sku":"{product}","budget_amount":{amount},"prevent_further_usage":{stops}}}]}}"#
            ),
        );
        let check = codespaces.check_limit(&org).await.expect("looked");
        assert_eq!(check.found, LimitFound::NotSet);
        assert!(check.lines[0].contains(wrong), "{:?}", check.lines);
        let state = codespaces.spending_limit(&org).await.expect("told");
        let page = state.ask.expect("it is wrong").page.expect("a page");
        assert!(page.contains("/organizations/org/"), "{page}");
    }
    fake.put("not-admin", "");
    let check = codespaces.check_limit(&org).await.expect("looked");
    assert_eq!(check.found, LimitFound::Unknown);
    let state = codespaces.spending_limit(&org).await.expect("told");
    assert!(state.ask.is_none() && state.told.contains("administrators"));
}

#[tokio::test]
async fn one_that_is_still_stopping_starts_once_it_is_off() {
    let fake = Fake::new();
    let codespaces = fake.codespaces();
    codespaces.stop("runs-1").await.expect("stopped");
    fake.put("still-on", "");
    let started = codespaces.start("runs-1").await.expect("started");
    assert_eq!(started.state, MachineState::Starting);
    let calls = fake.calls();
    let starts = calls.iter().filter(|call| call.contains("/start"));
    assert_eq!(starts.count(), 2);
}

#[tokio::test]
async fn another_size_counts_with_its_own_hours() {
    let fake = Fake::new();
    let told = fake.codespaces().sizes_for("off-1").await.expect("told");
    assert_eq!(told.now.as_deref(), Some("4-core"));
    assert_eq!(told.sizes, ["2-core", "8-core"]);
    // Enough for the size that it has, beside the one that runs.
    fake.uses(120.0 - 90.0);
    let refused = fake.codespaces().start_sized("off-1", "8-core").await;
    assert_eq!(refused.expect_err("too little").code, NOT_PAID);
    assert!(!fake.calls().iter().any(|call| call.contains("PATCH")));
    let started = fake.codespaces().start_sized("off-1", "2-core").await;
    let started = started.expect("started");
    assert_eq!(started.size.as_deref(), Some("2-core"));
    assert_eq!(started.name, "old");

    fake.put("repository", BLANK);
    let told = fake.codespaces().sizes_for("runs-1").await.expect("told");
    assert_eq!(told.sizes, [""; 0]);
    assert!(told.why.is_some_and(|why| why.contains("blank template")));
}

#[tokio::test]
async fn a_start_ends_in_time_whatever_it_waits_for() {
    let fake = Fake::new();
    let codespaces = fake.codespaces();
    let within = |millis| tokio::time::Instant::now() + Duration::from_millis(millis);
    let starts = || {
        let calls = fake.calls();
        calls.iter().filter(|call| call.contains("/start")).count()
    };
    // Another command is at it.
    std::fs::create_dir(fake.at("home")).expect("made");
    let other = std::fs::File::create(fake.at("home/lock")).expect("lock");
    other.lock().expect("locked");
    let refused = codespaces.start_by("off-1", within(500)).await;
    let message = refused.expect_err("too late").message;
    assert!(message.contains("another command"), "{message}");
    assert_eq!(starts(), 0);
    other.unlock().expect("unlocked");
    // GitHub still stops it, and there is no time to ask again.
    fake.put("still-on", "");
    let refused = codespaces.start_by("off-1", within(1900)).await;
    let message = refused.expect_err("too late").message;
    assert!(message.contains("still stopping"), "{message}");
    assert_eq!(starts(), 1);
    codespaces.start("off-1").await.expect("started");
}

#[tokio::test]
async fn the_repository_is_where_github_put_it() {
    let fake = Fake::new();
    let projects = fake.codespaces().projects("runs-1").await.expect("told");
    let [project] = &projects[..] else {
        panic!("{projects:?}")
    };
    assert_eq!(project.repository, "https://github.com/me/ready");
    assert_eq!(project.directory, "/workspaces/ready");
    fake.put("repository", BLANK);
    let projects = fake.codespaces().projects("runs-1").await.expect("told");
    assert_eq!(projects, []);
}

#[tokio::test]
async fn what_was_seen_counts_until_github_tells_it() {
    let fake = Fake::new();
    let codespaces = fake.codespaces();
    fake.uses(10.0);
    let before = codespaces.allowance().await.expect("told").left;
    assert!((before - 110.0).abs() < 0.1, "{before}");
    let started = Utc::now() - chrono::Duration::minutes(20);
    // The month may have begun since.
    let month = Utc::now().date_naive().with_day(1).expect("day");
    let since = started.max(month.and_time(chrono::NaiveTime::MIN).and_utc());
    let hours = (Utc::now() - since).as_seconds_f64() / 3600.0;
    let started = started.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    fake.put(
        "spaces/runs-1",
        &format!("web [bcode]|Available|8|120|me|{started}\n"),
    );
    fake.put(
        "spaces/mine-1",
        &format!("their own|Available|32|30|org|{started}\n"),
    );
    // They are other ones than those that the first look saw.
    std::fs::remove_file(fake.at("home/seen.json")).expect("removed");
    codespaces.list().await.expect("listed");
    codespaces.delete("runs-1").await.expect("deleted");
    let used = 110.0 - codespaces.allowance().await.expect("told").left;
    assert!(8.0f64.mul_add(-hours, used).abs() < 0.1, "{used}");
    // It is the same use, and not more, once GitHub tells it.
    fake.uses(20.0);
    let left = codespaces.allowance().await.expect("told").left;
    assert!((left - 100.0).abs() < 0.1, "{left}");
}

#[tokio::test]
async fn one_that_was_allowed_to_start_stays_reachable() {
    let fake = Fake::new();
    std::fs::remove_file(fake.at("spaces/mine-1")).expect("removed");
    let codespaces = fake.codespaces();
    let started = now() - 35 * 60;
    let key = format!("runs-1 {started}");
    std::fs::create_dir(fake.at("home")).expect("made");
    let run = serde_json::json!({"payer": "me", "cores": 2, "from": started, "until": now() - 60, "told": 95.0});
    fake.put(
        "home/seen.json",
        &serde_json::json!({ key: run }).to_string(),
    );
    // GitHub has told nothing of its use yet.
    fake.uses(95.0);
    let at = chrono::DateTime::from_timestamp(started.cast_signed(), 0).expect("time");
    let at = at.to_rfc3339();
    fake.put(
        "spaces/runs-1",
        &format!("web [bcode]|Available|2|120|me|{at}\n"),
    );
    codespaces.reach("runs-1", false).await.expect("reached");
    assert_eq!(codespaces.left_alone("runs-1").await.expect("told"), None);
    // Another one is still too much.
    let refused = codespaces.create(&wanted()).await;
    assert_eq!(refused.expect_err("too little").code, NOT_PAID);
}

#[test]
fn many_at_once_lose_nothing_of_what_they_saw() {
    let fake = Fake::new();
    let started = Utc::now().to_rfc3339();
    std::thread::scope(|scope| {
        for number in 0..8 {
            let (fake, started) = (&fake, &started);
            scope.spawn(move || {
                let text = format!(
                    r#"{{"name":"n{number}","state":"Available","last_used_at":"{started}"}}"#
                );
                let one: Codespace = serde_json::from_str(&text).expect("codespace");
                for _ in 0..20 {
                    fake.codespaces().see(&mut [one.clone()]);
                }
            });
        }
    });
    let seen = std::fs::read_to_string(fake.at("home/seen.json")).expect("seen");
    let seen: serde_json::Value = serde_json::from_str(&seen).expect("read");
    assert_eq!(seen.as_object().expect("runs").len(), 8);
}

#[tokio::test]
async fn one_that_moved_is_off_wherever_it_is_asked_about() {
    let fake = Fake::new();
    fake.put("spaces/runs-1", "web [bcode]|Moved|2|120|me\n");
    let codespaces = fake.codespaces();
    let machine = codespaces.get("runs-1").await.expect("found");
    assert_eq!(machine.state, MachineState::Stopped);
    let left = codespaces.allowance().await.expect("told");
    assert_eq!(left.used_per_hour, Some(2.0));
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
    for status in [3, 0, 141] {
        let output = run(&format!("exit {status}"));
        assert_eq!(output.status.code(), Some(status));
        assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    }
    // Every byte goes there and comes back, and the end of the input arrives.
    let bytes: Vec<u8> = (0..=u8::MAX).cycle().take(1 << 20).collect();
    let mut copy = Command::new(&reach.program);
    copy.args(&reach.args).arg("cat; exit 3");
    copy.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut copy = copy.spawn().expect("began");
    let mut input = copy.stdin.take().expect("input");
    let sent = bytes.clone();
    let sends = std::thread::spawn(move || input.write_all(&sent));
    let output = copy.wait_with_output().expect("ran");
    sends.join().expect("sent").expect("sent");
    assert!(output.stdout == bytes, "not what was sent");
    assert_eq!(output.status.code(), Some(3));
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
