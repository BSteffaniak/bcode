use super::*;

fn request() -> RunRequest {
    RunRequest {
        id: uuid::Uuid::new_v4().to_string(),
        machine: "web".to_owned(),
        machine_id: None,
        command: "true".to_owned(),
        folder: None,
        env: BTreeMap::new(),
        input: true,
        limit_seconds: None,
        wait_seconds: None,
        unattended: false,
        session: None,
        group: None,
        wait_ms: 0,
    }
}

fn kept(change: impl FnOnce(&mut Kept)) -> Kept {
    let mut kept = Kept::new(request(), None, false);
    change(&mut kept);
    kept
}

fn records() -> (tempfile::TempDir, Records) {
    let directory = tempfile::tempdir().expect("directory");
    let records = Records::new(directory.path().join("runs"));
    (directory, records)
}

#[test]
fn the_next_server_goes_on_where_that_is_safe() {
    let state = |may_run, change: fn(&mut Kept)| {
        let mut kept = kept(|kept| {
            kept.may_run = may_run;
            change(kept);
        });
        let changed = kept.recover();
        assert!(!kept.recover(), "it is told once");
        (changed, kept.run.state, kept.run.stop, kept.takes_input())
    };
    let waits = RunState::Waiting;
    // Nothing is lost as long as nothing was given.
    assert_eq!(state(false, |_| {}), (false, waits, None, true));
    assert_eq!(state(true, |_| {}), (false, waits, None, true));
    let prepares = |kept: &mut Kept| kept.run.state = RunState::Preparing;
    assert_eq!(state(false, prepares), (true, waits, None, true));
    let gone = (true, RunState::NotStarted, None, false);
    assert_eq!(state(false, |kept| kept.had_environment = true), gone);
    assert_eq!(state(false, |kept| kept.fed = Fed::Some), gone);
    // Only the machine knows whether the rest of the input came.
    let asked = (false, waits, None, false);
    assert_eq!(state(true, |kept| kept.fed = Fed::Some), asked);
    let whole = |kept: &mut Kept| {
        kept.fed = Fed::All;
    };
    assert_eq!(state(true, whole), (false, waits, None, false));
    let over = |kept: &mut Kept| {
        kept.fed = Fed::Some;
        kept.run.state = RunState::Ended;
    };
    assert_eq!(state(true, over), (false, RunState::Ended, None, false));
}

#[test]
fn one_server_at_a_time_has_a_command() {
    let (_directory, records) = records();
    let other = Records::new(records.directory.clone());
    let kept = kept(|_| {});
    let id = &kept.run.id;
    let owned = records.own(id).expect("told").expect("free");
    owned.write(&kept).expect("written");
    assert!(other.own(id).expect("told").is_none());
    // Everybody can read it.
    assert!(other.read(id).expect("readable").is_some());
    assert!(matches!(&*other.all()[id], Seen::Known { run, .. } if run.id == *id));
    drop(owned);
    let owned = other.own(id).expect("told").expect("free");
    owned.remove().expect("removed");
    assert!(!records.has(id) && records.all().is_empty());
    assert!(records.own(id).expect("told").is_some());
}

#[test]
fn a_working_copy_stays_with_a_command_that_runs_without_a_server() {
    let (_directory, records) = records();
    let on = RunMachine {
        provider: "boat".to_owned(),
        id: "1".to_owned(),
        name: "web".to_owned(),
    };
    let folder = RunFolder {
        state: "ab-cd".to_owned(),
        directory: None,
        copy: None,
        ignore_changes: false,
    };
    let copy = copy_of(&on, &folder);
    let mut runs = kept(|kept| {
        kept.run.on = Some(on.clone());
        kept.request.folder = Some(folder.clone());
    });
    let owned = records.own(&runs.run.id).expect("told").expect("free");
    let mut is_free = |change: fn(&mut Kept), id: &str| {
        change(&mut runs);
        owned.write(&runs).expect("written");
        records.own_copy(&copy, id).expect("told").is_some()
    };
    assert!(is_free(|_| {}, "other"), "it did not begin");
    assert!(!is_free(|kept| kept.may_run = true, "other"));
    let own = runs.run.id.clone();
    let held = records.own_copy(&copy, &own).expect("told");
    assert!(held.is_some());
    assert!(records.own_copy(&copy, &own).expect("told").is_none());
    drop(held);
    runs.run.state = RunState::Ended;
    owned.write(&runs).expect("written");
    assert!(records.own_copy(&copy, "other").expect("told").is_some());
    let elsewhere = RunFolder {
        copy: Some("two".to_owned()),
        ..folder
    };
    assert_ne!(copy_of(&on, &elsewhere), copy);
}

#[test]
fn what_this_version_does_not_know_stays_or_stops_it() {
    let (_directory, records) = records();
    let mut kept = kept(|kept| kept.run.detail = Some("waits".to_owned()));
    let id = kept.run.id.clone();
    let owned = records.own(&id).expect("told").expect("free");
    owned.write(&kept).expect("written");
    let change = |change: &dyn Fn(&mut Value)| {
        let text = fs::read(records.file(&id)).expect("record");
        let mut all = serde_json::from_slice(&text).expect("value");
        change(&mut all);
        fs::write(records.file(&id), all.to_string()).expect("written");
    };
    change(&|all| {
        all["new"] = 1.into();
        all["run"]["newer"] = "kept".into();
    });
    kept = records.read(&id).expect("readable").expect("there");
    // What is gone on purpose does not come back.
    kept.run.detail = None;
    owned.write(&kept).expect("written");
    let text = fs::read_to_string(records.file(&id)).expect("record");
    let all: Value = serde_json::from_str(&text).expect("value");
    assert_eq!(
        (&all["new"], &all["run"]["newer"]),
        (&1.into(), &"kept".into())
    );
    assert!(all["run"].get("detail").is_none_or(Value::is_null));

    change(&|all| all["version"] = 2.into());
    assert!(records.read(&id).is_err() && records.has(&id));
    assert!(matches!(&*records.all()[&id], Seen::Unreadable));
    records.clean();
    assert!(records.has(&id));
}

#[test]
fn what_was_over_long_ago_goes() {
    let (_directory, records) = records();
    let kept = kept(|kept| {
        kept.run.state = RunState::Ended;
        kept.run.ended_at_ms = Some(1);
    });
    let owned = records.own(&kept.run.id).expect("told").expect("free");
    owned.write(&kept).expect("written");
    records.clean();
    assert!(records.has(&kept.run.id), "somebody has it");
    drop(owned);
    records.clean();
    assert!(!records.has(&kept.run.id));
}
