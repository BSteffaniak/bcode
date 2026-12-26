//! A runtime with fake adapters whose loading and recognition a test holds, fails or limits.
use super::*;
use crate::contracts::{Capture, RecognitionOptions, Transcript};
use std::collections::VecDeque;

const PATIENCE: Duration = Duration::from_secs(10);

/// What the fakes do next, and what they saw.
#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent switches of a test"
)]
pub struct Script {
    /// Loading models waits while set.
    pub hold_load: bool,
    /// Errors of the next loads.
    pub load_errors: VecDeque<Error>,
    /// Recognition waits while set, and ignores cancellation.
    pub hold_recognition: bool,
    /// The next recognition panics.
    pub panic: bool,
    /// The recognizer lacks support for vocabulary.
    pub no_vocabulary: bool,
    pub loads: usize,
    pub loading: bool,
    pub recordings: usize,
    pub recognitions: usize,
    /// Vocabulary of the latest recognition.
    pub vocabulary: Vec<String>,
    /// What the runtime told the user.
    pub reports: Vec<String>,
}

#[derive(Clone, Default)]
pub struct Stage(Arc<(Mutex<Script>, Condvar)>);

impl Stage {
    pub fn with<T>(&self, change: impl FnOnce(&mut Script) -> T) -> T {
        let result = change(&mut self.0.0.lock().unwrap());
        self.0.1.notify_all();
        result
    }

    /// Wait until `ready`, for a bounded time.
    pub fn until(&self, what: &str, mut ready: impl FnMut(&mut Script) -> bool) {
        let (_script, waited) = self
            .0
            .1
            .wait_timeout_while(self.0.0.lock().unwrap(), PATIENCE, |script| !ready(script))
            .unwrap();
        assert!(!waited.timed_out(), "waited too long until {what}");
    }

    /// A runtime with host delivery that loads the fakes as a real one loads its adapters.
    pub fn spawn(&self, config: Config) -> Handle {
        self.spawn_owning(config, None)
    }

    pub(in crate::runtime) fn spawn_owning(
        &self,
        config: Config,
        ownership: Option<Ownership>,
    ) -> Handle {
        let config = Config {
            delivery: DeliveryMode::Host,
            ..config
        };
        let stage = self.clone();
        let reports = self.clone();
        spawn_workers(
            move || {
                let microphone = Microphone {
                    audio: Box::new(stage.clone()),
                    seconds: config.max_recording_seconds,
                };
                let (stage, config) = (stage.clone(), config.clone());
                let rest = move || {
                    let error = stage.with(|script| {
                        script.loads += 1;
                        script.loading = true;
                        script.load_errors.pop_front()
                    });
                    stage.until("loading is released", |script| !script.hold_load);
                    stage.with(|script| script.loading = false);
                    error.map_or(Ok(()), Err)?;
                    Ok(Engine {
                        config,
                        recognizer: Box::new(stage.clone()),
                        gate: Box::new(stage.clone()),
                        processor: Box::new(stage),
                        sink: Box::new(HostOnlySink),
                    })
                };
                Ok((microphone, Box::new(rest) as LoadEngine))
            },
            move |message| reports.with(|script| script.reports.push(message.into())),
            ownership,
        )
        .unwrap()
    }
}

/// Wait until the runtime's status is as wanted, and return it.
pub fn until_status(handle: &Handle, what: &str, wanted: impl Fn(&Status) -> bool) -> Status {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let status = handle.status();
        if wanted(&status) {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "waited too long until {what}: {status:?}"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

/// Start, record, stop and take the text.
pub fn dictate(stage: &Stage, handle: &Handle) -> String {
    let before = stage.with(|script| script.recordings);
    let started = handle.action(Action::Start).unwrap();
    assert!(matches!(started, Status::Recording { .. }), "{started:?}");
    stage.until("it records", |script| script.recordings > before);
    handle.action(Action::Stop).unwrap();
    until_status(handle, "the dictation ends", |status| {
        *status == Status::Idle
    });
    handle.take_final_text().unwrap().text
}

impl AudioSource for Stage {
    fn start(&mut self, _: u32) -> Result<Box<dyn Capture>> {
        self.with(|script| script.recordings += 1);
        Ok(Box::new(self.clone()))
    }
}

impl Capture for Stage {
    fn finish(self: Box<Self>) -> Result<Recording> {
        Ok(Recording {
            samples: vec![0.5; 32],
            sample_rate: 16_000,
        })
    }
}

impl Recognizer for Stage {
    fn recognize(
        &mut self,
        _: &Recording,
        options: &RecognitionOptions,
        _: &Cancellation,
    ) -> Result<Transcript> {
        let panics = self.with(|script| {
            script.recognitions += 1;
            script.vocabulary.clone_from(&options.vocabulary);
            std::mem::take(&mut script.panic)
        });
        assert!(!panics, "the fake recognizer panics");
        self.until("recognition is released", |script| !script.hold_recognition);
        let text = self.with(|script| format!("text {}", script.recognitions));
        Ok(Transcript { text })
    }

    fn supports_vocabulary(&self) -> bool {
        self.with(|script| !script.no_vocabulary)
    }
}

impl SpeechGate for Stage {
    fn has_speech(&mut self, _: &Recording) -> Result<bool> {
        Ok(true)
    }
}

impl TextProcessor for Stage {
    fn process(&self, text: &str) -> Result<String> {
        Ok(text.into())
    }
}
