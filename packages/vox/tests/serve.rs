//! The `vox serve` process: how it ends, and how it starts after another one.
#![cfg(target_os = "linux")]

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};

const PATIENCE: Duration = Duration::from_secs(20);

/// A private runtime directory for services of one test.
///
/// All Vox runtimes of a user share one capture lock below `/run/user`, so only one test
/// at a time may run services.
struct Bench {
    runtime: tempfile::TempDir,
    _turn: File,
}

struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Bench {
    /// `None` where this user cannot run a Vox service at all.
    fn new() -> Option<Self> {
        let turn = File::create(concat!(env!("CARGO_TARGET_TMPDIR"), "/vox-serve.lock")).unwrap();
        rustix::fs::flock(&turn, rustix::fs::FlockOperation::LockExclusive).unwrap();
        let runtime = tempfile::tempdir().unwrap();
        std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let user = runtime.path().metadata().unwrap().uid();
        if user == 0 || !PathBuf::from(format!("/run/user/{user}")).is_dir() {
            eprintln!("skipped: a Vox service needs a non-root user with a runtime directory");
            return None;
        }
        Some(Self {
            runtime,
            _turn: turn,
        })
    }

    fn vox(&self, verb: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vox"));
        command
            .arg(verb)
            .env("XDG_RUNTIME_DIR", self.runtime.path())
            .env("XDG_CONFIG_HOME", self.runtime.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        command
    }

    fn output(&self, verb: &str) -> String {
        let output = self.vox(verb).stdout(Stdio::piped()).output().unwrap();
        assert!(output.status.success(), "vox {verb}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Write the configuration that every command reads by default.
    fn configure(&self, source: &str) {
        std::fs::create_dir_all(self.runtime.path().join("vox")).unwrap();
        std::fs::set_permissions(
            self.runtime.path().join("vox"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        std::fs::write(self.runtime.path().join("vox/config.toml"), source).unwrap();
    }

    fn socket(&self) -> PathBuf {
        self.runtime.path().join("vox/control-v1.sock")
    }

    fn answers(&self) -> bool {
        self.vox("status").output().unwrap().status.success()
    }

    fn start(&self) -> Service {
        Service(self.vox("serve").spawn().unwrap())
    }

    fn start_and_wait(&self) -> Service {
        let mut service = self.start();
        until("the service answers", || {
            assert_eq!(service.0.try_wait().unwrap(), None, "the service ended");
            self.answers().then_some(())
        });
        service
    }
}

fn until<T>(what: &str, mut attempt: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(value) = attempt() {
            return value;
        }
        assert!(Instant::now() < deadline, "waited too long until {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn end_with(service: &mut Service, signal: Signal) -> ExitStatus {
    kill_process(Pid::from_child(&service.0), signal).unwrap();
    until("the service ends", || service.0.try_wait().unwrap())
}

#[test]
fn signals_end_the_service_cleanly() {
    let Some(bench) = Bench::new() else { return };
    for signal in [Signal::TERM, Signal::INT] {
        let mut service = bench.start_and_wait();
        let status = end_with(&mut service, signal);
        assert!(status.success(), "{signal:?}: {status}");
        assert!(!bench.socket().exists(), "{signal:?} left the socket");
    }
}

#[test]
fn a_retry_without_a_text_tells_that_there_is_none() {
    let Some(bench) = Bench::new() else { return };
    let _service = bench.start_and_wait();
    let output = bench.vox("retry").output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let told = String::from_utf8(output.stderr).unwrap();
    assert!(told.contains("no text to retry"), "{told}");
}

#[test]
fn a_killed_service_starts_again() {
    let Some(bench) = Bench::new() else { return };
    let mut killed = bench.start_and_wait();
    end_with(&mut killed, Signal::KILL);
    assert!(bench.socket().exists(), "a killed service cannot clean up");
    assert!(!bench.answers());
    let mut service = bench.start_and_wait();
    assert!(end_with(&mut service, Signal::TERM).success());
}

#[test]
fn of_two_services_started_at_once_one_stays() {
    let Some(bench) = Bench::new() else { return };
    let mut killed = bench.start_and_wait();
    end_with(&mut killed, Signal::KILL);

    let mut services = [bench.start(), bench.start()];
    let (loser, status) = until("one service gives up", || {
        services
            .iter_mut()
            .enumerate()
            .find_map(|(index, service)| Some((index, service.0.try_wait().unwrap()?)))
    });
    assert!(!status.success());
    let winner = &mut services[1 - loser];
    until("the other service answers", || {
        bench.answers().then_some(())
    });
    assert_eq!(winner.0.try_wait().unwrap(), None);

    // A later start fails as well and leaves the running service alone.
    let inode = bench.socket().symlink_metadata().unwrap().ino();
    let mut late = bench.start();
    let status = until("the late service gives up", || late.0.try_wait().unwrap());
    assert!(!status.success());
    assert_eq!(bench.socket().symlink_metadata().unwrap().ino(), inode);
    assert!(bench.answers());
    assert!(end_with(winner, Signal::TERM).success());
}

#[test]
fn a_failed_start_tells_its_reason_and_tries_again_with_the_changed_configuration() {
    let Some(bench) = Bench::new() else { return };
    // No build can record from a device without a name.
    bench.configure("audio_device = ''\n");
    let mut service = bench.start_and_wait();
    let failed = |reason: &str| {
        until(reason, || {
            let status = bench.output("status");
            (status.starts_with("failed: ") && status.contains(reason)).then_some(())
        });
    };
    failed("audio device selection must not be empty");

    bench.output("cancel");
    assert_eq!(bench.output("status"), "idle\n");
    bench.configure("compute = 'gpu'\n");
    bench.output("start");
    failed("compute must be one of: cpu, cpu-accel, auto, vulkan, metal");

    assert!(end_with(&mut service, Signal::TERM).success());
    let mut errors = String::new();
    let mut stderr = service.0.stderr.take().unwrap();
    stderr.read_to_string(&mut errors).unwrap();
    let lines: Vec<_> = errors.lines().collect();
    assert_eq!(lines.len(), 2, "{errors}");
    assert!(lines[0].contains("audio device selection"), "{errors}");
    assert!(lines[1].contains("compute must be one of"), "{errors}");
}

#[test]
fn doctor_names_unknown_values_and_the_allowed_ones() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.toml");
    std::fs::write(&path, "compute = 'gpu'\ndelivery_backend = 'mir'\n").unwrap();
    let doctor = |path: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_vox"))
            .arg("--config")
            .arg(path)
            .arg("doctor")
            .output()
            .unwrap()
    };
    let output = doctor(&path);
    assert_eq!(output.status.code(), Some(2));
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("compute must be one of: cpu, cpu-accel, auto, vulkan, metal"));
    assert!(error.contains("delivery_backend must be one of: auto, wayland, x11"));

    std::fs::write(&path, "compute = 'gpu'\nbackend = 'cloud'\n").unwrap();
    let output = doctor(&path);
    assert!(output.status.success(), "{output:?}");
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(
        report.contains("Warning: compute must be one of: cpu, "),
        "{report}"
    );

    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/config.toml");
    let output = doctor(example.as_ref());
    assert!(output.status.success(), "{output:?}");
}
