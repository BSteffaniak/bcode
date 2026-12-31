//! What `bmux` said before, so that nobody waits for it, or for a computer that is off.
//!
//! Every command that means any machine asks this provider, also for people who have `bmux` for
//! something else. So an answer is waited for only briefly, and arrives for the next time otherwise.
use crate::{
    bmux::{Host, Hosts, Silent, hosts, late, listed},
    program::Program,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// How long each thing is waited for or remembered.
#[derive(Clone, Copy, Debug)]
pub struct Times {
    /// Nobody waits longer than this for news of what is known.
    pub wait: Duration,
    /// So long somebody waits when there never was a list, not even a kept one: without any, a
    /// computer that is there would seem not to be.
    pub first: Duration,
    /// `bmux` may take so long while nobody waits. It gives computers 8 seconds to answer, and its own
    /// plugins 5.
    pub patience: Duration,
    /// Until then a list serves again. One command asks for it several times.
    pub list: Duration,
    /// After `bmux` did not answer at all, nobody waits for it again for so long.
    pub silence: Duration,
    /// So long it may take to answer whoever named a computer.
    pub named: Duration,
    /// When computers that did not answer, or were not asked, are asked again, and a `bmux` that did
    /// not.
    pub ask_again: Duration,
    /// Until then it counts what a computer said.
    pub said: Duration,
    /// Until then one that answered is there, without being asked again.
    pub just_now: Duration,
}

impl Default for Times {
    fn default() -> Self {
        Self {
            wait: Duration::from_secs(1),
            first: Duration::from_secs(8),
            patience: Duration::from_secs(12),
            list: Duration::from_secs(1),
            silence: Duration::from_mins(1),
            named: Duration::from_secs(10),
            ask_again: Duration::from_secs(20),
            said: Duration::from_mins(10),
            just_now: Duration::from_secs(30),
        }
    }
}

#[derive(Default)]
struct State {
    /// Whom all of this is from.
    of: Option<Program>,
    /// The last answer, and when it came.
    list: Option<(Instant, Result<Hosts, Silent>)>,
    /// The last list that there was.
    told: Option<Hosts>,
    /// Since when it is asked for a new one.
    listing: Option<Instant>,
    /// Since when it asks computers how they are, and when it last had.
    asking: Option<Instant>,
    asked: Option<Instant>,
    /// Whether that told anything. One that is not known then is new.
    has_answered: bool,
    /// What each computer said last, by its identifier.
    said: BTreeMap<String, (Instant, Host)>,
    /// Changes with every change from here, so that an answer from before is not kept.
    changes: u64,
}

impl State {
    fn answered(&mut self, list: Result<Hosts, Silent>) {
        if let Ok(list) = &list {
            self.told = Some(list.clone());
        }
        self.list = Some((Instant::now(), list));
        self.listing = None;
    }

    /// What it told before it was slow, with that.
    fn before(&self) -> Result<Hosts, Silent> {
        let told = self.told.clone().ok_or_else(late)?;
        Ok(told.with_doubt("it does not answer in time, so these are the computers of before"))
    }

    /// What it answered last, and what it told before when that was nothing.
    fn answer(&self) -> Result<Hosts, Silent> {
        match &self.list {
            Some((_, Err(silent))) if *silent == late() => self.before(),
            Some((_, list)) => list.clone(),
            None => self.before(),
        }
    }

    fn hear(&mut self, host: &Host) {
        self.said.insert(host.id(), (Instant::now(), host.clone()));
    }
}

/// What is known of the computers.
#[derive(Default)]
pub struct Known {
    times: Times,
    state: Mutex<State>,
    news: Condvar,
    /// Where the last list is kept, to be shown until there is a new one.
    kept: Option<PathBuf>,
}

/// More than any list has.
const MAX_KEPT: u64 = 4 * 1024 * 1024;

/// The list that was kept, of which nobody knows any more who is there.
fn recall(file: &Path, of: &Program) -> Option<Hosts> {
    if std::fs::metadata(file).ok()?.len() > MAX_KEPT {
        return None;
    }
    let text = std::fs::read(file).ok()?;
    let (program, list) = serde_json::from_slice::<(Vec<String>, String)>(&text).ok()?;
    let mut hosts = (program == of.words()).then(|| listed(list.as_bytes()).ok())??;
    for host in &mut hosts.computers {
        host.forget_state();
    }
    Some(hosts)
}

/// Keep a list. That it cannot be kept only makes the next first look slower.
fn keep(file: &Path, of: &Program, list: &[u8]) -> std::io::Result<()> {
    let list = String::from_utf8_lossy(list);
    let text = serde_json::to_vec(&(of.words(), list))?;
    let directory = file.parent().ok_or(std::io::ErrorKind::NotFound)?;
    std::fs::create_dir_all(directory)?;
    // Only the user may read it, and nobody ever sees half of it.
    let mut new = tempfile::NamedTempFile::new_in(directory)?;
    std::io::Write::write_all(&mut new, &text)?;
    new.persist(file)?;
    Ok(())
}

impl Known {
    /// One that keeps the last list in this file.
    pub fn kept_in(file: PathBuf) -> Self {
        Self {
            kept: Some(file),
            ..Self::default()
        }
    }

    /// Ask `program` which computers it knows, and keep that.
    fn ask(&self, program: &Program, limit: Duration) -> Result<Hosts, Silent> {
        let (list, text) = hosts(program, false, limit)?;
        if let Some(file) = &self.kept {
            let _ = keep(file, program, &text);
        }
        Ok(list)
    }

    /// What is known is from this one. When the user chose another, nothing is.
    fn turn_to(&self, state: &mut State, program: &Program) {
        if state.of.as_ref() == Some(program) {
            return;
        }
        *state = State {
            of: Some(program.clone()),
            told: self.kept.as_deref().and_then(|file| recall(file, program)),
            changes: state.changes + 1,
            ..State::default()
        };
    }

    /// The same with other times than the usual ones.
    #[cfg(all(test, unix))]
    pub fn kept_with(file: PathBuf, times: Times) -> Self {
        Self {
            times,
            ..Self::kept_in(file)
        }
    }

    /// One with other times than the usual ones.
    #[cfg(all(test, unix))]
    pub fn with(times: Times) -> Self {
        Self {
            times,
            ..Self::default()
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait until this is no longer so, but not past the time that began at `since`.
    fn wait<'s>(
        &self,
        state: MutexGuard<'s, State>,
        since: Instant,
        is_so: impl Fn(&State) -> bool,
    ) -> MutexGuard<'s, State> {
        let limit = if state.told.is_none() && state.list.is_none() {
            self.times.first
        } else {
            self.times.wait
        };
        let left = limit.saturating_sub(since.elapsed());
        let waited = self
            .news
            .wait_timeout_while(state, left, |state| is_so(state));
        waited.unwrap_or_else(PoisonError::into_inner).0
    }

    /// The computers as `bmux` has them at hand. While it is slow, those that it told last, which is then
    /// one of the problems of the list. Nobody may be connected to one of these by its name: another
    /// computer may have that by now. [`Self::fresh`] is for that.
    pub fn hosts(self: &Arc<Self>, program: &Program) -> Result<Hosts, Silent> {
        let mut state = self.state();
        self.turn_to(&mut state, program);
        let age = state.list.as_ref().map(|(at, _)| at.elapsed());
        let was_late = matches!(&state.list, Some((_, Err(silent))) if *silent == late());
        if !was_late && age.is_some_and(|age| age < self.times.list) {
            return state.answer();
        }
        let is_silent = was_late && age.is_some_and(|age| age < self.times.silence);
        if is_silent && age.is_some_and(|age| age < self.times.ask_again) {
            return state.answer();
        }
        let since = state.listing.unwrap_or_else(|| {
            let (known, program) = (Arc::clone(self), program.clone());
            let changes = state.changes;
            std::thread::spawn(move || {
                let list = known.ask(&program, known.times.patience);
                let mut state = known.state();
                if state.changes == changes {
                    state.answered(list);
                }
                drop(state);
                known.news.notify_all();
            });
            Instant::now()
        });
        state.listing = Some(since);
        if is_silent {
            return state.answer();
        }
        state = self.wait(state, since, |state| state.listing.is_some());
        if state.listing.is_some() {
            state.before()
        } else {
            state.answer()
        }
    }

    /// The computers as `bmux` has them now, which is waited for: what it told before says nothing about
    /// whose a name is.
    pub fn fresh(&self, program: &Program) -> Result<Hosts, Silent> {
        let mut state = self.state();
        self.turn_to(&mut state, program);
        let changes = state.changes;
        drop(state);
        let list = self.ask(program, self.times.named)?;
        let mut state = self.state();
        if state.changes == changes {
            // Whatever was asked before this knows less.
            state.changes += 1;
            state.answered(Ok(list.clone()));
        }
        drop(state);
        self.news.notify_all();
        Ok(list)
    }

    /// The same, with what those said that `bmux` does not know to be there. They are asked again
    /// without anybody waiting for one that is off.
    pub fn checked(self: &Arc<Self>, program: &Program) -> Result<Hosts, Silent> {
        let list = self.hosts(program)?;
        let all = &list.computers;
        if all.iter().all(Host::is_online) {
            return Ok(list);
        }
        let mut state = self.state();
        let has_said = |state: &State, host: &Host| {
            let said = state.said.get(&host.id());
            said.is_some_and(|(at, _)| at.elapsed() < self.times.said)
        };
        let is_new = |state: &State| {
            let mut unsure = all.iter().filter(|host| !host.is_online());
            unsure.any(|host| !has_said(state, host))
        };
        let is_due = state
            .asked
            .is_none_or(|at| at.elapsed() >= self.times.ask_again);
        if state.asking.is_none() && (is_due || state.has_answered && is_new(&state)) {
            state.asking = Some(Instant::now());
            let (known, program) = (Arc::clone(self), program.clone());
            std::thread::spawn(move || {
                let asked = hosts(&program, true, known.times.patience);
                known.told(asked.as_ref().ok().map(|(all, _)| all));
            });
        }
        if let Some(since) = state.asking.filter(|_| is_new(&state)) {
            state = self.wait(state, since, |state| state.asking.is_some());
        }
        let hosts = all.iter().cloned().map(|host| {
            let said = state.said.get(&host.id());
            let said = said.filter(|_| !host.is_online() && has_said(&state, &host));
            match said {
                Some((_, said)) => host.with(said),
                None => host,
            }
        });
        let hosts = hosts.collect();
        drop(state);
        Ok(Hosts {
            computers: hosts,
            ..list
        })
    }

    /// Ask all of them now, however long that takes.
    pub fn check(&self, program: &Program) -> Result<Hosts, Silent> {
        let (all, _) = hosts(program, true, self.times.patience)?;
        self.told(Some(&all));
        Ok(all)
    }

    fn told(&self, all: Option<&Hosts>) {
        let mut state = self.state();
        for host in all.into_iter().flat_map(|all| &all.computers) {
            state.hear(host);
        }
        state.asking = None;
        state.asked = Some(Instant::now());
        state.has_answered = all.is_some();
        drop(state);
        self.news.notify_all();
    }

    /// One was asked alone.
    pub fn heard(&self, host: &Host) {
        self.state().hear(host);
    }

    /// What the computer said, if that was just now. One that was not there may be by now, and counts
    /// for nothing.
    pub fn answered_just_now(&self, id: &str) -> Option<Host> {
        let (at, said) = self.state().said.get(id).cloned()?;
        (said.is_online() && at.elapsed() < self.times.just_now).then_some(said)
    }

    /// Something was changed, so that what `bmux` told before is of no use.
    pub fn changed(&self) {
        let mut state = self.state();
        state.list = None;
        state.told = None;
        state.listing = None;
        state.changes += 1;
    }
}
