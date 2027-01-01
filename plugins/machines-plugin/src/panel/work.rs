//! What the panel has under way, which goes on when it is closed.
//!
//! What may take minutes runs `bcode machine` as a program of its own. It reads and writes files
//! rather than pipes and has its own process group, so that neither the end of the panel nor
//! ctrl+c on its terminal ends it. Only cancelling does, with everything that it started.
use super::talk;
use crate::run::Printed;
use bcode_machines_ui::{Cancel, Progress};
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{File, OpenOptions},
    io::{Read as _, Seek as _, Write as _},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime},
};
use tokio::{process::Child, sync::Notify};

/// How much is shown of what an action tells about its result, in bytes.
const MOST_TOLD: usize = 4000;
/// Between two reads of what a program says.
const READ_EVERY: Duration = Duration::from_millis(100);
/// How long a program has to end by itself when it is cancelled.
#[cfg(unix)]
const PATIENCE: Duration = Duration::from_millis(500);
/// How long is kept what those said that went on without the panel.
const KEPT: Duration = Duration::from_hours(7 * 24);
/// The last lines that may hold the reason of a failure.
const LAST_LINES: usize = 12;

/// What cancelling ends with. The panel says the rest.
pub const CANCELLED: &str = "cancelled";

#[cfg(not(test))]
fn directory() -> PathBuf {
    bcode_config::default_state_dir().join("machines-panel")
}

/// Tests leave what is kept on this computer alone.
#[cfg(test)]
fn directory() -> PathBuf {
    crate::record::directory().with_file_name("machines-panel")
}

/// Everything that is under way.
#[derive(Default)]
pub struct Works {
    all: Mutex<All>,
    changed: Notify,
}

#[derive(Default)]
struct All {
    next: u64,
    under_way: BTreeMap<u64, One>,
    /// Nobody sees a result any more but whoever waits for it.
    left: bool,
    /// Why some failed since then.
    failures: Vec<String>,
}

struct One {
    what: String,
    /// Whether it ends with this process, and that would be a loss.
    needs_us: bool,
    /// Where a program tells what it does that goes on without this process.
    log: Option<PathBuf>,
}

/// One of them, until it has ended.
pub struct Work {
    works: Arc<Works>,
    number: u64,
}

impl Works {
    fn all(&self) -> std::sync::MutexGuard<'_, All> {
        self.all.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Note that something is under way, said for people. Whoever closes the panel waits for it as
    /// long as it `needs_us`.
    pub fn begin(self: &Arc<Self>, what: String, needs_us: bool) -> Work {
        let mut all = self.all();
        all.next += 1;
        let number = all.next;
        let one = One {
            what,
            needs_us,
            log: None,
        };
        all.under_way.insert(number, one);
        drop(all);
        Work {
            works: Arc::clone(self),
            number,
        }
    }

    /// Nobody looks any more. Returns what can only end while this process runs.
    pub fn leave(&self) -> Vec<String> {
        let mut all = self.all();
        all.left = true;
        let held = all.under_way.values().filter(|one| one.needs_us);
        let held = held.map(|one| one.what.clone()).collect();
        drop(all);
        held
    }

    /// Wait until nothing needs this process any more. Returns the failures, and what goes on
    /// without it, with where that tells how it goes.
    pub async fn settled(&self) -> (Vec<String>, Vec<(String, PathBuf)>) {
        loop {
            let changed = self.changed.notified();
            {
                let mut all = self.all();
                if !all.under_way.values().any(|one| one.needs_us) {
                    let on = all.under_way.values();
                    let on = on.filter_map(|one| Some((one.what.clone(), one.log.clone()?)));
                    let on = on.collect();
                    return (std::mem::take(&mut all.failures), on);
                }
            }
            changed.await;
        }
    }
}

impl Work {
    /// It goes on without this process, and tells there what it does.
    fn goes_on(&self, log: &Path) {
        if let Some(one) = self.works.all().under_way.get_mut(&self.number) {
            one.needs_us = false;
            one.log = Some(log.to_owned());
        }
        self.works.changed.notify_one();
    }

    /// It is being ended, for which this process is needed again.
    fn ends(&self) {
        if let Some(one) = self.works.all().under_way.get_mut(&self.number) {
            one.needs_us = true;
            one.log = None;
        }
        self.works.changed.notify_one();
    }

    /// Why it failed, for when nobody else is told.
    pub fn failed(&self, reason: &str) {
        let mut all = self.works.all();
        if all.left
            && let Some(one) = all.under_way.get(&self.number)
        {
            let failure = format!("{}: {reason}", one.what);
            all.failures.push(failure);
        }
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        self.works.all().under_way.remove(&self.number);
        self.works.changed.notify_one();
    }
}

/// The files of one program: what it says, and its result where the panel tells that.
struct Files {
    log: PathBuf,
    result: Option<PathBuf>,
}

impl Files {
    /// New ones, which only this user can read. The result is in the log unless it is `apart`.
    fn new(apart: bool) -> std::io::Result<(Self, File, File)> {
        let directory = directory();
        std::fs::create_dir_all(&directory)?;
        prune(&directory);
        let named = tempfile::Builder::new()
            .prefix("machine-")
            .suffix(".log")
            .tempfile_in(&directory)?;
        let (log, path) = named.keep().map_err(|error| error.error)?;
        let mut files = Self {
            log: path,
            result: None,
        };
        if !apart {
            let result = log.try_clone()?;
            return Ok((files, log, result));
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let path = files.log.with_extension("result");
        let result = options.open(&path)?;
        files.result = Some(path);
        Ok((files, log, result))
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        for file in std::iter::once(&self.log).chain(&self.result) {
            // One that stays is removed later.
            let _ = std::fs::remove_file(file);
        }
    }
}

/// Remove what was left by programs that the panel did not see the end of.
fn prune(directory: &Path) {
    let now = SystemTime::now();
    let files = std::fs::read_dir(directory).into_iter().flatten().flatten();
    for file in files {
        let changed = file.metadata().and_then(|about| about.modified());
        let age = changed.map(|changed| now.duration_since(changed).unwrap_or_default());
        if age.is_ok_and(|age| age > KEPT) {
            let _ = std::fs::remove_file(file.path());
        }
    }
}

/// Input that is there as a whole, whoever still runs when it is read.
fn input_file(input: &str) -> std::io::Result<File> {
    let mut file = tempfile::tempfile()?;
    file.write_all(input.as_bytes())?;
    file.rewind()?;
    Ok(file)
}

/// Run a program and tell what it says while it works. Returns what it printed as its result, when
/// that is to be kept `apart` from the rest. It goes on when this is dropped.
pub async fn run(
    mut command: tokio::process::Command,
    input: &str,
    apart: bool,
    work: &Work,
    progress: &Progress,
    cancel: Cancel,
) -> Result<String, String> {
    let failed = |error: std::io::Error| format!("could not run Bcode: {error}");
    let (files, log, result) = Files::new(apart).map_err(failed)?;
    let input = input_file(input).map_err(failed)?;
    let mut reader = File::open(&files.log).map_err(failed)?;
    command
        .stdin(Stdio::from(input))
        .stdout(Stdio::from(result))
        .stderr(Stdio::from(log));
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(failed)?;
    // What the program itself was given is closed here with it.
    drop(command);
    // Whoever drops this stops looking, and the files stay for the user.
    let files = std::mem::ManuallyDrop::new(files);
    work.goes_on(&files.log);

    let mut said = Said::default();
    let mut cancel = std::pin::pin!(cancel.told());
    let ended = loop {
        tokio::select! {
            ended = child.wait() => break ended.map_err(failed),
            () = &mut cancel => {
                work.ends();
                end(&mut child).await;
                break Err(CANCELLED.to_owned());
            }
            () = tokio::time::sleep(READ_EVERY) => said.read(&mut reader, progress),
        }
    };
    let files = std::mem::ManuallyDrop::into_inner(files);
    let status = ended?;
    said.read(&mut reader, progress);
    said.finish(progress);
    if !status.success() {
        return Err(reason(said.lines.make_contiguous()));
    }
    let mut printed = Printed::new(MOST_TOLD);
    if let Some(result) = &files.result
        && let Ok(result) = tokio::fs::File::open(result).await
    {
        printed.read(result).await;
    }
    let mut told = String::new();
    printed.add_to(&mut told);
    Ok(told)
}

/// End a program with everything that it started. It may clean up first.
async fn end(child: &mut Child) {
    #[cfg(unix)]
    if let Some(group) = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(rustix::process::Pid::from_raw)
    {
        use rustix::process::{Signal, kill_process_group};
        // Nobody waits for the program before the second signal, so that its number, which is that
        // of the group, cannot be another's by then.
        let _ = kill_process_group(group, Signal::TERM);
        tokio::time::sleep(PATIENCE).await;
        let _ = kill_process_group(group, Signal::KILL);
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}

/// What a program said so far.
#[derive(Default)]
struct Said {
    /// The line that is not whole yet.
    rest: Vec<u8>,
    lines: VecDeque<String>,
}

impl Said {
    /// Much at once is no reason to hold everything else up: the rest is read next time.
    fn read(&mut self, from: &mut File, progress: &Progress) {
        let mut part = Vec::new();
        // The next time finds what this one could not read.
        let _ = from.take(1 << 20).read_to_end(&mut part);
        for piece in part.split_inclusive(|byte| *byte == b'\n') {
            self.rest.extend_from_slice(piece);
            if piece.ends_with(b"\n") {
                self.finish(progress);
            }
        }
    }

    fn finish(&mut self, progress: &Progress) {
        let line = std::mem::take(&mut self.rest);
        let line = talk::brief(&String::from_utf8_lossy(&line), 400);
        if line.is_empty() {
            return;
        }
        progress(line.clone());
        self.lines.push_back(line);
        if self.lines.len() > LAST_LINES {
            self.lines.pop_front();
        }
    }
}

/// Why a command failed, from the last lines it printed.
fn reason(said: &[String]) -> String {
    let begins = said.iter().rposition(|line| line.starts_with("error: "));
    let lines = begins.map_or_else(
        || said.last_chunk::<1>().map_or(&[][..], |last| last),
        |at| &said[at..],
    );
    let mut reason = String::new();
    for line in lines {
        let line = line.strip_prefix("error: ").unwrap_or(line);
        // Bcode puts this before what any plugin's command says.
        let line = line
            .strip_prefix("plugin CLI command failed: ")
            .unwrap_or(line);
        if !reason.is_empty() {
            let ended = reason.ends_with(['.', ':', '!', '?', ',', ';']);
            reason.push_str(if ended { " " } else { ". " });
        }
        reason.push_str(line);
    }
    if reason.is_empty() {
        return "it failed without a reason".to_owned();
    }
    reason
}

#[cfg(all(test, unix))]
#[path = "work_tests.rs"]
mod tests;
