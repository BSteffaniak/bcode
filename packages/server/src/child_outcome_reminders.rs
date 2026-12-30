//! Children whose parent is still to be told how their turn ends.
//!
//! One small file per child under the session store root says that somebody waits to be told, so
//! that the next daemon does it when this one ends first. It is a reminder and never the truth: how
//! the turn ended is read from the child's history, and the parent from its creation. Losing one, or
//! failing to write it, loses at most the notice and never stops a turn.

use bcode_session_models::SessionId;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Directory of the reminders under the session store root.
const DIRECTORY: &str = "child-outcomes";
/// Version of the files that this build writes and reads.
const VERSION: u32 = 1;
/// Files read at once, at most.
const MAX_SCANNED: usize = 4_096;
/// Largest file that is read.
const MAX_BYTES: u64 = 8_192;
/// When a child is looked at again whose parent could not be told; it doubles up to
/// [`LAST_PAUSE`].
const FIRST_PAUSE: Duration = Duration::from_mins(1);
const LAST_PAUSE: Duration = Duration::from_mins(10);

/// A reminder as stored. The file is named by the child.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reminder {
    version: u32,
    pub child_id: SessionId,
    pub parent_id: SessionId,
    /// The plugin that delegated the child and words the notice.
    pub producer_plugin_id: String,
    /// The turn of Bcode's agent, or the submission that the agent of a harness got.
    pub turn: String,
    /// The message that tells a parent in a harness how the turn ended, once that is to be queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    batch: Option<String>,
}

/// What a parent in a harness is to be told of a child.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct News {
    pub key: String,
    pub text: String,
    pub label: String,
    /// Whether it tells the end of the child's turn, so that nothing follows it.
    pub ends: bool,
}

/// The [`News`] of a child, and the message that has them.
#[derive(Debug, Clone)]
pub struct Held {
    pub child: SessionId,
    pub producer: String,
    pub news: News,
    pub batch: Option<String>,
    /// Whether this daemon queued that message.
    pub queued: bool,
}

impl Reminder {
    pub const fn new(
        child_id: SessionId,
        parent_id: SessionId,
        producer_plugin_id: String,
        turn: String,
    ) -> Self {
        Self {
            version: VERSION,
            child_id,
            parent_id,
            producer_plugin_id,
            turn,
            batch: None,
        }
    }
}

#[derive(Debug)]
struct Entry {
    reminder: Reminder,
    /// The child has the message, so that what its agent does belongs to it.
    begun: bool,
    /// The requests of this turn that the parent was told of.
    asked: BTreeSet<String>,
    /// When to look at the child again, if no page of its agent comes before.
    again: Option<Instant>,
    /// The last pause before such a look.
    pause: Duration,
    /// For a parent in a harness: what it is to be told, and the message that has it.
    news: Option<News>,
    batch: Option<String>,
    queued: bool,
}

impl Entry {
    fn new(reminder: Reminder, begun: bool) -> Self {
        Self {
            batch: reminder.batch.clone(),
            news: None,
            queued: false,
            reminder,
            begun,
            asked: BTreeSet::new(),
            again: None,
            pause: Duration::ZERO,
        }
    }

    fn held(&self) -> Option<Held> {
        Some(Held {
            child: self.reminder.child_id,
            producer: self.reminder.producer_plugin_id.clone(),
            news: self.news.clone()?,
            batch: self.batch.clone(),
            queued: self.queued,
        })
    }

    /// Whether the end of the turn is on its way to the parent.
    fn ended(&self) -> bool {
        self.news.as_ref().is_some_and(|news| news.ends)
    }
}

/// The reminders of this daemon.
#[derive(Debug, Default)]
pub struct Reminders {
    entries: Mutex<BTreeMap<SessionId, Entry>>,
    recovered: AtomicBool,
    flushing: tokio::sync::Mutex<()>,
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
        let earlier = entries.insert(reminder.child_id, Entry::new(reminder, begun));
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
        (self.lock().get(&child))
            .filter(|entry| entry.begun)
            .map(|entry| entry.reminder.clone())
    }

    /// Which of the `requests` that the turn of `child` waits for its parent was not told of. They
    /// count as told from now on.
    pub fn asks(&self, child: SessionId, requests: &[String]) -> Vec<String> {
        (self.lock().get_mut(&child))
            .filter(|entry| entry.begun)
            .map_or_else(Vec::new, |entry| {
                let new = |id: &&String| entry.asked.insert((*id).clone());
                requests.iter().filter(new).cloned().collect()
            })
    }

    /// The parent could not be told of `requests` after all.
    pub fn not_asked(&self, child: SessionId, requests: &[String]) {
        if let Some(entry) = self.lock().get_mut(&child) {
            entry.asked.retain(|id| !requests.contains(id));
        }
    }

    /// Look after a stored `reminder`, unless this daemon has one for the same child.
    pub fn watch(&self, reminder: Reminder) -> bool {
        let mut entries = self.lock();
        let new = !entries.contains_key(&reminder.child_id);
        if new {
            entries.insert(reminder.child_id, Entry::new(reminder, true));
        }
        drop(entries);
        new
    }

    /// The children that this daemon has reminders of.
    pub fn known(&self) -> BTreeSet<SessionId> {
        self.lock().keys().copied().collect()
    }

    /// What this daemon found at its start is looked at.
    pub fn recovered(&self) {
        self.recovered.store(true, Ordering::Release);
    }

    pub fn are_recovered(&self) -> bool {
        self.recovered.load(Ordering::Acquire)
    }

    /// Hold `news` of `child` in place of earlier ones. `false` when it has no reminder.
    pub fn hold(&self, child: SessionId, news: News) -> bool {
        let mut entries = self.lock();
        let Some(entry) = entries.get_mut(&child).filter(|entry| entry.begun) else {
            return false;
        };
        if entry.reminder.batch.is_none() {
            // The message that has the earlier ones goes its way.
            entry.batch = None;
            entry.queued = false;
        }
        entry.news = Some(news);
        entry.pause = FIRST_PAUSE;
        entry.again = Some(Instant::now() + FIRST_PAUSE);
        drop(entries);
        true
    }

    /// Whether the parent of `child` is about to be told how its turn ended.
    pub fn has_ended(&self, child: SessionId) -> bool {
        self.lock().get(&child).is_some_and(Entry::ended)
    }

    /// Whoever holds this is the only one that gives parents what is held for them.
    pub async fn flushing(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.flushing.lock().await
    }

    fn of<T>(&self, parent: SessionId, wanted: impl Fn(&Entry) -> Option<T>) -> Vec<T> {
        self.lock()
            .values()
            .filter(|entry| entry.reminder.parent_id == parent)
            .filter_map(wanted)
            .collect()
    }

    /// Whether something is held for `parent`.
    pub fn has_news(&self, parent: SessionId) -> bool {
        !self.of(parent, Entry::held).is_empty()
    }

    /// What is held for `parent` and in no message yet.
    pub fn unsent(&self, parent: SessionId) -> Vec<Held> {
        self.of(parent, |entry| {
            entry.held().filter(|held| held.batch.is_none())
        })
    }

    /// The messages for `parent` and what each has, but not one of which something is missing: a
    /// daemon that takes over a message looks at its children one by one.
    pub fn batches(&self, parent: SessionId) -> BTreeMap<String, Vec<Held>> {
        let entries = self.of(parent, |entry| Some((entry.batch.clone()?, entry.held())));
        let mut batches = BTreeMap::new();
        for (key, held) in entries {
            let members = batches.entry(key).or_insert_with(|| Some(Vec::new()));
            match (held, &mut *members) {
                (Some(held), Some(members)) => members.push(held),
                _ => *members = None,
            }
        }
        batches
            .into_iter()
            .filter_map(|(key, members)| Some((key, members?)))
            .collect()
    }

    /// The message `key` is going to have the news of `members`.
    pub fn batch(&self, root: Option<&Path>, members: &[Held], key: &str) {
        let mut entries = self.lock();
        for one in members {
            let Some(entry) = entries.get_mut(&one.child) else {
                continue;
            };
            if entry.news.as_ref() != Some(&one.news) {
                continue;
            }
            entry.batch = Some(key.to_owned());
            if one.news.ends {
                entry.reminder.batch = Some(key.to_owned());
                if let Some(root) = root
                    && let Err(error) = write(root, &entry.reminder)
                {
                    tracing::warn!(child = %one.child, %error, "a parent may be told twice about its child if this daemon ends first");
                }
            }
        }
        drop(entries);
    }

    /// The message with the news of `one` is in the queue of the parent.
    pub fn queued(&self, one: &Held) {
        if let Some(entry) = self.lock().get_mut(&one.child)
            && entry.news.as_ref() == Some(&one.news)
        {
            entry.queued = true;
            entry.again = Some(Instant::now() + FIRST_PAUSE);
        }
    }

    /// The parent has the news of `one`, or needs them no more.
    pub fn told(&self, root: Option<&Path>, one: &Held) {
        let turn = {
            let mut entries = self.lock();
            let Some(entry) = entries.get_mut(&one.child) else {
                return;
            };
            if entry.news.as_ref() != Some(&one.news) {
                return;
            }
            entry.news = None;
            entry.batch = None;
            entry.queued = false;
            one.news.ends.then(|| entry.reminder.turn.clone())
        };
        if let Some(turn) = turn {
            self.done(root, one.child, &turn);
        }
    }

    /// The held news `key` of `child`.
    pub fn seen(&self, child: SessionId, key: &str) -> Option<Held> {
        let held = self.lock().get(&child)?.held()?;
        (held.news.key == key).then_some(held)
    }

    /// The children of `parent` whose end is not on its way to it.
    pub fn at_work(&self, parent: SessionId) -> Vec<SessionId> {
        self.of(parent, |entry| {
            (!entry.ended()).then_some(entry.reminder.child_id)
        })
    }

    /// Whether the parent of `child` was told of all these `requests`.
    pub fn knows(&self, child: SessionId, requests: &[String]) -> bool {
        (self.lock().get(&child)).is_some_and(|entry| {
            entry.news.is_none() && requests.iter().all(|id| entry.asked.contains(id))
        })
    }

    /// Another daemon looks after `child`.
    pub fn forget(&self, child: SessionId) {
        self.lock().remove(&child);
    }

    /// Look at `child` again later, each time after a longer pause if that `grows`.
    pub fn again(&self, child: SessionId, grows: bool) {
        if let Some(entry) = self.lock().get_mut(&child) {
            entry.pause = if grows {
                (entry.pause * 2).clamp(FIRST_PAUSE, LAST_PAUSE)
            } else {
                FIRST_PAUSE
            };
            entry.again = Some(Instant::now() + entry.pause);
        }
    }

    /// The children to look at again at `now`, each once.
    pub fn due(&self, now: Instant) -> Vec<SessionId> {
        self.lock()
            .iter_mut()
            .filter_map(|(child, entry)| entry.again.take_if(|at| *at <= now).map(|_| *child))
            .collect()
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

/// The stored reminders of other children than the `known`. What is no reminder of this version is
/// left alone.
pub fn others(root: &Path, known: &BTreeSet<SessionId>) -> Vec<Reminder> {
    let Ok(files) = std::fs::read_dir(root.join(DIRECTORY)) else {
        return Vec::new();
    };
    let child = |file: std::io::Result<std::fs::DirEntry>| {
        let name = file.ok()?.file_name();
        name.to_str()?.strip_suffix(".json")?.parse().ok()
    };
    files
        .filter_map(child)
        .filter(|child| !known.contains(child))
        .take(MAX_SCANNED)
        .filter_map(|child| stored(root, child))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reminder(child: SessionId, turn: &str) -> Reminder {
        let parent = SessionId::new();
        Reminder::new(child, parent, "plugin".into(), turn.into())
    }

    #[test]
    fn a_reminder_outlives_the_daemon_until_it_is_done_and_damage_is_left_alone() {
        let directory = tempfile::tempdir().unwrap();
        let (path_of_root, none) = (directory.path(), Vec::<String>::new());
        let root = Some(path_of_root);
        let (child, damaged) = (SessionId::new(), SessionId::new());
        let reminders = Reminders::default();
        let first = reminder(child, "first");
        assert_eq!(reminders.expect(root, first.clone(), true), None);
        let second = reminder(child, "second");
        assert_eq!(reminders.expect(root, second.clone(), false), Some(first));
        assert_eq!(reminders.get(child), None, "the child may not have it yet");
        let one = ["one".to_owned()];
        assert_eq!(reminders.asks(child, &one), none);
        reminders.begun(child, "second");
        assert_eq!(reminders.get(child), Some(second.clone()));
        assert_eq!(reminders.asks(child, &one), one);
        assert_eq!(reminders.asks(child, &one), none);
        let both = ["one".to_owned(), "two".to_owned()];
        assert_eq!(reminders.asks(child, &both), ["two"]);
        reminders.not_asked(child, &one);
        assert_eq!(reminders.asks(child, &both), ["one"]);

        // An earlier turn that ends late does not take the later one with it.
        reminders.done(root, child, "first");
        let root = path_of_root;
        assert_eq!(stored(root, child), Some(second.clone()));
        std::fs::write(path(root, damaged), "{").unwrap();
        assert_eq!(stored(root, damaged), None);
        assert_eq!(
            others(root, &BTreeSet::new()),
            std::slice::from_ref(&second)
        );
        assert_eq!(others(root, &reminders.known()), []);

        // What could not be told is looked at again, after pauses that grow up to a bound.
        let after = |pause| Instant::now() + pause;
        assert_eq!(reminders.due(after(LAST_PAUSE)), []);
        reminders.again(child, true);
        assert_eq!(reminders.due(Instant::now()), []);
        assert_eq!(reminders.due(after(FIRST_PAUSE)), [child]);
        assert_eq!(reminders.due(after(LAST_PAUSE)), [], "once each");
        for _ in 0..20 {
            reminders.again(child, true);
        }
        assert_eq!(reminders.due(after(FIRST_PAUSE)), []);
        assert_eq!(reminders.due(after(LAST_PAUSE)), [child]);
        assert_eq!(stored(root, child), Some(second));
        Reminders::default().done(Some(root), child, "second");
        assert_eq!(others(root, &BTreeSet::new()), []);
        assert!(path(root, damaged).exists());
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
