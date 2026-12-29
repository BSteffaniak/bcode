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
    /// After `bmux` did not answer at all, nobody asks it again for so long.
    pub silence: Duration,
    /// When computers that did not answer, or were not asked, are asked again.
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
            ask_again: Duration::from_secs(20),
            said: Duration::from_mins(10),
        }
    }
}

#[derive(Default)]
struct State {
    /// The last list, and when it came.
    list: Option<(Instant, Result<Hosts, Silent>)>,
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

    /// The last list, while it serves again.
    fn recent(&self) -> Option<Result<Hosts, Silent>> {
        let answer = self.state().list.clone();
        let (at, list) = answer?;
        let lasts = match &list {
            Err(silent) if *silent == late() => self.times.silence,
            _ => self.times.list,
        };
        (at.elapsed() < lasts).then_some(list)
    }

    /// The computers as `bmux` has them at hand. While it is slow, those that it told last.
    pub fn hosts(self: &Arc<Self>, program: &Path) -> Result<Hosts, Silent> {
        if let Some(list) = self.recent() {
            return list;
        }
        let mut state = self.state();
        let since = state.listing.unwrap_or_else(|| {
            let (known, program) = (Arc::clone(self), program.to_owned());
            let changes = state.changes;
            std::thread::spawn(move || {
                let list = hosts(&program, false, known.times.patience);
                let mut state = known.state();
                if state.changes == changes {
                    state.list = Some((Instant::now(), list));
                    state.listing = None;
                }
                drop(state);
                known.news.notify_all();
            });
            Instant::now()
        });
        state.listing = Some(since);
        state = self.wait(state, since, |state| state.listing.is_some());
        let is_late = state.listing.is_some();
        let list = match &state.list {
            Some((_, Err(_))) | None if is_late => Err(late()),
            Some((_, list)) => list.clone(),
            None => Err(late()),
        };
        drop(state);
        list
    }

    /// The same, with what those said that `bmux` does not know to be there. They are asked again
    /// without anybody waiting for one that is off.
    pub fn checked(self: &Arc<Self>, program: &Path) -> Result<Vec<Host>, Silent> {
        let all = self.hosts(program)?.hosts;
        if all.iter().all(Host::is_online) {
            return Ok(all);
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
        Ok(hosts)
    }

    /// Ask all of them now, however long that takes.
    pub fn check(&self, program: &Path) -> Result<Hosts, Silent> {
        let all = hosts(program, true, self.times.patience)?;
        self.told(Some(&all));
        Ok(all)
    }

    fn told(&self, all: Option<&Hosts>) {
        let mut state = self.state();
        for host in all.into_iter().flat_map(|all| &all.hosts) {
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
        state.listing = None;
        state.changes += 1;
    }
}
