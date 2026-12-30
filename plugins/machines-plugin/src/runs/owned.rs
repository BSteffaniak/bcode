//! The records of commands on machines, and who may change them.
//!
//! Several servers may use the same records at once, such as those of two versions of Bcode. A command belongs
//! to the one that holds its lock. Only that one sees to it and writes its record, for which it needs [`Owned`].
//! What a server that ended left is free for the next one, which first has [`Kept::recover`] tell how it goes on.
//!
//! A working copy on a machine has a lock as well. The command that uses it holds that from before its folder is
//! sent until its changes are known. One that runs without a server keeps it all the same, by its record.
use super::folders::Changes;
use crate::{cli::now, record::Locked};
use bcode_machine_models::runs::{Run, RunFolder, RunMachine, RunRequest, RunState, RunStop};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::SystemTime,
};

/// The version of the records. One of another version is left alone.
const VERSION: u32 = 1;
/// Seconds that a command which is over stays known.
const REMEMBERED: u64 = 7 * 24 * 60 * 60;

/// How much of a command's input was taken.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Fed {
    Nothing,
    /// Some of it, or its end, which may not have arrived.
    Some,
    /// The command has all of it.
    All,
}

/// What is written of a command.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Kept {
    version: u32,
    /// Without what its environment has besides.
    pub request: RunRequest,
    pub run: Run,
    /// The machine may have begun it.
    pub may_run: bool,
    /// Its environment had more, which nobody has any more.
    pub had_environment: bool,
    pub fed: Fed,
    /// What its folder is called on the machine.
    pub place: Option<String>,
    pub changes: Option<Changes>,
    /// What this version does not know of it, which stays there.
    #[serde(skip)]
    unknown: Value,
}

pub(super) const fn is_over(state: RunState) -> bool {
    matches!(
        state,
        RunState::Ended | RunState::NotStarted | RunState::Lost
    )
}

pub(super) fn now_ms() -> u64 {
    bcode_session_models::current_unix_timestamp_ms()
}

/// What tells working copies apart: the machine, the folder, and the name of the copy.
pub(super) fn copy_of(on: &RunMachine, folder: &RunFolder) -> String {
    let store = folder.state.split('-').next().unwrap_or_default();
    let copy = folder.copy.as_deref().unwrap_or_default();
    let name = Sha256::digest(format!("{}\n{}\n{store}\n{copy}", on.provider, on.id));
    let name = name.iter().take(16).map(|byte| format!("{byte:02x}"));
    format!("copy-{}", name.collect::<String>())
}

impl Kept {
    pub fn new(request: RunRequest, on: Option<RunMachine>, had_environment: bool) -> Self {
        let run = Run {
            id: request.id.clone(),
            machine: request.machine.clone(),
            on,
            command: request.command.clone(),
            session: request.session.clone(),
            group: request.group.clone(),
            state: RunState::Waiting,
            detail: None,
            unreachable: false,
            stop: None,
            exit_code: None,
            asked_at_ms: now_ms(),
            began_at_ms: None,
            ended_at_ms: None,
            seen_at_ms: None,
            out_bytes: 0,
            err_bytes: 0,
            changed_files: None,
        };
        Self {
            version: VERSION,
            request,
            run,
            may_run: false,
            had_environment,
            fed: Fed::Nothing,
            place: None,
            changes: None,
            unknown: Value::Null,
        }
    }

    pub const fn is_over(&self) -> bool {
        is_over(self.run.state)
    }

    /// Whether somebody can still give its input from the beginning.
    pub const fn takes_input(&self) -> bool {
        self.request.input && matches!(self.fed, Fed::Nothing) && !self.is_over()
    }

    /// Have it go on without the server that had it. Returns whether that changes something.
    ///
    /// * One that is over stays so.
    /// * One that certainly did not begin does when it can, unless something that it needs is gone. One that is
    ///   not to begin unattended waits for somebody first, see [`Self::needs_somebody`].
    /// * One that may have begun is followed, and ended when it lacks a part of its input.
    pub fn recover(&mut self) -> bool {
        if self.is_over() {
            return false;
        }
        if !self.may_run && (self.had_environment || self.fed != Fed::Nothing) {
            self.run.state = RunState::NotStarted;
            self.run.ended_at_ms = Some(now_ms());
            let why = "Bcode restarted before it began, and does not keep its environment or input";
            self.run.detail = Some(why.to_owned());
            return true;
        }
        if self.may_run && self.fed == Fed::Some && self.run.stop.is_none() {
            self.run.stop = Some(RunStop::InputLost);
            let why = "Bcode restarted before all of its input was there";
            self.run.detail = Some(why.to_owned());
            return true;
        }
        // Whoever brought its folder there is gone.
        if self.run.state == RunState::Preparing && !self.may_run {
            self.run.state = RunState::Waiting;
            return true;
        }
        false
    }

    /// Whether it is only to begin once somebody follows it, when a server has it from another one. Whoever
    /// wanted it may have been gone for days.
    pub const fn needs_somebody(&self) -> bool {
        !self.request.unattended && !self.may_run && !self.is_over()
    }

    /// The working copy that it may be using.
    fn uses(&self) -> Option<String> {
        if !self.may_run || self.is_over() {
            return None;
        }
        Some(copy_of(
            self.run.on.as_ref()?,
            self.request.folder.as_ref()?,
        ))
    }

    fn read(text: &[u8]) -> Option<Self> {
        let all: Value = serde_json::from_slice(text).ok()?;
        if all.get("version")?.as_u64()? != u64::from(VERSION) {
            return None;
        }
        let mut kept: Self = serde_json::from_value(all.clone()).ok()?;
        kept.unknown = beyond(&all, &serde_json::to_value(&kept).ok()?);
        Some(kept)
    }

    fn text(&self) -> Result<String, serde_json::Error> {
        let mut all = serde_json::to_value(self)?;
        add(&mut all, &self.unknown);
        serde_json::to_string(&all)
    }
}

/// What `all` has under names that `known` lacks.
fn beyond(all: &Value, known: &Value) -> Value {
    let (Value::Object(all), Value::Object(known)) = (all, known) else {
        return Value::Null;
    };
    let more = all.iter().filter_map(|(name, value)| {
        let more = known
            .get(name)
            .map_or_else(|| value.clone(), |known| beyond(value, known));
        (!more.is_null()).then(|| (name.clone(), more))
    });
    let more: Map<_, _> = more.collect();
    if more.is_empty() {
        Value::Null
    } else {
        Value::Object(more)
    }
}

fn add(to: &mut Value, more: &Value) {
    let (Value::Object(to), Value::Object(more)) = (to, more) else {
        return;
    };
    for (name, more) in more {
        match to.get_mut(name) {
            Some(to) => add(to, more),
            None => drop(to.insert(name.clone(), more.clone())),
        }
    }
}

/// What the records tell of one command.
#[derive(Clone)]
pub(super) enum Seen {
    Known {
        run: Box<Run>,
        uses: Option<String>,
    },
    /// It is damaged, or of another version of Bcode. Nobody can tell anything about the command.
    Unreadable,
}

/// The records of all commands of this computer.
pub(super) struct Records {
    directory: PathBuf,
    /// What was read of each, and of which file that was.
    seen: Mutex<BTreeMap<String, (Stamp, Arc<Seen>)>>,
}

/// Tells whether a file is another one, or changed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Stamp {
    at: Option<SystemTime>,
    size: u64,
    file: (u64, u64),
}

impl Stamp {
    fn of(file: &fs::Metadata) -> Self {
        Self {
            at: file.modified().ok(),
            size: file.len(),
            file: which(file),
        }
    }
}

/// The right to change the record of one command.
pub(super) struct Owned {
    file: PathBuf,
    lock: PathBuf,
    _held: Locked,
}

impl Owned {
    pub fn write(&self, kept: &Kept) -> Result<(), String> {
        let text = kept.text().map_err(|error| error.to_string())?;
        crate::claude::write_private(&self.file, &text)
            .map_err(|error| format!("could not write {}: {error}", self.file.display()))
    }

    /// Forget the command.
    pub fn remove(self) -> Result<(), String> {
        match fs::remove_file(&self.file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!("could not remove {}: {error}", self.file.display()));
            }
            _ => {}
        }
        // Whoever waits for this lock notices that it is no file any more.
        let _ = fs::remove_file(&self.lock);
        Ok(())
    }
}

impl Records {
    pub const fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            seen: Mutex::new(BTreeMap::new()),
        }
    }

    fn file(&self, id: &str) -> PathBuf {
        self.directory.join(format!("{id}.json"))
    }

    /// The record of a command. None when there is none.
    ///
    /// # Errors
    /// When nobody can tell what is in it.
    pub fn read(&self, id: &str) -> Result<Option<Kept>, String> {
        let file = self.file(id);
        let failed = |why: &str| format!("{}: {why}", file.display());
        match fs::read(&file) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(failed(&error.to_string())),
            Ok(text) => Kept::read(&text)
                .map(Some)
                .ok_or_else(|| failed("it is damaged, or of another version of Bcode")),
        }
    }

    pub fn has(&self, id: &str) -> bool {
        self.file(id).exists()
    }

    /// Have a command, unless another process or another part of this one does.
    ///
    /// # Errors
    /// When nobody can tell.
    pub fn own(&self, id: &str) -> Result<Option<Owned>, String> {
        let lock = self.lock_file(id);
        Ok(self.lock(&lock)?.map(|held| Owned {
            file: self.file(id),
            lock,
            _held: held,
        }))
    }

    /// Whether no server has a command now, as far as anybody can tell.
    pub fn is_free(&self, id: &str) -> bool {
        matches!(self.own(id), Ok(Some(_)))
    }

    /// Have a working copy for the command `id`. None while another one has it.
    ///
    /// # Errors
    /// When nobody can tell.
    pub fn own_copy(&self, copy: &str, id: &str) -> Result<Option<Locked>, String> {
        let Some(held) = self.lock(&self.lock_file(copy))? else {
            return Ok(None);
        };
        // One that runs without a server has no lock.
        let is_used = self.all().iter().any(|(other, seen)| {
            matches!(&**seen, Seen::Known { uses: Some(uses), .. } if uses == copy) && other != id
        });
        Ok((!is_used).then_some(held))
    }

    fn lock_file(&self, name: &str) -> PathBuf {
        self.directory.join("locks").join(name)
    }

    fn lock(&self, path: &Path) -> Result<Option<Locked>, String> {
        let failed = |error: std::io::Error| format!("could not lock {}: {error}", path.display());
        fs::create_dir_all(self.directory.join("locks")).map_err(failed)?;
        loop {
            let file = fs::File::create(path).map_err(failed)?;
            match file.try_lock() {
                Ok(()) => {}
                Err(fs::TryLockError::WouldBlock) => return Ok(None),
                Err(fs::TryLockError::Error(error)) => return Err(failed(error)),
            }
            let (held, now) = (file.metadata().map_err(failed)?, fs::metadata(path).ok());
            // Whoever had it may have removed it meanwhile.
            if now.is_some_and(|now| which(&held) == which(&now)) {
                return Ok(Some(Locked::new(file)));
            }
        }
    }

    /// All commands, by identifier. Only what changed since the last time is read.
    pub fn all(&self) -> BTreeMap<String, Arc<Seen>> {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let mut before = std::mem::take(&mut *seen);
        for entry in fs::read_dir(&self.directory)
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            let id = path.file_stem().and_then(|name| name.to_str());
            let (Some(id), Ok(file)) = (id, entry.metadata()) else {
                continue;
            };
            if path.extension().is_none_or(|kind| kind != "json") {
                continue;
            }
            let stamp = Stamp::of(&file);
            let known = before.remove(id);
            let known = known.filter(|known| known.0 == stamp && stamp.at.is_some());
            let told = known.map(|known| known.1).or_else(|| match self.read(id) {
                Ok(None) => None,
                Ok(Some(kept)) => Some(Arc::new(Seen::Known {
                    uses: kept.uses(),
                    run: Box::new(kept.run),
                })),
                Err(_) => Some(Arc::new(Seen::Unreadable)),
            });
            if let Some(told) = told {
                seen.insert(id.to_owned(), (stamp, told));
            }
        }
        let all = seen
            .iter()
            .map(|(id, (_, told))| (id.clone(), Arc::clone(told)));
        let all = all.collect();
        drop(seen);
        all
    }

    /// Forget what was over long ago.
    pub fn clean(&self) {
        for (id, seen) in self.all() {
            if matches!(&*seen, Seen::Known { run, .. } if is_old(run))
                && let Ok(Some(owned)) = self.own(&id)
            {
                let _ = owned.remove();
            }
        }
    }
}

/// Which file this is, whatever it is called.
#[cfg(unix)]
fn which(file: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt as _;
    (file.dev(), file.ino())
}

/// There, nobody can remove a file that is open.
#[cfg(not(unix))]
const fn which(_: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

fn is_old(run: &Run) -> bool {
    let ended = run.ended_at_ms.unwrap_or(run.asked_at_ms) / 1000;
    is_over(run.state) && ended + REMEMBERED < now()
}

#[cfg(test)]
#[path = "owned_tests.rs"]
mod tests;
