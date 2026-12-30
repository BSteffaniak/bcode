//! `machine-folders/v1`, and the folders that commands begin with: a command has its folder's state sent to a
//! working copy on its machine, and tells which files it changed there. Commands with the same working copy
//! run one after another.
use super::{
    Gives, There,
    owned::copy_of,
    pause,
    service::{Engine, Held, failed},
};
use crate::{
    cli::printable_lines,
    folder::{self, Also, Brought, Folder, Refused},
    placement::going::For,
    rest,
    setup::quote,
};
use bcode_machine_models::{
    folders::{
        self as api, BringRequest, ChangedFile, ChangedFiles, ChangesRequest, Conflict, Failure,
        FolderState, TakeRequest,
    },
    runs::{RunFolder, RunMachine, RunRequest, RunState},
};
use bmux_plugin_sdk::author::{self, Call};
use futures_util::FutureExt as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    path::{Component, Path},
    sync::{Arc, PoisonError},
    time::Duration,
};

/// How many files a list has at most.
const MOST: usize = 1000;
/// The most that is taken from a machine at once.
const MOST_BACK: u64 = 256 << 20;
/// The same for whoever wants large files.
const MOST_LARGE: u64 = 8 << 30;
/// How often a working copy is looked at that another server may have. Nothing tells of that.
const LOOKS: Duration = Duration::from_secs(10);
/// How often a machine is asked what a command changed.
const NOTE_TRIES: u32 = 6;
/// How much a machine says of itself.
const MOST_TOLD: u64 = 64 << 20;

/// What a command changed in its folder.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Changes {
    /// The state after it.
    after: String,
    files: ChangedFiles,
}

impl Changes {
    pub const fn count(&self) -> u64 {
        self.files.files.len() as u64 + self.files.more
    }
}

/// Why a command has no folder on its machine.
pub(super) enum Lacks {
    /// Trying again may help.
    Now(String),
    ForGood(String),
}

/// How much of a folder is sent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Sends {
    /// What the machine lacks, as far as is known.
    Difference,
    /// All of it, beside what the machine has.
    All,
    /// All of it, as what the machine has is broken.
    Anew,
}

/// Has something done that reads files or runs Git.
async fn apart<T: Send + 'static>(
    does: impl FnOnce() -> Result<T, Refused> + Send + 'static,
) -> Result<T, Refused> {
    // The records of a test belong to its thread.
    if cfg!(test) {
        return does();
    }
    let done = tokio::task::spawn_blocking(does).await;
    done.unwrap_or_else(|error| Err(error.to_string().into()))
}

/// What the machine is called in the store of a folder.
fn its_name(on: &RunMachine) -> String {
    let name = Sha256::digest(format!("{}\n{}", on.provider, on.id));
    name.iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .concat()
}

/// Whether a directory is within the folder.
pub(super) fn is_within(directory: &str) -> bool {
    let mut parts = Path::new(directory).components();
    parts.all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

/// The first of a list, and how many more there are.
fn first<T>(all: impl IntoIterator<Item = T>) -> (Vec<T>, u64) {
    let mut all = all.into_iter();
    let first: Vec<_> = all.by_ref().take(MOST).collect();
    (first, all.count() as u64)
}

fn told(brought: Brought) -> api::Brought {
    let (written, more) = first(brought.written);
    let conflicts = brought.conflicts.into_iter().map(|(path, other)| Conflict {
        path,
        other: other.map(|other| other.display().to_string()),
    });
    let (conflicts, more_conflicts) = first(conflicts);
    let failed = brought.failed.into_iter();
    let (failed, more_failed) = first(failed.map(|(path, reason)| Failure { path, reason }));
    api::Brought {
        written,
        more,
        conflicts,
        more_conflicts,
        failed,
        more_failed,
    }
}

impl api::v1::MachineFolders for crate::MachinesPlugin {
    async fn take(&self, _cx: &Call, request: TakeRequest) -> author::Result<FolderState> {
        self.runs().on(|_| take(request).boxed()).await
    }

    async fn changes(&self, _cx: &Call, request: ChangesRequest) -> author::Result<ChangedFiles> {
        let runs = self.runs();
        runs.on(|engine| async move { engine.changes(&request.run) }.boxed())
            .await
    }

    async fn bring(&self, _cx: &Call, request: BringRequest) -> author::Result<api::Brought> {
        let runs = self.runs();
        runs.on(|engine| async move { engine.bring(request).await }.boxed())
            .await
    }
}

pub(super) async fn take(request: TakeRequest) -> author::Result<FolderState> {
    if !Path::new(&request.folder).is_absolute() {
        return Err(failed(
            "invalid_request",
            "the folder's path is not absolute",
        ));
    }
    let folder = apart(move || {
        let folder = Folder::of(Path::new(&request.folder), None)?;
        Ok((folder, request))
    });
    let (folder, request) = folder
        .await
        .map_err(|why| failed("not_a_checkout", why.to_string()))?;
    let taken = apart(move || {
        let also = Also {
            paths: request.also,
            large: request.large,
        };
        let state = folder.take(&also)?;
        Ok(FolderState {
            state: folder.keep(&state)?,
            folder: folder.top().display().to_string(),
            held_back: state.held_back,
            committed: state.committed,
        })
    });
    taken.await.map_err(|why| {
        let code = match why {
            Refused::TooLarge(_) => "folder_too_large",
            Refused::Failed(_) => "folder_failed",
        };
        failed(code, why.to_string())
    })
}

impl Engine {
    /// Wait until no other command uses the working copy of this one, and have it.
    pub(super) async fn turn(
        &self,
        held: &Held,
        on: &RunMachine,
        folder: &RunFolder,
    ) -> Result<(), String> {
        let id = held.with(|now| now.kept.run.id.clone());
        let copy = copy_of(on, folder);
        let mut frees = self.frees.subscribe();
        let mut is_told = false;
        loop {
            frees.borrow_and_update();
            if let Some(has) = self.records.own_copy(&copy, &id)? {
                *held.copy.lock().unwrap_or_else(PoisonError::into_inner) = Some(has);
                break;
            }
            if !is_told {
                is_told = true;
                let why = format!("another command uses the folder on {}", on.name);
                held.with(|now| {
                    now.is_unreachable = false;
                    now.kept.run.detail = Some(why);
                });
                self.tell(held);
            }
            let _ = tokio::time::timeout(LOOKS, frees.changed()).await;
        }
        if is_told {
            held.with(|now| now.kept.run.detail = None);
            self.tell(held);
        }
        Ok(())
    }

    /// Let others have the working copy of a command.
    pub(super) fn leaves(&self, held: &Held) {
        let mut copy = held.copy.lock().unwrap_or_else(PoisonError::into_inner);
        let has = copy.take();
        drop(copy);
        // One that began under an earlier server has none.
        if has.is_some() || held.with(|now| now.kept.request.folder.is_some()) {
            drop(has);
            self.frees.send_modify(|count| *count += 1);
        }
    }

    /// Have the folder of a command as it was taken. Returns the directory there that the command runs in.
    pub(super) async fn send(
        &self,
        held: &Held,
        there: &There<'_>,
        on: &RunMachine,
        wanted: &RunFolder,
    ) -> Result<String, Lacks> {
        held.with(|now| now.kept.run.state = RunState::Preparing);
        self.save(held);
        let machine = its_name(on);
        let mut way = Sends::Difference;
        loop {
            let (name, copy) = (wanted.state.clone(), wanted.copy.clone());
            let on_it = machine.clone();
            let transfer = self.transfers.acquire().await;
            let packs = apart(move || {
                let (folder, state) = Folder::begin_with(&name, copy.as_deref())?;
                let known = folder.known(&on_it);
                let known = known.filter(|_| way == Sends::Difference);
                let put = folder.put(&state, known.as_deref(), way == Sends::Anew)?;
                Ok((folder.place, state.id, known.is_some(), put))
            });
            let packed = packs.await.map_err(|why| Lacks::ForGood(why.to_string()))?;
            let (place, state, is_part, put) = packed;
            let script = folder::script(&put.command);
            let gives = Gives {
                first: put.first,
                then: Some(put.pack),
            };
            let mut told = Vec::new();
            let talked = there.exchange(&script, gives, &mut told, MOST_TOLD).await;
            talked.map_err(Lacks::Now)?;
            drop(transfer);
            let told = String::from_utf8_lossy(&told);
            let says = |word: &str| told.lines().find_map(|line| line.strip_prefix(word));
            if let Some(at) = says("at ") {
                held.with(|now| now.kept.place = Some(place));
                let (name, copy) = (wanted.state.clone(), wanted.copy.clone());
                let notes = apart(move || {
                    let (folder, _) = Folder::begin_with(&name, copy.as_deref())?;
                    Ok(folder.note(&machine, Some(&state))?)
                });
                // Without that, all of it is sent the next time.
                let _ = notes.await;
                let below = wanted
                    .directory
                    .as_deref()
                    .filter(|below| !below.is_empty());
                return Ok(below.map_or_else(|| at.to_owned(), |below| format!("{at}/{below}")));
            }
            if let Some(why) = says("refused ") {
                let why = format!("{}: {why}", there.machine.name);
                return Err(Lacks::ForGood(printable_lines(&why)));
            }
            way = match way {
                Sends::Difference | Sends::All if says("broken").is_some() => Sends::Anew,
                // It does not have what it had, or not all of that.
                Sends::Difference if is_part => Sends::All,
                _ => {
                    let why = format!("{} did not take the folder", there.machine.name);
                    return Err(Lacks::Now(why));
                }
            };
        }
    }

    /// Have the machine tell what a command changed. Fails when that stays unknown.
    pub(super) async fn note(
        &self,
        held: &Held,
        there: &There<'_>,
        request: &RunRequest,
    ) -> Result<Option<Changes>, String> {
        let place = held.with(|now| now.kept.place.clone());
        let (Some(folder), Some(place)) = (&request.folder, place) else {
            return Ok(None);
        };
        if folder.ignore_changes {
            return Ok(None);
        }
        let state = folder.state.split('-').nth(1).unwrap_or_default();
        let words = [&*place, state, there.id].map(quote).join(" ");
        let script = folder::script(&format!("note_state {words}"));
        let mut failures = 0;
        loop {
            let why = match there.talk(&script, MOST_TOLD).await {
                Ok((true, told)) => {
                    let noted = folder::noted(&String::from_utf8_lossy(&told));
                    let noted = noted.ok_or("the machine did not tell in order")?;
                    let files = noted.changed.iter().map(|one| ChangedFile {
                        path: one.path.clone(),
                        change: one.kind(),
                    });
                    let (files, more) = first(files);
                    let (left, _) = first(noted.left);
                    return Ok(Some(Changes {
                        after: noted.state,
                        files: ChangedFiles { files, more, left },
                    }));
                }
                Ok((false, _)) => "git failed there".to_owned(),
                Err(why) => why,
            };
            failures += 1;
            if failures == NOTE_TRIES {
                return Err(why);
            }
            tokio::time::sleep(pause(failures)).await;
        }
    }

    pub(super) fn changes(self: &Arc<Self>, id: &str) -> author::Result<ChangedFiles> {
        let changes = self.changes_of(id)?.1;
        Ok(changes.files)
    }

    /// The command that changed something, and what.
    fn changes_of(self: &Arc<Self>, id: &str) -> author::Result<(Arc<Held>, Changes)> {
        let held = self.held(id)?;
        let (is_over, changes) = held.with(|now| (now.kept.is_over(), now.kept.changes.clone()));
        if !is_over {
            return Err(failed("run_not_over", "the command goes on"));
        }
        let unknown = "nobody looked for what the command changed, or could tell";
        let changes = changes.ok_or_else(|| failed("changes_unknown", unknown))?;
        Ok((held, changes))
    }

    pub(super) async fn bring(
        self: &Arc<Self>,
        request: BringRequest,
    ) -> author::Result<api::Brought> {
        let (held, changes) = self.changes_of(&request.run)?;
        let known = held.with(|now| {
            let kept = &now.kept;
            Some((
                kept.run.on.clone()?,
                kept.request.folder.clone()?,
                kept.place.clone()?,
            ))
        });
        let (on, folder, place) =
            known.ok_or_else(|| failed("changes_unknown", "it had no folder"))?;
        let state = folder
            .state
            .split('-')
            .nth(1)
            .unwrap_or_default()
            .to_owned();
        if changes.after == state {
            return Ok(told(Brought::default()));
        }
        let after = changes.after;
        let most = if request.large { MOST_LARGE } else { MOST_BACK };
        let words = [&*place, &*state, &*after].map(quote).join(" ");
        let script = folder::script(&format!("pack_state {words}"));
        let refused = |why: Refused| {
            let code = match why {
                Refused::TooLarge(_) => "changes_too_large",
                Refused::Failed(_) => "changes_refused",
            };
            failed(code, printable_lines(&why.to_string()))
        };
        let _transfer = self.transfers.acquire().await;
        let (name, copy) = (folder.state.clone(), folder.copy.clone());
        let empty = apart(move || {
            let (own, _) = Folder::begin_with(&name, copy.as_deref())?;
            Ok(own.spare()?)
        });
        let empty = empty
            .await
            .map_err(|why| failed("folder_failed", printable_lines(&why.to_string())))?;
        let pack = self.packed(&on, &request.run, &script, most, empty).await;
        let pack = pack.map_err(|why| failed("machine_failed", printable_lines(&why)))?;
        let is_all = request.paths.is_none();
        let brings = apart(move || {
            let (own, state) = Folder::begin_with(&folder.state, folder.copy.as_deref())?;
            let only = request.paths.map(|paths| paths.into_iter().collect());
            own.bring(&state.id, &after, pack, request.large, only.as_ref())
        });
        let brought = brings.await.map(told).map_err(refused)?;
        // The machine's version of a file that changed here too is beside it.
        if is_all && brought.failed.is_empty() {
            self.note_brought(&held);
        }
        Ok(brought)
    }

    /// Keep that nothing of what a command changed is only on its machine.
    fn note_brought(&self, held: &Held) {
        let kept = held.with(|now| {
            let is_new = !std::mem::replace(&mut now.kept.run.changes_brought, true);
            is_new.then(|| now.kept.clone())
        });
        let Some(kept) = kept else { return };
        // Its record is anybody's, and may be gone by now.
        if let Ok(Some(owned)) = self.records.own(&kept.run.id)
            && self.records.has(&kept.run.id)
            && let Err(error) = owned.write(&kept)
        {
            eprintln!("a command on a machine could not be recorded: {error}");
        }
    }

    /// Have what a script packs in a file, which is read from where the pack begins.
    async fn packed(
        &self,
        on: &RunMachine,
        id: &str,
        script: &str,
        most: u64,
        into: std::fs::File,
    ) -> Result<std::fs::File, String> {
        let providers = self.reaches.providers().await?;
        let provider = providers.wanted(&on.provider).await?;
        let machine = provider.look_up(&on.id).await?;
        let machine = machine.ok_or_else(|| format!("{} is gone", on.name))?;
        rest::start_if_stopping(provider, &machine).await?;
        let (_used, machine) = rest::keep_running(provider, &machine, For::Moment).await?;
        let there = There {
            provider,
            machine: &machine,
            id,
        };
        let mut into = tokio::fs::File::from_std(into);
        let done = there.exchange(script, Gives::default(), &mut into, most);
        let done = done.await?;
        let into = into.into_std().await;
        let found = apart(move || Ok(folder::pack_in(into)?)).await;
        let found = found.map_err(|why| why.to_string())?;
        found
            .filter(|_| done)
            .ok_or_else(|| format!("{} did not send what the command changed", on.name))
    }
}

#[cfg(all(test, unix))]
#[path = "folders_tests.rs"]
pub(super) mod tests;
