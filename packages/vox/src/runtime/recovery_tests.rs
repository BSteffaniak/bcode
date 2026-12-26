//! Dictation goes on after cancels, failed loads and panics.
use super::fakes::{Stage, dictate, until_status};
use super::*;

fn failed(status: &Status) -> bool {
    matches!(status, Status::Failed { .. })
}

#[test]
fn a_start_after_a_cancel_during_loading_records_before_loading_ends() {
    let stage = Stage::default();
    stage.with(|script| script.hold_load = true);
    let handle = stage.spawn(Config::default());
    stage.until("it loads", |script| script.loading);
    assert_eq!(handle.action(Action::Cancel).unwrap(), Status::Idle);

    handle.action(Action::Toggle).unwrap();
    stage.until("it records", |script| script.recordings == 1);
    handle.action(Action::Toggle).unwrap();
    until_status(&handle, "the recording waits for the model", |status| {
        matches!(status, Status::Transcribing { operation: 1 })
    });
    stage.with(|script| script.hold_load = false);
    until_status(&handle, "it is recognized", |status| {
        *status == Status::Idle
    });
    assert_eq!(handle.take_final_text().unwrap().text, "text 1");
    assert_eq!(stage.with(|script| script.loads), 1);
}

#[test]
fn a_recording_cancelled_during_loading_is_never_recognized() {
    let stage = Stage::default();
    stage.with(|script| script.hold_load = true);
    let handle = stage.spawn(Config::default());
    handle.action(Action::Start).unwrap();
    stage.until("it records", |script| script.recordings == 1);
    handle.action(Action::Stop).unwrap();
    until_status(&handle, "the recording waits", |status| {
        matches!(status, Status::Transcribing { .. })
    });
    handle.action(Action::Cancel).unwrap();
    stage.with(|script| script.hold_load = false);
    assert_eq!(dictate(&stage, &handle), "text 1");
}

#[test]
fn a_start_records_while_a_cancelled_recognition_has_not_returned() {
    let stage = Stage::default();
    stage.with(|script| script.hold_recognition = true);
    let handle = stage.spawn(Config::default());
    handle.action(Action::Start).unwrap();
    handle.action(Action::Stop).unwrap();
    stage.until("it recognizes", |script| script.recognitions == 1);
    // Each of these waits for the engine in turn, but only the last is wanted.
    for recordings in 2..5 {
        handle.action(Action::Cancel).unwrap();
        handle.action(Action::Start).unwrap();
        stage.until("it records", |script| script.recordings == recordings);
        handle.action(Action::Stop).unwrap();
        until_status(&handle, "the recording waits", |status| {
            matches!(status, Status::Transcribing { .. })
        });
    }
    assert!(handle.take_final_text().is_none());
    stage.with(|script| script.hold_recognition = false);
    until_status(&handle, "the last one is done", |status| {
        *status == Status::Idle
    });
    let text = handle.take_final_text().unwrap();
    assert_eq!((text.operation, text.text.as_str()), (4, "text 2"));
}

#[test]
fn a_failed_load_tells_its_reason_and_the_next_start_loads_again() {
    let stage = Stage::default();
    stage.with(|script| {
        script
            .load_errors
            .push_back(Error::Invalid("the model file was not found".into()));
    });
    let handle = stage.spawn(Config::default());
    let status = until_status(&handle, "loading fails", failed);
    let reason = "dictation could not start: invalid input: the model file was not found";
    assert_eq!(
        status,
        Status::Failed {
            message: reason.into()
        }
    );
    stage.until("it is reported", |script| script.reports == [reason]);
    // Neither stop nor cancel is an attempt.
    handle.action(Action::Stop).unwrap();
    handle.action(Action::Cancel).unwrap();
    assert_eq!(stage.with(|script| script.loads), 1);

    assert_eq!(dictate(&stage, &handle), "text 1");
    assert_eq!(dictate(&stage, &handle), "text 2");
    assert_eq!(stage.with(|script| script.loads), 2);
}

#[test]
fn a_load_that_fails_while_recording_ends_the_recording_with_the_reason() {
    let stage = Stage::default();
    stage.with(|script| {
        script.hold_load = true;
        script
            .load_errors
            .push_back(Error::Backend("out of memory".into()));
    });
    let handle = stage.spawn(Config::default());
    handle.action(Action::Start).unwrap();
    stage.until("it records", |script| script.recordings == 1);
    stage.with(|script| script.hold_load = false);
    let status = until_status(&handle, "loading fails", failed);
    assert!(format!("{status:?}").contains("out of memory"));
    assert_eq!(dictate(&stage, &handle), "text 1");
}

#[test]
fn a_load_that_panics_can_be_repeated() {
    let stage = Stage::default();
    let script = stage.clone();
    let mut first = true;
    let handle = spawn_workers(
        move || {
            assert!(!std::mem::take(&mut first), "the first load panics");
            let engine = Engine {
                config: Config {
                    delivery: DeliveryMode::Host,
                    ..Config::default()
                },
                recognizer: Box::new(script.clone()),
                gate: Box::new(script.clone()),
                processor: Box::new(script.clone()),
                sink: Box::new(HostOnlySink),
            };
            let microphone = Microphone {
                audio: Box::new(script.clone()),
                seconds: 1,
            };
            Ok((microphone, Box::new(move || Ok(engine)) as LoadEngine))
        },
        |_| {},
        None,
    )
    .unwrap();
    until_status(&handle, "loading fails", failed);
    assert_eq!(dictate(&stage, &handle), "text 1");
}

#[test]
fn a_panic_in_recognition_costs_one_dictation() {
    let stage = Stage::default();
    stage.with(|script| script.panic = true);
    let handle = stage.spawn(Config::default());
    handle.action(Action::Start).unwrap();
    handle.action(Action::Stop).unwrap();
    until_status(&handle, "it fails", failed);
    assert_eq!(dictate(&stage, &handle), "text 2");
    assert_eq!(stage.with(|script| script.loads), 2);
}

#[test]
fn a_vocabulary_without_support_is_left_out_and_reported_once() {
    let mut config = Config {
        model_path: Some("/private/models/parakeet.gguf".into()),
        ..Config::default()
    };
    config.recognition.vocabulary = vec!["Vox".into()];

    let stage = Stage::default();
    let handle = stage.spawn(config.clone());
    dictate(&stage, &handle);
    assert_eq!(stage.with(|script| script.vocabulary.clone()), ["Vox"]);
    assert_eq!(stage.with(|script| script.reports.len()), 0);

    let stage = Stage::default();
    stage.with(|script| script.no_vocabulary = true);
    let handle = stage.spawn(config);
    dictate(&stage, &handle);
    // A panic makes it load again; the user already knows.
    stage.with(|script| script.panic = true);
    handle.action(Action::Start).unwrap();
    handle.action(Action::Stop).unwrap();
    until_status(&handle, "it fails", failed);
    dictate(&stage, &handle);
    assert_eq!(stage.with(|script| script.vocabulary.len()), 0);
    let reports = stage.with(|script| std::mem::take(&mut script.reports));
    let about: Vec<_> = reports
        .iter()
        .filter(|report| report.contains("`vocabulary`"))
        .collect();
    assert_eq!(about.len(), 1, "{reports:?}");
    assert!(about[0].contains("parakeet.gguf"));
    assert!(!about[0].contains("/private"));
}

#[test]
fn shutdown_ends_the_workers_after_a_failed_load() {
    let stage = Stage::default();
    stage.with(|script| script.load_errors.push_back(Error::Busy));
    let handle = stage.spawn(Config::default());
    until_status(&handle, "loading fails", failed);
    let shared = Arc::downgrade(&handle.controller.shared);
    handle.shutdown();
    assert!(handle.action(Action::Start).is_err());
    drop(handle);
    let deadline = Instant::now() + Duration::from_secs(10);
    while shared.strong_count() > 0 {
        assert!(Instant::now() < deadline, "a worker stays");
        thread::yield_now();
    }
}
