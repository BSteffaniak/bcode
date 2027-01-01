use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

fn shell(script: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("sh");
    command.args(["-c", script]);
    command
}

/// A loop for `sh` that goes on while this holds, but never much longer than its test: only while its
/// directory is there, and for about a minute when nobody could remove that.
fn while_tested(place: &Path, holds: &str) -> String {
    let place = place.display();
    format!(
        "n=0; while [ -d {place} ] && [ $n -lt 600 ] && {holds}; do n=$((n + 1)); sleep 0.1; done"
    )
}

/// What is told while it works.
fn steps() -> (Arc<Mutex<Vec<String>>>, Progress) {
    let steps = Arc::<Mutex<Vec<String>>>::default();
    let told = Arc::clone(&steps);
    let progress = move |step| told.lock().expect("steps").push(step);
    (steps, Arc::new(progress))
}

/// Wait until a file holds something, and return it.
async fn wait_for(path: &Path) -> String {
    for _ in 0..500 {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if text.ends_with('\n') {
            return text;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("nothing in {}", path.display());
}

fn is_there(process: &str) -> bool {
    let process = process.trim().parse().expect("a number");
    let process = rustix::process::Pid::from_raw(process).expect("a process");
    // One that has ended may still wait for whoever collects it.
    let state = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &process.as_raw_nonzero().to_string()])
        .output()
        .expect("ps");
    // Some leave the state empty.
    state.status.success() && !state.stdout.trim_ascii().starts_with(b"Z")
}

#[tokio::test]
async fn a_program_gets_its_input_and_tells_its_steps_and_result() {
    let works = Arc::<Works>::default();
    let work = works.begin("Trying".to_owned(), true);
    let (steps, progress) = steps();
    let (_cancel, never) = Cancel::channel();
    let script = "echo one >&2; cat; sleep 0.3; printf two >&2";
    let done = run(shell(script), "given", true, &work, &progress, never).await;
    assert_eq!(done, Ok("given".to_owned()));
    assert_eq!(*steps.lock().expect("steps"), ["one", "two"]);
    let (_cancel, never) = Cancel::channel();
    let script = "echo 'error: no room' >&2; exit 1";
    let done = run(shell(script), "", false, &work, &progress, never).await;
    assert_eq!(done, Err("no room".to_owned()));
}

/// Wait until a process is no longer running (accounting for asynchronous kernel teardown
/// after `SIGKILL`).
async fn wait_until_gone(process: &str) {
    for _ in 0..500 {
        if !is_there(process) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("process {} is still running", process.trim());
}

#[tokio::test]
async fn cancelling_ends_everything_that_a_program_started() {
    let place = tempfile::tempdir().expect("directory");
    // What it started ignores the first signal, and the program itself is gone after it.
    // Install the outer TERM trap before starting the inner process and wait on a backgrounded
    // sleep so SIGTERM runs the trap immediately rather than waiting for a foreground sleep
    // under load.
    let script = format!(
        "trap 'echo cleaned >{0}/cleaned; exit' TERM
         sh -c 'trap \"\" TERM; echo $$ >{0}/inner; {goes_on}' &
         echo ready >{0}/ready
         n=0; while [ -d {0} ] && [ $n -lt 600 ]; do n=$((n + 1)); sleep 0.1 & wait $!; done",
        place.path().display(),
        goes_on = while_tested(place.path(), ":")
    );
    let works = Arc::<Works>::default();
    let work = works.begin("Copying".to_owned(), true);
    let all = Arc::clone(&works);
    let (_, progress) = steps();
    let (cancel, told) = Cancel::channel();
    let (ran_tx, ran_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let running = tokio::spawn(async move {
        let result = run(shell(&script), "", false, &work, &progress, told).await;
        // Hold `work` after cancellation teardown so the test deterministically verifies
        // `work.ends()` re-acquired ownership (`leave()`) and keeps `settled()` pending
        // until `work` drops.
        let _ = ran_tx.send(());
        let _ = release_rx.await;
        drop(work);
        result
    });
    let inner = wait_for(&place.path().join("inner")).await;
    let _ = wait_for(&place.path().join("ready")).await;
    assert!(is_there(&inner));
    // Wait until `run` has handed the child off (`goes_on`) before cancelling, so `leave()`
    // below observes the cancellation re-acquiring ownership (`ends`) rather than the initial
    // startup state.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while all.all().under_way.values().any(|one| one.needs_us) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "work never handed off before cancellation"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    cancel.send(()).expect("it runs");
    ran_rx.await.expect("cancelled run finished");
    // Whoever closes the panel right then sees the held work and waits until it settles.
    assert_eq!(all.leave(), vec!["Copying".to_owned()]);
    let mut settled = Box::pin(all.settled());
    tokio::select! {
        biased;
        outcome = &mut settled => panic!("settled while cancelled work was still held: {outcome:?}"),
        () = tokio::task::yield_now() => {}
    }
    release_tx.send(()).expect("release held work");
    assert_eq!(settled.await, (Vec::new(), Vec::new()));
    assert_eq!(running.await.expect("ended"), Err(CANCELLED.to_owned()));
    assert_eq!(wait_for(&place.path().join("cleaned")).await, "cleaned\n");
    wait_until_gone(&inner).await;
}

#[tokio::test]
async fn what_takes_long_goes_on_without_the_panel() {
    let place = tempfile::tempdir().expect("directory");
    let end = place.path().join("end");
    let script = format!(
        "echo begun >&2; {}; cat >{1}/end; echo finished",
        while_tested(
            place.path(),
            &format!("[ ! -e {}/go ]", place.path().display())
        ),
        place.path().display()
    );
    let works = Arc::<Works>::default();
    let work = works.begin("Copying web".to_owned(), true);
    let (_, progress) = steps();
    let running = tokio::spawn(async move {
        let (_cancel, never) = Cancel::channel();
        run(shell(&script), "given\n", false, &work, &progress, never).await
    });
    works.leave();
    let (failures, on) = works.settled().await;
    assert_eq!(failures, Vec::<String>::new());
    let [(what, log)] = &on[..] else {
        panic!("one goes on: {on:?}");
    };
    assert_eq!(what, "Copying web");
    // As when the panel's process ends.
    running.abort();
    assert_eq!(wait_for(log).await, "begun\n");
    std::fs::write(place.path().join("go"), "").expect("written");
    assert_eq!(wait_for(&end).await, "given\n");
    for _ in 0..500 {
        if std::fs::read_to_string(log).is_ok_and(|text| text == "begun\nfinished\n") {
            return std::fs::remove_file(log).expect("removed");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("it did not tell that it finished");
}

#[tokio::test]
async fn whoever_closes_the_panel_waits_for_an_answer_and_hears_of_a_failure() {
    let works = Arc::<Works>::default();
    let work = works.begin("Answering web".to_owned(), true);
    let check = works.begin("Checking".to_owned(), false);
    assert_eq!(works.leave(), ["Answering web"]);
    let is_done = Arc::<AtomicBool>::default();
    let done = Arc::clone(&is_done);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        done.store(true, Ordering::Relaxed);
        work.failed("it is off");
        drop(work);
    });
    let (failures, on) = works.settled().await;
    assert!(is_done.load(Ordering::Relaxed) && on.is_empty());
    assert_eq!(failures, ["Answering web: it is off"]);
    drop(check);
}

#[test]
fn the_reason_of_a_failure_is_told() {
    let said = |lines: &[&str]| {
        reason(
            &lines
                .iter()
                .map(|line| (*line).to_owned())
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(
        said(&["web: starting", "error: no room", "try later"]),
        "no room. try later"
    );
    assert_eq!(
        said(&["error: plugin CLI command failed: web is off.", "Start it"]),
        "web is off. Start it"
    );
    assert_eq!(said(&["web: starting"]), "web: starting");
    assert_eq!(said(&[]), "it failed without a reason");
}
