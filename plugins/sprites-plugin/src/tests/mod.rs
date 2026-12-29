mod fake;
mod signing_in;

use super::*;
use crate::reach::tests::{carried, replace};
use crate::{SpritesPlugin, cli};
use bcode_machine_contract_tests::{Given, Provider, check};
use fake::{BOUND, Fake, Fault, NARROW, TOKEN, USAGE};
use std::{
    io::Write as _,
    os::unix::fs::PermissionsExt as _,
    path::Path,
    process::{Command, Output, Stdio},
    sync::Arc,
};

/// An `ssh` that notes its arguments and runs the command on this computer, in the home directory
/// `sprite` beside it. It needs a key and a certificate.
const SSH: &str = r#"#!/bin/sh
here=$(dirname "$0")
printf '%s\n' "$*" >>"$here/log"
[ -s key ] && [ -s key-cert.pub ] || { echo 'who is this?' >&2; exit 255; }
while [ "$1" != -- ]; do shift; done
cd "$here/sprite"
HOME="$here/sprite" exec sh -c "$3"
"#;

struct Setup {
    fake: Fake,
    sprites: Arc<Sprites>,
    directory: tempfile::TempDir,
}

/// Write a program. Another process does, because one that this process still has open for writing
/// cannot run.
fn program(path: &Path, text: &str) {
    let mut writer = Command::new("sh")
        .args(["-c", r#"cat >"$0" && chmod 755 "$0""#])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("shell");
    let mut input = writer.stdin.take().expect("input");
    input.write_all(text.as_bytes()).expect("written");
    drop(input);
    assert!(writer.wait().expect("shell").success());
}

fn setup() -> Setup {
    let fake = Fake::start();
    let directory = tempfile::tempdir().expect("directory");
    let at = |name: &str| directory.path().join(name);
    std::fs::create_dir(at("sprite")).expect("home");
    std::fs::write(at("token"), NARROW).expect("token");
    std::fs::write(at("sprites-usage-token"), USAGE).expect("token");
    program(&at("ssh"), SSH);
    let ssh = Ssh::new(at("ssh"), at("keys"));
    let mut sprites = Sprites::new(fake.address.clone(), at("token"), ssh);
    sprites.patience = Duration::from_millis(50);
    Setup {
        fake,
        sprites: Arc::new(sprites),
        directory,
    }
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

fn copy(name: &str, source: &str) -> MachineCreateRequest {
    MachineCreateRequest {
        copy_of: Some(source.to_owned()),
        ..wanted(name)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_contract_is_kept() {
    let it = setup();
    let (running, stopped) = {
        let mut world = it.fake.world();
        let running = world.add("bcode-on", "running");
        (running, world.add("bcode-off", "suspended"))
    };
    let plugin = Arc::new(SpritesPlugin {
        sprites: it.sprites.clone(),
        ..SpritesPlugin::default()
    });
    let provider = Provider::new(&plugin, include_str!("../../bcode-plugin.toml"))
        .with_offers(&plugin)
        .with_kind(&plugin)
        .with_account(&plugin)
        .with_sign_in(&plugin)
        .with_care(&plugin)
        .with_sizes(&plugin)
        .with_resize(&plugin)
        .with_sleep(&plugin);
    let given = Given {
        running: &running,
        stopped: Some(&stopped),
        gone: "bcode-gone--0191d3a4-0000-7000-8000-000000000099",
        may_be_hidden: false,
        address: None,
    };
    check(&provider, given).await;
}

#[tokio::test]
async fn a_new_machine_is_marked_and_has_the_size_that_was_asked_for() {
    let it = setup();
    let mut request = wanted("Web");
    request.size = Some("small".to_owned());
    let machine = it.sprites.create(&request).await.expect("created");
    assert_eq!((&*machine.name, machine.stops_at), ("web", None));
    assert_eq!(machine.size.as_deref(), Some("small"));
    let sprite = it.fake.world().get("bcode-web").clone();
    assert_eq!(machine.id, format!("bcode-web--{}", sprite.id));
    assert_eq!(sprite.config["max_disk_gb"], 100);

    request.size = Some("huge".to_owned());
    let refused = it.sprites.create(&request).await.expect_err("no such size");
    assert!(refused.message.contains("small"), "{}", refused.message);
    for name in ["a--b", "-a", "a b", "", &"a".repeat(59)] {
        let refused = it.sprites.create(&wanted(name)).await;
        refused.expect_err("no name for a sprite");
    }
    let taken = it.sprites.create(&wanted("web")).await.expect_err("taken");
    assert!(taken.message.contains("already"), "{}", taken.message);
    // That one is not touched.
    assert_eq!(it.sprites.list().await.expect("listed"), [machine]);
}

#[tokio::test]
async fn another_size_gives_up_the_memory_only_once_the_service_took_it() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "suspended");
    let forbidden = Fault::Say(403, None, json!({ "error": "not with this token" }));
    it.fake.fail("PUT /v1/sprites/", forbidden);
    let refused = it.sprites.start_sized(&id, "large", 60).await;
    refused.expect_err("the token may not");
    assert_eq!(it.fake.world().get("bcode-web").status, "suspended");

    let machine = it.sprites.start_sized(&id, "large", 60).await;
    let machine = machine.expect("started");
    assert_eq!(
        (machine.state, machine.size.as_deref()),
        (MachineState::Running, Some("large"))
    );
    let sprite = it.fake.world().get("bcode-web").clone();
    assert_eq!(sprite.config["max_disk_gb"], 100);
}

#[tokio::test]
async fn a_machine_whose_answer_was_lost_is_found_again() {
    let it = setup();
    it.fake.fail("POST /v1/sprites", Fault::Lose);
    let machine = it.sprites.create(&wanted("web")).await.expect("found");
    assert_eq!(it.sprites.list().await.expect("listed"), [machine]);
    let changed = it.fake.world().changed();
    let creates = |line: &&String| line.starts_with("POST /v1/sprites {");
    assert_eq!(changed.iter().filter(creates).count(), 1);

    // That somebody else has the name is a clear answer, also when that one may not be looked at.
    it.fake.world().add("bcode-foreign", "running");
    let hidden = json!({ "error": "not for this token" });
    it.fake.fail(
        "GET /v1/sprites/bcode-foreign",
        Fault::Say(403, None, hidden),
    );
    let taken = it.sprites.create(&wanted("foreign")).await;
    let message = taken.expect_err("taken").message;
    assert_eq!(message, "there is already a sprite with that name");
}

#[tokio::test]
async fn a_machine_that_was_made_late_is_found_when_its_name_is_taken() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "running");
    // The look before, and the two after the first request, do not see it yet.
    for _ in 0..3 {
        let none = json!({ "error": "no such sprite" });
        it.fake
            .fail("GET /v1/sprites/bcode-web", Fault::Say(404, None, none));
    }
    it.fake
        .fail("POST /v1/sprites", Fault::Say(503, Some(0), json!("")));
    let machine = it.sprites.create(&wanted("web")).await.expect("found");
    assert_eq!(machine.id, id);
}

#[tokio::test]
async fn one_that_may_be_of_somebody_else_is_neither_taken_nor_removed() {
    let it = setup();
    let source = it.fake.world().add("bcode-base", "running");
    let lose = |request| {
        let late = json!({ "error": { "code": "operation_timeout", "message": "late" } });
        it.fake.fail(request, Fault::Say(504, None, late));
    };
    let is_free = |request| {
        let none = json!({ "error": "no such sprite" });
        it.fake.fail(request, Fault::Say(404, None, none));
    };
    // The one is older than the request, the other has no label.
    let old = it.fake.world().add("bcode-old", "running");
    it.fake.world().wait(60);
    let plain = it.fake.world().add("bcode-plain", "running");
    (it.fake.world().sprites.get_mut("bcode-plain"))
        .expect("it")
        .labels = Vec::new();
    for (name, look) in [
        ("old", "GET /v1/sprites/bcode-old"),
        ("plain", "GET /v1/sprites/bcode-plain"),
    ] {
        for (request, post) in [
            (wanted(name), "POST /v1/sprites"),
            (copy(name, &source), "POST /v1/sprites/bcode-base/fork"),
        ] {
            is_free(look);
            lose(post);
            it.fake.world().asked.clear();
            let failed = it.sprites.create(&request).await.expect_err("not ours");
            assert!(failed.message.contains("left alone"), "{failed:?}");
            let changed = it.fake.world().changed().join("\n");
            assert!(
                !changed.contains(&format!("sprites/bcode-{name}")),
                "{changed}"
            );
        }
    }
    assert!(old.ends_with(&it.fake.world().get("bcode-old").id));
    assert!(plain.ends_with(&it.fake.world().get("bcode-plain").id));

    // One that was found is most likely ours, but that is not enough to remove it.
    it.fake.fail("POST /v1/sprites", Fault::Lose);
    let refused = json!({ "error": "no exec" });
    it.fake.fail(
        "POST /v1/sprites/bcode-new/exec",
        Fault::Say(403, None, refused),
    );
    let failed = it.sprites.create(&wanted("new")).await;
    let message = failed.expect_err("without an end").message;
    assert!(message.contains("no exec"), "{message}");
    assert!(message.contains("still there"), "{message}");
    assert!(it.fake.world().sprites.contains_key("bcode-new"));
}

#[tokio::test]
async fn a_copy_whose_answer_was_lost_is_found_again() {
    let it = setup();
    let source = it.fake.world().add("bcode-base", "suspended");
    it.fake
        .fail("POST /v1/sprites/bcode-base/fork", Fault::Lose);
    let machine = it.sprites.create(&copy("new", &source)).await;
    let machine = machine.expect("found");
    assert_eq!(
        (&*machine.name, machine.state),
        ("new", MachineState::Running)
    );
    let changed = it.fake.world().changed();
    let done: Vec<_> = (changed.iter())
        .filter_map(|line| line.split([' ', '/']).nth(5))
        .map(str::to_owned)
        .collect();
    assert_eq!(done, ["exec", "checkpoint", "fork", "exec"]);

    // One without the label may be somebody else's then.
    it.fake.world().drops_labels = true;
    it.fake
        .fail("POST /v1/sprites/bcode-base/fork", Fault::Lose);
    let unsure = it.sprites.create(&copy("whose", &source)).await;
    let message = unsure.expect_err("not known").message;
    assert!(message.contains("bcode-whose"), "{message}");
    assert!(it.fake.world().sprites.contains_key("bcode-whose"));

    let mut large = copy("other", &source);
    large.size = Some("large".to_owned());
    let refused = it.sprites.create(&large).await.expect_err("another size");
    assert!(refused.message.contains("default"), "{}", refused.message);
    let taken = it.sprites.create(&copy("new", &source)).await;
    taken.expect_err("taken");
}

#[tokio::test]
async fn what_is_made_but_of_no_use_is_removed() {
    let it = setup();
    let source = it.fake.world().add("bcode-base", "running");
    it.fake.world().drops_labels = true;
    let failed = it.sprites.create(&copy("new", &source)).await;
    let failed = failed.expect_err("without the label");
    assert!(failed.message.contains("label"), "{}", failed.message);
    let world = it.fake.world();
    assert_eq!(world.sprites.keys().collect::<Vec<_>>(), ["bcode-base"]);
}

#[tokio::test]
async fn others_are_neither_shown_nor_changed() {
    let it = setup();
    let old = it.fake.world().add("bcode-web", "running");
    let plain = {
        let mut world = it.fake.world();
        world.add("somebody", "running");
        world.sprites.remove("bcode-web");
        // The name is used again.
        world.add("bcode-web", "running");
        let plain = world.add("bcode-plain", "running");
        world.sprites.get_mut("bcode-plain").expect("it").labels = Vec::new();
        world.asked.clear();
        plain
    };
    let listed = it.sprites.list().await.expect("listed");
    assert_eq!(listed.len(), 1);
    assert_ne!(listed[0].id, old);
    for (id, code) in [
        (&*old, NOT_FOUND),
        (&*plain, UNSUPPORTED),
        ("somebody--1", NOT_FOUND),
        ("bcode-web", NOT_FOUND),
        ("bcode-web/../x--1", NOT_FOUND),
    ] {
        let codes = [
            it.sprites.get(id).await.map(drop),
            it.sprites.start(id, 60).await.map(drop),
            it.sprites.stop(id).await.map(drop),
            it.sprites.reach(id, false).await.map(drop),
            it.sprites.create(&copy("new", id)).await.map(drop),
        ];
        for result in codes {
            assert_eq!(result.expect_err(id).code, code, "{id}");
        }
        let deleted = it.sprites.delete(id).await;
        assert_eq!(deleted.is_ok(), code == NOT_FOUND, "{id}");
    }
    assert_eq!(it.fake.world().changed(), [""; 0]);
}

#[tokio::test]
async fn an_answer_of_the_real_service_is_read() {
    let it = setup();
    let real = json!({
        "id": "c1015b46-7d35-4a04-b3e7-e58c6d37134f", "name": "bcode-trial", "type": "sprite",
        "status": "running", "organization": "ORG", "org_id": "ORG", "external_group_id": "ORG",
        "labels": ["machine=managed"], "created_at": "2026-12-27T23:35:47.458785Z",
        "created_at_ms": 1_798_414_547_457_u64, "updated_at": "2026-12-27T23:35:47.834124Z",
        "last_running_at": "2026-12-27T23:35:49Z", "last_warming_at": null, "version": null,
        "config": { "init": "auto", "ephemeral_disk": false, "max_cpus": 2, "max_disk_gb": 100.0,
            "max_ram_gb": 4.0 },
        "last_start": { "at_ms": 1_798_414_549_375_u64, "from": "stopped", "reason": null,
            "resumed": false },
        "vm_snapshot": { "machine": { "vcpu_count": 2, "mem_size_mib": 4096 },
            "status": "running", "started_at": 1_798_414_548_288_u64 }
    });
    // What is not needed may look different, and one that cannot be read hides no other.
    let mut odd = real.clone();
    odd["name"] = json!("bcode-odd");
    odd["config"] = json!({ "max_cpus": "2", "max_ram_gb": 6.5 });
    odd["last_start"] = json!("never");
    let page = json!({ "sprites": [{ "id": 7, "name": "bcode-bad" }, odd, real] });
    it.fake
        .fail("GET /v1/sprites?", Fault::Say(200, None, page));
    let listed = it.sprites.list().await.expect("listed");
    let seen: Vec<_> = (listed.iter())
        .map(|it| (&*it.name, it.state, it.size.as_deref()))
        .collect();
    let running = MachineState::Running;
    assert_eq!(
        seen,
        [("odd", running, None), ("trial", running, Some("small"))]
    );
}

#[tokio::test]
async fn all_pages_are_read() {
    let it = setup();
    it.fake.world().page = 2;
    for number in 0..5 {
        let name = format!("bcode-{number}");
        it.fake.world().add(&name, "running");
    }
    assert_eq!(it.sprites.list().await.expect("listed").len(), 5);
    assert_eq!(it.fake.world().asked.len(), 3);
}

#[tokio::test]
async fn looking_wakes_none_and_lost_memory_is_told() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "running");
    it.fake.world().wait(20);
    assert_eq!(
        it.sprites.get(&id).await.expect("found").state,
        MachineState::Running
    );
    it.fake.world().wait(20);
    for _ in 0..3 {
        let sprites = it.sprites.sprites().await.expect("listed");
        assert!(sprites[0].is_asleep());
        let machine = it.sprites.get(&id).await.expect("found");
        assert_eq!(
            (machine.state, machine.detail),
            (MachineState::Stopped, None)
        );
    }
    let woken = it.sprites.start(&id, 60).await.expect("started");
    assert_eq!((woken.state, woken.detail), (MachineState::Running, None));

    // One that was turned off says that it resumed, too.
    it.fake
        .world()
        .sprites
        .get_mut("bcode-web")
        .expect("it")
        .status = "warm";
    let woken = it.sprites.start(&id, 60).await.expect("started");
    let detail = woken.detail.expect("told");
    assert!(detail.contains("have ended"), "{detail}");

    let slept = it.sprites.stop(&id).await.expect("stopped");
    assert_eq!((slept.state, slept.detail), (MachineState::Stopped, None));
    it.fake
        .world()
        .sprites
        .get_mut("bcode-web")
        .expect("it")
        .forgets = true;
    let woken = it.sprites.start(&id, 60).await.expect("started");
    let detail = woken.detail.expect("told");
    assert!(detail.contains("have ended"), "{detail}");
}

#[tokio::test]
async fn a_stop_that_ends_the_programs_says_so() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "running");
    it.fake.world().now += 300;
    for (reason, told) in [
        ("memory_too_large", "too much memory"),
        ("network_policy", "network policy"),
        ("suspend_failed", "saving it failed"),
        ("something_new", "does not say why"),
    ] {
        it.fake.world().keeps_no_memory = Some(reason);
        let slept = it.sprites.stop(&id).await.expect("stopped");
        assert_eq!(slept.state, MachineState::Stopped);
        let detail = slept.detail.expect("told");
        assert!(detail.contains("programs have ended"), "{detail}");
        assert!(detail.contains(told), "{detail}");
        // Later, the reason is not known any more.
        let later = it.sprites.get(&id).await.expect("found").detail;
        assert!(later.expect("told").contains("programs have ended"));
        let woken = it.sprites.start(&id, 60).await.expect("started");
        assert!(woken.detail.expect("told").contains("from its disk"));
    }
    // There is nothing to tell about a new one, as nothing ran there before.
    let copied = it.sprites.create(&copy("new", &id)).await.expect("copied");
    let made = it.sprites.create(&wanted("made")).await.expect("created");
    for new in [copied, made] {
        assert_eq!(new.detail, None);
        let later = it.sprites.get(&new.id).await.expect("found");
        assert_eq!(later.detail, None);
    }
}

#[tokio::test]
async fn deleting_waits_until_the_name_is_free() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "running");
    it.fake.world().deletes_after = 3;
    it.sprites.delete(&id).await.expect("deleted");
    assert!(it.fake.world().sprites.is_empty());
    it.sprites.delete(&id).await.expect("gone");
    // Its answer may be lost too.
    let id = it.fake.world().add("bcode-web", "running");
    it.fake.fail("DELETE", Fault::Lose);
    it.sprites.delete(&id).await.expect("deleted");
    // Lists show it for a while.
    let id = it.fake.world().add("bcode-web", "running");
    it.fake.world().lists_after = 3;
    it.sprites.delete(&id).await.expect("deleted");
    assert_eq!(it.sprites.list().await.expect("listed"), []);
}

#[tokio::test]
async fn one_that_goes_is_not_shown() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "deleting");
    it.fake
        .world()
        .sprites
        .get_mut("bcode-web")
        .expect("it")
        .lingers = 9;
    assert_eq!(it.sprites.list().await.expect("listed"), []);
    let gone = it.sprites.get(&id).await.expect_err("gone");
    assert_eq!(gone.code, NOT_FOUND);
}

#[tokio::test]
async fn an_operation_that_began_well_may_still_fail() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "suspended");
    let line = |value| format!("{}\n{value}\n", json!({ "type": "sprite_status" }));
    let error = json!({ "type": "error", "error": { "code": "sprite_start_failed",
        "message": "no host" } });
    let flat = json!({ "type": "error", "code": "x", "error": "no host" });
    for body in [line(error), line(flat)] {
        it.fake.fail("POST", Fault::Say(200, None, json!(body)));
        let failed = it.sprites.start(&id, 60).await.expect_err("failed");
        assert_eq!(failed.message, "Fly.io says: no host");
    }
    let cut = line(json!({ "type": "sprite_status" }));
    it.fake.fail("POST", Fault::Say(200, None, json!(cut)));
    it.sprites.start(&id, 60).await.expect_err("cut");
}

#[tokio::test]
async fn a_busy_service_is_asked_again_and_a_limit_is_explained() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "running");
    let error = |code: &str| json!({ "error": { "code": code, "message": "not now" } });
    it.fake
        .fail("GET", Fault::Say(429, Some(0), error("rate_limited")));
    it.fake.fail("GET", Fault::Say(503, Some(0), json!("")));
    it.sprites.get(&id).await.expect("found");
    for (status, code) in [
        (429, "rate_limited"),
        (409, "name_being_deleted"),
        (503, "storage_busy"),
    ] {
        it.fake
            .fail("POST /v1/sprites", Fault::Say(status, Some(0), error(code)));
    }
    it.sprites.create(&wanted("new")).await.expect("created");
    it.fake.fail(
        "POST /v1/sprites/bcode-web/fork",
        Fault::Say(409, Some(0), error("fork_source_busy")),
    );
    it.sprites.create(&copy("next", &id)).await.expect("copied");

    // Nobody waits so long.
    it.fake
        .fail("GET", Fault::Say(429, Some(3600), error("rate_limited")));
    it.sprites.get(&id).await.expect_err("busy");
    it.fake.world().asked.clear();
    it.fake.fail(
        "POST /v1/sprites",
        Fault::Say(429, Some(3600), error("rate_limited")),
    );
    let create = wanted("later");
    let create = tokio::time::timeout(Duration::from_secs(10), it.sprites.create(&create)).await;
    create.expect("without waiting").expect_err("busy");
    assert_eq!(it.fake.world().changed().len(), 1);
    for (status, code, told) in [
        (402, "free_plan_limit", "Free plan"),
        (429, "org_limit_exceeded", "bcode machine stop"),
        (403, "forbidden", "Fly.io says: not now"),
    ] {
        it.fake
            .fail("POST /v1/sprites", Fault::Say(status, Some(0), error(code)));
        let failed = it.sprites.create(&wanted("more")).await;
        let message = failed.expect_err("refused").message;
        assert!(message.contains(told), "{message}");
    }
}

#[tokio::test]
async fn one_that_spent_its_limit_is_off_rather_than_asleep() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "cold");
    it.fake
        .world()
        .sprites
        .get_mut("bcode-web")
        .expect("it")
        .is_spent = true;
    assert!(!it.sprites.sprites().await.expect("listed")[0].is_asleep());
    let machine = it.sprites.get(&id).await.expect("found");
    assert_eq!(machine.state, MachineState::Stopped);
    assert_eq!(machine.detail.as_deref(), Some(SPENT));
    for failed in [
        it.sprites.start(&id, 60).await.map(drop),
        it.sprites.reach(&id, false).await.map(drop),
    ] {
        assert_eq!(failed.expect_err("spent").message, SPENT);
    }
}

#[tokio::test]
async fn usage_is_told_with_an_estimate_of_the_money() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "running");
    let used = it.sprites.usage(&id).await.expect("told").used;
    assert!(used[2].unit.contains("not counted everything"));
    it.fake.world().counted_all = true;
    let used = it.sprites.usage(&id).await.expect("told").used;
    assert_eq!(used[2].unit, "USD");
    let amounts: Vec<_> = used.iter().map(|one| one.amount).collect();
    assert!((amounts[0] - 1.0).abs() < 1e-9 && (amounts[1] - 2.0).abs() < 1e-9);
    assert!((amounts[2] - (0.0385 + 0.043_75 + 0.005)).abs() < 1e-9);
    let asked = it.fake.world().asked.last().cloned().expect("asked");
    assert_eq!(
        asked,
        "GET /v1/usage/bcode-web?start=2026-12-27T02%3A37%3A00.458Z"
    );
    // A new sign-in is advised only where it helps.
    let told = json!({ "error": "not today" });
    it.fake.fail("GET /v1/usage", Fault::Say(403, None, told));
    let refused = it.sprites.usage(&id).await.expect_err("refused");
    assert_eq!(refused.message, "Fly.io says: not today");
    std::fs::remove_file(it.directory.path().join("sprites-usage-token")).expect("removed");
    let missing = it.sprites.usage(&id).await.expect_err("no token");
    assert!(
        missing
            .message
            .contains("`bcode machine login sprites` again")
    );
}

#[tokio::test]
async fn the_given_token_is_replaced_by_a_narrow_one() {
    let it = setup();
    let saved = it.directory.path().join("config/sprites-token");
    let service = Service::new(&it.fake.address, TOKEN.to_owned()).expect("service");
    token::narrow(&service, &saved).await.expect("signed in");
    assert_eq!(std::fs::read_to_string(&saved).expect("saved"), NARROW);
    let mode = std::fs::metadata(&saved)
        .expect("file")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let asked = it.fake.world().asked.last().cloned().expect("asked");
    let (_, body) = asked.split_once("/tokens ").expect("body");
    let body: serde_json::Value = serde_json::from_str(body).expect("json");
    assert_eq!(
        body["policy"],
        json!({ "name_prefix": PREFIX, "label": LABEL })
    );
    let narrow = Service::new(&it.fake.address, NARROW.to_owned()).expect("service");
    // One that cannot make another is not saved instead.
    let other = it.directory.path().join("other");
    let refused = token::narrow(&narrow, &other).await.expect_err("narrow");
    assert!(refused.message.contains("nothing was saved"));
    assert!(!other.exists());
}

#[tokio::test]
async fn another_organization_is_noticed() {
    let it = setup();
    let service = Service::new(&it.fake.address, TOKEN.to_owned()).expect("service");
    let other = async || {
        let this = token::organization(&service).await.expect("told");
        token::other_organization(&it.fake.address, NARROW, this.as_deref()).await
    };
    assert_eq!(other().await.expect("told"), None);
    it.fake.world().organizations = [(TOKEN.to_owned(), "new-org")].into();
    assert_eq!(other().await.expect("told").as_deref(), Some("my-org"));
    it.fake.world().tokens.remove(NARROW);
    other().await.expect_err("revoked");
}

#[tokio::test]
async fn without_a_valid_token_the_user_is_told_to_sign_in() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "running");
    assert_eq!(it.sprites.describe().problem, None);
    assert!(!it.sprites.lacks_sign_in());
    it.fake.world().tokens.clear();
    let ended = it.sprites.get(&id).await.expect_err("revoked").message;
    let checked = it.sprites.check().await.expect("told");
    assert_eq!(checked.problems, [&*ended]);
    let left = it.sprites.sign_out().expect("signed out");
    for name in ["Bcode machines", "Bcode usage", "Bcode sign-in"] {
        assert!(left.contains(name), "{left}");
    }
    assert!(!it.directory.path().join("sprites-usage-token").exists());
    it.fake.world().asked.clear();
    let info = it.sprites.describe();
    let missing = it.sprites.list().await.expect_err("signed out").message;
    assert!(info.not_set_up && it.sprites.lacks_sign_in());
    for told in [ended, missing, info.problem.expect("told")] {
        assert!(told.contains("bcode machine login sprites"), "{told}");
    }
    assert_eq!(it.fake.world().asked, [""; 0]);
}

/// Run a command on a sprite, with this input.
async fn run(it: &Setup, id: &str, command: &str, input: &[u8]) -> Output {
    let reach = it.sprites.reach(id, false).await.expect("reached");
    let mut child = Command::new(reach.program)
        .args(reach.args)
        .arg(command)
        .env_remove("SPRITE_TOKEN")
        .env_remove("XDG_STATE_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("started");
    let mut stdin = child.stdin.take().expect("input");
    stdin.write_all(input).expect("written");
    drop(stdin);
    child.wait_with_output().expect("ended")
}

#[tokio::test]
async fn commands_keep_their_input_output_and_status() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "suspended");
    let bytes: Vec<u8> = (0..60_000_u32).map(|n| n.to_le_bytes()[0]).collect();
    let output = run(&it, &id, "cat; echo \"it's $HOME\" >&2; exit 7", &bytes).await;
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(output.stdout, bytes);
    let home = it.directory.path().join("sprite");
    let told = format!("it's {}\n", home.display());
    assert_eq!(String::from_utf8_lossy(&output.stderr), told);

    let log = std::fs::read_to_string(it.directory.path().join("log")).expect("log");
    assert!(log.starts_with("-T -F /dev/null -i key "), "{log}");
    let address = " -- bcode-web--default--my-org@sprites.dev exec sh -c ";
    assert!(log.contains(address), "{log}");
    let terminal = it.sprites.reach(&id, true).await.expect("reached");
    assert!(terminal.args.contains(&"-t".to_owned()));

    // Nothing is left of the sign-in for a command that was made before.
    it.sprites.sign_out().expect("signed out");
    std::fs::write(it.directory.path().join("log"), "").expect("log");
    let mut command = Command::new(terminal.program);
    let output = command.args(terminal.args).output().expect("ended");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("bcode machine login sprites"));
    let log = std::fs::read_to_string(it.directory.path().join("log")).expect("log");
    assert_eq!(log, "");
}

/// How many tokens for SSH were made.
fn bound(it: &Setup) -> usize {
    let changed = it.fake.world().changed();
    changed.iter().filter(|it| it.contains("ssh_key")).count()
}

#[tokio::test]
async fn a_certificate_carries_a_token_and_is_made_again_before_it_ends() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "suspended");
    let [one, two] = [it.sprites.reach(&id, false), it.sprites.reach(&id, false)];
    let (one, two) = tokio::join!(one, two);
    assert_eq!(one.expect("reached"), two.expect("reached"));
    assert_eq!(bound(&it), 1);
    // Preparing it wakes nothing.
    assert_eq!(it.fake.world().get("bcode-web").status, "suspended");
    let keys = it.directory.path().join("keys");
    let directory = std::fs::read_dir(&keys).expect("keys").next();
    let directory = directory.expect("one").expect("entry").path();
    assert_eq!(carried(&directory), BOUND);
    for file in ["key", "key-cert.pub"] {
        let file = std::fs::metadata(directory.join(file)).expect("file");
        assert_eq!(file.permissions().mode() & 0o777, 0o600);
    }

    let days = |days: u64| std::time::SystemTime::now() + Duration::from_hours(24 * days);
    replace(&directory, days(8));
    it.sprites.reach(&id, false).await.expect("reached");
    assert_eq!((bound(&it), &*carried(&directory)), (1, "old"));
    replace(&directory, days(6));
    it.sprites.reach(&id, false).await.expect("reached");
    assert_eq!((bound(&it), &*carried(&directory)), (2, BOUND));
    // A damaged key is replaced, with its certificate.
    std::fs::write(directory.join("key"), "no key").expect("written");
    it.sprites.reach(&id, false).await.expect("reached");
    assert_eq!((bound(&it), &*carried(&directory)), (3, BOUND));

    // Another sign-in has its own.
    std::fs::write(it.directory.path().join("token"), TOKEN).expect("token");
    it.fake.fail(
        "POST /v1/tokens",
        Fault::Say(403, None, json!({ "error": ":exec" })),
    );
    let refused = it.sprites.reach(&id, false).await.expect_err("refused");
    assert!(refused.message.contains("read, exec, fs and console"));
    assert!(refused.message.contains(":exec"), "{}", refused.message);
    it.sprites.reach(&id, false).await.expect("reached");
    assert_eq!(std::fs::read_dir(&keys).expect("keys").count(), 2);
}

#[tokio::test]
async fn a_new_machine_gets_what_packs_need() {
    let it = setup();
    let machine = it.sprites.create(&wanted("web")).await.expect("created");
    assert_eq!(machine.detail, None);
    let asked = it.fake.world().asked.last().cloned().expect("asked");
    assert!(asked.starts_with("POST /v1/sprites/bcode-web/exec"));
    // Without it, the machine is of use nevertheless.
    it.fake.world().lacks_tools = true;
    let machine = it.sprites.create(&wanted("other")).await.expect("created");
    assert_eq!(machine.state, MachineState::Running);
    assert!(machine.detail.expect("told").contains("zstd"));
}

#[tokio::test]
async fn the_token_is_nowhere_to_be_seen() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "running");
    let reach = it.sprites.reach(&id, false).await.expect("reached");
    let output = run(
        &it,
        &id,
        "env; cat /proc/self/environ 2>/dev/null; true",
        b"",
    )
    .await;
    let log = std::fs::read_to_string(it.directory.path().join("log")).expect("log");
    let info = it.sprites.describe();
    let used = it.sprites.usage(&id).await;
    it.fake.world().tokens.clear();
    // This service repeats the token in its answer.
    let refused = it.sprites.get(&id).await.expect_err("revoked");
    let repeated = json!({ "error": format!("{NARROW} is not good") });
    it.fake.fail("GET", Fault::Say(400, None, repeated));
    let echoed = it.sprites.get(&id).await.expect_err("refused");
    assert!(echoed.message.contains("[token]"), "{}", echoed.message);
    let seen = format!(
        "{reach:?} {} {} {log} {info:?} {used:?} {refused:?} {echoed:?} {:?} {:?} {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        it.sprites.check().await,
        cli::login(true),
        it.fake.world().asked,
    );
    // As all of them begin. A variable of the user's may well be called a marker.
    assert!(!seen.contains("fm2_MARKER"), "{seen}");
}

/// A `bcode` whose sessions are in the file `doing`, one on each line: identifier, what it does, title,
/// and "child" for one that another session began. Lines that begin with "issue:" are told as they are.
/// `catalog` is what it says about its list. With a file `released`, it is the published release, which
/// has no `session status`, and with a file `code` it only fails.
#[cfg(target_os = "linux")]
const BCODE: &str = r#"#!/bin/sh
cd "$HOME" || exit
[ ! -e code ] || exit "$(cat code)"
command=$2
shift 2
case $command in
list)
    grep -v '^issue:' doing | cut -f 1 | while read -r id; do
        printf '{"sessions":[{"parent_id":null,"id":"%s","name":"a \"b\""}],"catalog_status":"loaded"}\n' "$id"
    done
    printf '{"sessions":[],"catalog_status":%s,"next_cursor":null}\n' "$(cat catalog)"
    ;;
status)
    [ ! -e released ] || exit 2
    if [ $# = 0 ]; then
        grep -v 'child$' doing
    else
        for id in "$@"; do grep "^$id" doing; done
        grep '^issue:' doing
    fi
    exit 0
    ;;
activity)
    case $(grep "^$1" doing | cut -f 2) in
    working) states='"running"' ;;
    'waits for an answer') states='"permission_wait","running"' ;;
    unknown) states='"unknown"' ;;
    *) states='"idle"' ;;
    esac
    printf '%s\t[%s]\ncoverage="complete"\n' "$1" "$states"
    ;;
*) exit 2 ;;
esac
"#;

/// One session for `BCODE`.
#[cfg(target_os = "linux")]
fn session(number: u8, does: &str, whose: &str) -> String {
    format!("0191d3a4-0000-7000-8000-0000000000{number:02}\t{does}\tworking\t{whose}\n")
}

/// The programs that the watcher uses there: `bcode` as above, and `sprite-env`, which notes the
/// leases. The time is in the file `clock`.
#[cfg(target_os = "linux")]
fn with_programs(it: &Setup) -> impl Fn() -> String {
    let home = it.directory.path().join("sprite");
    let bin = home.join(".local/bin");
    std::fs::create_dir_all(&bin).expect("directory");
    // A login shell sets its own path.
    let profile = "PATH=\"$HOME/.local/bin:$PATH\"\nexport pause=0.05\n";
    std::fs::write(home.join(".profile"), profile).expect("profile");
    program(&bin.join("bcode"), BCODE);
    std::fs::write(home.join("doing"), "").expect("sessions");
    std::fs::write(home.join("catalog"), "\"loaded\"").expect("catalog");
    program(
        &bin.join("sprite-env"),
        "#!/bin/sh\necho \"$*\" >>\"$HOME/leases\"\n",
    );
    std::fs::write(home.join("clock"), "1000000000").expect("clock");
    program(&bin.join("date"), "#!/bin/sh\ncat \"$HOME/clock\"\n");
    move || std::fs::read_to_string(home.join("leases")).unwrap_or_default()
}

#[cfg(target_os = "linux")]
async fn until(what: impl Fn() -> bool) {
    for _ in 0..600 {
        if what() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("it did not happen");
}

/// Write a file that may be read at the same time.
#[cfg(target_os = "linux")]
fn put(path: &Path, text: &str) {
    let next = path.with_extension("next");
    std::fs::write(&next, text).expect("written");
    std::fs::rename(next, path).expect("renamed");
}

/// Long enough for several looks of the watcher.
#[cfg(target_os = "linux")]
async fn some_looks() {
    tokio::time::sleep(Duration::from_millis(600)).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_sprite_stays_awake_while_an_agent_works_and_not_longer() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "running");
    let leases = with_programs(&it);
    let home = it.directory.path().join("sprite");
    let does = |what: &str| {
        let text = session(1, "finished", "") + &session(2, what, "");
        put(&home.join("doing"), &text);
    };
    does("waits for an answer");
    // Each of them starts a watcher, and one stays.
    for _ in 0..3 {
        assert!(run(&it, &id, "true", b"").await.status.success());
    }
    some_looks().await;
    assert_eq!(leases(), "");

    does("working");
    until(|| leases() == "keep-awake --for 300s\n").await;
    put(&home.join("clock"), "1000000059");
    some_looks().await;
    assert_eq!(leases().lines().count(), 1);
    put(&home.join("clock"), "1000000060");
    until(|| leases().lines().count() == 2).await;
    assert!(leases().ends_with("keep-awake --for 300s\n"));
    does("finished");
    until(|| leases().ends_with("keep-awake --for 10s\n")).await;
    some_looks().await;
    assert_eq!(leases().lines().count(), 3);

    // One that hangs does not count for ever.
    let used = home.join(".local/state/bcode/used");
    let touched = Command::new("touch")
        .args(["-d", "13 hours ago"])
        .arg(&used)
        .status();
    assert!(touched.expect("touch").success());
    // One look must not see the old time and the new work.
    some_looks().await;
    does("working");
    some_looks().await;
    assert_eq!(leases().lines().count(), 3);
    // An end that was asked for counts instead.
    put(&home.join(".local/state/bcode/ends"), "1000100000\n");
    until(|| leases().lines().count() == 4).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn work_of_a_child_and_of_an_agent_in_the_published_release_counts() {
    for released in [false, true] {
        let it = setup();
        let id = it.fake.world().add("bcode-web", "running");
        let leases = with_programs(&it);
        let home = it.directory.path().join("sprite");
        let does = |parent: &str, child: &str| {
            let text = session(1, parent, "") + &session(2, child, "child");
            put(&home.join("doing"), &text);
        };
        if released {
            put(&home.join("released"), "");
        }
        does("waits for an answer", "finished");
        assert!(run(&it, &id, "true", b"").await.status.success());
        some_looks().await;
        assert_eq!(leases(), "", "{released}");
        does("finished", "working");
        until(|| leases() == "keep-awake --for 300s\n").await;
        does("finished", "finished");
        until(|| leases().ends_with("keep-awake --for 10s\n")).await;
        does("finished", "unknown");
        until(|| leases().lines().count() == 3).await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn when_nobody_can_tell_a_sprite_stays_awake_for_twelve_hours_at_most() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "running");
    let leases = with_programs(&it);
    let home = it.directory.path().join("sprite");
    let state = home.join(".local/state/bcode");
    let set = |file: &str, text: &str| put(&home.join(file), text);
    let ended = || leases().ends_with("keep-awake --for 10s\n");
    // Bcode calls the list damaged as long as there was no session at all.
    set("catalog", r#"{"degraded":"it requires maintenance"}"#);
    assert!(run(&it, &id, "true", b"").await.status.success());
    some_looks().await;
    assert_eq!(leases(), "");
    std::fs::create_dir_all(state.join("sessions/0191d3a4-0000-7000-8000-000000000003"))
        .expect("session");
    until(|| leases() == "keep-awake --for 300s\n").await;
    set("catalog", "\"loaded\"");
    until(ended).await;

    let idle = session(1, "idle", "");
    set("doing", &idle);
    let mut taken = 2;
    for (file, wrong, right) in [
        ("catalog", "\"loading\"", "\"loaded\""),
        ("doing", &*format!("{idle}issue: it is locked\n"), &*idle),
        ("code", "124", ""),
        ("code", "1", ""),
    ] {
        set(file, wrong);
        until(|| leases().lines().count() == taken + 1).await;
        assert!(!ended(), "{file} {wrong}");
        if right.is_empty() {
            std::fs::remove_file(home.join(file)).expect("removed");
        } else {
            set(file, right);
        }
        until(ended).await;
        taken += 2;
    }

    // That holds although the end that was asked for is later.
    put(&state.join("ends"), "1000100000\n");
    set("catalog", "\"loading\"");
    until(|| leases().lines().count() == taken + 1).await;
    let touched = Command::new("touch")
        .args(["-d", "13 hours ago"])
        .arg(state.join("used"))
        .status();
    assert!(touched.expect("touch").success());
    until(ended).await;
    some_looks().await;
    assert_eq!(leases().lines().count(), taken + 2);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn no_lease_reaches_past_the_end_which_can_be_moved() {
    let it = setup();
    let id = it.fake.world().add("bcode-web", "running");
    let leases = with_programs(&it);
    let home = it.directory.path().join("sprite");
    let ends = home.join(".local/state/bcode/ends");
    let clock = |now: u64| put(&home.join("clock"), &now.to_string());
    let last = |lease: &str| leases().ends_with(&format!("keep-awake --for {lease}\n"));
    put(&home.join("doing"), &session(1, "working", ""));
    std::fs::create_dir_all(ends.parent().expect("directory")).expect("directory");
    put(&ends, "1000000100");
    assert!(run(&it, &id, "true", b"").await.status.success());
    until(|| last("98s")).await;
    clock(1_000_000_070);
    some_looks().await;
    assert_eq!(leases().lines().count(), 1);
    // Later, shortly before the end and after it.
    put(&ends, "1000000200\n");
    until(|| last("128s")).await;
    clock(1_000_000_198);
    some_looks().await;
    clock(1_000_009_000);
    some_looks().await;
    assert_eq!(leases().lines().count(), 2);
    put(&ends, "1000020000\n");
    until(|| last("300s")).await;
    // Earlier: the lease that goes on for too long is replaced.
    put(&ends, "1000009102\n");
    until(|| last("100s")).await;
    put(&ends, "1000008000\n");
    until(|| last("10s")).await;
    // What cannot be read is no reason to go on.
    clock(1_000_010_000);
    for wrong in ["", "soon", "0", "99999999999", "-5", "10000200000x"] {
        put(&ends, wrong);
        some_looks().await;
        assert_eq!(leases().lines().count(), 5, "{wrong}");
    }
}

#[tokio::test]
async fn the_time_limit_is_written_on_the_machine() {
    let it = setup();
    let set = |command: &str, name: &str, seconds: u64| {
        let asked = it.fake.world().changed();
        let wanted = format!("POST /v1/sprites/{name}/exec ");
        let set = |line: &&String| {
            line.starts_with(&wanted)
                && line.contains(&format!("+ {seconds}"))
                && line.contains("ends")
        };
        assert_eq!(asked.iter().filter(set).count(), 1, "{command}: {asked:?}");
        it.fake.world().asked.clear();
    };
    let web = it.sprites.create(&wanted("web")).await.expect("created");
    set("create", "bcode-web", 7200);
    // A copy has the disk of its source, with another end on it.
    let twin = it.sprites.create(&copy("twin", &web.id)).await;
    twin.expect("copied");
    set("copy", "bcode-twin", 7200);
    let slept = it.sprites.stop(&web.id).await.expect("stopped");
    assert_eq!(slept.state, MachineState::Stopped);
    let extended = it.sprites.extend(&web.id, 300).await.expect("extended");
    assert_eq!(extended.state, MachineState::Running);
    set("extend", "bcode-web", 300);
    it.sprites.stop(&web.id).await.expect("stopped");
    it.sprites.start(&web.id, 400).await.expect("started");
    set("start", "bcode-web", 400);

    // A new one without its limit could cost more than was agreed to.
    let failed = json!("{\"type\":\"exec\",\"exit_status\":1}\n");
    it.fake.fail(
        "POST /v1/sprites/bcode-new/exec",
        Fault::Say(200, None, failed),
    );
    let refused = it.sprites.create(&wanted("new")).await.expect_err("failed");
    assert!(
        refused.message.contains("time limit"),
        "{}",
        refused.message
    );
    assert!(!it.fake.world().sprites.contains_key("bcode-new"));
}

#[test]
fn the_end_is_so_many_seconds_from_now() {
    let home = tempfile::tempdir().expect("directory");
    let now = || {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        now.expect("time").as_secs()
    };
    let begun = now();
    for seconds in [5, 7200] {
        let status = Command::new("sh")
            .args(["-c", &set_end(seconds)])
            .env("HOME", home.path())
            .env("XDG_STATE_HOME", "/nowhere")
            .status();
        assert!(status.expect("sh").success());
        let text = std::fs::read_to_string(home.path().join(".local/state/bcode/ends"));
        let end: u64 = text.expect("file").trim().parse().expect("number");
        assert!((begun + seconds..=now() + seconds).contains(&end));
    }
}
