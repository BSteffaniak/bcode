//! Going on past the end that a machine was given: whoever reaches one then reserves its time first,
//! and tells the machine where it has to end itself.
use super::{
    config::PlacementConfig,
    decide::{self, Facts, Question, Target, Told},
    limits::{Commitment, Costs},
    size::Need,
    starts::{Before, Ledger, Start, Starts},
    told::{About, Answers},
};
use crate::{
    cli::now,
    config::Settings,
    providers::Provider,
    setup::{login, remote},
};
use bcode_machine_models::Machine;
use std::{sync::Arc, time::Duration};
use tokio::{sync::Notify, task::JoinHandle};

/// For how many seconds is reserved what does not start an agent, again and again while it runs.
const MOMENT: u64 = 10 * 60;
/// How long before that is over it is reserved again, in seconds.
const AHEAD: u64 = 60;
/// How long a provider may take to tell what is left of a plan.
const TELL_LIMIT: Duration = Duration::from_secs(5);

/// The service stops its machines at their time.
pub const STOPS: &str = "stops";
/// They fall asleep once nothing keeps them awake.
pub const SLEEPS: &str = "sleeps";

/// What a machine is reached for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum For {
    /// An agent may begin or go on, for the hours that are usual there.
    Agent,
    /// Anything else, which ends by itself.
    Moment,
}

/// Whether limits only warn, as a person typed the command. What an agent types obeys them, and so
/// does the process in the background.
fn may_pass() -> bool {
    #[cfg(test)]
    if let Some(may_pass) = MAY_PASS.get() {
        return may_pass;
    }
    !super::is_agent() && !crate::carry::is_background()
}

#[cfg(test)]
thread_local! {
    /// Whoever runs the tests may be a person or an agent.
    pub static MAY_PASS: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// What is against this machine running until then, by the rules that it is under. `ledger` is what is
/// reserved for all, and `new` what the machine takes with it.
fn against(
    config: &PlacementConfig,
    ledger: &Ledger,
    start: &Start,
    new: &Commitment,
    told: Option<Told>,
    now: u64,
) -> Vec<String> {
    let others = ledger.starts.iter().filter(|one| one.id != start.id);
    let others = Ledger::counting(others);
    let target = match &new.target {
        Some(name) if config.targets.contains_key(name) => Target {
            name: name.clone(),
            is_configured: true,
            settings: config.targets[name].clone(),
            hours: None,
        },
        _ => Target::of_provider(&new.provider),
    };
    let question = Question {
        need: Need {
            hours: super::limits::hours(new.ends().saturating_sub(now)),
            ..Need::default()
        },
        now,
        ..Question::default()
    };
    let told = told.unwrap_or_default();
    let facts = Facts {
        question: &question,
        config,
        told: &[(target.name.clone(), told)].into(),
        commitments: &others,
        unread: &ledger.unread,
        // It has its place, or only takes it back.
        kept: &std::collections::BTreeMap::new(),
    };
    decide::against_going_on(&facts, &target, new)
}

/// What a provider tells of its plan, where a rule of the machine's target asks for that.
async fn plan(config: &PlacementConfig, provider: &Provider<'_>, start: &Start) -> Option<Told> {
    let target = start.commitment.target.as_ref()?;
    let needs = config.targets.get(target)?.within_plan && provider.tells_allowance();
    if !needs {
        return None;
    }
    let ask = async { Some(provider.allowance().await) };
    let about = (&*provider.info.provider_id, About::Allowance);
    let answers = Answers::here();
    let answer = answers.get(about, &(), TELL_LIMIT, |_| None, ask).await;
    Some(Told {
        allowance: answer.map(|answer| answer.is),
        ..Told::default()
    })
}

/// A reservation that can be taken back when nothing came of it.
#[must_use]
pub struct Reserved {
    provider: String,
    machine: String,
    before: Option<Before>,
}

impl Reserved {
    /// The machine does not go on after all.
    pub fn take_back(self) {
        if let Some(before) = self.before {
            let _ = Starts::here().runs_as_before(&self.provider, &self.machine, &before);
        }
    }
}

/// Reserve that a machine runs until then, before it does. What limits do not know is not counted.
///
/// # Errors
/// When a rule forbids it and nobody may pass that, or when it cannot be written.
pub async fn reserve(
    config: &PlacementConfig,
    provider: &Provider<'_>,
    machine: &Machine,
    until: u64,
) -> Result<Reserved, String> {
    let (on, id) = (&*provider.info.provider_id, &*machine.id);
    let starts = Starts::here();
    let mut reserved = Reserved {
        provider: on.to_owned(),
        machine: id.to_owned(),
        before: None,
    };
    let Some(start) = starts.of_machine(on, id) else {
        return Ok(reserved);
    };
    let told = plan(config, provider, &start).await;
    reserved.before = write(config, provider, machine, until, told, (true, may_pass()))?;
    Ok(reserved)
}

/// The same without anybody who may pass a rule.
///
/// # Errors
/// When a rule forbids it, or when it cannot be written.
pub async fn reserve_within(
    config: &PlacementConfig,
    provider: &Provider<'_>,
    machine: &Machine,
    until: u64,
) -> Result<Reserved, String> {
    let (on, id) = (&*provider.info.provider_id, &*machine.id);
    let before = match Starts::here().of_machine(on, id) {
        Some(start) => {
            let told = plan(config, provider, &start).await;
            write(config, provider, machine, until, told, (true, false))?
        }
        None => None,
    };
    Ok(Reserved {
        provider: on.to_owned(),
        machine: id.to_owned(),
        before,
    })
}

/// Reserve that a machine has another size, and that it runs until then where that is told. Returns what
/// it had, unless nothing is known of it here. Only a person may pass a rule, who typed that.
///
/// # Errors
/// When a rule forbids it, or when it cannot be written.
pub async fn reserve_size(
    config: &PlacementConfig,
    provider: &Provider<'_>,
    machine: &Machine,
    costs: &Costs,
    until: Option<u64>,
) -> Result<Option<Costs>, String> {
    let (on, id) = (&*provider.info.provider_id, &*machine.id);
    let starts = Starts::here();
    let Some(start) = starts.of_machine(on, id) else {
        return Ok(None);
    };
    let told = plan(config, provider, &start).await;
    let now = now();
    let runs = until.map(|until| (now, until));
    starts.resize(on, id, costs, runs, |ledger, start, new| {
        let against = against(config, ledger, start, new, told, now);
        judged(&machine.name, against, may_pass())
    })
}

/// Reserve it with what the provider told. `is_given` when the machine has that time from now on.
fn write(
    config: &PlacementConfig,
    provider: &Provider<'_>,
    machine: &Machine,
    until: u64,
    told: Option<Told>,
    (is_given, may_pass): (bool, bool),
) -> Result<Option<Before>, String> {
    let (on, id, now) = (&*provider.info.provider_id, &*machine.id, now());
    Starts::here().go_on(on, id, (now, until), is_given, |ledger, start, new| {
        let against = against(config, ledger, start, new, told, now);
        judged(&machine.name, against, may_pass)
    })
}

/// Fails for what is against it, or only tells a person of it.
fn judged(name: &str, against: Vec<String>, may_pass: bool) -> Result<(), String> {
    if against.is_empty() {
        return Ok(());
    }
    if !may_pass {
        return Err(format!("{name} cannot go on: {}", against.join("; ")));
    }
    for rule in against {
        eprintln!("{name}: that is against a rule: {rule}");
    }
    Ok(())
}

/// Tell a machine that falls asleep by itself when it ends, by its own clock.
///
/// # Errors
/// When that is not written, so that no agent may begin there.
pub async fn tell_end(
    provider: &Provider<'_>,
    machine: &Machine,
    until: u64,
) -> Result<(), String> {
    let seconds = until.saturating_sub(now());
    let script = format!(
        "at=\"$HOME/.local/state/bcode\"; mkdir -p \"$at\" && \
         echo $(($(date +%s) + {seconds})) >\"$at/ends.new\" && mv \"$at/ends.new\" \"$at/ends\""
    );
    let told = remote(provider, machine, &login(&script), &[]).await;
    told.map(drop).map_err(|error| {
        format!(
            "{} does not know when it ends, so no agent begins there: {error}",
            machine.name
        )
    })
}

/// Have a machine that falls asleep by itself know its end before an agent gets a task.
///
/// # Errors
/// As for [`tell_end`].
pub async fn before_a_task(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    let start = Starts::here().of_machine(&provider.info.provider_id, &machine.id);
    match start {
        Some(start) if start.ends.as_deref() == Some(SLEEPS) => {
            tell_end(provider, machine, start.commitment.ends()).await
        }
        _ => Ok(()),
    }
}

/// Held while something that is not an agent reaches a machine past its end.
pub struct Moment {
    renews: JoinHandle<()>,
    refused: Arc<Notify>,
    provider: String,
    machine: String,
}

impl Moment {
    /// Returns when a rule forbids that it goes on any longer.
    pub async fn is_over(&self) {
        self.refused.notified().await;
    }
}

impl Drop for Moment {
    fn drop(&mut self) {
        self.renews.abort();
        // What is left of it is given back.
        let _ = Starts::here().ends_moment(&self.provider, &self.machine, now(), MOMENT);
    }
}

/// Reserve the time of a machine that is reached past its end, or that slept meanwhile. Nothing is to
/// be done where the service ends its machines, as one that is there then has time left.
///
/// # Errors
/// When a rule forbids it, or a machine cannot be told its end.
pub async fn go_on(
    provider: &Provider<'_>,
    machine: &Machine,
    reached_for: For,
) -> Result<Option<Moment>, String> {
    let (on, id) = (&*provider.info.provider_id, &*machine.id);
    let is_due =
        |start: &Start| start.ends.as_deref() != Some(STOPS) && !start.commitment.is_awake(now());
    let Some(start) = (Starts::here().of_machine(on, id)).filter(is_due) else {
        return Ok(None);
    };
    go_on_with(Settings::load(), provider, machine, start, reached_for).await
}

/// The same with these settings, for a machine whose time has to be reserved.
async fn go_on_with(
    settings: Result<Settings, String>,
    provider: &Provider<'_>,
    machine: &Machine,
    start: Start,
    reached_for: For,
) -> Result<Option<Moment>, String> {
    let (on, id) = (&*provider.info.provider_id, &*machine.id);
    // An unknown limit is not none.
    if let Err(error) = &settings {
        let error = format!("your limits cannot be read: {error}");
        judged(&machine.name, vec![error], may_pass())?;
    }
    let settings = settings.unwrap_or_default();
    let now = now();
    let until = match reached_for {
        For::Moment => now + MOMENT,
        // One that only slept goes on until the end that it had.
        For::Agent => match start.until.filter(|until| *until > now) {
            Some(until) => until,
            None => now + crate::cli::usual_lifetime(&settings, provider, machine, None)?,
        },
    };
    let told = plan(&settings.placement, provider, &start).await;
    let is_given = reached_for == For::Agent;
    let reserved = Reserved {
        provider: on.to_owned(),
        machine: id.to_owned(),
        before: write(
            &settings.placement,
            provider,
            machine,
            until,
            told.clone(),
            (is_given, may_pass()),
        )?,
    };
    if start.ends.as_deref() == Some(SLEEPS)
        && let Err(error) = tell_end(provider, machine, until).await
    {
        reserved.take_back();
        return Err(error);
    }
    if reached_for != For::Moment {
        return Ok(None);
    }
    let refused = Arc::new(Notify::new());
    let renews = tokio::spawn(renew(
        Starts::here(),
        settings.placement,
        told,
        on.to_owned(),
        id.to_owned(),
        machine.name.clone(),
        Arc::clone(&refused),
    ));
    Ok(Some(Moment {
        renews,
        refused,
        provider: on.to_owned(),
        machine: id.to_owned(),
    }))
}

/// Reserve the next minutes before the last are over, until a rule forbids it.
async fn renew(
    starts: Starts,
    config: PlacementConfig,
    told: Option<Told>,
    provider: String,
    id: String,
    name: String,
    refused: Arc<Notify>,
) {
    let mut was_told = false;
    loop {
        tokio::time::sleep(Duration::from_secs(MOMENT - AHEAD)).await;
        let now = now();
        let done = starts.go_on(
            &provider,
            &id,
            (now, now + MOMENT),
            false,
            |ledger, start, new| {
                let against = against(&config, ledger, start, new, told.clone(), now);
                // Once is enough.
                if was_told || against.is_empty() {
                    return Ok(());
                }
                was_told = true;
                judged(&name, against, may_pass())
            },
        );
        if let Err(error) = done {
            eprintln!("{error}");
            refused.notify_one();
            return;
        }
    }
}

#[cfg(test)]
#[path = "going_tests.rs"]
mod tests;
