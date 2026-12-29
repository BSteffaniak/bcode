//! Going on with the work of machines that end, by itself or when asked.
//!
//! A machine saves its work alone. Moving it on takes the user's sign-ins, so that is for this
//! computer: a process in the background waits until a machine is about to end. When this computer
//! was off then, it goes on with what the machine saved last.
use crate::{
    cli::{Continue, Create, Fresh, Typed, create, now, settings_of},
    config::{MachinesConfig, Settings},
    credentials::{self, Slot},
    find::{Answers, Looked, Purpose, find, look_up},
    next,
    placement::{
        going::For,
        starts::{Next, Starts},
    },
    providers::{Provider, Providers},
    record::{self, Named, Record, Stage},
    rest,
    sign_ins::rules::Way,
    stores,
    work::{self, Work},
};
use bcode_client::BcodeClient;
use bcode_machine_models::Machine;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    process::Stdio,
    time::Duration,
};

/// How long the work of a machine that ended is kept, in seconds.
const ENDED_LAST: u64 = 30 * 24 * 60 * 60;
/// Seconds after its end in which work still moves on by itself. Later it would be a surprise.
const LATE: u64 = 24 * 60 * 60;
/// Set for the process that waits, and for what it starts.
const WATCHED: &str = "BCODE_MACHINE_WATCH";
const POLL: Duration = Duration::from_secs(20);
/// Seconds between two looks at what became of starts whose command ended.
const SETTLE_EVERY: u64 = 10 * 60;
/// How many processes see to starts at once. Each does so with all that nobody else works on.
const MOST_SETTLING: usize = 4;
/// Longest pause between attempts that fail, in seconds.
const LONGEST_PAUSE: u64 = 15 * 60;

/// Have the machine save its work from now on, if it should. It is used without that when it
/// fails, so that is only told.
pub async fn keep_work(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
) {
    if let Err(error) = try_to_keep(client, settings, provider, machine).await {
        eprintln!(
            "{}: its work is not saved for when it ends: {error}",
            machine.name
        );
    }
    let rests = rest::note(settings, provider, machine, now());
    let watched = rests.and_then(|rests| if rests { start_watch() } else { Ok(()) });
    if let Err(error) = watched {
        eprintln!(
            "{}: it does not stop by itself when nothing happens there: {error}",
            machine.name
        );
    }
}

/// Whether work is saved: as it is configured, and otherwise where a machine can go for good.
fn saves_work(config: &MachinesConfig, provider: &Provider<'_>) -> bool {
    let can_go = provider.info.disposable || provider.may_be_reclaimed();
    config.save_work.unwrap_or(can_go)
}

async fn try_to_keep(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<(), String> {
    let info = &provider.info;
    let (record, config) = settings_of(settings, provider, machine)?;
    let Some(mut record) = record else {
        return Ok(());
    };
    if info.existing || !saves_work(&config, provider) {
        return Ok(());
    }
    let store = stores::choose(client, settings.store.as_deref()).await?;
    // Nobody asked for it, and the machine keeps its disk unless its service takes it back.
    if store.is_none() && config.save_work.is_none() && !info.disposable {
        return Ok(());
    }
    let store = store.ok_or("that needs a store, such as `bcode s3-store login` sets up")?;
    record.work = Some(work::keep(&store, provider, machine).await?);
    // One that can start again has its work.
    record.moves_on = info.disposable && config.auto_continue != Some(false);
    record::save(provider, machine, &record)?;
    if record.moves_on {
        start_watch()?;
    }
    let old = now().saturating_sub(ENDED_LAST);
    for (work, _) in record::with_work() {
        if work.provider == info.provider_id && work.ends < old {
            forget_work(client, settings, &work).await?;
        }
    }
    Ok(())
}

/// Have a machine save its work, as that is to move on now.
///
/// # Errors
/// When no store is ready, or the machine cannot do it.
pub async fn saves_from_now(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<Work, String> {
    let store = stores::choose(client, settings.store.as_deref()).await?;
    let store = store.ok_or("that needs a store, such as `bcode s3-store login` sets up")?;
    work::keep(&store, provider, machine).await
}

/// Delete saved work and what this computer remembers of its machine.
pub async fn forget_work(
    client: &BcodeClient,
    settings: &Settings,
    work: &Work,
) -> Result<(), String> {
    if let Some(store) = stores::choose(client, settings.store.as_deref()).await? {
        store
            .delete(vec![work.file.clone(), work.in_use_file()])
            .await?;
    }
    record::forget(&work.provider, &work.machine)
}

/// The machines that ended and left saved work, the last to end first. One whose provider cannot
/// be asked may still be there.
pub async fn ended(answers: &Answers<'_, '_>) -> Vec<(Work, Record)> {
    let mut left = Vec::new();
    for (work, record) in record::with_work() {
        let mut providers = answers.providers.iter();
        let Some(provider) = providers.find(|provider| provider.info.provider_id == work.provider)
        else {
            continue;
        };
        let is_there = (answers.machines.iter())
            .any(|(owner, machine)| std::ptr::eq(*owner, *provider) && machine.id == work.machine);
        let is_gone = !is_there
            && (answers.is_whole(provider)
                || provider.info.problem.is_none()
                    && matches!(provider.look_up(&work.machine).await, Ok(None)));
        if is_gone {
            left.push((work, record));
        }
    }
    left
}

/// The work of a machine that ended, the first of those that are given. Only its provider is asked.
/// One that cannot tell stops this, so that older work is not taken for it.
async fn ended_work(
    providers: &Providers<'_>,
    named: Named<'_>,
    works: Vec<(Work, Record)>,
) -> Result<Option<(Work, Record)>, String> {
    for (work, record) in works {
        if !named.did(&work) {
            continue;
        }
        let owner = match &record.plugin {
            Some(plugin) => providers.of(plugin).await,
            None => owner_of(providers, &work).await?,
        };
        // One that is disabled or not set up has no machines here.
        let Some(owner) = owner.filter(|owner| !owner.info.not_set_up) else {
            continue;
        };
        let there = match owner.problem() {
            Some(problem) => Err(problem),
            None => owner.look_up(&work.machine).await,
        };
        match there {
            Ok(None) => return Ok(Some((work, record))),
            Ok(Some(_)) => {}
            Err(problem) => return Err(untold(&work, &problem)),
        }
    }
    Ok(None)
}

/// The provider of work whose record does not tell the plugin, unless that is disabled.
async fn owner_of<'a, 'b>(
    providers: &'b Providers<'a>,
    work: &Work,
) -> Result<Option<&'b Provider<'a>>, String> {
    let all = providers.all().await;
    let owner = all
        .iter()
        .find(|owner| owner.info.provider_id == work.provider);
    if let Some(owner) = owner {
        return Ok(Some(owner));
    }
    // It may be one that did not even tell its identifier.
    let silent = all.iter().find(|owner| !owner.is_described);
    silent
        .and_then(|owner| owner.problem())
        .map_or(Ok(None), |problem| Err(untold(work, &problem)))
}

fn untold(work: &Work, problem: &str) -> String {
    let Work { name, provider, .. } = work;
    format!(
        "{name} saved work on {provider}, which cannot tell now whether that machine ended:\n\
         {problem}\nTry again later. If you mean a machine of another provider, name both, as in \
         PROVIDER/{name}. `bcode machine forget {provider}/{name}` deletes the work."
    )
}

/// Where the work of a machine goes on: the new machine, as the user would name it. Without a name
/// for it, one that was named with its provider stays there, unless another is chosen.
fn target_of(arguments: &Continue) -> String {
    match (&arguments.target, &arguments.provider) {
        (Some(target), _) => target.clone(),
        (None, Some(provider)) => format!("{provider}/{}", Named::new(&arguments.name).name),
        (None, None) => arguments.name.clone(),
    }
}

/// Continue the work of one machine on another.
pub async fn go_on(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    arguments: Continue,
) -> Result<(), String> {
    let store = stores::choose(client, settings.store.as_deref())
        .await?
        .ok_or("saved work is in a store, and none is ready")?;
    let name = &arguments.name;
    let gone = ended_work(providers, Named::new(name), record::with_work()).await?;
    let has_ended = gone.is_some();
    let (work, mut record) = match gone {
        Some(gone) => gone,
        None => running(providers, name, arguments.target.is_some()).await?,
    };
    if has_ended {
        // What the background would do, the user does. That goes on, whatever becomes of the machine
        // that was made for it.
        let gives_up = next::give_up(client, settings, providers, &work.provider, &work.machine);
        if let Err(error) = gives_up.await {
            eprintln!("{error}");
            // It is given up later, and must not get the work too until then.
            record.moves_on = false;
            record::save_for(&work, &record)?;
        }
    }
    let target = target_of(&arguments);
    if Named::new(&target).provider.is_some() {
        // It stays with the provider that was named.
        record.typed = None;
    }
    let there = match look_up(providers, &target, Purpose::Use).await? {
        Looked::Found(..) => true,
        Looked::Missing(_) => false,
    };
    if !there {
        let mut asked = arguments.clone();
        let new = Named::new(&target);
        // Its project and size are for the provider it was on.
        if let Some(provider) = new.provider.filter(|provider| *provider != work.provider) {
            asked.provider = Some(provider.to_owned());
        }
        let mut new = like(settings, &record, &work, asked, new.name.to_owned());
        // What follows needs the machine.
        new.by.never_waits = true;
        Box::pin(create(client, providers, settings, new)).await?;
    }
    let (owner, machine) = find(providers, &target).await?;
    let (_used, machine) = rest::keep_running(owner, &machine, For::Agent).await?;
    let there = (owner, &machine);
    let failed = put_back(&store, &work, there, &target)
        .await
        .map_err(|error| {
            format!("{error}\nTry again with `bcode machine continue {name} --as {target}`.")
        })?;
    // It may have been made for this, or for other work, and must not be given up any more.
    Starts::here().has_work(&owner.info.provider_id, &machine.id)?;
    if !failed.is_empty() {
        return Err(lacking(&target, &failed));
    }
    if has_ended {
        if let Some(in_use) = &record.moving {
            let mut new = record::load(&owner.info.provider_id, &machine).unwrap_or_default();
            new.shown = in_use.shown;
            record::save(owner, &machine, &new)?;
            work::resume(owner, &machine, &in_use.working).await?;
            if !in_use.limited.is_empty() {
                // It goes on with these by itself.
                work::start_bcode(owner, &machine).await?;
            }
        }
        // The new machine has saved the same before this is gone.
        let mut new = record::load(&owner.info.provider_id, &machine).unwrap_or_default();
        if all_saved(owner, &machine, &mut new).await? {
            forget_work(client, settings, &work).await?;
        } else {
            // It went on, so it does not again by itself.
            let mut old = record;
            old.moves_on = false;
            old.moving = None;
            old.resting = None;
            record::save_for(&work, &old)?;
            eprintln!("{target}: what {name} saved is kept too");
        }
    }
    eprintln!("{target}: see its sessions with `bcode machine sessions {target}`");
    Ok(())
}

/// Put saved work onto a machine, which the user knows as `target`. Returns the checkouts for which
/// that failed.
pub async fn put_back(
    store: &stores::Store<'_>,
    work: &Work,
    (owner, machine): (&Provider<'_>, &Machine),
    target: &str,
) -> Result<Vec<String>, String> {
    let name = &work.name;
    let restored = work::restore(store, work, owner, machine)
        .await
        .map_err(|error| {
            format!("{target} did not get the work of {name}, which is still saved: {error}")
        })?;
    for path in &restored.checkouts {
        eprintln!("{target}: ~/{path} is as it was");
    }
    if !restored.unsaved.is_empty() {
        eprintln!(
            "{target}: {} may lack files or changes, which {name} could not save",
            work::in_home(&restored.unsaved)
        );
    }
    if let Some(home) = &restored.missing_home {
        eprintln!("{target}: sessions will not find their directories, which were in {home}");
    }
    Ok(restored.failed)
}

pub fn lacking(target: &str, failed: &[String]) -> String {
    format!(
        "{target}: could not put back {}. What was saved of it is there in ~/unrestored.",
        failed.join(", ")
    )
}

/// Have a machine save its work now. Returns whether that was everything in its checkouts, and tells
/// what was not when that changed.
pub async fn all_saved(
    owner: &Provider<'_>,
    machine: &Machine,
    record: &mut Record,
) -> Result<bool, String> {
    let unsaved = work::save_now(owner, machine).await?;
    if record.unsaved != unsaved {
        if !unsaved.is_empty() {
            eprintln!(
                "{}: could not save everything in {}, such as files of another user",
                machine.name,
                work::in_home(&unsaved)
            );
        }
        record.unsaved = unsaved;
        record::save(owner, machine, record)?;
    }
    Ok(record.unsaved.is_empty())
}

/// The work of a machine that is still there, saved just now.
async fn running(
    providers: &Providers<'_>,
    name: &str,
    has_target: bool,
) -> Result<(Work, Record), String> {
    let (owner, machine) = find(providers, name).await?;
    let known = || record::load(&owner.info.provider_id, &machine).unwrap_or_default();
    let Some(work) = known().work else {
        return Err(format!("{name} does not save its work"));
    };
    if !has_target {
        return Err(format!(
            "{name} is still there; name the new machine with --as"
        ));
    }
    let (_used, machine) = rest::keep_running(owner, &machine, For::Moment).await?;
    // That may have changed it.
    let mut record = record::load(&owner.info.provider_id, &machine).unwrap_or_default();
    all_saved(owner, &machine, &mut record).await?;
    Ok((work, record))
}

/// What makes a machine like the one that was recorded, but for what is asked for.
pub fn like(
    settings: &Settings,
    record: &Record,
    work: &Work,
    asked: Continue,
    name: String,
) -> Create {
    let is_there = |name: &String| {
        let placement = &settings.placement;
        placement.targets.contains_key(name) || placement.groups.contains_key(name)
    };
    // The limits of its target count the next one too.
    let its = its_target(settings, record, &work.provider);
    let same_place = || Typed {
        provider: its.is_none().then(|| work.provider.clone()),
        target: its.clone(),
        project: record.project.clone(),
        ..Typed::default()
    };
    // Without anything typed, the rules decide again. A size or project of one provider is not for
    // another.
    let typed = match (&asked.provider, &record.typed) {
        (Some(_), _) => Typed::default(),
        (None, typed) if asked.stays_there => Typed {
            need: typed.as_ref().map_or_default(|typed| typed.need.clone()),
            ..same_place()
        },
        (None, Some(typed)) if typed.target.as_ref().is_none_or(is_there) => typed.clone(),
        (None, _) => same_place(),
    };
    let fresh = Fresh {
        profile: record.profile.clone(),
        with: record.with.clone(),
        plain: record.plain,
        size: asked.size.or(typed.size),
        project: asked.project.or(typed.project),
        provider: asked.provider.or(typed.provider),
        target: typed.target,
        need: typed.need,
        hours: asked.hours.or(record.hours),
        claude: record.claude,
        sign_in: record.ways.clone().into_iter().collect(),
        agent: record.agent.clone(),
        yes: asked.yes,
        ..Fresh::default()
    };
    Create {
        name: Some(name),
        fresh,
        told: record.instructions.clone(),
        layer: record.layer.clone(),
        harnesses: record.harnesses.clone(),
        may_copy: allowed_copies(record),
        origin: record.origin.clone(),
        most: asked.most,
        ..Create::default()
    }
}

/// The target that a machine was made at, if that is still one of its provider.
pub fn its_target(settings: &Settings, record: &Record, provider: &str) -> Option<String> {
    record.target.clone().filter(|name| {
        let target = settings.placement.targets.get(name);
        target.is_some_and(|target| target.provider == provider)
    })
}

/// The sign-ins of which a machine was allowed a copy. The one that goes on with its work may have
/// them too.
pub fn allowed_copies(record: &Record) -> BTreeSet<String> {
    let placed = record.sign_ins.iter();
    let copied = placed.filter(|(_, placed)| placed.way == Some(Way::Copy));
    let copied = copied.map(|(name, _)| name.clone());
    let github = credentials::has_copy(record, Slot::Github);
    let github = github.then(|| Slot::Github.kind().to_owned());
    let mut all: BTreeSet<_> = copied.chain(record.may_copy.iter().cloned()).collect();
    all.extend(github);
    all
}

/// Whether work waits that moves on by itself.
fn is_waiting(work: &Work, record: &Record, next: &Next, now: u64) -> bool {
    let end = (record.resting.as_ref()).map_or(work.ends, |resting| resting.until.max(work.ends));
    if record.sizing.moves().is_some() || record.stage() == Stage::Left {
        return true;
    }
    // One that waits for its machine goes on however long that takes.
    record.moves_on && (now < end + LATE || next.is_coming() || matches!(next, Next::Ready(_)))
}

/// Whether this is that process, or was started by it, so that nobody typed the command.
pub fn is_background() -> bool {
    std::env::var_os(WATCHED).is_some()
}

/// Start the process that moves work on when there is some to wait for. It may have ended since,
/// as with this computer.
pub fn wake() {
    let waits = || {
        let now = now();
        let ledger = Starts::here().read();
        let moves = |(work, record): &(Work, Record)| {
            let next = ledger.next_of(&work.provider, &work.machine);
            is_waiting(work, record, &next, now)
        };
        record::with_work().iter().any(moves)
            || (record::known_all().iter()).any(|(_, record)| rest::is_watched(record, now))
            || Starts::here().need_care(now)
            || !Starts::here().to_end(now).is_empty()
    };
    // What that process starts must not start another one.
    if !is_background()
        && waits()
        && let Err(error) = start_watch()
    {
        eprintln!("{error}");
    }
}

/// Whether a pause of at most `longest` seconds is over that was to last until then. One that would
/// last longer began before the clock was set back.
const fn is_over(until: u64, longest: u64, clock: u64) -> bool {
    clock >= until || until > clock + longest
}

/// Have a process look at what waits now. Returns whether it does.
pub fn look_now() -> bool {
    start(&["machine", "settle"]).is_ok_and(|()| !cfg!(test))
}

/// Start the process that moves work on, unless it runs.
fn start_watch() -> Result<(), String> {
    start(&["machine", "watch"])
        .map_err(|error| format!("its work will not move on by itself: {error}"))
}

/// Start Bcode in the background, with this command.
fn start(words: &[&str]) -> std::io::Result<()> {
    // The program of a test runs tests, whatever it is told.
    if cfg!(test) {
        return Ok(());
    }
    let log = record::directory().join("watch.log");
    let log = OpenOptions::new().create(true).append(true).open(log)?;
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .args(words)
        .env(WATCHED, "1")
        // It goes on for the user, also when an agent's command started it.
        .env_remove("BCODE_SESSION_ID")
        .current_dir(std::path::MAIN_SEPARATOR_STR)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    outlive_terminal(&mut command);
    command.spawn().map(drop)
}

/// Closing the terminal does not end what `command` starts.
fn outlive_terminal(command: &mut std::process::Command) {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    // A console without a window, which what it starts shares. Without any, each of those would
    // open a window.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        command,
        0x0800_0000 | 0x0000_0200, // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
    );
    #[cfg(not(any(unix, windows)))]
    let _ = command;
}

/// Move the work of every machine on that is about to end, and stop those whose agents all wait for
/// a usage limit until it is reset. Also finds out what became of starts whose command ended. Returns
/// when there is nothing of that.
pub async fn watch() -> Result<(), String> {
    let error = |error: std::io::Error| error.to_string();
    let lock = File::create(record::directory().join("watch.lock")).map_err(error)?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    let program = std::env::current_exe().map_err(error)?;
    let mut running = Running::default();
    // When to look again at what became of starts.
    let mut settles = 0;
    // What sees to starts may set a machine up, so that nothing waits for it.
    let mut settling: Vec<tokio::process::Child> = Vec::new();
    loop {
        // Time goes on while this computer sleeps, so this looks at the clock.
        let clock = now();
        running.collect(clock);
        let tasks = tasks(&running.looked, clock);
        // An update replaced the program: the next one started takes over.
        let has_starts = Starts::here().need_care(clock);
        if tasks.is_empty() && running.is_empty() && !has_starts || !program.exists() {
            return Ok(());
        }
        settling.retain_mut(|one| matches!(one.try_wait(), Ok(None)));
        let is_late = is_over(settles, SETTLE_EVERY, clock) || Starts::here().has_left(clock);
        let is_due = has_starts && is_late;
        if is_due && settling.len() < MOST_SETTLING {
            settles = clock + SETTLE_EVERY;
            // What it could not find out, the next one does.
            let settle = tokio::process::Command::new(&program)
                .args(["machine", "settle"])
                .spawn();
            settling.extend(settle);
        }
        for (due, task) in tasks {
            if clock >= due {
                running.begin(&program, due, task, clock);
            }
        }
        tokio::time::sleep(POLL).await;
    }
}

/// A command for one machine: what it does, and the words that name the machine.
pub type Task = [String; 3];

/// What there is to do for machines, now or later, with when. `looked` is when each running one was
/// last looked at for usage limits.
pub fn tasks(looked: &BTreeMap<String, u64>, clock: u64) -> Vec<(u64, Task)> {
    let ledger = Starts::here().read();
    let hand_over = |provider: String, machine: String| ["hand-over".to_owned(), provider, machine];
    let mut tasks = Vec::new();
    for (work, record) in record::with_work() {
        let next = ledger.next_of(&work.provider, &work.machine);
        if is_waiting(&work, &record, &next, clock) {
            let at = next::moves_at(&work, &record, &next, clock);
            tasks.push((at, hand_over(work.provider, work.machine)));
        }
    }
    // The machine before these was deleted.
    let orphans = Starts::here().orphans().into_iter();
    tasks.extend(orphans.map(|moves| (0, hand_over(moves.provider, moves.machine))));
    let known = record::known_all().into_iter();
    tasks.extend(known.filter_map(|(known, record)| {
        if !rest::is_watched(&record, clock) {
            return None;
        }
        let last = looked.get(&known.id).filter(|last| **last <= clock);
        let at = rest::due(&record, last.copied());
        Some((at, ["rest".to_owned(), known.plugin?, known.id]))
    }));
    let ending = Starts::here().to_end(clock).into_iter();
    tasks.extend(ending.map(|one| (one.at, ["end".to_owned(), one.provider, one.machine])));
    tasks
}

/// How many machines are seen to at once.
const MOST_AT_ONCE: usize = 8;

/// The commands that run now, each for another machine: one that takes long holds up no other, whose
/// time may be over meanwhile.
#[derive(Default)]
struct Running {
    of: Vec<(Task, tokio::process::Child)>,
    /// When to try again after a failure, and how long to wait after another one.
    failed: BTreeMap<String, (u64, u64)>,
    /// When each running machine was last looked at for usage limits.
    looked: BTreeMap<String, u64>,
}

impl Running {
    const fn is_empty(&self) -> bool {
        self.of.is_empty()
    }

    /// Whether a task waits after a failure. One that is due since for another reason does not.
    fn is_paused(&self, task: &Task, due: u64, clock: u64) -> bool {
        let failed = self.failed.get(&task.join(" "));
        failed.is_some_and(|(again, pause)| {
            due + pause <= *again && !is_over(*again, LONGEST_PAUSE, clock)
        })
    }

    fn begin(&mut self, program: &std::path::Path, due: u64, task: Task, clock: u64) {
        let is_seen_to = self.of.iter().any(|(other, _)| other[2] == task[2]);
        if is_seen_to || self.of.len() >= MOST_AT_ONCE || self.is_paused(&task, due, clock) {
            return;
        }
        // A process of its own starts the daemon when needed.
        let begun = tokio::process::Command::new(program)
            .arg("machine")
            .args(&task)
            .spawn();
        match begun {
            Ok(child) => self.of.push((task, child)),
            Err(_) => self.fails(&task, clock),
        }
    }

    fn fails(&mut self, task: &Task, clock: u64) {
        let key = task.join(" ");
        let pause = self
            .failed
            .get(&key)
            .map_or(30, |(_, pause)| (pause * 2).min(LONGEST_PAUSE));
        self.failed.insert(key, (clock + pause, pause));
    }

    /// Note what came of those that are done.
    fn collect(&mut self, clock: u64) {
        for (task, mut child) in std::mem::take(&mut self.of) {
            match child.try_wait() {
                Ok(None) => self.of.push((task, child)),
                Ok(Some(status)) if status.success() => {
                    self.failed.remove(&task.join(" "));
                    let [kind, _, machine] = task;
                    if kind == "rest" {
                        self.looked.insert(machine, clock);
                    }
                }
                _ => self.fails(&task, clock),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::AgentConfig,
        find::tests::{Fake, Fakes, machine},
        placement::starts::Start,
    };

    #[tokio::test]
    async fn work_is_saved_where_a_machine_can_go_for_good() {
        let saves = async |disposable, reclaims, save_work| {
            let fake = Fake {
                disposable,
                reclaims,
                ..Fake::default()
            };
            let config = MachinesConfig {
                save_work,
                ..MachinesConfig::default()
            };
            let fakes = Fakes::new([("one", fake)]);
            let providers = fakes.providers();
            let one = providers.named("one").await.expect("provider");
            saves_work(&config, one)
        };
        assert!(!saves(false, None, None).await);
        assert!(saves(true, None, None).await);
        assert!(saves(false, Some("idle"), None).await);
        assert!(!saves(false, Some("idle"), Some(false)).await);
        assert!(saves(false, None, Some(true)).await);
    }

    #[tokio::test]
    async fn older_work_is_not_taken_for_work_that_cannot_be_told_about() {
        let work = |provider: &str, id: &str, plugin: Option<&str>| {
            let work = Work {
                provider: provider.to_owned(),
                machine: id.to_owned(),
                name: "web".to_owned(),
                ..Work::default()
            };
            let record = Record {
                plugin: plugin.map(str::to_owned),
                ..Record::default()
            };
            (work, record)
        };
        let ended = async |fakes: &Fakes, name: &str, works| {
            let found = ended_work(&fakes.providers(), Named::new(name), works).await;
            found.map(|found| found.map(|(work, _)| work.machine))
        };
        let both = |plugin| vec![work("one", "new", plugin), work("one", "old", plugin)];
        for plugin in [Some("plugin.one"), None] {
            let works = Fakes::new([("one", Fake::default())]);
            let found = ended(&works, "web", both(plugin)).await;
            assert_eq!(found, Ok(Some("new".to_owned())));

            // One request fails, or the provider as a whole.
            let once = Fake {
                fails_for: Some("new"),
                ..Fake::default()
            };
            let always = Fake {
                fails: Some("no answer"),
                ..Fake::default()
            };
            for fails in [once, always] {
                let fakes = Fakes::new([("one", fails), ("two", Fake::default())]);
                let error = ended(&fakes, "web", both(plugin)).await;
                assert!(error.expect_err("not told").contains("no answer"));
                let two = Some("plugin.two");
                let works = vec![work("one", "new", plugin), work("two", "other", two)];
                assert!(ended(&fakes, "web", works.clone()).await.is_err());
                let found = ended(&fakes, "two/web", works).await;
                assert_eq!(found, Ok(Some("other".to_owned())));
            }

            // One that is not used any more is not waited for.
            let unused = Fake {
                not_set_up: true,
                ..Fake::default()
            };
            let fakes = Fakes::new([("one", unused)]);
            assert_eq!(ended(&fakes, "web", both(plugin)).await, Ok(None));
        }
    }

    #[tokio::test]
    async fn a_terminal_follows_work_on_its_provider() {
        let has = |id| Fake {
            machines: vec![machine(id, "web")],
            ..Fake::default()
        };
        let fakes = Fakes::new([("one", has("new")), ("two", has("other"))]);
        let providers = fakes.providers();
        let one = providers.of("plugin.one").await.expect("provider");
        let followed = next::follow(&providers, one, &machine("old", "web")).await;
        let name = "one/web".to_owned();
        assert_eq!(followed, Ok(Some(next::Followed { name, shown: None })));
        let two = providers.of("plugin.two").await.expect("provider");
        let followed = next::follow(&providers, two, &machine("other", "web")).await;
        assert_eq!(followed, Ok(None), "it is still the same machine");
    }

    #[test]
    fn work_is_saved_before_the_end_whatever_failed_shortly_before() {
        let work = Work {
            ends: 10_000,
            ..Work::default()
        };
        // Nothing is noted when the provider did not answer.
        let record = Record::default();
        let ready = Next::Ready(Box::new(Start::new("web-m2", 0)));
        let due = |clock| next::moves_at(&work, &record, &ready, clock);
        let task = || ["hand-over".to_owned(), "one".to_owned(), "a".to_owned()];
        let mut running = Running::default();
        for clock in [9_000, 9_030, 9_090, 9_210, 9_450] {
            assert!(!running.is_paused(&task(), due(clock), clock), "{clock}");
            running.fails(&task(), clock);
            assert!(running.is_paused(&task(), due(clock + 1), clock + 1));
        }
        assert!(running.is_paused(&task(), due(9_759), 9_759));
        assert!(!running.is_paused(&task(), due(9_760), 9_760));
        running.fails(&task(), 9_761);
        assert!(running.is_paused(&task(), due(9_762), 9_762));
    }

    #[test]
    fn work_goes_on_where_it_was_named() {
        let continued = |name: &str, target: Option<&str>, provider: Option<&str>| {
            target_of(&Continue {
                name: name.to_owned(),
                target: target.map(str::to_owned),
                provider: provider.map(str::to_owned),
                ..Continue::default()
            })
        };
        assert_eq!(continued("web", None, None), "web");
        assert_eq!(continued("one/web", None, None), "one/web");
        assert_eq!(continued("one/web", None, Some("two")), "two/web");
        assert_eq!(continued("one/web", Some("api"), Some("two")), "api");
    }

    #[test]
    fn the_copy_for_github_that_a_machine_has_is_allowed_for_the_next_one() {
        let holds = |tokens: &[&str]| {
            let tokens = tokens
                .iter()
                .map(|it| credentials::Secret::new(it).fingerprint());
            Record {
                sent: Some("x".to_owned()),
                holds: [("github".to_owned(), tokens.collect())].into(),
                ..Record::default()
            }
        };
        let is_allowed = |record: &Record| allowed_copies(record).contains("github");
        let made = credentials::Secret::new("gho_made_for_machines");
        Slot::Github.save(&made).expect("saved");
        assert!(is_allowed(&holds(&["gho_here"])));
        assert!(!is_allowed(&holds(&["gho_made_for_machines"])));
        assert!(!is_allowed(&holds(&[])));
        // An earlier version did not note which it had.
        let earlier = Record {
            sent: Some("x".to_owned()),
            ..Record::default()
        };
        assert!(is_allowed(&earlier) && !is_allowed(&Record::default()));
    }

    #[test]
    fn a_machine_that_takes_over_is_like_the_one_before_it() {
        let record = Record {
            profile: Some("docs".to_owned()),
            target: Some("near".to_owned()),
            with: vec!["tools".to_owned()],
            instructions: vec!["Told on the command line.".to_owned()],
            layer: Some("one = 1".to_owned()),
            agent: AgentConfig {
                harness: Some("tool".to_owned()),
                ..AgentConfig::default()
            },
            ..Record::default()
        };
        let work = Work {
            provider: "one".to_owned(),
            ..Work::default()
        };
        let next = |settings: &Settings, asked: Continue| {
            like(settings, &record, &work, asked, "next".to_owned())
        };
        let usual = next(&Settings::default(), Continue::default());
        let place = |new: &Create| (new.fresh.target.clone(), new.fresh.provider.clone());
        let one = Some("one".to_owned());
        assert_eq!(place(&usual), (None, one.clone()), "it is gone by now");
        // The limits of its target count it, unless it goes elsewhere.
        let with = |provider: &str| {
            Settings::of(&format!(
                "[placement.targets.near]\nprovider = \"{provider}\""
            ))
        };
        let there = next(&with("one"), Continue::default());
        assert_eq!(place(&there), (Some("near".to_owned()), None));
        let moved = next(&with("two"), Continue::default());
        assert_eq!(place(&moved), (None, one));
        let two = Some("two".to_owned());
        let asked = Continue {
            provider: two.clone(),
            ..Continue::default()
        };
        assert_eq!(place(&next(&with("one"), asked)), (None, two));
        // Of a later version, which tells what the user typed: that, or whatever the rules say then.
        let typed = |typed: Typed| Record {
            typed: Some(typed),
            project: Some("of one".to_owned()),
            ..record.clone()
        };
        let goes = |record: &Record| {
            let asked = Continue::default();
            let new = like(&with("one"), record, &work, asked, "next".to_owned());
            assert_eq!(new.fresh.project, None, "that is for its provider");
            place(&new)
        };
        assert_eq!(goes(&typed(Typed::default())), (None, None));
        let near = Typed {
            target: Some("near".to_owned()),
            ..Typed::default()
        };
        assert_eq!(goes(&typed(near)), (Some("near".to_owned()), None));
        let next = usual;
        assert_eq!(next.fresh.profile, record.profile);
        assert_eq!(next.fresh.with, record.with);
        assert_eq!(next.told, record.instructions);
        assert_eq!(next.layer, record.layer);
        assert_eq!(next.fresh.agent, record.agent);
        assert!(next.task.is_none(), "its sessions go on instead");
        assert_eq!(next.fresh.provider.as_deref(), Some("one"));
    }
}
