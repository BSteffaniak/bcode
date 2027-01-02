//! Bringing a machine what its agents need: their programs, sign-ins and settings.
use super::{
    consent::{self, Copy, Word},
    found::{self, All, Program},
    place::{self, Came, Works},
    plan::{Fix, Left, Plan, plan, rules_for},
    rules::{Rule, Way, settle, settle_shared},
    shared::{self, Shared},
    there::{Signed, ToOffer, signed},
};
use crate::{
    cli::now,
    config::{AgentConfig, MachinesConfig},
    held::Limits,
    providers::Provider,
    record::{self, Record},
    setup::{login, remote},
};
use bcode_machine_models::{Machine, agent::SignInState};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    sync::{Mutex, MutexGuard, PoisonError},
};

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
    /// Those of the agents that are about to be used there.
    wanted: BTreeSet<String>,
    /// What may go there, where that was asked.
    limits: Option<Limits>,
    /// Whether the machine is new, so that it has nothing that it could keep.
    pub is_new: bool,
    /// The rules for this machine, where they were asked, with whether it has the usual ones.
    rules: Option<(BTreeMap<String, Rule>, bool)>,
    /// Whether it gets the settings of its agents from this computer.
    shares_settings: bool,
    /// The files there that are somebody's own, in the place of a sign-in that machines share.
    theirs: Mutex<BTreeMap<String, String>>,
}

/// Something that a machine lacks.
#[derive(Debug)]
pub struct Lacking {
    /// What it is, with the one command that changes it.
    pub text: String,
    /// The same, where the machine says that nobody made it there yet, which it has to be.
    pub there: Option<ToOffer>,
    /// Whether an agent that is about to be used there needs it.
    pub is_wanted: bool,
}

/// The agent that works there, unless it is only the general one and this is a computer that the user
/// already had.
fn agent_of(config: &MachinesConfig, record: &Record) -> AgentConfig {
    let usual = config.agent_is_meant.then(|| config.agent.clone());
    usual.unwrap_or_default().with(record.agent.clone())
}

impl Bringing {
    /// Settle it before the machine is touched. The question about copies is asked here, once, and
    /// the answer is noted in the `record`. `chosen` are the harnesses of agents that were chosen just now.
    ///
    /// # Errors
    /// When it cannot be read which copies the user allowed.
    pub async fn settle<'h>(
        provider: &Provider<'_>,
        limits: &Limits,
        config: &MachinesConfig,
        record: &mut Record,
        chosen: impl IntoIterator<Item = &'h str>,
        ask: impl FnOnce(&[Copy], &str) -> Word,
    ) -> Result<Self, String> {
        let (host, plugins) = provider.sign_ins();
        let asked = limits;
        let limits = Some(limits.clone());
        let rules = Some((rules_for(config, &record.ways), config.signs_in()));
        if plugins.is_empty() {
            return Ok(Self {
                limits,
                rules,
                ..Self::default()
            });
        }
        let mut wanted: BTreeSet<_> = chosen.into_iter().map(str::to_owned).collect();
        if wanted.is_empty() {
            wanted.extend(agent_of(config, record).harness().map(str::to_owned));
        }
        let harnesses = record.harnesses.union(&wanted).cloned().collect();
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
            wanted,
            limits,
            is_new: false,
            rules,
            shares_settings: config.inherits(),
            theirs: Mutex::default(),
        })
    }

    /// Only the programs of the agents that machines usually have, for one that others are copied from.
    pub async fn programs(
        provider: &Provider<'_>,
        config: &MachinesConfig,
        record: &Record,
    ) -> Self {
        let (host, plugins) = provider.sign_ins();
        let usual = agent_of(config, record);
        let harnesses: BTreeSet<_> = usual.harness().map(str::to_owned).into_iter().collect();
        if plugins.is_empty() || harnesses.is_empty() {
            return Self::default();
        }
        let mut all = found::ask(host, plugins).await;
        all.sign_ins.clear();
        Self {
            all,
            harnesses,
            shares_settings: config.inherits(),
            ..Self::default()
        }
    }

    /// Bring the sign-in `name` not, and take back one that is there.
    pub fn leave_out(&mut self, name: &str) {
        self.plan
            .gets
            .retain(|planned| planned.found.told.name != name);
    }

    /// The broker's credentials that the machine has to be allowed for this.
    pub fn broker_credentials(&self) -> impl Iterator<Item = &String> {
        self.plan
            .gets
            .iter()
            .filter_map(|planned| planned.broker.as_ref())
    }

    /// Bring what is missing or changed, and take back what the machine should no longer have. `again`
    /// brings all of it, as when the machine is set up. What it lacks is told and stops nothing: the
    /// machine is of use without it.
    ///
    /// # Errors
    /// When it may still have what it should no longer have. Everything else is done then.
    pub async fn bring(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
        record: &mut Record,
        again: bool,
    ) -> Result<(), String> {
        let tell = |text: &str| eprintln!("{}: {text}", machine.name);
        for problem in &self.all.problems {
            tell(problem);
        }
        // Another computer may have put its own in the place of one of these.
        if again || provider.info.existing && !record.sign_ins.is_empty() {
            self.look(provider, machine, record).await;
        }
        // Some sign-ins are placed by the agent's own program.
        for program in self.programs_there() {
            let harness = &program.told.harness;
            if !again && record.harnesses.contains(harness) {
                continue;
            }
            match install(provider, machine, program).await {
                Ok(()) => {
                    record.harnesses.insert(harness.clone());
                    if harness == "codex"
                        && let Some(warning) = sandbox_warning(provider, machine).await
                    {
                        tell(warning);
                    }
                }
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
            // One that renews itself there may be newer than the one here, if it is of the same account.
            let renews = told.ways.iter().any(|offer| {
                offer.exclusive && Way::from(offer.way) == planned.way && planned.way == Way::Copy
            });
            if renews && before.is_some_and(|before| before.mark == place::mark(planned)) {
                let works = place::check(provider, machine, &told.name).await;
                if !again || works == Ok(Works::Yes) {
                    continue;
                }
            }
            let may_use = |credential| {
                let all = record.brokered.as_ref();
                record.access == record::Access::Settled
                    && all.is_some_and(|all| all.contains(credential))
            };
            if planned.way == Way::Relay && !again && !planned.broker.as_ref().is_some_and(may_use)
            {
                // While it is in use, only setting it up gives it access to one more credential of
                // the broker.
                // An earlier version may have done so, which nobody noted, so once is enough.
                if record.told_to_set_up.insert(told.name.clone()) {
                    tell(&format!(
                        "{} is used through the broker after `bcode machine setup {}`",
                        told.title, machine.name
                    ));
                }
                continue;
            }
            // Where somebody signed in, that is what its agent uses.
            if before.is_none()
                && planned.found.shared == Shared::Kept
                && !self
                    .is_free(provider, machine, record, &planned.found, again)
                    .await
            {
                continue;
            }
            record.told_to_set_up.remove(&told.name);
            match give(provider, machine, record, planned).await {
                Ok(None) => {}
                Ok(Some(path)) => drop(self.theirs().insert(told.name.clone(), path)),
                Err(error) => tell(&error),
            }
        }
        let taken_back = self.take_back(provider, machine, record).await;
        self.send_settings(provider, machine, record).await;
        taken_back
    }

    /// Bring the settings of the agents that work there, or take them back.
    async fn send_settings(&self, provider: &Provider<'_>, machine: &Machine, record: &mut Record) {
        for program in self.programs_there() {
            let name = place::settings_name(&program.told.harness);
            let before = record.sign_ins.get(&name);
            let sent = if self.shares_settings {
                place::send_settings(provider, machine, program, before).await
            } else if before.is_some() {
                place::remove(provider, machine, &name).await.map(|_| None)
            } else {
                continue;
            };
            match sent {
                Ok(Some(placed)) => drop(record.sign_ins.insert(name, placed)),
                Ok(None) => drop(record.sign_ins.remove(&name)),
                Err(error) => eprintln!(
                    "{}: the settings of {} were not sent: {error}",
                    machine.name, program.told.title
                ),
            }
        }
    }

    fn theirs(&self) -> MutexGuard<'_, BTreeMap<String, String>> {
        self.theirs.lock().unwrap_or_else(PoisonError::into_inner)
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
        let there = there.into_iter().map(|(name, mark)| {
            let placed = place::Placed::of_mark(mark, record.sign_ins.get(&name));
            (name, placed)
        });
        record.sign_ins = there.collect();
    }

    /// Whether the rules let no machine of this kind have this sign-in in the way that it has it,
    /// whatever is known of the one on this computer.
    fn forbids(&self, name: &str, placed: &place::Placed) -> bool {
        let (Some((rules, as_usual)), Some(way)) = (&self.rules, placed.way) else {
            return false;
        };
        // Also when its plugin is not there to say so.
        let rule = if placed.way == Some(Way::Copy) && shared::is_kept(name) {
            settle_shared(rules, name, *as_usual)
        } else {
            settle(rules, name, *as_usual)
        };
        if !rule.ways().contains(&way) {
            return true;
        }
        // A kind that nobody could tell this time takes nothing off a machine that has it.
        let limits = self.limits.as_ref();
        let limits = limits.filter(|limits| self.is_new || !limits.is_unsure());
        way == Way::Copy && limits.is_some_and(|limits| !rule.copies_to(limits.kind()))
    }

    /// Whether a machine keeps what it has of a sign-in that would stay here now. Nothing is taken off
    /// it only because its provider had no answer this time.
    fn keeps(&self, name: &str) -> bool {
        self.plan.held.contains_key(name)
            && !self.is_new
            && (self.limits.as_ref()).is_some_and(|limits| !limits.clears)
    }

    /// Take back what the rules no longer give it, or nobody is signed in with any more. Where nobody
    /// can say whether somebody is, it stays as long as the rules allow it.
    async fn take_back(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
        record: &mut Record,
    ) -> Result<(), String> {
        let mut gone = Vec::new();
        for (name, placed) in &record.sign_ins {
            let planned = (self.plan.gets.iter()).any(|planned| planned.found.told.name == *name);
            let known = self.all.sign_in(name).is_some_and(|found| {
                found.shared != Shared::Never
                    || matches!(
                        found.told.state,
                        SignInState::SignedIn | SignInState::SignedOut
                    )
            });
            let limits = self.limits.as_ref();
            // Also of one that nobody can tell anything about here.
            let is_barred = (limits.filter(|limits| limits.clears || self.is_new))
                .is_some_and(|limits| placed.way.is_some_and(|way| !limits.lets(name, way)));
            let is_forbidden = is_barred || self.forbids(name, placed);
            // Its plugin need not be there to say so.
            let is_forgotten = self.all.sign_in(name).is_none()
                && placed.way == Some(Way::Copy)
                && shared::is_refused(name);
            if is_forbidden || is_forgotten || (known && !planned && !self.keeps(name)) {
                gone.push(name.clone());
            }
        }
        let mut left = Vec::new();
        for name in gone {
            match place::remove(provider, machine, &name).await {
                Ok(taken) => {
                    eprintln!("{}: {}", machine.name, taken.told(&name));
                    let noted = record::note_sign_in(provider, machine, record, &name, None);
                    if let Err(error) = noted {
                        eprintln!("{}: {error}", machine.name);
                    }
                }
                Err(error) => left.push(format!("{name} may still be there: {error}")),
            }
        }
        if left.is_empty() {
            Ok(())
        } else {
            Err(left.join("; "))
        }
    }

    /// What to say of those that stay on this computer because of where the machine is.
    pub fn told_of_held(&self) -> Option<String> {
        let held: Vec<_> = self.plan.held.values().cloned().collect();
        self.limits.as_ref()?.told(&held)
    }

    /// What the machine lacks once all was brought: of `all` its agents, or only the sign-ins that those
    /// that are about to be used need to be made there. One that is there already is not lacking.
    pub async fn lacking(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
        all: bool,
    ) -> Vec<Lacking> {
        let mut lacking = Vec::new();
        for (left, text) in self.plan.left.iter().zip(self.lacks(&machine.name)) {
            let there = matches!(left.fix, Some(Fix::There(_)));
            let found = self.all.sign_in(&left.name).filter(|_| there);
            let is_wanted = found.is_some_and(|found| self.wants(found));
            if !(all || is_wanted) {
                continue;
            }
            let mut to_offer = None;
            if let Some(found) = found {
                match signed(provider, machine, found).await {
                    Ok(Signed::In) => continue,
                    Ok(Signed::Out) => {
                        let lacks = format!("{}: {}", left.title, left.why);
                        to_offer = Some(self.to_offer(found, lacks));
                    }
                    Ok(Signed::Unknown) | Err(_) => {}
                }
            }
            lacking.push(Lacking {
                text,
                there: to_offer,
                is_wanted,
            });
        }
        let shared = self.plan.gets.iter().map(|planned| &planned.found);
        for found in shared.filter(|found| found.shared == Shared::Kept) {
            let is_wanted = self.wants(found);
            if !(all || is_wanted) || signed(provider, machine, found).await != Ok(Signed::Out) {
                continue;
            }
            let told = &found.told;
            let own = self.theirs().get(&told.name).cloned();
            let why = if own.is_some() {
                "this machine has one of its own, which does not work any more, so it did not get the \
                 one that your private machines share"
            } else {
                "the one that your private machines share does not work there any more"
            };
            let lacks = format!("{}: {why}", told.title);
            lacking.push(Lacking {
                text: format!(
                    "{lacks}. Run `{}`",
                    super::there::command(&machine.name, &told.name)
                ),
                there: Some(ToOffer {
                    own,
                    ..self.to_offer(found, lacks)
                }),
                is_wanted,
            });
        }
        lacking
    }

    /// Whether nobody is signed in there, so that the one that machines share can be placed. When its program
    /// there does not say, as one that is missing, that is told once, and each time that a machine is set up
    /// `again`.
    async fn is_free(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
        record: &mut Record,
        found: &found::Found,
        again: bool,
    ) -> bool {
        let (name, title) = (&found.told.name, &found.told.title);
        // Its agent may never work there. Then its program is looked for once, and nothing is said of it.
        let mut harnesses = found.told.harnesses.iter();
        let works_there = harnesses.any(|one| self.harnesses.contains(one));
        if !works_there && !again && record.without_program.contains(name) {
            return false;
        }
        record.without_program.remove(name);
        let why = match signed(provider, machine, found).await {
            Ok(Signed::Out) => return true,
            Ok(Signed::In) => {
                record.told_to_set_up.remove(name);
                return false;
            }
            // Without a check nobody ever knows more.
            _ if matches!(found.check(provider).await, Ok(None)) => return true,
            Ok(Signed::Unknown) => {
                if !works_there {
                    record.without_program.insert(name.clone());
                    return false;
                }
                if !record.told_to_set_up.insert(name.clone()) && !again {
                    return false;
                }
                "its program there does not say whether somebody is signed in".to_owned()
            }
            Err(error) => format!(
                "it could not be told whether somebody is signed in there: {}",
                crate::cli::printable(&error)
            ),
        };
        eprintln!(
            "{}: {title}: {why}. So the one that your private machines share was not placed; each use tries \
             again",
            machine.name
        );
        false
    }

    /// Whether an agent that is about to be used there needs it.
    fn wants(&self, found: &found::Found) -> bool {
        let mut harnesses = found.told.harnesses.iter();
        harnesses.any(|one| self.wanted.contains(one))
    }

    fn to_offer(&self, found: &found::Found, lacks: String) -> ToOffer {
        ToOffer {
            found: found.clone(),
            lacks,
            own: None,
            is_private: self.limits.as_ref().is_some_and(Limits::is_private),
        }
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

/// Place one, and note it before, so that it is known whatever happens. When that fails, the machine
/// is asked what it has now. Returns the path of somebody's own file that is there in the place of one that
/// machines share.
pub async fn give(
    provider: &Provider<'_>,
    machine: &Machine,
    record: &mut Record,
    planned: &super::plan::Planned,
) -> Result<Option<String>, String> {
    let name = &planned.found.told.name;
    let before = record.sign_ins.get(name).cloned();
    let mut is_sent = false;
    let placed = place::place(provider, machine, planned, || {
        let may_have = place::Placed::unfinished(planned.way);
        record::note_sign_in(provider, machine, record, name, Some(&may_have))?;
        is_sent = true;
        Ok(())
    });
    let placed = placed.await;
    match placed {
        Ok(Came::Placed(placed)) => {
            record::note_sign_in(provider, machine, record, name, Some(&placed)).map(|()| None)
        }
        Ok(Came::Theirs(path)) => {
            record::note_sign_in(provider, machine, record, name, None).map(|()| Some(path))
        }
        Err(error) => {
            if is_sent && let Ok(mut there) = place::there(provider, machine).await {
                let mark = there.remove(name);
                let now = mark.map(|mark| place::Placed::of_mark(mark, before.as_ref()));
                record::note_sign_in(provider, machine, record, name, now.as_ref())?;
            }
            Err(error)
        }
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

/// Probe as the agent's user. Never suggest turning off isolation or escalating permissions.
async fn sandbox_warning(provider: &Provider<'_>, machine: &Machine) -> Option<&'static str> {
    let command = login(
        r#"
if [ "$(uname -s)" != Linux ]; then echo skip
elif codex sandbox linux -- /bin/true </dev/null >/dev/null 2>&1; then echo works
elif ! command -v bwrap >/dev/null; then echo missing
elif ! bwrap --ro-bind / / --unshare-user -- /bin/true </dev/null >/dev/null 2>&1; then echo denied
else echo failed
fi"#,
    );
    let result = crate::setup::remote_within(
        provider,
        machine,
        &command,
        std::time::Duration::from_secs(10),
    )
    .await;
    match result
        .as_ref()
        .ok()
        .and_then(|(output, _)| output.lines().last())
    {
        Some("skip" | "works") => None,
        Some("missing") => {
            Some("Codex sandbox failed and bwrap is missing. Install bubblewrap on the machine.")
        }
        Some("denied") => Some(
            "Codex sandbox failed and bubblewrap cannot create a user namespace. Check the machine's kernel and container restrictions.",
        ),
        _ => Some(
            "Could not verify the Codex sandbox. Run 'codex sandbox linux -- /bin/true' there for details.",
        ),
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn a_blocked_codex_sandbox_explains_the_namespace_failure() {
    let fleet = crate::fleet::Fleet::new(["web"]);
    fleet.program("web", "uname", "#!/bin/sh\necho Linux");
    fleet.program("web", "codex", "#!/bin/sh\nexit 1");
    fleet.program("web", "bwrap", "#!/bin/sh\nexit 1");
    let fakes = fleet.fakes();
    let providers = fakes.providers();
    let (provider, machine) = crate::find::find(&providers, "web").await.unwrap();
    let warning = sandbox_warning(provider, &machine).await.unwrap();
    assert!(warning.contains("namespace"));
    fleet.program("web", "codex", "#!/bin/sh\nexit 0");
    assert_eq!(sandbox_warning(provider, &machine).await, None);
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
    let noted = format!("{title} was installed by its own script");
    crate::setup::note(provider, machine, &noted).await?;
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
