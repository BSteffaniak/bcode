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
    record,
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

/// How a size is changed.
#[derive(Clone, Copy, Debug, Default)]
pub struct How {
    pub now: bool,
    pub hours: Option<f64>,
    pub yes: bool,
    /// An agent typed it, who cannot agree to what it costs.
    pub by_agent: bool,
}

impl How {
    /// As the command says that is running.
    #[must_use]
    pub fn typed(yes: bool) -> Self {
        Self {
            yes,
            by_agent: placement::is_agent(),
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
    if let Some(noted) = crate::sizing::noted(id, &machine.name, &record, &short, now) {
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
    let mut record = record::load(id, &machine).unwrap_or_default();
    if record.sizing.doing.is_some() {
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
    let compared = size.map_or_else(
        || "What that costs is not known.".to_owned(),
        |size| choice.compared(size),
    );
    let moves = if in_place {
        ""
    } else {
        " Its work moves on to a new machine for that, and this one is deleted. What Git ignores, such \
         as builds, does not move."
    };
    let question = format!("{name}: give it the size {to}? {compared}{moves}");
    if !(is_free && in_place || how.yes && !how.by_agent) {
        if how.by_agent {
            record.sizing.asks = Some(Asked {
                to: to.to_owned(),
                moves: !in_place,
                text: printable(&question),
                why: String::new(),
            });
            record::save(provider, &machine, &record)?;
            return Err(format!(
                "{name}: the user is asked first, as only they decide what it may cost. {compared} \
                 `bcode machine answer {id}/{name}` shows the question"
            ));
        }
        if provider.can_ask && !ending::confirm(&question)? {
            return Err(format!("{name} keeps its size"));
        }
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
    record.sizing.asks = None;
    record.sizing.problem = None;
    record.sizing.doing = Some(Doing {
        to: to.to_owned(),
        step: Step::Waits,
        agreed: true,
        at_once: how.now,
        was_off: !runs,
        moves: !in_place,
        since: now,
        hours: how.hours,
        ..Doing::default()
    });
    record::save(provider, &machine, &record)?;
    finish(sizer, machine, to).await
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
        let is_moving = record::load(&provider.info.provider_id, &machine)
            .and_then(|record| record.sizing.doing)
            .is_some_and(|doing| doing.moves);
        match stand {
            Ok(Stand::Done(Ok(()))) => return Ok(format!("it has the size {to} now")),
            Ok(Stand::Done(Err(why))) => return Err(format!("{name}: {why}")),
            Ok(Stand::Waits) if is_moving => {
                return Ok(format!(
                    "a machine of the size {to} gets ready, and its work moves there then. See \
                     `bcode machine list`"
                ));
            }
            Ok(Stand::Waits) => {
                if !told {
                    eprintln!(
                        "{name}: it stops when its agents have brought what they do to an end, in {} \
                         minutes at the latest. That also goes on without this command",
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
        ..How::default()
    };
    if let Err(error) = Box::pin(change(sizer, machine.clone(), to, how)).await {
        eprintln!("{error}");
    }
    provider.usable(provider.get(&machine.id).await?)
}
