//! What `bmux` said before, so that nobody waits for it, or for a computer that is off.
//!
//! Every command that means any machine asks this provider, also for people who have `bmux` for
//! something else. So an answer is waited for only briefly, and arrives for the next time otherwise.
use crate::bmux::{Host, Hosts, Silent, hosts, late};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// How long each thing is waited for or remembered.
#[derive(Clone, Copy, Debug)]
pub struct Times {
    /// Nobody waits longer than this.
    pub wait: Duration,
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
}

impl Default for Times {
    fn default() -> Self {
        Self {
            wait: Duration::from_secs(1),
            patience: Duration::from_secs(12),
            list: Duration::from_secs(1),
            silence: Duration::from_mins(1),
            named: Duration::from_secs(10),
            ask_again: Duration::from_secs(20),
            said: Duration::from_mins(10),
        }
    }
}

#[derive(Default)]
struct State {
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
}

impl Known {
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
        let left = self.times.wait.saturating_sub(since.elapsed());
        let waited = self
            .news
            .wait_timeout_while(state, left, |state| is_so(state));
        waited.unwrap_or_else(PoisonError::into_inner).0
    }

    /// The computers as `bmux` has them at hand. While it is slow, those that it told last, which is then
    /// one of the problems of the list. Nobody may be connected to one of these by its name: another
    /// computer may have that by now. [`Self::fresh`] is for that.
    pub fn hosts(self: &Arc<Self>, program: &Path) -> Result<Hosts, Silent> {
        let mut state = self.state();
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
            let (known, program) = (Arc::clone(self), program.to_owned());
            let changes = state.changes;
            std::thread::spawn(move || {
                let list = hosts(&program, false, known.times.patience);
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
    pub fn fresh(&self, program: &Path) -> Result<Hosts, Silent> {
        let changes = self.state().changes;
        let list = hosts(program, false, self.times.named)?;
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
    pub fn checked(self: &Arc<Self>, program: &Path) -> Result<Hosts, Silent> {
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
            let (known, program) = (Arc::clone(self), program.to_owned());
            std::thread::spawn(move || {
                let asked = hosts(&program, true, known.times.patience);
                known.told(asked.as_ref().ok());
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
    pub fn check(&self, program: &Path) -> Result<Hosts, Silent> {
        let all = hosts(program, true, self.times.patience)?;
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

    /// Something was changed, so that what `bmux` told before is of no use.
    pub fn changed(&self) {
        let mut state = self.state();
        state.list = None;
        state.told = None;
        state.listing = None;
        state.changes += 1;
    }
}
