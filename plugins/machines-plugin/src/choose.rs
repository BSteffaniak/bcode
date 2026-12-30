//! Doing the same on several machines at once.
use crate::{
    cli::printable,
    find::{asked, find},
    providers::{Provider, Providers},
    record::Named,
    runs::is_like_id,
};
use bcode_machine_models::{Machine, MachineState};
use bcode_session_models::SessionId;
use clap::Args;
use futures_util::{
    StreamExt as _,
    future::{BoxFuture, join_all},
    stream,
};
use std::collections::BTreeSet;

/// On how many machines something is done at the same time. Each may take a connection and a process
/// here, and services count requests.
pub const AT_ONCE: usize = 16;
/// Looks at more machines may be under way at once than changes to them.
pub const LOOKS_AT_ONCE: usize = 3 * AT_ONCE;

/// The machines that the user means.
#[derive(Clone, Debug, Default, Args)]
pub struct Which {
    /// Machines, by name or by a pattern such as 'web*'.
    #[arg(required_unless_present = "all", value_name = "NAME")]
    pub names: Vec<String>,
    /// Every machine that this can be done with.
    #[arg(long, conflicts_with = "names")]
    pub all: bool,
    /// The sessions that are meant on machines, by the names of the machines as the user wrote them.
    #[arg(skip)]
    pub sessions: Vec<(String, String)>,
}

/// The fewest letters that may stand for a session, so that hardly any machine is called like that.
const FEWEST_LETTERS: usize = 8;

/// Whether a word may be the beginning of a session's identifier.
pub fn is_like_session(word: &str) -> bool {
    word.len() >= FEWEST_LETTERS && is_like_id(word)
}

/// A machine and the beginning of a session's identifier there, as in `web/1a2b3c4d`.
///
/// `boat/deadbeef` is a machine of that provider when there is one.
pub async fn with_session<'w>(
    providers: &Providers<'_>,
    word: &'w str,
) -> Option<(&'w str, &'w str)> {
    let (name, session) = word.rsplit_once('/')?;
    if !is_like_session(session) {
        return None;
    }
    let may_be_provider = !name.contains('/') && session.parse::<SessionId>().is_err();
    let is_machine = may_be_provider
        && {
            let named = Named::new(word);
            let all = providers.all().await;
            all.iter().any(|one| named.may_be_on(&one.info.provider_id))
        }
        && find(providers, word).await.is_ok();
    (!is_machine).then_some((name, session))
}

/// Whether this is a session whose identifier begins like that.
pub fn is_session(id: SessionId, letters: &str) -> bool {
    id.to_string().starts_with(&letters.to_ascii_lowercase())
}

/// The one session that these letters mean, of those on a machine.
///
/// # Errors
/// None or several begin like that.
pub fn the_session<T>(
    sessions: impl IntoIterator<Item = T>,
    id: impl Fn(&T) -> SessionId,
    letters: &str,
    machine: &str,
) -> Result<T, String> {
    let mut found = (sessions.into_iter()).filter(|session| is_session(id(session), letters));
    let first = found.next().ok_or_else(|| {
        format!("{machine} has no session {letters}; `bcode machine sessions {machine}` shows them")
    })?;
    if let Some(second) = found.next() {
        let (first, second) = (id(&first), id(&second));
        return Err(format!(
            "{letters} may be {first} or {second}; write more of its letters"
        ));
    }
    Ok(first)
}

impl Which {
    /// As [`Self::new`], where a word may name one session of a machine too, as in `web/1a2b3c4d`.
    ///
    /// # Errors
    /// A pattern cannot have a session.
    pub async fn with_sessions(
        providers: &Providers<'_>,
        words: &[String],
        all: bool,
    ) -> Result<Self, String> {
        let mut which = Self::new(words, all);
        for word in &mut which.names {
            let Some((name, session)) = with_session(providers, word).await else {
                continue;
            };
            if is_pattern(name) {
                return Err(format!("{word}: a session belongs to one machine"));
            }
            let (name, session) = (name.to_owned(), session.to_owned());
            which.sessions.push((name.clone(), session));
            *word = name;
        }
        Ok(which)
    }

    /// The sessions that are meant on this machine. All of them when there is none.
    pub fn sessions_on(&self, provider: &str, machine: &str) -> Vec<&str> {
        let on = (self.sessions.iter()).filter(|(name, _)| Named::new(name).is(provider, machine));
        on.map(|(_, session)| &**session).collect()
    }

    /// These words, each of which may hold several names with commas between them.
    pub fn new(words: &[String], all: bool) -> Self {
        Self {
            names: words
                .iter()
                .flat_map(|word| word.split(','))
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect(),
            all,
            sessions: Vec::new(),
        }
    }

    /// Whether they were found by a pattern rather than named one by one.
    pub fn is_open(&self) -> bool {
        self.all || self.names.iter().any(|name| is_pattern(name))
    }
}

pub fn is_pattern(name: &str) -> bool {
    name.contains(['*', '?'])
}

/// Whether a name fits a pattern: `*` is any text and `?` any letter.
pub fn fits(pattern: &str, name: &str) -> bool {
    let mut letters = pattern.chars();
    match letters.next() {
        None => name.is_empty(),
        Some('*') => {
            let rest = letters.as_str();
            name.char_indices()
                .map(|(at, _)| at)
                .chain([name.len()])
                .any(|at| fits(rest, &name[at..]))
        }
        Some(wanted) => {
            let mut name = name.chars();
            name.next()
                .is_some_and(|letter| wanted == '?' || wanted == letter)
                && fits(letters.as_str(), name.as_str())
        }
    }
}

/// The machines that were found.
pub struct Chosen<'b, 'a> {
    pub machines: Vec<One<'b, 'a>>,
    /// Why a machine that the user named by its whole name is not among them.
    pub missing: Vec<String>,
    /// Why some that the user means may not be among them.
    pub problems: Vec<String>,
}

/// One of them.
#[derive(Clone)]
pub struct One<'b, 'a> {
    pub provider: &'b Provider<'a>,
    pub machine: Machine,
    /// The user wrote its whole name.
    pub named: bool,
}

impl One<'_, '_> {
    /// What tells it from every other one.
    pub fn key(&self) -> (String, String) {
        (
            self.provider.info.provider_id.clone(),
            self.machine.id.clone(),
        )
    }
}

/// Find the machines that the user means, each once. Without a name and without `all`, there are
/// none.
pub async fn choose<'b, 'a>(providers: &'b Providers<'a>, which: &Which) -> Chosen<'b, 'a> {
    let mut chosen = Chosen {
        machines: Vec::new(),
        missing: Vec::new(),
        problems: Vec::new(),
    };
    let exact = which.names.iter().filter(|name| !is_pattern(name));
    for found in join_all(exact.map(|name| find(providers, name))).await {
        match found {
            Ok((provider, machine)) => chosen.machines.push(One {
                provider,
                machine,
                named: true,
            }),
            Err(problem) => chosen.missing.push(problem),
        }
    }
    if which.is_open() {
        let answers = asked(providers).await;
        answers.tell_not_set_up();
        (chosen.problems).extend(
            answers
                .problems()
                .map(|problem| format!("some machines may be missing: {problem}")),
        );
        let patterns = which.names.iter().filter(|name| is_pattern(name));
        for pattern in patterns.clone() {
            let named = Named::new(pattern);
            if !(answers.machines.iter()).any(|(provider, machine)| {
                named.may_be_on(&provider.info.provider_id) && fits(named.name, &machine.name)
            }) {
                chosen
                    .problems
                    .push(format!("no machine's name fits {pattern}"));
            }
        }
        for (provider, machine) in answers.machines {
            let wanted = patterns.clone().any(|pattern| {
                let named = Named::new(pattern);
                named.may_be_on(&provider.info.provider_id) && fits(named.name, &machine.name)
            });
            if which.all || wanted {
                chosen.machines.push(One {
                    provider,
                    machine,
                    named: false,
                });
            }
        }
    }
    let mut seen = BTreeSet::new();
    chosen.machines.retain(|one| {
        seen.insert((
            one.provider.info.provider_id.clone(),
            one.machine.id.clone(),
        ))
    });
    chosen
        .machines
        .sort_by_key(|one| natural(&one.machine.name));
    chosen
}

/// A key that sorts `web2` before `web10`.
pub fn natural(name: &str) -> Vec<(String, u64)> {
    let mut parts = vec![(String::new(), 0_u64)];
    for letter in name.chars() {
        let last = parts.len() - 1;
        if let Some(digit) = letter.to_digit(10) {
            parts[last].1 = parts[last]
                .1
                .saturating_mul(10)
                .saturating_add(u64::from(digit) + u64::from(parts[last].1 == 0));
        } else if parts[last].1 == 0 {
            parts[last].0.push(letter);
        } else {
            parts.push((letter.to_string(), 0));
        }
    }
    parts
}

impl<'b, 'a> Chosen<'b, 'a> {
    /// Fails when one that the user named was not found, before anything is done to the others.
    /// Machines that a pattern may have missed are told at the end instead.
    pub fn found(mut self) -> Result<Self, String> {
        let is_open = self.machines.iter().any(|one| !one.named);
        if self.missing.is_empty() && (self.problems.is_empty() || is_open) {
            return Ok(self);
        }
        self.problems.splice(0..0, self.missing);
        let done = if self.machines.is_empty() {
            ""
        } else {
            "\nNothing was done."
        };
        Err(format!("{}{done}", self.problems.join("\n")))
    }

    /// Keep those in one of these states. The others are told, unless the user means all that it can
    /// be done with. One that the user named stays, so that it fails with its state.
    pub async fn in_state(mut self, which: &Which, wanted: &[MachineState]) -> Self {
        if wanted.contains(&MachineState::Running) {
            self.look_again().await;
        }
        self.machines.retain(|one| {
            let state = one.machine.state;
            // Only a user who names one that sleeps wakes it.
            let fits =
                one.named || (wanted.contains(&state) && !one.provider.is_asleep(&one.machine));
            // A computer that the user already had may only be off for now.
            if !fits && (!which.all || one.provider.info.existing) {
                eprintln!(
                    "{}: left alone, it is {}",
                    one.machine.name,
                    one.provider.status(&one.machine)
                );
            }
            fits
        });
        self
    }

    /// Ask each computer that the user already had and that does not seem to run: its list may be of
    /// before, or not tell yet. One that cannot be asked is a problem, not one that is off.
    async fn look_again(&mut self) {
        let looks = std::mem::take(&mut self.machines).into_iter().map(|one| {
            let look: BoxFuture<'_, _> = Box::pin(async move {
                if one.named {
                    return Ok(Some(one));
                }
                let One {
                    provider, machine, ..
                } = &one;
                match now(provider, machine).await {
                    Ok(machine) => Ok(machine.map(|machine| One { machine, ..one })),
                    Err(why) => Err(format!("{}: left out: {why}", machine.name)),
                }
            });
            look
        });
        for look in at_once(LOOKS_AT_ONCE, looks.collect()).await {
            match look {
                Ok(one) => self.machines.extend(one),
                Err(why) => self.problems.push(why),
            }
        }
    }

    /// Their providers and names, for a question about all of them.
    pub fn names(&self) -> Vec<(&'b Provider<'a>, &str)> {
        let machines = self.machines.iter();
        machines
            .map(|one| (one.provider, &*one.machine.name))
            .collect()
    }

    /// Leave the user's own computers out, unless they were named: their provider cannot turn them
    /// on and off.
    pub fn rented(mut self) -> Self {
        self.machines
            .retain(|one| one.named || !one.provider.info.existing);
        self
    }

    /// Do something on each machine, several at a time, and print what came of it as it does.
    ///
    /// # Errors
    /// The error of the only machine, or how many of several failed. Also when there is no machine.
    pub async fn each(
        self,
        act: impl Fn(&'b Provider<'a>, Machine) -> BoxFuture<'b, Result<String, String>>,
    ) -> Result<(), String> {
        let count = self.machines.len();
        let alone = count == 1 && self.machines[0].named && self.problems.is_empty();
        let mut failed = 0_usize;
        let mut acts: Vec<BoxFuture<'_, _>> = Vec::new();
        for one in self.machines {
            let name = one.machine.name.clone();
            let result = act(one.provider, one.machine);
            acts.push(Box::pin(async move { (name, result.await) }));
        }
        let mut results = stream::iter(acts).buffer_unordered(AT_ONCE);
        while let Some((name, result)) = results.next().await {
            match result {
                Ok(said) if said.is_empty() => println!("{name}"),
                Ok(said) => print!("{}", told_by(&name, &said)),
                Err(error) if alone => return Err(error),
                Err(error) => {
                    failed += 1;
                    // Some errors begin with the name already.
                    let error = error.strip_prefix(&format!("{name}: ")).unwrap_or(&error);
                    eprint!("{}", told_by(&name, error));
                }
            }
        }
        let mut problems = self.problems;
        if failed > 0 {
            problems.insert(0, format!("it failed on {failed} of {count} machines"));
        } else if count == 0 && problems.is_empty() {
            problems.push("there is no machine that this can be done with".to_owned());
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("\n"))
        }
    }
}

/// A machine of a list as it is now, or nothing when it no longer exists. Only a computer that the user
/// already had is asked, and only when it does not seem to run.
///
/// # Errors
/// When nobody can tell.
pub async fn now(provider: &Provider<'_>, machine: &Machine) -> Result<Option<Machine>, String> {
    if !provider.info.existing || machine.state == MachineState::Running {
        return Ok(Some(machine.clone()));
    }
    provider.look_up(&machine.id).await
}

/// The results of all of these in their order, with so many under way at once.
pub async fn at_once<T: Send>(limit: usize, all: Vec<BoxFuture<'_, T>>) -> Vec<T> {
    stream::iter(all).buffered(limit).collect().await
}

/// Text from a machine, line by line, with whose it is.
fn told_by(name: &str, text: &str) -> String {
    text.lines().fold(String::new(), |mut lines, line| {
        lines.push_str(name);
        lines.push_str(": ");
        lines.push_str(&printable(line));
        lines.push('\n');
        lines
    })
}

#[cfg(test)]
#[path = "choose_tests.rs"]
mod tests;
