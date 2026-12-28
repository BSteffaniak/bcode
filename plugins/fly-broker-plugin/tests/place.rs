#![cfg(unix)]
//! The place with a stand-in for `flyctl`, which runs what would run at Fly.io in a directory.
use bcode_broker_contract_tests::check;
use bcode_broker_models::{PlaceApplyRequest, PlaceRequest, PlaceState};
use bcode_fly_broker_plugin::{Fly, FlyBrokerPlugin, Settings};
use std::{fs, os::unix::fs::PermissionsExt as _, path::Path, sync::Arc};

fn program(file: &Path, text: &str) {
    fs::write(file, text).expect("program");
    fs::set_permissions(file, fs::Permissions::from_mode(0o755)).expect("mode");
}

fn stand_in(organizations: &str) -> tempfile::TempDir {
    let directory = tempfile::tempdir().expect("directory");
    let bin = directory.path().join("bin");
    fs::create_dir(&bin).expect("programs");
    program(&directory.path().join("flyctl"), include_str!("flyctl.sh"));
    program(&bin.join("chown"), "#!/bin/sh\n");
    program(
        &bin.join("setpriv"),
        "#!/bin/sh\nwhile [ \"$1\" != env ]; do shift; done\nexec \"$@\"\n",
    );
    fs::write(directory.path().join("orgs"), organizations).expect("organizations");
    let ids = "personal id-me\none id-1\ntwo id-2\n";
    fs::write(directory.path().join("ids"), ids).expect("identifiers");
    directory
}

fn fly(directory: &Path, settings: Settings) -> Fly {
    Fly::new(
        vec!["/nowhere/flyctl".into(), directory.join("flyctl")],
        settings,
    )
}

const PERSONAL: &str = r#"{"personal":"Me"}"#;

#[tokio::test(flavor = "multi_thread")]
async fn it_does_what_every_place_has_to() {
    let directory = stand_in(PERSONAL);
    let plugin = Arc::new(FlyBrokerPlugin::with(fly(
        directory.path(),
        Settings::default(),
    )));
    assert_eq!(check(&plugin).await, Ok(()));
    let made: toml::Value =
        toml::from_str(&fs::read_to_string(directory.path().join("fly.toml")).expect("made"))
            .expect("fly.toml");
    // A machine that stops, or a second one, would end what a broker does.
    let service = &made["http_service"];
    assert_eq!(service["auto_stop_machines"].as_str(), Some("off"));
    assert_eq!(service["internal_port"].as_integer(), Some(8080));
    assert_eq!(made["deploy"]["strategy"].as_str(), Some("immediate"));
    let calls = fs::read_to_string(directory.path().join("calls")).expect("calls");
    assert!(
        calls
            .lines()
            .any(|call| call.starts_with("deploy") && call.contains("--ha=false"))
    );
}

#[tokio::test]
async fn the_users_settings_decide_who_pays_and_where_it_runs() {
    let directory = stand_in(r#"{"one":"One","two":"Two"}"#);
    let unsettled = fly(directory.path(), Settings::default());
    let refused = unsettled.plan(None).await.expect_err("two organizations");
    assert!(refused.contains("one, two"), "{refused}");

    let settled = Settings {
        organization: Some("two".to_owned()),
        region: Some("ams".to_owned()),
        size: Some("shared-cpu-2x".to_owned()),
        memory: None,
    };
    let fly = fly(directory.path(), settled);
    assert_eq!(fly.describe().await.choices[0], "ams");
    let plan = fly.plan(None).await.expect("plan");
    let cost = plan.cost.expect("cost");
    // The price of another size is not known.
    assert_eq!(cost.month, None);
    let about = cost.about.expect("about");
    for part in ["two", "shared-cpu-2x", "512mb", "ams"] {
        assert!(about.contains(part), "{about}");
    }
    assert!(fly.plan(Some("a b")).await.is_err());
}

fn request(name: &str, account: Option<String>, may_make: bool) -> PlaceApplyRequest {
    PlaceApplyRequest {
        name: name.to_owned(),
        account,
        choice: None,
        may_make,
        may_change_cost: false,
        files: Vec::new(),
        command: "exec sleep 600".to_owned(),
        listen: "0.0.0.0:8080".to_owned(),
    }
}

#[tokio::test]
async fn an_app_of_another_account_is_not_taken_for_deleted() {
    let directory = stand_in(PERSONAL);
    let fly = fly(directory.path(), Settings::default());
    let plan = fly.plan(None).await.expect("plan");
    let make = request(&plan.name, plan.account.clone(), true);
    fly.apply(&make).await.expect("made");
    let one = PlaceRequest {
        name: plan.name.clone(),
        account: plan.account.clone(),
    };

    // Another account has a `personal` organization too, and does not see this app.
    let (apps, hidden) = (
        directory.path().join("apps"),
        directory.path().join("hidden"),
    );
    fs::rename(&apps, &hidden).expect("hide");
    for ids in ["personal id-other\n", ""] {
        fs::write(directory.path().join("ids"), ids).expect("identifiers");
        assert_eq!(
            fly.state(&one).await.expect("state").state,
            PlaceState::Unknown
        );
        let refused = fly.remove(&one).await.expect_err("it cannot tell");
        assert_eq!(refused.code, "place_unknown", "{}", refused.message);
        assert!(fly.apply(&make).await.is_err());
        assert!(!apps.exists(), "nothing is made in another account");
    }

    fs::write(directory.path().join("ids"), "personal id-me\n").expect("identifiers");
    fs::rename(&hidden, &apps).expect("show");
    assert!(fly.remove(&one).await.expect("removed"));
    assert!(!fly.remove(&one).await.expect("gone already"));
}

#[tokio::test]
async fn nothing_is_made_again_without_being_asked() {
    let directory = stand_in(PERSONAL);
    let fly = fly(directory.path(), Settings::default());
    let plan = fly.plan(None).await.expect("plan");
    let change = request(&plan.name, plan.account.clone(), false);
    let app = directory.path().join("apps").join(&plan.name);
    let refused = fly.apply(&change).await.expect_err("there is none");
    assert_eq!(refused.code, "place_missing");
    assert!(!app.exists());
    // An app without its machine costs nothing, and a deployment would make one.
    fs::create_dir_all(&app).expect("app");
    let refused = fly.apply(&change).await.expect_err("it has no machine");
    assert_eq!(refused.code, "place_missing");
    let make = request(&plan.name, plan.account.clone(), true);
    fly.apply(&make).await.expect("made");
    fly.apply(&change).await.expect("changed");
    let one = PlaceRequest {
        name: plan.name,
        account: plan.account,
    };
    fly.remove(&one).await.expect("removed");
}

#[tokio::test]
async fn another_size_is_not_paid_for_without_being_asked() {
    let directory = stand_in(PERSONAL);
    let small = fly(directory.path(), Settings::default());
    let plan = small.plan(None).await.expect("plan");
    let make = request(&plan.name, plan.account.clone(), true);
    small.apply(&make).await.expect("made");
    let change = request(&plan.name, plan.account.clone(), false);
    let deployed = || {
        let calls = fs::read_to_string(directory.path().join("calls")).expect("calls");
        calls
            .lines()
            .filter(|call| call.starts_with("deploy"))
            .count()
    };
    for (size, memory) in [(Some("shared-cpu-4x"), None), (None, Some("2gb"))] {
        let settings = Settings {
            size: size.map(str::to_owned),
            memory: memory.map(str::to_owned),
            ..Settings::default()
        };
        let other = fly(directory.path(), settings);
        let before = deployed();
        // To make one that is missing is another question.
        for request in [&change, &make] {
            let refused = other.apply(request).await.expect_err("it costs more");
            assert_eq!(refused.code, "place_cost_changed");
        }
        assert_eq!(deployed(), before);
        let agreed = PlaceApplyRequest {
            may_change_cost: true,
            ..change.clone()
        };
        other.apply(&agreed).await.expect("agreed");
        other.apply(&change).await.expect("the same size");
    }
    let one = PlaceRequest {
        name: plan.name,
        account: plan.account,
    };
    small.remove(&one).await.expect("removed");
}

#[tokio::test]
async fn apps_that_are_not_brokers_are_left_alone() {
    let directory = stand_in(PERSONAL);
    let fly = fly(directory.path(), Settings::default());
    for name in ["my-shop", "bcode-broker-x; rm", "--app"] {
        let one = PlaceRequest {
            name: name.to_owned(),
            account: Some("personal id-me".to_owned()),
        };
        assert!(fly.remove(&one).await.is_err(), "{name}");
        assert!(fly.state(&one).await.is_err(), "{name}");
        assert!(
            fly.apply(&request(name, one.account, true)).await.is_err(),
            "{name}"
        );
    }
    assert!(!directory.path().join("calls").exists());
}
