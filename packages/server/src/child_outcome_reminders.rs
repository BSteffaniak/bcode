//! Children whose parent is still to be told how their turn ends.
//!
//! One small file per child under the session store root says that somebody waits to be told, so
//! that the next daemon does it when this one ends first. It is a reminder and never the truth: how
//! the turn ended is read from the child's history, and the parent from its creation. Losing one, or
//! failing to write it, loses at most the notice and never stops a turn.

use bcode_session_models::SessionId;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Directory of the reminders under the session store root.
const DIRECTORY: &str = "child-outcomes";
/// Version of the files that this build writes and reads.
const VERSION: u32 = 1;
/// Files examined at startup, at most.
const MAX_SCANNED: usize = 4_096;
/// Largest file that is read.
const MAX_BYTES: u64 = 8_192;

/// Who runs the turns of the child.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Harness,
}

/// A reminder as stored. The file is named by the child.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reminder {
    version: u32,
    pub child_id: SessionId,
    pub parent_id: SessionId,
    /// The plugin that delegated the child and words the notice.
    pub producer_plugin_id: String,
    pub kind: Kind,
    /// The submission that the agent got.
    pub turn: String,
    pub notify_parent: bool,
}

impl Reminder {
    pub const fn new(
        child_id: SessionId,
        parent_id: SessionId,
        producer_plugin_id: String,
        kind: Kind,
        turn: String,
    ) -> Self {
        Self {
            version: VERSION,
            child_id,
            parent_id,
            producer_plugin_id,
            kind,
            turn,
            notify_parent: true,
        }
    }
}

#[derive(Debug)]
struct Entry {
    reminder: Reminder,
    /// The child has the message, so that what its agent does belongs to it.
    begun: bool,
    /// The parent was told that the turn waits for an answer.
    waits: bool,
}

/// The reminders of this daemon.
#[derive(Debug, Default)]
pub struct Reminders {
    entries: Mutex<BTreeMap<SessionId, Entry>>,
}

impl Reminders {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<SessionId, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Remember `reminder` in place of an earlier one for the same child, which is returned. Until
    /// `begun` nothing that the child does counts for it.
    pub fn expect(&self, root: Option<&Path>, reminder: Reminder, begun: bool) -> Option<Reminder> {
        let mut entries = self.lock();
        if let Some(root) = root
            && let Err(error) = write(root, &reminder)
        {
            tracing::warn!(child = %reminder.child_id, %error, "a parent will not be told about its child if this daemon ends first");
        }
        let entry = Entry {
            reminder,
            begun,
            waits: false,
        };
        let earlier = entries.insert(entry.reminder.child_id, entry);
        drop(entries);
        earlier.map(|entry| entry.reminder)
    }

    /// The child got the message of `turn`.
    pub fn begun(&self, child: SessionId, turn: &str) {
        if let Some(entry) = self.lock().get_mut(&child)
            && entry.reminder.turn == turn
        {
            entry.begun = true;
        }
    }

    /// The reminder of `child`, once its turn has begun.
    pub fn get(&self, child: SessionId) -> Option<Reminder> {
        let entries = self.lock();
        let entry = entries.get(&child).filter(|entry| entry.begun)?;
        Some(entry.reminder.clone())
    }

    /// Whether the turn of `child` begins to wait for an answer that its parent was not told of.
    pub fn begins_to_wait(&self, child: SessionId) -> bool {
        self.lock()
            .get_mut(&child)
            .is_some_and(|entry| entry.begun && !std::mem::replace(&mut entry.waits, true))
    }

    /// Nothing is left to tell about `turn`.
    pub fn done(&self, root: Option<&Path>, child: SessionId, turn: &str) {
        let mut entries = self.lock();
        if entries
            .get(&child)
            .is_some_and(|entry| entry.reminder.turn != turn)
        {
            return;
        }
        entries.remove(&child);
        if let Some(root) = root
            && let Err(error) = std::fs::remove_file(path(root, child))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%child, %error, "a parent may be told twice about its child");
        }
        drop(entries);
    }

    /// Leave the reminder of `turn` to the next daemon.
    pub fn leave(&self, child: SessionId, turn: &str) {
        let mut entries = self.lock();
        if entries
            .get(&child)
            .is_some_and(|entry| entry.reminder.turn == turn)
        {
            entries.remove(&child);
        }
    }
}

fn path(root: &Path, child: SessionId) -> PathBuf {
    root.join(DIRECTORY).join(format!("{child}.json"))
}

fn write(root: &Path, reminder: &Reminder) -> std::io::Result<()> {
    let directory = root.join(DIRECTORY);
    bcode_confined_fs::create_private_dir_all(&directory)?;
    let bytes = serde_json::to_vec(reminder).map_err(std::io::Error::other)?;
    // Written beside and renamed, so that no reader sees a part of it.
    let temporary = directory.join(format!(".{}.tmp", reminder.child_id));
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path(root, reminder.child_id))
}

/// The stored reminder of `child`, if it is readable and of this version.
pub fn stored(root: &Path, child: SessionId) -> Option<Reminder> {
    let path = path(root, child);
    let found = std::fs::symlink_metadata(&path).ok()?;
    if !found.is_file() || found.len() > MAX_BYTES {
        return None;
    }
    serde_json::from_slice::<Reminder>(&std::fs::read(path).ok()?)
        .ok()
        .filter(|reminder| reminder.version == VERSION && reminder.child_id == child)
}

/// The children that have a reminder. What is no reminder of this version is left alone.
pub fn children(root: &Path) -> Vec<SessionId> {
    let Ok(files) = std::fs::read_dir(root.join(DIRECTORY)) else {
        return Vec::new();
    };
    files
        .take(MAX_SCANNED)
        .filter_map(|file| {
            let name = file.ok()?.file_name();
            name.to_str()?.strip_suffix(".json")?.parse().ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reminder(child: SessionId, turn: &str) -> Reminder {
        let parent = SessionId::new();
        Reminder::new(child, parent, "plugin".into(), Kind::Harness, turn.into())
    }

    #[test]
    fn a_reminder_outlives_the_daemon_until_it_is_done_and_damage_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let root = Some(root.path());
        let (child, damaged) = (SessionId::new(), SessionId::new());
        let reminders = Reminders::default();
        let first = reminder(child, "first");
        assert_eq!(reminders.expect(root, first.clone(), true), None);
        let second = reminder(child, "second");
        assert_eq!(reminders.expect(root, second.clone(), false), Some(first));
        assert_eq!(reminders.get(child), None, "the child may not have it yet");
        assert!(!reminders.begins_to_wait(child));
        reminders.begun(child, "second");
        assert_eq!(reminders.get(child), Some(second.clone()));
        assert!(reminders.begins_to_wait(child));
        assert!(!reminders.begins_to_wait(child));

        // An earlier turn that ends late does not take the later one with it.
        reminders.done(root, child, "first");
        let root = root.unwrap();
        assert_eq!(stored(root, child), Some(second.clone()));
        std::fs::write(path(root, damaged), "{").unwrap();
        assert_eq!(stored(root, damaged), None);
        assert_eq!(children(root).len(), 2);

        // A turn that this daemon cannot tell of stays for the next one.
        reminders.leave(child, "second");
        assert_eq!(reminders.get(child), None);
        assert_eq!(stored(root, child), Some(second));
        Reminders::default().done(Some(root), child, "second");
        assert_eq!(children(root), [damaged]);
    }

    #[test]
    fn a_reminder_that_cannot_be_stored_still_counts_for_this_daemon() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let reminders = Reminders::default();
        let child = SessionId::new();
        reminders.expect(Some(file.path()), reminder(child, "turn"), true);
        assert!(reminders.get(child).is_some());
        reminders.done(Some(file.path()), child, "turn");
        assert_eq!(reminders.get(child), None);
    }
}
