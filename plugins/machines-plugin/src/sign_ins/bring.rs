//! Bringing a machine what its agents need: their programs, sign-ins and settings.
use super::{
    consent::{self, Copy, Word},
    found::{self, All, Program},
    place::{self, Works},
    plan::{Fix, Left, Plan, plan},
    rules::Way,
};
use crate::{
    cli::now,
    config::MachinesConfig,
    held::Limits,
    providers::Provider,
    record::Record,
    setup::{login, remote},
};
use bcode_machine_models::{Machine, agent::SignInState};
use std::{collections::BTreeSet, fmt::Write as _};

/// Separates an answer from what a login shell prints first.
const MARK: &str = "--- program: ";
/// How long before one ends it is placed again.
const RENEW_EARLY: u64 = 86_400;

/// What a machine is to get, settled with the user.
#[derive(Debug, Default)]
pub struct Bringing {
    all: All,
    plan: Plan,
    /// The harnesses whose agents work there.
    harnesses: BTreeSet<String>,
    /// What may go there, where that was asked.
    limits: Option<Limits>,
    /// Whether the machine is new, so that it has nothing that it could keep.
    pub is_new: bool,
}

impl Bringing {
    /// Settle it before the machine is touched. The question about copies is asked here, once, and
    /// the answer is noted in the `record`. `harness` is one that was chosen just now.
    ///
    /// # Errors
    /// When it cannot be read which copies the user allowed.
    pub async fn settle(
        provider: &Provider<'_>,
        limits: &Limits,
        config: &MachinesConfig,
        record: &mut Record,
        harness: Option<&str>,
        ask: impl FnOnce(&[Copy], &str) -> Word,
    ) -> Result<Self, String> {
        let (host, plugins) = provider.sign_ins();
        let asked = limits;
        let limits = Some(limits.clone());
        if plugins.is_empty() {
            return Ok(Self {
                limits,
                ..Self::default()
            });
        }
        let mut harnesses = record.harnesses.clone();
        let usual = config.agent.clone().with(record.agent.clone());
        let wanted = harness.or_else(|| usual.harness());
        harnesses.extend(wanted.map(str::to_owned));
        let all = found::ask(host, plugins).await;
        let mut plan = plan(&all, config, &record.ways, asked, &harnesses);
        let has = |name: &str| {
            let placed = record.sign_ins.get(name);
            record.may_copy.contains(name)
                || placed.is_some_and(|placed| placed.way == Some(Way::Copy))
        };
        let new = plan.gets.iter().filter(|planned| {
            let name = &planned.found.told.name;
            planned.way == Way::Copy && !has(name) && !record.no_copy.contains(name)
        });
        let new: Vec<_> = new.map(copy_of).collect();
        let said = consent::settle(&new, &where_to(provider, record), ask)?;
        let may = |name: &str| has(name) || said.may.contains(name);
        let mut left = Vec::new();
        plan.gets.retain(|planned| {
            let told = &planned.found.told;
            let goes = planned.way != Way::Copy || may(&told.name);
            if !goes {
                left.push(Left {
                    name: told.name.clone(),
                    title: told.title.clone(),
                    why: "it would be a copy, which you have not allowed".to_owned(),
                    fix: Some(Fix::Here(format!("bcode accounts allow {}", told.name))),
                });
            }
            goes
        });
        plan.left.extend(left);
        let asked = new.into_iter().map(|copy| copy.name);
        record
            .may_copy
            .extend(asked.filter(|name| said.may.contains(name)));
        record.no_copy.extend(said.refused);
        Ok(Self {
            all,
            plan,
            harnesses,
            limits,
            is_new: false,
        })
    }

    /// Only the programs of the agents that machines usually have, for one that others are copied from.
    pub async fn programs(
        provider: &Provider<'_>,
        config: &MachinesConfig,
        record: &Record,
    ) -> Self {
        let (host, plugins) = provider.sign_ins();
        let usual = config.agent.clone().with(record.agent.clone());
        let harnesses: BTreeSet<_> = usual.harness().map(str::to_owned).into_iter().collect();
        if plugins.is_empty() || harnesses.is_empty() {
            return Self::default();
        }
        let mut all = found::ask(host, plugins).await;
        all.sign_ins.clear();
        Self {
            all,
            harnesses,
            ..Self::default()
        }
    }

    /// The broker's credentials that the machine has to be allowed for this.
    pub fn broker_credentials(&self) -> impl Iterator<Item = &String> {
        self.plan
            .gets
            .iter()
            .filter_map(|planned| planned.broker.as_ref())
    }

    /// Bring what is missing or changed, and take back what the machine should no longer have. `again`
    /// brings all of it, as when the machine is set up. What goes wrong is told and stops nothing: the
    /// machine is of use without it.
    pub async fn bring(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
        record: &mut Record,
        again: bool,
    ) {
        let tell = |text: &str| eprintln!("{}: {text}", machine.name);
        for problem in &self.all.problems {
            tell(problem);
        }
        if again {
            self.look(provider, machine, record).await;
        }
        // Some sign-ins are placed by the agent's own program.
        for program in self.programs_there() {
            let harness = &program.told.harness;
            if !again && record.harnesses.contains(harness) {
                continue;
            }
            match install(provider, machine, program).await {
                Ok(()) => drop(record.harnesses.insert(harness.clone())),
                Err(error) => {
                    record.harnesses.remove(harness);
                    tell(&error);
                }
            }
        }
        for planned in &self.plan.gets {
            let told = &planned.found.told;
            let before = record.sign_ins.get(&told.name);
            if before.is_some() && self.keeps(&told.name) {
                continue;
            }
            let is_same = before.is_some_and(|before| {
                let due = before.renew_by.is_some_and(|by| by < now() + RENEW_EARLY);
                before.mark == place::mark(planned) && !due
            });
            if is_same && !again {
                continue;
            }
            // One that renews itself there may be newer than the one here.
            let renews = told.ways.iter().any(|offer| {
                offer.exclusive && Way::from(offer.way) == planned.way && planned.way == Way::Copy
            });
            if renews && before.is_some_and(|before| before.way == Some(planned.way)) {
                let works = place::check(provider, machine, &told.name).await;
                if !again || works == Ok(Works::Yes) {
                    continue;
                }
            }
            if planned.way == Way::Relay && !again {
                // Only setting it up gives it access to one more credential of the broker.
                tell(&format!(
                    "{} is used through the broker after `bcode machine setup {}`",
                    told.title, machine.name
                ));
                continue;
            }
            match place::place(provider, machine, planned).await {
                Ok(placed) => {
                    record.sign_ins.insert(told.name.clone(), placed);
                }
                Err(error) => {
                    record.sign_ins.remove(&told.name);
                    tell(&error);
                }
            }
        }
        self.take_back(provider, machine, record).await;
        for program in self.programs_there() {
            let name = place::settings_name(&program.told.harness);
            let before = record.sign_ins.remove(&name);
            match place::send_settings(provider, machine, program, before.as_ref()).await {
                Ok(Some(placed)) => drop(record.sign_ins.insert(name, placed)),
                Ok(None) => {}
                Err(error) => tell(&format!(
                    "the settings of {} were not sent: {error}",
                    program.told.title
                )),
            }
        }
    }

    /// The programs of the agents that work there.
    fn programs_there(&self) -> impl Iterator<Item = &Program> {
        let harnesses = self.harnesses.iter();
        harnesses.filter_map(|harness| self.all.program(harness))
    }

    /// Learn what the machine has. An earlier version may have lost the note of it.
    async fn look(&self, provider: &Provider<'_>, machine: &Machine, record: &mut Record) {
        let Ok(there) = place::there(provider, machine).await else {
            return;
        };
        record.sign_ins.retain(|name, _| there.contains_key(name));
        for (name, mark) in there {
            let ways = [Way::Relay, Way::Token, Way::Copy];
            let way = ways
                .into_iter()
                .find(|way| mark.starts_with(&format!("{}-", way.name())));
            let known = record.sign_ins.entry(name).or_default();
            if known.mark != mark {
                *known = place::Placed {
                    way,
                    mark,
                    renew_by: None,
                };
            }
        }
    }

    /// Whether a machine keeps what it has of a sign-in that would stay here now. Nothing is taken off
    /// it only because its provider had no answer this time.
    fn keeps(&self, name: &str) -> bool {
        self.plan.held.contains_key(name)
            && !self.is_new
            && (self.limits.as_ref()).is_some_and(|limits| !limits.clears)
    }

    /// Take back what the rules no longer give it, or nobody is signed in with any more. What could
    /// not be found out stays.
    async fn take_back(&self, provider: &Provider<'_>, machine: &Machine, record: &mut Record) {
        let mut gone = Vec::new();
        for (name, placed) in &record.sign_ins {
            let planned = (self.plan.gets.iter()).any(|planned| planned.found.told.name == *name);
            let known = self.all.sign_in(name).is_some_and(|found| {
                matches!(
                    found.told.state,
                    SignInState::SignedIn | SignInState::SignedOut
                )
            });
            let limits = self.limits.as_ref();
            // Also of one that nobody can tell anything about here.
            let is_barred = (limits.filter(|limits| limits.clears || self.is_new))
                .is_some_and(|limits| placed.way.is_some_and(|way| !limits.lets(name, way)));
            if is_barred || (known && !planned && !self.keeps(name)) {
                gone.push(name.clone());
            }
        }
        for name in gone {
            match place::remove(provider, machine, &name).await {
                Ok(()) => drop(record.sign_ins.remove(&name)),
                Err(error) => {
                    eprintln!("{}: {name} may still be there: {error}", machine.name);
                }
            }
        }
    }

    /// What to say of those that stay on this computer because of where the machine is.
    pub fn told_of_held(&self) -> Option<String> {
        let held: Vec<_> = self.plan.held.values().cloned().collect();
        self.limits.as_ref()?.told(&held)
    }

    /// What the machine lacks, with the one command that changes it.
    pub fn lacks(&self, machine: &str) -> Vec<String> {
        let lines = self.plan.left.iter().map(|left| {
            let mut line = format!("{}: {}", left.title, left.why);
            if let Some(fix) = &left.fix {
                let _ = write!(line, ". Run `{}`", fix.command(machine));
            }
            line
        });
        lines.collect()
    }
}

fn copy_of(planned: &super::plan::Planned) -> Copy {
    let told = &planned.found.told;
    let offer = (told.ways.iter()).find(|offer| Way::from(offer.way) == Way::Copy);
    Copy {
        name: told.name.clone(),
        title: told.title.clone(),
        account: told.account.clone(),
        risk: offer.and_then(|offer| offer.risk.clone()),
    }
}

/// How the machine is called in a question, also before there is one.
pub fn where_to(provider: &Provider<'_>, record: &Record) -> String {
    record.its_name().map_or_else(
        || format!("The new machine at {}", provider.info.display_name),
        str::to_owned,
    )
}

/// Have the program of an agent on the machine.
pub async fn install(
    provider: &Provider<'_>,
    machine: &Machine,
    program: &Program,
) -> Result<(), String> {
    let told = &program.told;
    let there = async || {
        let command = format!(
            "if ( {} ) >/dev/null 2>&1 </dev/null; then echo '{MARK}yes'; else echo '{MARK}no'; fi",
            told.there
        );
        let answer = remote(provider, machine, &login(&command), &[]).await?;
        match answer.rsplit_once(MARK).map(|(_, is)| is.trim()) {
            Some("yes") => Ok(true),
            Some("no") => Ok(false),
            _ => Err("unexpected output from the machine".to_owned()),
        }
    };
    if there().await? {
        return Ok(());
    }
    let title = crate::cli::printable(&told.title);
    let by_hand = |why: &str| {
        let how = told.by_hand.as_deref().map(crate::cli::printable);
        let how = how.map_or_else(String::new, |how| format!(". {how}"));
        format!("{title} {why}{how}")
    };
    let Some(script) = &told.install else {
        return Err(by_hand("is not installed"));
    };
    eprintln!("{}: installing {title}", machine.name);
    let command = format!("(\n{script}\n) >&2 </dev/null");
    if let Err(error) = remote(provider, machine, &login(&command), &[]).await {
        return Err(by_hand(&format!("was not installed: {error}")));
    }
    if there().await? {
        Ok(())
    } else {
        Err(by_hand("was installed, but is not found there"))
    }
}
