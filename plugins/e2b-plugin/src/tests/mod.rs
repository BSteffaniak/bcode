mod fake;
mod programs;

use crate::{
    E2bPlugin, cli,
    config::{self, Entry, Network},
    key, offers,
    place::Place,
    provider::{self, Provider},
};
use bcode_machine_contract_tests::{self as contract_tests, Given, Lost, check, check_lost};
use bcode_machine_models::{
    AttemptName, AttemptRequest, EntryRequest, MachineCreateRequest, MachineRequest, MachineState,
    Refused, contract, entries, kind,
};
use bcode_model_provider_runtime::RetainedRuntime;
use fake::{Fake, Fault, KEY, TOKEN, now};
use serde_json::{Value, json};
use std::{os::unix::fs::PermissionsExt as _, path::PathBuf, sync::Arc};

/// One of the bundled entries, with a service on this computer.
struct Setup {
    fake: Fake,
    place: Place,
    directory: tempfile::TempDir,
}

fn setup_as(id: &str, change: impl FnOnce(&mut Entry)) -> Setup {
    let directory = tempfile::tempdir().expect("directory");
    let home = directory.path().join("home");
    std::fs::create_dir(&home).expect("home");
    let fake = Fake::start(home);
    let entries = config::entries(None).expect("entries");
    let mut entry = entries
        .into_iter()
        .find(|entry| entry.id == id)
        .expect("entry");
    entry.api.clone_from(&fake.address);
    entry.machines = format!("{}/envd/{{id}}", fake.address);
    // Nobody's own key is used here.
    entry.key_env = None;
    change(&mut entry);
    let place = Place {
        entry,
        keys: directory.path().join("keys"),
        program: Some(PathBuf::from("/opt/bcode")),
        broken: None,
    };
    key::save(&place.keys, &place.entry, KEY).expect("key");
    Setup {
        fake,
        place,
        directory,
    }
}

fn setup(id: &str) -> Setup {
    setup_as(id, |_| {})
}

fn wanted(name: &str) -> MachineCreateRequest {
    MachineCreateRequest {
        name: name.to_owned(),
        copy_of: None,
        size: None,
        project: None,
        origin: None,
        address: None,
        lifetime_seconds: 7200,
    }
}

/// As the contract's tests want it: with a manifest of what it serves.
fn contract_provider(place: &Place) -> contract_tests::Provider {
    let services = provider::interfaces(&place.entry);
    let services = services
        .iter()
        .map(|id| format!("[[services]]\ninterface_id = \"{id}\"\n"));
    let plugin = Arc::new(Provider::new(
        place.clone(),
        Arc::new(RetainedRuntime::default()),
    ));
    let provider = contract_tests::Provider::new(&plugin, &services.collect::<String>())
        .with_offers(&plugin)
        .with_account(&plugin)
        .with_sign_in(&plugin)
        .with_care(&plugin)
        .with_sizes(&plugin)
        .with_room(&plugin)
        .with_attempts(&plugin)
        .with_kind(&plugin);
    // Minitap does both, and E2B neither.
    if place.entry.tells_balance && place.entry.wakes {
        provider.with_allowances(&plugin).with_looks(&plugin)
    } else {
        provider
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_contract_is_kept_by_each_entry() {
    for id in ["minitap", "e2b"] {
        let it = setup(id);
        let (running, stopped) = {
            let mut world = it.fake.world();
            (world.ours("running", "on"), world.ours("paused", "off"))
        };
        let given = Given {
            running: &running,
            stopped: Some(&stopped),
            gone: "i9999999999999999999",
            may_be_hidden: it.place.entry.keys_apart,
            address: None,
        };
        check(&contract_provider(&it.place), given).await;
    }
}

#[tokio::test]
async fn each_entry_says_what_speaks_against_credentials() {
    for (id, link) in [
        ("minitap", Some("https://www.minitap.ai/terms")),
        ("e2b", None),
    ] {
        let provider = Provider::new(setup(id).place, Arc::new(RetainedRuntime::default()));
        let client: kind::v1::Client = kind::v1::Client::direct(Arc::new(provider));
        let kind = client.kind().await.expect("told");
        assert!(kind.private && kind.kept, "{id}");
        let concern = kind.against_credentials;
        assert_eq!(concern.is_some(), link.is_some(), "{id}");
        assert_eq!(concern.and_then(|it| it.link).as_deref(), link);
    }
}

#[tokio::test]
async fn a_machine_that_is_paused_in_a_moment_is_left_alone() {
    let it = setup("minitap");
    let id = it.fake.world().ours("running", "web");
    let set = |ends| it.fake.world().machines.get_mut(&id).expect("machine").ends = ends;
    set(now() + 600);
    assert_eq!(it.place.left_alone(&id).await.expect("told"), None);
    set(now() + 30);
    let why = it.place.left_alone(&id).await.expect("told");
    assert!(why.expect("a reason").contains("start it again"));
    assert_eq!(it.fake.world().changed(), [""; 0]);
    // Nothing that is asked there wakes one at E2B, so it is not even looked up.
    let it = setup("e2b");
    assert_eq!(it.place.left_alone("i1").await.expect("told"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_second_machine_is_made_after_a_lost_connection() {
    for (lost, fault) in [
        (Lost::Answer, Fault::LoseAnswer),
        (Lost::Question, Fault::LoseQuestion),
    ] {
        for id in ["minitap", "e2b"] {
            let it = setup(id);
            it.fake.fail("POST /v2/sandboxes", fault.clone());
            let given = Given {
                running: "",
                stopped: None,
                gone: "",
                may_be_hidden: false,
                address: None,
            };
            check_lost(&contract_provider(&it.place), given, lost).await;
            let asked = it.fake.world().asked.clone();
            let made = asked
                .iter()
                .filter(|line| line.starts_with("POST /v2/sandboxes "));
            assert_eq!(made.count(), 1, "{lost:?}");
        }
    }
}

fn plugin(places: Vec<Place>) -> Arc<E2bPlugin> {
    Arc::new(E2bPlugin {
        places: Some(places),
        ..E2bPlugin::default()
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn each_service_is_a_provider_of_its_own() {
    let (first, second) = (setup("minitap"), setup("e2b"));
    let id = first.fake.world().ours("running", "web");
    let plugin = plugin(vec![first.place.clone(), second.place.clone()]);
    contract_tests::check_entries(&plugin).await;

    // Asked as the host asks, with the failure's code on the way back.
    let client: entries::v1::Client = entries::v1::Client::direct(plugin);
    let ask = async |entry: &str, id: &str| {
        let request = contract::client::GetRequest {
            request: MachineRequest { id: id.to_owned() },
        };
        let answer = bcode_plugin_sdk::call_endpoint::<contract::client::GetEndpoint, _, _>(
            async |asked: bcode_plugin_sdk::ServiceRequest| {
                let request = EntryRequest {
                    entry: entry.to_owned(),
                    interface_id: asked.interface_id,
                    operation: asked.operation,
                    request: asked.payload,
                };
                match client.ask(request).await {
                    Ok(answer) => bcode_plugin_sdk::ServiceResponse {
                        payload: answer.response,
                        error: None,
                    },
                    Err(error) => bcode_plugin_sdk::ServiceResponse::error(
                        error.service_code().expect("code"),
                        error.to_string(),
                    ),
                }
            },
            &request,
        );
        answer.await
    };
    assert_eq!(ask("minitap", &id).await.expect("found").name, "web");
    let error = ask("e2b", &id).await.expect_err("it is at the other one");
    assert_eq!(error.code, "machine_not_found");
    key::forget(&second.place.keys, &second.place.entry).expect("forgotten");
    let error = ask("e2b", &id).await.expect_err("nobody is signed in");
    assert_eq!(error.code, "machine_signed_out");
}

/// What a new machine was asked for with.
async fn asked(it: &Setup, wanted: &MachineCreateRequest) -> Value {
    let machine = it.place.create(wanted).await.expect("created");
    it.fake.world().machines[&machine.id].asked.clone()
}

#[tokio::test]
async fn a_machine_is_always_paused_at_its_end() {
    let it = setup("minitap");
    let body = asked(&it, &wanted("web")).await;
    assert_eq!(body["autoPause"], true);
    assert_eq!(body["autoPauseIdle"], 0);
    assert_eq!(body["timeout"], 7200);
    assert_eq!(body["templateID"], "base");
    assert_eq!(
        body["metadata"],
        json!({ "machine": "managed", "name": "web" })
    );

    // The free plan there has an hour at once, which is told and not refused.
    let it = setup("e2b");
    let mut large = wanted("web");
    large.size = Some("my-template".to_owned());
    let body = asked(&it, &large).await;
    assert_eq!(body["autoPause"], true);
    assert_eq!(body.get("autoPauseIdle"), None);
    assert_eq!(
        (&body["timeout"], &body["templateID"]),
        (&json!(3600), &json!("my-template"))
    );
    let machine = &it.place.list().await.expect("listed")[0];
    assert!(machine.stops_at.expect("an end") <= now() + 3600);

    let mut long = wanted("web");
    long.lifetime_seconds = 25 * 3600;
    let refused = it.place.create(&long).await.expect_err("too long");
    assert!(refused.message.contains("24 hours"), "{}", refused.message);
}

#[tokio::test]
async fn only_what_is_needed_is_open_to_the_outside() {
    let body = asked(&setup("minitap"), &wanted("web")).await;
    let open = &body["egress"]["add"];
    for name in ["github", "npm", "crates", "llm-apis"] {
        assert!(
            open.as_array().expect("names").contains(&json!(name)),
            "{name}"
        );
    }
    for (id, network, expected) in [
        (
            "minitap",
            Network::Open,
            json!({ "egress": { "mode": "open" } }),
        ),
        (
            "minitap",
            Network::Closed,
            json!({ "egress": { "mode": "closed" } }),
        ),
        (
            "e2b",
            Network::Open,
            json!({ "allow_internet_access": true }),
        ),
        (
            "e2b",
            Network::Closed,
            json!({ "allow_internet_access": false }),
        ),
        (
            "e2b",
            Network::Listed,
            json!({ "network": { "allowOut": ["example.com"], "denyOut": ["0.0.0.0/0"] } }),
        ),
    ] {
        let it = setup_as(id, |entry| {
            entry.network = network;
            entry.allow = vec!["example.com".to_owned()];
        });
        let body = asked(&it, &wanted("web")).await;
        let names = ["egress", "allow_internet_access", "network"];
        let told = names
            .iter()
            .filter_map(|name| Some(((*name).to_owned(), body.get(name)?.clone())));
        assert_eq!(Value::Object(told.collect()), expected, "{id} {network:?}");
    }
}

#[tokio::test]
async fn other_machines_of_the_account_are_left_alone() {
    let it = setup("minitap");
    let other = it.fake.world().add("running", &[("name", "theirs")]);
    assert_eq!(it.place.list().await.expect("listed"), []);
    for refused in [
        it.place.get(&other).await,
        it.place.extend(&other, 3600).await,
        it.place.start(&other, 3600).await,
        it.place.stop(&other).await,
        it.place.rename(&other, "mine").await,
    ] {
        assert_eq!(refused.expect_err("not ours").code, "machine_not_found");
    }
    it.place.reach(&other, false).await.expect_err("not ours");
    assert!(it.place.connect(&other).await.is_err());
    for id in [&*other, "../v1/billing"] {
        let refused = it.place.delete(id).await.expect_err("not ours");
        assert!(refused.message.contains("no machine of Bcode"));
    }
    assert_eq!(it.fake.world().changed(), [""; 0]);
    assert!(it.fake.world().machines.contains_key(&other));
}

#[tokio::test]
async fn a_long_list_is_read_to_its_end() {
    let it = setup("minitap");
    it.fake.world().page = 2;
    for state in ["running", "paused", "running", "paused", "running"] {
        it.fake.world().ours(state, "web");
    }
    assert_eq!(it.place.list().await.expect("listed").len(), 5);
}

#[tokio::test]
async fn it_waits_while_the_service_has_no_time() {
    let it = setup("minitap");
    let busy = json!({ "code": 429, "message": "slowly" });
    it.fake
        .fail("GET /v2/sandboxes", Fault::Say(429, Some(0), busy.clone()));
    it.place.list().await.expect("asked again");
    it.fake
        .fail("GET /v2/sandboxes", Fault::Say(429, Some(60), busy));
    let failure = it.place.list().await.expect_err("too long to wait");
    assert!(failure.message.contains("slowly"), "{}", failure.message);
}

#[tokio::test]
async fn it_goes_on_and_stops_and_says_until_when_it_is_kept() {
    let it = setup("minitap");
    let id = it.fake.world().ours("running", "web");
    let machine = it.place.extend(&id, 7200).await.expect("extended");
    assert!(machine.stops_at.expect("an end") >= now() + 7100);
    let stopped = it.place.stop(&id).await.expect("stopped");
    assert_eq!(
        (stopped.state, stopped.stops_at),
        (MachineState::Stopped, None)
    );
    // It ran for an hour of the two since it was made, as the service tells.
    let kept = it.place.kept().await.expect("told").machines;
    let started = it.fake.world().machines[&id].started;
    assert_eq!(
        (&*kept[0].id, kept[0].until),
        (&*id, started + 3600 + 30 * 24 * 3600)
    );
    it.place.stop(&id).await.expect("it is already");
    it.place
        .extend(&id, 3600)
        .await
        .expect_err("only one that runs");
    let machine = it.place.start(&id, 3600).await.expect("started");
    assert_eq!(machine.state, MachineState::Running);
    assert_eq!(it.place.kept().await.expect("told").machines, []);
    it.place.rename(&id, "api").await.expect("renamed");
    assert_eq!(it.place.get(&id).await.expect("found").name, "api");

    // The other service keeps them until they are deleted.
    let it = setup("e2b");
    it.fake.world().ours("paused", "web");
    assert_eq!(it.place.kept().await.expect("told").machines, []);
}

fn attempt(name: &str) -> AttemptRequest {
    AttemptRequest {
        attempt: name.to_owned(),
        create_before: now() + 60,
        machine: wanted("web"),
        snapshot: None,
    }
}

#[tokio::test]
async fn the_service_says_why_it_makes_none() {
    for (status, body, expected) in [
        (
            429,
            json!({ "message": "too many", "reason": "x" }),
            Some(Refused::Limit),
        ),
        (
            503,
            json!({ "message": "full", "reason": "capacity_exhausted" }),
            Some(Refused::Full),
        ),
        (
            400,
            json!({ "message": "no such template" }),
            Some(Refused::Impossible),
        ),
        (
            402,
            json!({ "message": "no credit" }),
            Some(Refused::Impossible),
        ),
        // It may have been made nevertheless.
        (500, json!({ "message": "oh" }), None),
        (
            409,
            json!({ "message": "wait", "reason": "idempotency_in_progress" }),
            None,
        ),
    ] {
        let it = setup("minitap");
        it.fake
            .fail("POST /v2/sandboxes", Fault::Say(status, Some(7), body));
        let result = it.place.create_once(&attempt("a1")).await;
        let reason = result.ok().map(|result| result.refused.expect("refused"));
        let known = reason.as_ref().map(|refusal| Refused::of(&refusal.reason));
        assert_eq!(known, expected, "{status}");
        if status == 429 {
            assert_eq!(reason.expect("refused").retry_after_seconds, Some(7));
        }
        assert!(it.fake.world().machines.is_empty());
    }
}

#[tokio::test]
async fn the_same_attempt_makes_one_machine() {
    let it = setup("minitap");
    let first = it.place.create_once(&attempt("a1")).await.expect("asked");
    let again = it.place.create_once(&attempt("a1")).await.expect("asked");
    let id = first.made.expect("made").id;
    assert_eq!(again.made.expect("made").id, id);
    let name = AttemptName {
        attempt: "a1".to_owned(),
        create_before: now() + 60,
        name: "web".to_owned(),
        project: None,
    };
    let found = it.place.find_attempt(&name).await.expect("asked");
    assert_eq!(found.made.expect("made").id, id);
}

#[tokio::test]
async fn prices_and_room_are_told_as_far_as_they_are_known() {
    let it = setup_as("minitap", |entry| {
        entry.most_running = Some(3);
        entry.renew_hours = 12.0;
    });
    it.fake.world().add("running", &[]);
    let list = it.place.sizes().await;
    // Two processors at half a credit, and two GB at an eighth of one.
    let price = list.sizes[0].price.as_ref().expect("price");
    assert_eq!((&*price.unit, price.awake[0].amount), ("EUR", 1.25 * 0.01));
    assert_eq!(price.plan_per_hour, Some(1.25));
    assert_eq!(list.ends, None, "its time may be renewed");
    let cost = offers::cost(&it.place.entry, &list);
    assert!(cost.contains("0.0125 EUR an hour"), "{cost}");
    assert!(cost.contains("0.030 EUR a month for each GB"), "{cost}");
    let room = it.place.room().await.expect("told").pools;
    assert_eq!((room[0].used, room[0].most), (Some(1.0), Some(3.0)));
    let left = it.place.allowance().await.expect("told");
    assert_eq!((left.left, &*left.unit), (250.5, "credits"));

    it.fake
        .fail("GET /pricing.json", Fault::Say(404, None, json!({})));
    let list = it.place.sizes().await;
    assert_eq!(list.sizes[0].price, None, "a guess would be wrong");
    assert!(offers::cost(&it.place.entry, &list).contains("not known"));

    let it = setup("e2b");
    let list = it.place.sizes().await;
    assert_eq!(list.ends.as_deref(), Some("stops"));
    let cost = offers::cost(&it.place.entry, &list);
    assert!(cost.contains("nothing while it is paused"), "{cost}");
    assert!(cost.contains("large builds do not fit"), "{cost}");
}

#[tokio::test]
async fn only_a_key_that_works_is_saved_and_only_for_this_user() {
    let it = setup("minitap");
    let file = it.place.keys.join("e2b-minitap-key");
    let refused = cli::sign_in(&it.place, || Ok("mtm_other".to_owned())).await;
    let refused = refused.expect_err("of no use");
    assert!(!refused.contains("mtm_other"), "{refused}");
    assert_eq!(std::fs::read_to_string(&file).expect("the one before"), KEY);
    key::forget(&it.place.keys, &it.place.entry).expect("forgotten");
    assert!(it.place.describe().not_set_up);

    let told = cli::sign_in(&it.place, || Ok(format!("{KEY}\n"))).await;
    let told = told.expect("signed in");
    for part in [
        "buys nothing",
        "EUR an hour",
        "may only reach",
        "production credentials",
        "https://www.minitap.ai/terms",
    ] {
        assert!(told.contains(part), "{part} is not in {told}");
    }
    assert!(!told.contains(KEY));
    let mode = std::fs::metadata(&file)
        .expect("saved")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(it.place.describe().problem, None);
}

#[tokio::test]
async fn no_secret_is_shown() {
    let it = setup("minitap");
    let id = it.fake.world().ours("running", "web");
    // Even when the service repeats it.
    let body = json!({ "message": format!("{KEY} is bad") });
    it.fake
        .fail("GET /v2/sandboxes", Fault::Say(400, None, body));
    let failure = it.place.list().await.expect_err("bad");
    let command = it.place.reach(&id, true).await.expect("reached");
    let machine = it.place.get(&id).await.expect("found");
    let told = format!("{failure:?} {command:?} {machine:?}");
    assert!(!told.contains(KEY) && !told.contains(TOKEN), "{told}");
    assert_eq!(
        command.args,
        ["e2b", "reach", "--terminal", "minitap", &*id, "--"]
    );
}

#[tokio::test]
async fn wrong_settings_are_told_and_reach_nobody() {
    let mut it = setup("minitap");
    it.place.broken = Some("`api` is wrong".to_owned());
    let info = it.place.describe();
    assert_eq!(
        (info.problem.as_deref(), info.not_set_up),
        (Some("`api` is wrong"), false)
    );
    it.place.list().await.expect_err("broken");
    assert_eq!(it.fake.world().asked, [""; 0]);
}

#[tokio::test]
async fn a_machine_that_a_key_does_not_see_is_not_called_deleted() {
    let gone = "i9999999999999999999";
    let refused = setup("minitap").place.delete(gone).await;
    let refused = refused.expect_err("nobody knows");
    assert_eq!(refused.code, "machine_not_found");
    assert!(
        refused.message.contains("another key"),
        "{}",
        refused.message
    );
    // There, each key sees all.
    let deleted = setup("e2b").place.delete(gone).await;
    deleted.expect("it is certain that there is none");

    // What was there a moment ago was not made with another key.
    let it = setup("minitap");
    let id = it.fake.world().ours("running", "web");
    let none = json!({ "code": 404, "message": "there is none" });
    it.fake
        .fail("DELETE /sandboxes", Fault::Say(404, None, none));
    it.place.delete(&id).await.expect("somebody was faster");

    let told = cli::sign_in(&it.place, || Ok(KEY.to_owned())).await;
    assert!(told.expect("signed in").contains("earlier key"));
    for (id, sees_all) in [("minitap", false), ("e2b", true)] {
        let it = setup(id);
        let room = it.place.room().await.expect("told");
        assert_eq!(room.pools[0].complete, sees_all, "{id}");
    }
}

#[tokio::test]
async fn a_machine_that_does_not_answer_starts_from_its_disk() {
    let it = setup("e2b");
    for state in ["running", "paused"] {
        let id = it.fake.world().ours(state, "web");
        let machines = || it.fake.world().machines.clone();
        let mut hung = machines()[&id].clone();
        hung.hangs = true;
        it.fake.world().machines.insert(id.clone(), hung);
        if state == "paused" {
            let refused = it
                .place
                .start(&id, 3600)
                .await
                .expect_err("its memory is of no use");
            assert!(
                refused.message.contains("machine recover"),
                "{}",
                refused.message
            );
        }
        let machine = it.place.recover(&id).await.expect("recovered");
        assert_eq!(machine.state, MachineState::Running);
        assert!(!machines()[&id].hangs);
    }
}

#[tokio::test]
async fn starting_never_shortens_the_time() {
    let it = setup("minitap");
    let id = it.fake.world().ours("running", "web");
    let long = it.place.extend(&id, 7200).await.expect("extended").stops_at;
    let started = it.place.start(&id, 3600).await.expect("it runs");
    assert_eq!(started.stops_at, long);
    let started = it.place.start(&id, 9000).await.expect("it runs");
    assert!(started.stops_at > long);
}

#[test]
fn what_is_promised_is_true_of_the_plan() {
    let limit = |id: &str, hours: f64| {
        let it = setup_as(id, |entry| entry.renew_hours = hours);
        let offers = offers::offers(&it.place.entry);
        offers.abilities["extend"].limit.clone().expect("a limit")
    };
    // Unasked, nothing runs past its end.
    assert!(setup("minitap").place.entry.renew_hours <= 0.0);
    assert!(limit("minitap", 0.0).contains("`renew_hours`"));
    assert!(limit("minitap", 12.0).contains("up to 12 hours more"));
    assert!(limit("e2b", 12.0).contains("as far as your plan lets it"));
    let open = setup_as("minitap", |entry| entry.network = Network::Open).place;
    assert!(offers::network(&open.entry).contains("an owner"));
}
