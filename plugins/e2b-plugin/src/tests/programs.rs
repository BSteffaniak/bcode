//! What runs on a machine, through the stand-in's programs.
use super::{Setup, setup, setup_as};
use crate::{
    envd::{Envd, Window},
    place::now,
    reach::{Here, Run, run},
    renew::{Look, Renewal},
    tests::fake::Fault,
};
use serde_json::json;
use std::{collections::BTreeMap, os::unix::fs::PermissionsExt as _, time::Duration};
use tokio::sync::{mpsc, oneshot, watch};

/// What a command did.
#[derive(Debug, Default)]
struct Done {
    status: u8,
    output: Vec<u8>,
    errors: Vec<u8>,
}

async fn on(it: &Setup, id: &str, command: &str, input: Vec<u8>) -> Result<Done, String> {
    let (sender, receiver) = mpsc::channel(4);
    tokio::spawn(async move {
        for piece in input.chunks(64 << 10) {
            if sender.send(piece.to_vec()).await.is_err() {
                return;
            }
        }
    });
    let mut done = Done::default();
    let asked = Run {
        command: Some(command),
        window: None,
        environment: BTreeMap::new(),
        input: receiver,
        here: mpsc::channel(1).1,
    };
    let connected = it.place.connect(id).await;
    let (envd, _, _) = connected.map_err(|failure| failure.message)?;
    done.status = run(&envd, asked, &mut done.output, &mut done.errors).await?;
    Ok(done)
}

/// One with a machine that runs.
fn running(id: &str) -> (Setup, String) {
    let it = setup(id);
    let id = it.fake.world().ours("running", "web");
    (it, id)
}

async fn connected(it: &Setup, id: &str) -> (Envd, Renewal) {
    let connected = it.place.connect(id).await;
    let (envd, _, renewal) = connected.unwrap_or_else(|failure| panic!("{failure:?}"));
    (envd, renewal.expect("one with an end"))
}

/// Bytes of all kinds.
fn bytes(length: usize) -> Vec<u8> {
    let mut last = 1_u32;
    let next = |_| {
        last = last.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        last.to_be_bytes()[0]
    };
    (0..length).map(next).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_has_its_status_and_both_its_outputs() {
    let (it, id) = running("minitap");
    let done = on(&it, &id, "echo out; echo err >&2; exit 3", Vec::new()).await;
    let done = done.expect("ran");
    assert_eq!(
        (done.status, &*done.output, &*done.errors),
        (3, &b"out\n"[..], &b"err\n"[..])
    );
    let done = on(&it, &id, "exit 0", Vec::new()).await.expect("ran");
    assert_eq!(done.status, 0);
    let done = on(&it, &id, "kill -TERM $$", Vec::new())
        .await
        .expect("ran");
    assert_eq!(done.status, 143);
    // Quotes and odd letters arrive as they are.
    let done = on(
        &it,
        &id,
        "printf '%s' \"it's \\\"ä\\\" $((1+1))\"",
        Vec::new(),
    )
    .await;
    assert_eq!(done.expect("ran").output, "it's \"ä\" 2".as_bytes());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_copy_goes_both_ways_in_parts() {
    let (it, id) = running("e2b");
    let file = bytes(5 << 20);
    // The command ends only at the end of its input.
    let there = on(&it, &id, "cat > copy && wc -c < copy", file.clone())
        .await
        .expect("copied");
    let length = String::from_utf8(there.output).expect("text");
    assert_eq!(length.trim(), file.len().to_string());
    let parts = it.fake.world().parts.clone();
    assert!(parts.len() > 4 && parts.iter().all(|part| *part < 2 << 20));
    let back = on(&it, &id, "cat copy", Vec::new())
        .await
        .expect("copied back");
    assert!(back.output == file, "another content");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_connection_is_no_failed_command() {
    let (it, id) = running("minitap");
    it.fake.fail("/Start", Fault::Cut(1000));
    let error = on(&it, &id, "head -c 100000 /dev/zero", Vec::new())
        .await
        .expect_err("lost");
    assert!(
        error.contains("connection to the machine was lost"),
        "{error}"
    );
    for fault in [
        Fault::LoseQuestion,
        Fault::Say(502, None, json!("gateway")),
        Fault::Say(
            503,
            None,
            json!({ "code": "unavailable", "message": "gone" }),
        ),
    ] {
        it.fake.fail("/Start", fault.clone());
        let error = on(&it, &id, "true", Vec::new()).await.expect_err("lost");
        assert!(
            error.contains("connection to the machine was lost"),
            "{fault:?}: {error}"
        );
    }
    let refusal = json!({ "code": "permission_denied", "message": "no" });
    it.fake.fail("/Start", Fault::Say(403, None, refusal));
    let error = on(&it, &id, "true", Vec::new()).await.expect_err("refused");
    assert!(error.contains("refused"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_part_of_the_input_is_never_taken_for_the_whole() {
    let (it, id) = running("minitap");
    for request in ["/SendInput", "/CloseStdin"] {
        for fault in [Fault::LoseQuestion, Fault::LoseAnswer] {
            it.fake.fail(request, fault);
            let copy = on(&it, &id, "cat > copy && touch whole", bytes(3 << 20)).await;
            // An answer that was lost to the very end comes together with the command's own.
            if let Err(error) = copy {
                assert!(error.contains("lost"), "{error}");
            } else {
                assert_eq!(request, "/CloseStdin");
            }
        }
    }
    let world = it.fake.world();
    let whole = world.home.join("whole").exists();
    if whole {
        assert_eq!(
            std::fs::read(world.home.join("copy")).expect("copy").len(),
            3 << 20
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_may_end_before_its_input() {
    let (it, id) = running("minitap");
    let done = on(&it, &id, "head -c 3; exit 4", bytes(3 << 20))
        .await
        .expect("ran");
    assert_eq!((done.status, done.output.len()), (4, 3));
}

#[tokio::test(flavor = "multi_thread")]
async fn it_ends_there_when_it_is_ended_here() {
    let (it, id) = running("minitap");
    let (_input, input) = mpsc::channel(1);
    let (ends, here) = mpsc::channel(1);
    let (envd, _) = connected(&it, &id).await;
    let home = it.fake.world().home.clone();
    tokio::spawn(async move {
        while !home.join("began").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        ends.send(Here::Ended(15)).await.expect("heard");
    });
    let asked = Run {
        command: Some("trap 'touch ended; exit' TERM; touch began; while :; do sleep 0.05; done"),
        window: None,
        environment: BTreeMap::new(),
        input,
        here,
    };
    let status = run(&envd, asked, &mut Vec::new(), &mut Vec::new()).await;
    assert_eq!(status, Ok(143));
    let ended = it.fake.world().home.join("ended");
    let seen = async {
        while !ended.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), seen)
        .await
        .expect("it ended there, too");
}

/// An output that nobody reads any more.
struct Closed;

impl std::io::Write for Closed {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn it_ends_there_when_nobody_reads_it() {
    let (it, id) = running("minitap");
    let (envd, _) = connected(&it, &id).await;
    let asked = Run {
        command: Some("yes"),
        window: None,
        environment: BTreeMap::new(),
        input: mpsc::channel(1).1,
        here: mpsc::channel(1).1,
    };
    let done = run(&envd, asked, &mut Closed, &mut Vec::new()).await;
    done.expect_err("nobody has it");
    let asked = it.fake.world().asked.clone();
    assert!(asked.iter().any(|line| line.ends_with("/SendSignal")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shell_in_a_terminal_is_killed() {
    let (it, id) = running("minitap");
    let (envd, _) = connected(&it, &id).await;
    let (_input, input) = mpsc::channel(1);
    let (ends, here) = mpsc::channel(1);
    let home = it.fake.world().home.clone();
    tokio::spawn(async move {
        while !home.join("began").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        ends.send(Here::Ended(1)).await.expect("heard");
    });
    let asked = Run {
        command: Some("trap '' TERM HUP; echo $$ >began; while :; do sleep 0.05; done"),
        window: Some(Window {
            columns: 80,
            rows: 24,
        }),
        environment: BTreeMap::new(),
        input,
        here,
    };
    let status = run(&envd, asked, &mut Vec::new(), &mut Vec::new()).await;
    assert_eq!(status, Ok(129));
    let number = std::fs::read_to_string(it.fake.world().home.join("began")).expect("number");
    let runs = || {
        let mut asked = std::process::Command::new("kill");
        asked
            .args(["-0", number.trim()])
            .stderr(std::process::Stdio::null());
        asked.status().expect("kill").success()
    };
    let ended = async {
        while runs() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), ended)
        .await
        .expect("it is gone");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shell_has_a_terminal_and_its_kind() {
    let (it, id) = running("minitap");
    let (keys, input) = mpsc::channel(1);
    keys.send(b"echo $TERM\nexit 5\n".to_vec())
        .await
        .expect("sent");
    let asked = Run {
        command: Some("exec sh"),
        window: Some(Window {
            columns: 100,
            rows: 30,
        }),
        environment: [("TERM".to_owned(), "xterm-odd".to_owned())].into(),
        input,
        here: mpsc::channel(1).1,
    };
    let (envd, _) = connected(&it, &id).await;
    let mut output = Vec::new();
    let status = run(&envd, asked, &mut output, &mut Vec::new()).await;
    assert_eq!((status, &*output), (Ok(5), &b"xterm-odd\n"[..]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_machine_is_not_woken() {
    let it = setup("e2b");
    let id = it.fake.world().ours("paused", "web");
    let error = on(&it, &id, "true", Vec::new()).await.expect_err("paused");
    assert!(error.contains("bcode machine start"), "{error}");
    assert_eq!(it.fake.world().changed(), [""; 0]);
}

/// A `bcode` on the machine whose only session does this.
fn doing(it: &Setup, what: &str) {
    let bin = it.directory.path().join("home/.local/bin");
    std::fs::create_dir_all(&bin).expect("directory");
    let id = "0191d3a4-0000-7000-8000-000000000001";
    let text = format!(
        "#!/bin/sh\ncase \"$2\" in\nlist) echo '{{\"id\":\"{id}\"}}' ;;\n\
         status) printf '%s\\t{what}\\n' \"$3\" ;;\nesac\n"
    );
    std::fs::write(bin.join("bcode"), text).expect("written");
    std::fs::set_permissions(bin.join("bcode"), std::fs::Permissions::from_mode(0o755))
        .expect("mode");
}

/// One whose end is near while an agent does this, with what looks after it.
async fn ending(hours: f64, what: &str) -> (Setup, String, Renewal) {
    let it = setup_as("minitap", |entry| entry.renew_hours = hours);
    let id = it.fake.world().ours("running", "web");
    set(&it, &id, now() + 600);
    doing(&it, what);
    let (_, renewal) = connected(&it, &id).await;
    (it, id, renewal)
}

fn set(it: &Setup, id: &str, ends: u64) {
    it.fake.world().machines.get_mut(id).expect("machine").ends = ends;
}

/// What was asked of the machine and its programs.
fn changes(it: &Setup) -> Vec<String> {
    let world = it.fake.world();
    world.changed().into_iter().map(str::to_owned).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_goes_on_while_an_agent_works() {
    let (it, id, renewal) = ending(1.0, "done").await;
    let end = || it.fake.world().machines[&id].ends;
    let ends = end();
    let look = renewal.look().await;
    assert!(matches!(look, Ok(Look::Idle { .. })), "{look:?}");
    assert_eq!(end(), ends);

    doing(&it, "working");
    let look = renewal.look().await;
    assert!(matches!(look, Ok(Look::Renewed { .. })), "{look:?}");
    assert!(end().abs_diff(ends + 3600) <= 2);
    let look = renewal.look().await;
    assert!(matches!(look, Ok(Look::Early { .. })), "{look:?}");
    // One hour more is all that the settings let it have. By now it is near that end.
    let state = it.directory.path().join("home/.local/state/bcode/renewed");
    let near = now() + 600;
    std::fs::write(state, format!("{} {near}\n", near - 3600)).expect("written");
    set(&it, &id, near);
    let look = renewal.look().await;
    assert!(matches!(look, Ok(Look::Ends { .. })), "{look:?}");
    assert_eq!(end(), near);
}

#[tokio::test(flavor = "multi_thread")]
async fn time_that_somebody_else_gave_is_kept() {
    // Before the look, and while the machine is asked what its agents do.
    let (it, id, renewal) = ending(12.0, "working").await;
    let far = now() + 5 * 3600;
    set(&it, &id, far);
    assert_eq!(renewal.look().await, Ok(Look::Early { ends: far }));
    assert_eq!(changes(&it), [""; 0]);

    set(&it, &id, now() + 600);
    it.fake.world().meanwhile = Some(|machine| machine.ends += 5 * 3600);
    let look = renewal.look().await;
    assert!(matches!(look, Ok(Look::Early { .. })), "{look:?}");
    assert!(it.fake.world().machines[&id].ends > now() + 5 * 3600);
    assert!(!changes(&it).iter().any(|line| line.contains("/timeout")));
}

#[tokio::test(flavor = "multi_thread")]
async fn looking_after_the_end_wakes_no_paused_machine() {
    let (it, id, renewal) = ending(12.0, "working").await;
    it.place.stop(&id).await.expect("paused");
    let before = changes(&it);
    assert_eq!(renewal.look().await, Ok(Look::Over));
    assert_eq!(changes(&it), before, "its programs were not asked");
    assert_eq!(it.fake.world().machines[&id].state, "paused");

    // It pauses in a moment, when a question could arrive too late.
    let (it, id, renewal) = ending(12.0, "working").await;
    let ends = now() + 30;
    set(&it, &id, ends);
    assert_eq!(renewal.look().await, Ok(Look::Last { ends }));
    assert_eq!(changes(&it), [""; 0]);

    // Somebody pauses it while it is asked.
    set(&it, &id, now() + 600);
    it.fake.world().meanwhile = Some(|machine| machine.state = "paused");
    let look = renewal.look().await;
    assert!(!matches!(look, Ok(Look::Renewed { .. })), "{look:?}");
    assert!(!changes(&it).iter().any(|line| line.contains("/timeout")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_look_that_failed_is_not_the_last() {
    let (it, id, mut renewal) = ending(12.0, "working").await;
    let ends = it.fake.world().machines[&id].ends;
    renewal.retry = Duration::from_millis(10);
    for _ in 0..3 {
        let refused = Fault::Say(500, None, json!({ "message": "not now" }));
        it.fake.fail("GET /sandboxes/", refused);
    }
    let earlier = Some("it ends soon".to_owned());
    let ((looked, first), (says, said)) = (oneshot::channel(), watch::channel(earlier.clone()));
    let kept = tokio::spawn(renewal.keep(looked, says));
    first.await.expect("looked");
    assert_eq!(*said.borrow(), earlier, "nothing else is known");
    let renewed = async {
        while it.fake.world().machines[&id].ends <= ends {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let renewed = tokio::time::timeout(Duration::from_secs(20), renewed).await;
    renewed.expect("it went on");
    assert!(!kept.is_finished());
    kept.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn looking_ends_with_the_machine() {
    for goes in ["paused", "deleted"] {
        let (it, id, renewal) = ending(12.0, "working").await;
        if goes == "paused" {
            it.place.stop(&id).await.expect("paused");
        } else {
            it.place.delete(&id).await.expect("deleted");
        }
        let ((looked, _first), (says, _said)) = (oneshot::channel(), watch::channel(None));
        let kept = tokio::time::timeout(Duration::from_secs(20), renewal.keep(looked, says));
        kept.await.expect(goes);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn it_says_that_an_agent_works_when_nothing_is_renewed() {
    let (it, id, renewal) = ending(0.0, "working").await;
    let ends = it.fake.world().machines[&id].ends;
    let Ok(Look::Ends { says: said, .. }) = renewal.look().await else {
        panic!("it said nothing");
    };
    for part in [
        "still works on web",
        "machine extend minitap/web",
        "`renew_hours`",
    ] {
        assert!(said.contains(part), "{said}");
    }
    assert_eq!(it.fake.world().machines[&id].ends, ends);
    doing(&it, "done");
    let look = renewal.look().await;
    assert!(matches!(look, Ok(Look::Idle { .. })), "{look:?}");
}
