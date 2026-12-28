//! `bcode machine size`: which sizes a machine can have, and giving it one by hand.
use crate::{
    carry,
    cli::{printable, status},
    config::Settings,
    ending,
    find::find,
    placement::{
        self,
        larger::{costs, described, hourly},
    },
    providers::{Provider, Providers},
    record::{self, Record},
    rest::{self, start_if_stopping},
    short::{Short, gigabytes},
    sizing::{AGAIN, Asked, Doing, Sizer, Sizes, Stand, Step},
    work,
};
use bcode_client::BcodeClient;
use bcode_machine_models::{Ability, Machine, MachineState};
use clap::Args;
use std::{fmt::Write as _, time::Duration};

#[derive(Debug, Args)]
pub struct Resize {
    /// The machine.
    name: String,
    /// The provider's name for the size. Without it, those that the machine can have are shown.
    size: Option<String>,
    /// Do not wait until its agents can stop.
    #[arg(long, requires = "size")]
    now: bool,
    /// Hours until it stops by itself [default: as long as it had left].
    #[arg(long, requires = "size")]
    hours: Option<f64>,
    /// Do not ask, whatever it costs or loses.
    #[arg(long, short, requires = "size")]
    yes: bool,
}

/// Who wants a size.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum By {
    #[default]
    User,
    /// An agent typed it, who cannot agree to what it costs.
    Agent,
    /// Nobody typed it, so that whoever uses the machine is not disturbed.
    Bcode,
}

/// How a size is changed.
#[derive(Clone, Copy, Debug, Default)]
pub struct How {
    pub now: bool,
    pub hours: Option<f64>,
    pub yes: bool,
    pub by: By,
}

impl How {
    /// As the command says that is running.
    #[must_use]
    pub fn typed(yes: bool) -> Self {
        Self {
            yes,
            by: if placement::is_agent() {
                By::Agent
            } else {
                By::User
            },
            ..Self::default()
        }
    }
}

pub async fn run(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    options: Resize,
) -> Result<(), String> {
    let (provider, machine) = find(providers, &options.name).await?;
    if provider.info.existing {
        return Err(format!(
            "{} is a computer of yours, whose size Bcode cannot change",
            machine.name
        ));
    }
    let sizer = Sizer {
        client,
        settings,
        provider,
    };
    let Some(size) = &options.size else {
        println!("{}", shown(sizer, &machine).await?);
        return Ok(());
    };
    let how = How {
        now: options.now,
        hours: options.hours,
        ..How::typed(options.yes)
    };
    let said = change(sizer, machine, size, how).await?;
    println!("{}: {said}", options.name);
    Ok(())
}

/// The size that a machine has, and those that it could have.
async fn shown(sizer: Sizer<'_, '_>, machine: &Machine) -> Result<String, String> {
    let provider = sizer.provider;
    let id = &provider.info.provider_id;
    let record = record::load(id, machine).unwrap_or_default();
    if machine.state == MachineState::Running
        && let Err(error) = work::look_at_use(provider, machine).await
    {
        eprintln!("{}: its real size is not known: {error}", machine.name);
    }
    let choice = Sizes::of(sizer.settings, provider, machine, &record).await?;
    let short = Short::load(id, &machine.id);
    let mut text = format!("{}: {}", machine.name, status(machine));
    if let Some(now) = &choice.now {
        let described = choice.find(now).map_or_else(|| now.clone(), described);
        let _ = write!(text, "\nsize\t{}", printable(&described));
    }
    let real = [(short.memory, "memory"), (short.disk, "disk")];
    let real: Vec<_> = (real.into_iter())
        .filter_map(|(bytes, what)| Some(format!("{} of {what}", gigabytes(bytes?))))
        .collect();
    if !real.is_empty() {
        let _ = write!(text, "\nreally has\t{}", real.join(", "));
    }
    let now = crate::cli::now();
    let off = machine.state != MachineState::Running;
    if let Some(noted) = crate::sizing::noted((id, &machine.name), &record, &short, off, now) {
        let _ = write!(text, "\nnow\t{}", printable(&noted));
    }
    for size in &choice.all {
        if choice.now.as_ref() == Some(&size.value) {
            continue;
        }
        let costs = hourly(&costs(size)).unwrap_or_else(|| "price not known".to_owned());
        let how = if choice.is_in_place(&size.value) {
            "same machine"
        } else {
            "new machine, to which its work moves"
        };
        let _ = write!(
            text,
            "\ncan be\t{}\t{costs}\t{how}",
            printable(&described(size))
        );
    }
    // It may tell more names than it describes.
    for name in choice
        .in_place
        .iter()
        .filter(|name| choice.find(name).is_none())
    {
        let _ = write!(
            text,
            "\ncan be\t{}\tprice not known\tsame machine",
            printable(name)
        );
    }
    if let Some(why) = &choice.why {
        let _ = write!(text, "\n{}", printable(why));
    }
    if choice.all.is_empty() && choice.in_place.is_empty() {
        let _ = write!(text, "\n{}", provider.says("it tells no other sizes"));
    }
    Ok(text)
}

/// Which sizes there are, for whoever named another one.
fn names(provider: &Provider<'_>, choice: &Sizes) -> String {
    let mut all: Vec<_> = choice.all.iter().map(|size| &*size.value).collect();
    for name in &choice.in_place {
        if !all.contains(&&**name) {
            all.push(name);
        }
    }
    if all.is_empty() {
        return provider.says("it tells no sizes");
    }
    format!("there are: {}", all.join(", "))
}

/// Give a machine this size, unless it has it. One that is off starts with it. A typed size is the
/// user's will, but what an agent types only asks when it may cost more.
///
/// # Errors
/// When there is no such size, when the user does not agree, or when it did not work. The machine is as
/// it was then.
pub async fn change(
    sizer: Sizer<'_, '_>,
    machine: Machine,
    to: &str,
    how: How,
) -> Result<String, String> {
    let provider = sizer.provider;
    let id = &provider.info.provider_id;
    let name = &machine.name;
    let record = record::load(id, &machine).unwrap_or_default();
    // One that waits for the next start can be another one.
    if (record.sizing.doing.as_ref()).is_some_and(|doing| !doing.is_off) {
        return Err(format!("{name} gets another size already"));
    }
    if record.moving.is_some()
        || record
            .took_over
            .as_ref()
            .is_some_and(|it| !it.untold.is_empty())
    {
        return Err(format!("the work of {name} moves on, so its size stays"));
    }
    start_if_stopping(provider, &machine).await?;
    let machine = provider.get(&machine.id).await?;
    let choice = Sizes::of(sizer.settings, provider, &machine, &record).await?;
    let runs = machine.state == MachineState::Running;
    if runs && choice.now.as_deref() == Some(to) {
        return Ok(format!("it has the size {to}"));
    }
    let size = choice.find(to);
    let in_place = choice.is_in_place(to) || choice.now.as_deref() == Some(to);
    if size.is_none() && !in_place {
        let there = names(provider, &choice);
        return Err(format!("{name} cannot have the size {to}; {there}"));
    }
    if !in_place && !runs {
        return Err(format!(
            "{name} cannot start with the size {to}, and its work can only move on while it runs"
        ));
    }
    let is_free = size.is_some_and(|size| choice.is_free(size));
    let asked = choice.question(provider, name, (to, !in_place), "");
    if !(is_free && in_place) {
        agrees(sizer, &machine, &record, &asked, how)?;
    }
    let abilities = [Ability::Stop, Ability::Start];
    if in_place {
        let needed = if runs {
            &abilities[..]
        } else {
            &abilities[1..]
        };
        for ability in needed {
            provider.able(*ability, None)?;
        }
        ending::agree_told(
            needed,
            ("Stop and start", "started again"),
            &[(provider, name)],
            how.yes,
        )?;
    }
    provider.has_no_broker(&machine.id).await?;
    let now = crate::cli::now();
    let before = record.sizing.doing.clone().unwrap_or_default();
    let doing = Doing {
        to: to.to_owned(),
        step: Step::Waits,
        place: asked.place,
        costs: asked.costs,
        // An agent does not know who else has it open.
        agreed: how.by == By::User,
        knows: how.yes && how.by != By::Agent,
        at_once: how.now,
        was_off: !runs,
        moves: !in_place,
        since: now,
        hours: how.hours,
        // Its agents may still have to hear of an earlier attempt.
        untold: before.untold,
        cut: before.cut,
        ended: before.ended,
        limited: before.limited,
        ..Doing::default()
    };
    let is_noted = sizer.found(&machine, &record, |sizing| {
        sizing.asks = None;
        sizing.problem = None;
        sizing.doing = Some(doing);
    })?;
    if !is_noted {
        return Err(changed(name));
    }
    finish(sizer, machine, to).await
}

/// Ask the user, unless they agreed already. What an agent types only leaves the question.
fn agrees(
    sizer: Sizer<'_, '_>,
    machine: &Machine,
    record: &Record,
    asked: &Asked,
    how: How,
) -> Result<(), String> {
    let (provider, name) = (sizer.provider, &machine.name);
    if how.by == By::Agent {
        let asks = Some(asked.clone());
        if !sizer.found(machine, record, |sizing| sizing.asks = asks)? {
            return Err(changed(name));
        }
        return Err(format!(
            "the user is asked first, as only they decide what it may cost. `bcode machine answer \
             {}/{name} {}` shows this question:\n{}",
            provider.info.provider_id, asked.id, asked.text
        ));
    }
    if how.yes {
        return Ok(());
    }
    if !provider.can_ask {
        return Err(format!(
            "{}\nIt keeps its size. If you mean it, add --yes.",
            asked.text
        ));
    }
    if ending::confirm(&asked.text)? {
        Ok(())
    } else {
        Err(format!("{name} keeps its size"))
    }
}

fn changed(name: &str) -> String {
    format!("{name}: something of it changed meanwhile, so nothing was done. Try again")
}

/// See a change through, which waits for the agents there.
async fn finish(sizer: Sizer<'_, '_>, machine: Machine, to: &str) -> Result<String, String> {
    let (provider, name) = (sizer.provider, machine.name.clone());
    let mut told = false;
    loop {
        let there = provider.get(&machine.id).await?;
        let stand = sizer.go_on(there, crate::cli::now()).await;
        // The background goes on with it, also when this command ends.
        carry::wake();
        let doing = record::load(&provider.info.provider_id, &machine)
            .and_then(|record| record.sizing.doing);
        let is_moving = doing.as_ref().is_some_and(|doing| doing.moves);
        match stand {
            Ok(Stand::Done(Ok(()))) => return Ok(format!("it has the size {to} now")),
            Ok(Stand::Done(Err(why))) => return Err(format!("{name}: {why}")),
            Ok(Stand::Waits) if is_moving => {
                return Ok(format!(
                    "a machine of the size {to} gets ready, and its work moves there then. See \
                     `bcode machine list`"
                ));
            }
            Ok(Stand::Waits) if doing.is_some_and(|doing| doing.is_off) => {
                return Ok(format!(
                    "it is off meanwhile, and gets the size {to} when it starts next"
                ));
            }
            Ok(Stand::Waits) => {
                if !told {
                    eprintln!(
                        "{name}: it stops when its agents have brought what they do to an end and \
                         nobody has it open, in {} minutes at the latest. That also goes on without \
                         this command",
                        crate::sizing::NOTICE / 60
                    );
                    told = true;
                }
                tokio::time::sleep(Duration::from_secs(AGAIN)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Give a machine that is to have a task this size first.
///
/// # Errors
/// As for [`change`].
pub async fn before_use(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: Machine,
    size: Option<&str>,
    how: How,
) -> Result<Machine, String> {
    let Some(size) = size else {
        return Ok(machine);
    };
    let sizer = Sizer {
        client,
        settings,
        provider,
    };
    let (id, name) = (machine.id.clone(), machine.name.clone());
    let said = change(sizer, machine, size, how).await?;
    eprintln!("{name}: {said}");
    let there = provider.get(&id).await?;
    if record::load(&provider.info.provider_id, &there).is_some_and(|it| it.sizing.doing.is_some())
    {
        return Err(format!(
            "{name}: its work moves on to another machine first. Try again once it is ready"
        ));
    }
    Ok(there)
}

/// Make a machine that grew for an earlier task smaller again for the next one, which needs less by
/// what is known. It stays as it is when that does not work.
///
/// # Errors
/// When it does not run any more.
pub async fn for_next_task(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: Machine,
    to: &str,
) -> Result<Machine, String> {
    let id = &provider.info.provider_id;
    let record = record::load(id, &machine).unwrap_or_default();
    let grew = placement::starts::Starts::here()
        .of_machine(id, &machine.id)
        .is_some_and(|start| start.grew);
    if !grew || machine.state != MachineState::Running || rest::of(provider, &machine).is_some() {
        return Ok(machine);
    }
    let Ok(choice) = Sizes::of(settings, provider, &machine, &record).await else {
        return Ok(machine);
    };
    let is_cheaper =
        choice.is_in_place(to) && choice.find(to).is_some_and(|size| choice.is_free(size));
    let harmless = [Ability::Stop, Ability::Start]
        .iter()
        .all(|ability| provider.able(*ability, None).is_ok() && provider.loses(*ability).is_none());
    if !is_cheaper || !harmless || choice.now.as_deref() == Some(to) {
        return Ok(machine);
    }
    eprintln!(
        "{}: it gets the size {to} again, which did for earlier tasks",
        machine.name
    );
    let sizer = Sizer {
        client,
        settings,
        provider,
    };
    let how = How {
        now: true,
        by: By::Bcode,
        ..How::default()
    };
    if let Err(error) = Box::pin(change(sizer, machine.clone(), to, how)).await {
        eprintln!("{error}");
    }
    provider.usable(provider.get(&machine.id).await?)
}
