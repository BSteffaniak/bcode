//! A machine that is there already, for the next task of its project. Nothing is taken that anybody
//! may still need: what a look does not tell counts as no.
use crate::{
    cli::{Create, now, printable, refresh_unused},
    config::{self, AgentConfig, Settings},
    find::Answers,
    look::{self, checkout},
    placement::{
        Search,
        decide::{Decision, Kind, Target},
        going::{self, For},
        repository,
        starts::{Start, Starts, State},
    },
    providers::Provider,
    record::{self, Claim, Record},
    resize, rest,
    setup::{self, login, remote, remote_within},
    unsaved,
    work::{IN_USE, LookedOver, MOST_SESSIONS},
};
use bcode_client::BcodeClient;
use bcode_machine_models::{Ability, CheckoutStatus, Machine, MachineState};
use futures_util::future::join_all;
use std::{collections::BTreeSet, fmt::Write as _, time::Duration};

/// How many machines that sleep are woken at most for one start.
const MOST_WOKEN: usize = 3;
/// How long a machine may take to tell what is on it. One that sleeps needs some of that to wake.
const LOOK_LIMIT: Duration = Duration::from_secs(45);
/// So much less than the hours that are needed still counts as enough, in seconds.
const ABOUT: u64 = 60;

/// Tells the process with this number from every other one that has or had it, also before the machine
/// started again: by when it began. It prints nothing where nobody can tell. With `may_be`, a script asks
/// whether process `$1` may still be the one that this told `$2` of. That sets `$is_sure` when it is for certain:
/// nobody may end it otherwise, nor take it for gone while it may be. There are no single quotes in it.
pub const WHICH_ONE: &str = r#"
which_one() {
    if [ -r "/proc/$1/stat" ]; then
        echo "$(cat /proc/sys/kernel/random/boot_id) $(sed "s/.*) //" "/proc/$1/stat" | cut -d " " -f 20)"
    else
        echo $(LC_ALL=C TZ=UTC0 ps -o lstart= -p "$1")
    fi 2>/dev/null
}
may_be() {
    is_sure=
    kill -0 "$1" 2>/dev/null || return 1
    is_now=$(which_one "$1")
    if [ "$2" = "$is_now" ]; then
        is_sure=1
    else
        [ -z "$2" ] || [ -z "$is_now" ]
    fi
}
"#;

/// The script that defines `marks`, which prints the commands of `bcode machine run` that still run there.
pub fn marks() -> String {
    format!("{WHICH_ONE}{}", include_str!("marks.sh"))
}

/// Tells which programs run there that somebody may still need.
const PROGRAMS: &str = include_str!("programs.sh");

/// Have a new machine remember which programs run there before anybody uses it, which are not those
/// of a task. One that cannot is not used again.
pub async fn note_programs(provider: &Provider<'_>, machine: &Machine) {
    let command = login(&format!("{PROGRAMS}\nnote_programs"));
    if let Err(error) = remote(provider, machine, &command, &[]).await {
        eprintln!(
            "{}: later tasks do not use it again, as it cannot tell what runs there: {}",
            machine.name,
            printable(&error)
        );
    }
}

/// The user's command line in the machine's login shell, which leaves a mark there for as long as it
/// runs, by its process. What it prints as errors ends as [`setup::login_shell_after`] says.
pub fn marked(command: &str) -> String {
    let mark = format!(
        "{WHICH_ONE}uses=\"$HOME/.local/state/bcode/uses\"; mkdir -p \"$uses\" 2>/dev/null && \
         echo \"$(date +%s) $(which_one $$)\" >\"$uses/$$\"; "
    );
    setup::login_shell_after(&mark, command)
}

/// The script that tells whether a machine can be used again.
pub fn script() -> String {
    format!(
        "{}\n{IN_USE}\n{}\n{PROGRAMS}\ncd || exit\nbegan=$(date +%s)\nno_requests=1\nelsewhere=all\n\
         in_use {MOST_SESSIONS}\nterminals\nsessions {MOST_SESSIONS}\nmarks\nprograms\n\
         look_at_checkouts\ntell end",
        look::SCRIPT,
        marks()
    )
}

/// What stands against using a machine again.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Against {
    text: String,
    /// Work there is nowhere else, so that the user wants to know where it is.
    is_unpushed: bool,
}

impl From<String> for Against {
    fn from(text: String) -> Self {
        Self {
            text,
            is_unpushed: false,
        }
    }
}

impl From<&str> for Against {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

/// What a look told against it, if anything.
fn judged(output: &str) -> Result<(), Against> {
    let told = LookedOver::read(output);
    let mut is_whole = false;
    let mut program = None;
    let mut left = Vec::new();
    for line in output.lines() {
        let Some(line) = line.strip_prefix("--- ") else {
            continue;
        };
        let (what, rest) = line.split_once(' ').unwrap_or((line, ""));
        match what {
            "end" => is_whole = true,
            "program" => program = Some(format!("a program runs there: {}", printable(rest))),
            "programs" => {
                program = program.or_else(|| Some("nobody knows which programs run there".into()));
            }
            "more" => left.push("more checkouts than could be looked at".to_owned()),
            "checkout" => match checkout(rest) {
                Some(one) => left.extend(left_in(&one)),
                None => left.push("a checkout that could not be read".to_owned()),
            },
            _ => {}
        }
    }
    let in_use = &told.in_use;
    if !in_use.working.is_empty() {
        return Err("an agent works there".into());
    }
    if !in_use.limited.is_empty() {
        return Err("an agent waits there for its usage limit".into());
    }
    if in_use.shown.is_some() {
        return Err("a session is open there".into());
    }
    if told.has_terminal {
        return Err("a terminal is open there".into());
    }
    if !told.commands.is_empty() {
        return Err("a command runs there".into());
    }
    if let Some(program) = program {
        return Err(program.into());
    }
    if !left.is_empty() {
        return Err(Against {
            text: format!("it has {}", left.join(", ")),
            is_unpushed: true,
        });
    }
    if !is_whole || !told.is_known {
        return Err("it did not tell everything that happens there".into());
    }
    Ok(())
}

/// What a checkout has that is nowhere else, for people.
fn left_in(one: &CheckoutStatus) -> Option<String> {
    let counts = [
        (one.unpushed_commits, "unpushed commit", "unpushed commits"),
        (
            one.uncommitted_files,
            "uncommitted file",
            "uncommitted files",
        ),
        (one.stashes, "stash", "stashes"),
    ];
    let mut counts: Vec<_> = counts
        .into_iter()
        .filter(|(count, ..)| *count > 0)
        .map(|(count, one, many)| format!("{count} {}", if count == 1 { one } else { many }))
        .collect();
    if counts.is_empty() && one.unread {
        counts.push("something that Git could not tell".to_owned());
    }
    (!counts.is_empty()).then(|| {
        let directory = printable(&one.directory);
        format!(
            "{} in {}",
            counts.join(" and "),
            unsaved::placed(&directory)
        )
    })
}

/// A machine that is there, with what is known of it here.
struct There<'b, 'a> {
    provider: &'b Provider<'a>,
    machine: Machine,
    record: Record,
    start: Option<Start>,
}

impl There<'_, '_> {
    /// Whether it is one of a target.
    fn is_at(&self, target: &Target) -> bool {
        if self.provider.info.provider_id != target.settings.provider {
            return false;
        }
        let its = (self.start.as_ref())
            .and_then(|start| start.commitment.target.as_ref())
            .or(self.record.target.as_ref());
        !target.is_configured || its == Some(&target.name)
    }

    fn sleeps(&self) -> bool {
        self.provider.is_asleep(&self.machine)
    }

    fn ends(&self) -> Option<u64> {
        let start = self.start.as_ref();
        let reserved = start.map(|start| start.commitment.ends());
        self.machine.stops_at.or(reserved)
    }

    /// Whether it may be taken at all for this work, without a look at it. One that is not for other
    /// reasons than these is not spoken of.
    fn may_be_taken(&self, fresh: &crate::cli::Fresh) -> Result<(), Against> {
        let is_unnamed = self.start.as_ref().is_some_and(|start| start.is_unnamed);
        if !self.record.reuse.unwrap_or(is_unnamed) {
            let told = if self.record.reuse == Some(false) {
                "it is not to be used again".to_owned()
            } else {
                let name = &self.machine.name;
                format!("you named it, and `bcode machine reuse {name}` allows it")
            };
            return Err(told.into());
        }
        let is_prepared = (self.start.as_ref()).is_some_and(|start| start.moves.is_some());
        if (self.record.sizing.doing.as_ref()).is_some_and(|doing| !doing.is_off) {
            return Err("it gets another size".into());
        }
        if self.record.moving.is_some() || self.record.left.is_some() || is_prepared {
            return Err("its work moves on".into());
        }
        // What one task was given stays with its machine. Without a record nobody knows what it was
        // set up with.
        let its = &self.record.agent;
        let is_alike = self.record.with == fresh.with
            && (*its == AgentConfig::default() || *its == fresh.agent)
            && self.record.instructions.is_empty()
            && !self.record.plain
            && self.record.claude == fresh.claude
            && self.record.ways == fresh.sign_in.iter().cloned().collect()
            && self.record.layer.as_deref().unwrap_or_default().is_empty();
        if !is_alike {
            return Err("it was set up in another way".into());
        }
        Ok(())
    }

    /// Whether it has what the work needs, by the size that it was made with.
    fn fits(&self, search: &Search<'_>, target: &Target) -> Result<(), Against> {
        let made_with = self.start.as_ref().and_then(|start| start.size.as_deref());
        if search.fits(target, made_with) {
            return Ok(());
        }
        Err("it is not known to have what the work needs".into())
    }
}

/// A machine that is used again.
pub struct Taken<'b, 'a> {
    pub provider: &'b Provider<'a>,
    pub machine: Machine,
    /// Nobody else takes it for as long.
    pub claim: Claim,
}

/// The machines that one start may use again. It remembers those that it looked at.
pub struct Again<'b, 'a> {
    there: Vec<There<'b, 'a>>,
    looked: BTreeSet<(String, String)>,
    woken: usize,
    /// Why each is not used, by its name.
    not: Vec<(String, Against)>,
}

/// Whether a start may take a machine that is there. What only a new one can be like is not looked
/// for.
pub fn is_wanted(settings: &Settings, arguments: &Create, profile: Option<&str>) -> bool {
    let fresh = &arguments.fresh;
    let is_allowed = (settings.unplaced(profile)).is_ok_and(|config| config.reuse != Some(false));
    arguments.may_reuse
        && !fresh.anew.new
        // Settings that only this command is given stay with the machine that it makes.
        && config::overrides().is_empty()
        && is_allowed
        && arguments.name.is_none()
        && fresh.copy_of.is_none()
        && fresh.snapshot.is_none()
        && !fresh.plain
        && fresh.project.is_none()
        && arguments.told.is_empty()
}

impl<'b, 'a> Again<'b, 'a> {
    /// Those of this project and profile, among all that providers list.
    pub fn new(answers: &Answers<'b, 'a>, profile: Option<&str>, project: Option<&str>) -> Self {
        // Outside of a checkout there is no project, and nothing is used again.
        let machines = project.map_or(&[][..], |_| &answers.machines);
        let starts = Starts::here().read().starts;
        let there = machines.iter().filter_map(|(provider, machine)| {
            let id = &provider.info.provider_id;
            let is_there = machine.state == MachineState::Running || provider.is_asleep(machine);
            let record = record::load(id, machine).filter(|_| is_there)?;
            let start = starts.iter().rfind(|start| {
                start.machine.as_deref() == Some(&*machine.id) && start.commitment.provider == *id
            });
            let its = record.origin.as_deref().and_then(repository);
            // One that is still being made belongs to its start.
            let is_ready = start.is_none_or(|start| start.state == State::Done);
            let is_alike = its.as_deref() == project && record.profile.as_deref() == profile;
            (is_ready && is_alike && !provider.info.existing).then(|| There {
                provider,
                machine: machine.clone(),
                record,
                start: start.cloned(),
            })
        });
        let mut there: Vec<_> = there.collect();
        // The one with the most time left comes first, and any that is awake before all that sleep.
        there.sort_by_key(|one| (one.sleeps(), std::cmp::Reverse(one.ends())));
        Self {
            there,
            looked: BTreeSet::new(),
            woken: 0,
            not: Vec::new(),
        }
    }

    /// The first machine that can be used, going through the places by their rank. Nothing when a new
    /// machine comes before that.
    pub async fn take(
        &mut self,
        client: &BcodeClient,
        settings: &Settings,
        search: &Search<'_>,
        fresh: &crate::cli::Fresh,
    ) -> Option<Taken<'b, 'a>> {
        for (target, has_room, size) in places(search) {
            let mut at: Vec<_> = (0..self.there.len())
                .filter(|at| self.there[*at].is_at(&target))
                .filter(|at| {
                    let one = &self.there[*at];
                    let id = &one.provider.info.provider_id;
                    self.looked.insert((id.clone(), one.machine.id.clone()))
                })
                .collect();
            self.leave_out(&mut at, |one| {
                one.may_be_taken(fresh)?;
                one.fits(search, &target)
            });
            self.leave_out_busy(&mut at).await;
            for at in at {
                let one = &self.there[at];
                if one.sleeps() {
                    if self.woken == MOST_WOKEN {
                        break;
                    }
                    self.woken += 1;
                }
                let harness = fresh.agent.harness();
                let taken = try_one(client, settings, search, one, (&target, &size), harness);
                match Box::pin(taken).await {
                    Ok(taken) => return Some(taken),
                    Err(against) => self.note(at, against),
                }
            }
            if has_room {
                return None;
            }
        }
        None
    }

    /// Say of the first that stays behind with work that is nowhere else.
    pub fn tell_unpushed(&mut self) {
        for (name, against) in &mut self.not {
            // Once is enough.
            if std::mem::take(&mut against.is_unpushed) {
                eprintln!(
                    "{name} is not used again: {}. `bcode machine open {name}` goes there",
                    against.text
                );
            }
        }
    }

    fn note(&mut self, at: usize, against: Against) {
        let name = self.there[at].machine.name.clone();
        self.not.push((name, against));
    }

    fn leave_out(
        &mut self,
        at: &mut Vec<usize>,
        judge: impl Fn(&There<'b, 'a>) -> Result<(), Against>,
    ) {
        at.retain(|at| match judge(&self.there[*at]) {
            Ok(()) => true,
            Err(against) => {
                self.note(*at, against);
                false
            }
        });
    }

    /// Look at several that are awake at once first, so that those in use cost no time one by one.
    async fn leave_out_busy(&mut self, at: &mut Vec<usize>) {
        let awake: Vec<_> = (at.iter().copied())
            .filter(|at| !self.there[*at].sleeps())
            .collect();
        if awake.len() < 2 {
            return;
        }
        let looks = awake.iter().map(|at| look_at(&self.there[*at]));
        let looks = join_all(looks).await;
        for (one, look) in awake.into_iter().zip(looks) {
            if let Err(against) = look {
                at.retain(|at| *at != one);
                self.note(one, against);
            }
        }
    }

    /// What keeps the machines of this project from being used again, for people. One that sleeps is
    /// not looked at for that, as it would wake.
    pub async fn told(&mut self, search: &Search<'_>, fresh: &crate::cli::Fresh) -> String {
        let mut could = Vec::new();
        for (target, ..) in places(search) {
            let mut at: Vec<_> = (0..self.there.len())
                .filter(|at| self.there[*at].is_at(&target))
                .collect();
            self.leave_out(&mut at, |one| {
                one.may_be_taken(fresh)?;
                one.fits(search, &target)
            });
            for at in at {
                let one = &self.there[at];
                let name = one.machine.name.clone();
                if one.sleeps() {
                    could.push(format!("{name} sleeps, and is looked at once it is woken"));
                } else if let Err(against) = look_at(one).await {
                    self.note(at, against);
                } else {
                    could.push(format!("{name} is idle, and everything there is pushed"));
                }
            }
        }
        if self.there.is_empty() {
            return "no machine of this project is there".to_owned();
        }
        let mut text = if could.is_empty() {
            "no machine of this project is idle".to_owned()
        } else {
            format!("used again before a new one: {}", could.join("; "))
        };
        for (at, (name, why)) in self.not.iter().enumerate() {
            let sign = if at > 0 || !could.is_empty() {
                ';'
            } else {
                ':'
            };
            let _ = write!(text, "{sign} {name}: {}", why.text);
        }
        text
    }
}

/// The places in their order, with whether each has room for a new machine. One that is only full may
/// still have a machine that can be used again.
fn places(search: &Search<'_>) -> Vec<(Target, bool, String)> {
    let ledger = search.starts.read();
    let decision = search.decide(&ledger);
    let is_full = |decision: &Decision, name: &str| {
        let mut removed = decision.removed.iter();
        removed.any(|one| {
            one.target.name == name && matches!(one.reason.kind, Kind::Limit { .. } | Kind::Full)
        })
    };
    let has_room = |name: &str| decision.ranked.iter().any(|one| one.target.name == name);
    let ranked = search.decide_without_limits(&ledger).ranked.into_iter();
    ranked
        .map(|one| (one.target, one.size.value))
        .filter(|(target, _)| has_room(&target.name) || is_full(&decision, &target.name))
        .map(|(target, size)| {
            let has_room = has_room(&target.name);
            (target, has_room, size)
        })
        .collect()
}

async fn look_at(one: &There<'_, '_>) -> Result<(), Against> {
    let command = login(&script());
    let answer = remote_within(one.provider, &one.machine, &command, LOOK_LIMIT);
    let (output, _) = answer
        .await
        .map_err(|error| Against::from(printable(&error)))?;
    judged(&output)
}

/// About how long that is.
fn in_words(seconds: u64) -> String {
    let left = seconds.div_ceil(60);
    match (left / 60, left % 60) {
        (0, minutes) => format!("{minutes} minutes"),
        (1, 0..15) => "1 hour".to_owned(),
        (hours, 0..45) => format!("{hours} hours"),
        (hours, _) => format!("{} hours", hours + 1),
    }
}

/// Claim a machine, see to its time, and look at it. Whatever is against it leaves it as it was.
async fn try_one<'b, 'a>(
    client: &BcodeClient,
    settings: &Settings,
    search: &Search<'_>,
    one: &There<'b, 'a>,
    (target, suits): (&Target, &str),
    harness: Option<&str>,
) -> Result<Taken<'b, 'a>, Against> {
    let provider = one.provider;
    let id = &*provider.info.provider_id;
    let claim = record::claim(id, &one.machine.id).ok_or("another start takes it")?;
    // Whoever comes from this computer from now on knows that it is used.
    if rest::unused(id, &one.machine.id).is_none() {
        return Err("a command of this computer uses it".into());
    }
    let used = rest::using(id, &one.machine.id, &one.machine.name).await;
    // The one before may have ended meanwhile.
    let start = one.start.as_ref();
    let start = start.and_then(|_| Starts::here().of_machine(id, &one.machine.id));
    let hours = target.hours.unwrap_or(search.question.need.hours);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // It was checked.
    let seconds = (hours * 3600.0) as u64;
    let until = now() + seconds;
    let sleeps = one.sleeps();
    let falls_asleep = (start.as_ref()).is_some_and(|it| it.ends.as_deref() == Some(going::SLEEPS));
    let lasts = !sleeps && one.ends().is_some_and(|ends| ends + ABOUT >= until);
    let can_extend = provider.able(Ability::Extend, Some(seconds)).is_ok();
    if !lasts && !can_extend && !falls_asleep {
        return Err("its time is too short, and it cannot get more".into());
    }
    // What it takes is reserved before it wakes.
    let reserved = if lasts {
        None
    } else {
        let config = &settings.placement;
        let reserved = going::reserve_within(config, provider, &one.machine, until);
        Some(reserved.await.map_err(Against::from)?)
    };
    let mut has_time = false;
    let done = async {
        look_at(one).await?;
        let machine = if lasts {
            one.machine.clone()
        } else if can_extend {
            let given = provider.extend(&one.machine.id, seconds).await;
            let given = given.map_err(Against::from)?;
            has_time = true;
            given
        } else {
            one.machine.clone()
        };
        if falls_asleep {
            let told = going::tell_end(
                provider,
                &machine,
                one.ends().filter(|_| lasts).unwrap_or(until),
            );
            told.await.map_err(Against::from)?;
        }
        provider.usable(machine).map_err(Against::from)
    };
    let machine = match done.await {
        Ok(machine) => machine,
        Err(against) => {
            // What the service gave it costs what it costs, whatever failed after that.
            if let Some(reserved) = reserved.filter(|_| !has_time) {
                reserved.take_back();
            }
            // A connection could keep it awake.
            provider.leave(&one.machine.id);
            return Err(against);
        }
    };
    let (_, machine) = rest::keep_running(provider, &machine, For::Agent)
        .await
        .map_err(Against::from)?;
    let refreshed = refresh_unused(client, settings, provider, &machine, harness);
    if let Err(error) = Box::pin(refreshed).await {
        provider.leave(&one.machine.id);
        return Err(Against::from(printable(&error)));
    }
    let left = if lasts {
        one.ends().unwrap_or(until)
    } else {
        until
    };
    let left = in_words(left.saturating_sub(now()));
    let size = start
        .and_then(|start| start.size)
        .filter(|size| !size.is_empty());
    let size = size.map_or_else(String::new, |size| format!(", {size}"));
    let whose = if target.is_configured {
        format!("{} on {}", id, target.name)
    } else {
        id.to_owned()
    };
    eprintln!(
        "{} ({}) again: idle, everything pushed, {left} left",
        machine.name,
        printable(&format!("{whose}{size}"))
    );
    // Nothing on this computer uses it but this.
    drop(used);
    let smaller = resize::for_next_task(client, settings, provider, machine, suits);
    let machine = Box::pin(smaller).await?;
    Ok(Taken {
        provider,
        machine,
        claim,
    })
}
