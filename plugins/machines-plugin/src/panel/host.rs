//! What the panel needs, from the machines commands and what they reach.
use super::{
    act,
    events::Bridges,
    talk::brief,
    transcript::{self, Elsewhere},
    watch::{Called, Known, Watch},
    work::Works,
};
use crate::{
    care::amounts,
    choose::One,
    claude::write_private,
    cli::{DEFAULT_HOURS, replaced_by_sync},
    config::Settings,
    copy, credentials,
    placement::repository,
    record,
};
use bcode_machine_models::{Ability, SnapshotState};
use bcode_machines_ui::{
    Cancel, ComponentTheme, Feed, FeedEvent, FeedState, HostError, HostFuture, HostTask,
    MachinesHost, Outcome, Progress, Redraw, Transcript,
    models::{
        Choice, Choices, Command, Configured, Conversation, Credential, Direction, Ending, Fleet,
        MachineKey, Notes, Replaced, SessionKey, Snapshot,
    },
    run::{ExternalCommand, Handoff},
};
use bcode_session_models::SessionId;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

/// How long the providers may take to tell their snapshots.
const SNAPSHOTS_LIMIT: Duration = Duration::from_secs(20);
/// How long a machine may take to tell what a copy or the settings would replace.
const REPLACED_LIMIT: Duration = Duration::from_mins(1);
/// Lines of what a provider wrote down that are shown.
const LOG_LINES: u32 = 200;

/// Where sessions and shells are shown.
pub enum Door {
    /// On the panel's own terminal, which it leaves meanwhile.
    Terminal(Handoff),
    /// Somewhere else, because the terminal belongs to Bcode.
    Elsewhere,
}

type Shared<T> = Arc<Mutex<T>>;

/// The panel's host.
pub struct Host {
    watch: Arc<Watch>,
    bridges: Arc<Bridges>,
    works: Arc<Works>,
    runtime: tokio::runtime::Handle,
    theme: Shared<(ComponentTheme, u64)>,
    redraw: Shared<Option<Redraw>>,
    door: Door,
    /// The snapshots that were found last, until they are looked up again.
    snapshots: Shared<Vec<Snapshot>>,
}

impl Host {
    pub fn new(runtime: tokio::runtime::Handle, door: Door) -> Self {
        Self {
            watch: Arc::default(),
            bridges: Arc::default(),
            works: Arc::default(),
            runtime,
            theme: Arc::new(Mutex::new((ComponentTheme::default(), 0))),
            redraw: Arc::default(),
            door,
            snapshots: Arc::default(),
        }
    }

    /// What is under way.
    pub fn works(&self) -> Arc<Works> {
        Arc::clone(&self.works)
    }

    /// Show another theme.
    pub fn present(&self, theme: &ComponentTheme) {
        self.presenter()(*theme);
    }

    /// What shows another theme, also from elsewhere.
    pub fn presenter(&self) -> impl Fn(ComponentTheme) + Send + Sync + 'static {
        let shown = Arc::clone(&self.theme);
        let redraw = self.redraw();
        move |theme| {
            let mut shown = shown.lock().unwrap_or_else(PoisonError::into_inner);
            if shown.0 == theme {
                return;
            }
            *shown = (theme, shown.1 + 1);
            drop(shown);
            if let Some(redraw) = redraw() {
                redraw();
            }
        }
    }

    fn redraw(&self) -> impl Fn() -> Option<Redraw> + Send + Sync + 'static {
        let redraw = Arc::clone(&self.redraw);
        move || {
            redraw
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }
    }

    /// The same, after which the machine is looked at for a while.
    fn attended(
        &self,
        machine: MachineKey,
        shown: HostFuture<Option<String>>,
    ) -> HostFuture<Option<String>> {
        let watch = Arc::clone(&self.watch);
        Box::pin(async move {
            let result = shown.await;
            watch.attend(&machine);
            watch.look_again();
            result
        })
    }

    /// Do this with a machine until the user comes back, and with no other one.
    fn show_machine(&self, key: MachineKey, arguments: &[&str]) -> HostFuture<Option<String>> {
        self.watch.attend(&key);
        let shown = match self.watch.called(&key) {
            Ok(called) => self.show(&called, arguments),
            Err(error) => return Box::pin(async { Err(HostError::failed(error)) }),
        };
        self.attended(key, shown)
    }

    /// Show `bcode machine` with these arguments until the user comes back.
    fn show(&self, called: &Called, arguments: &[&str]) -> HostFuture<Option<String>> {
        let name = called.name.clone();
        let mut words = vec!["machine".to_owned(), called.only.clone()];
        words.retain(|word| !word.is_empty());
        words.extend(arguments.iter().map(|word| (*word).to_owned()));
        words.push(name.clone());
        match &self.door {
            Door::Terminal(terminal) => {
                let program = match std::env::current_exe() {
                    Ok(program) => program,
                    Err(error) => {
                        return Box::pin(async move { Err(HostError::failed(error.to_string())) });
                    }
                };
                let shown = terminal.run(ExternalCommand {
                    program,
                    args: words,
                });
                Box::pin(async move {
                    let result = shown.await;
                    // It has told on the terminal what went wrong, which the panel then covers.
                    result
                        .map(|()| None)
                        .map_err(|_| HostError::failed(format!("{name}: it ended with a failure")))
                })
            }
            Door::Elsewhere => {
                // Whoever types it knows the machine by its name.
                let typed = words
                    .iter()
                    .filter(|word| !called.is_name || **word != called.only)
                    // Only for a terminal that closes then.
                    .filter(|word| **word != credentials::THEN_WAIT);
                let typed: Vec<_> = typed.map(|word| crate::setup::quote(word)).collect();
                let typed = format!("bcode {}", typed.join(" "));
                Box::pin(async move { beside(&name, &words, &typed).await })
            }
        }
    }
}

fn has_tmux() -> bool {
    std::env::var_os("TMUX").is_some_and(|session| !session.is_empty())
}

/// Show it in another window where that is possible, and otherwise tell how to.
async fn beside(name: &str, words: &[String], command: &str) -> Result<Option<String>, HostError> {
    if !has_tmux() {
        return Err(HostError::failed(format!(
            "this terminal is Bcode's. Run this in another one: {command}"
        )));
    }
    let program = std::env::current_exe().map_err(|error| HostError::failed(error.to_string()))?;
    let output = tokio::process::Command::new("tmux")
        .args(["new-window", "-n", name, "--"])
        .arg(program)
        .args(words)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|error| HostError::failed(format!("could not run tmux: {error}")))?;
    if output.status.success() {
        return Ok(Some("shown in a new tmux window".to_owned()));
    }
    let reason = brief(&String::from_utf8_lossy(&output.stderr), 200);
    Err(HostError::failed(format!("tmux: {reason}. Run {command}")))
}

impl MachinesHost for Host {
    fn layout_file(&self) -> Option<std::path::PathBuf> {
        Some(record::directory().join("panels.toml"))
    }

    fn theme(&self) -> ComponentTheme {
        self.theme.lock().unwrap_or_else(PoisonError::into_inner).0
    }

    fn theme_generation(&self) -> u64 {
        self.theme.lock().unwrap_or_else(PoisonError::into_inner).1
    }

    fn keymap_overrides(&self) -> BTreeMap<String, BTreeMap<String, String>> {
        let config = bcode_config::load_config();
        config.map_or_default(|config| config.tui.keybindings.scopes.into_iter().collect())
    }

    fn now(&self) -> u64 {
        crate::cli::now()
    }

    fn subscribe_fleet(&self) -> Result<Feed<Fleet>, HostError> {
        let (sender, feed) = Feed::channel();
        let watch = Arc::clone(&self.watch);
        self.runtime.spawn(watch.follow(sender, self.redraw()));
        Ok(feed)
    }

    fn subscribe_conversation(&self, session: SessionKey) -> Result<Feed<Conversation>, HostError> {
        let id = identifier(&session).ok_or_else(|| HostError::failed("this is no session"))?;
        let (sender, feed) = Feed::channel();
        let watch = Arc::clone(&self.watch);
        self.runtime
            .spawn(watch.follow_conversation(session.machine, id, sender, self.redraw()));
        Ok(feed)
    }

    fn open_transcript(&self, session: SessionKey) -> Result<Box<dyn Transcript>, Option<String>> {
        let lender = bcode_plugin_sdk::tui::transcript::lender();
        let lender = lender.ok_or_else(|| Some("this Bcode cannot draw more here".to_owned()))?;
        let elsewhere = Elsewhere {
            bridges: Arc::clone(&self.bridges),
            watch: Arc::clone(&self.watch),
            session: identifier(&session).ok_or(None)?,
            machine: session.machine,
            reads: Arc::default(),
        };
        let transcript = transcript::open(&*lender, elsewhere, &self.runtime, self.redraw());
        Ok(Box::new(transcript))
    }

    fn refresh(&self, everything: bool) {
        if everything {
            self.watch.look_at_all();
        } else {
            self.watch.renew();
        }
    }

    fn subscribe_choices(&self) -> Result<Feed<Choices>, HostError> {
        let (sender, feed) = Feed::channel();
        let (watch, redraw) = (Arc::clone(&self.watch), self.redraw());
        let kept = Arc::clone(&self.snapshots);
        self.runtime.spawn(async move {
            let tell = async |event| {
                let told = sender.send(event).await.is_ok();
                if told && let Some(redraw) = redraw() {
                    redraw();
                }
                told
            };
            match Settings::load() {
                Ok(settings) => {
                    let origin = crate::cli::origin().await;
                    let project = origin.as_deref().and_then(project);
                    let repository = origin.as_deref().and_then(repository);
                    let known = watch.read(|seen| makers(&seen.providers));
                    let mut choices = Choices {
                        project,
                        last_provider: last_provider(),
                        snapshots: kept.lock().unwrap_or_else(PoisonError::into_inner).clone(),
                        ..choices(&settings, repository.as_deref(), &known)
                    };
                    // Providers may take long to tell their snapshots, and nobody waits for that.
                    if !tell(FeedEvent::Snapshot(choices.clone())).await {
                        return;
                    }
                    let found = snapshots(&watch).await;
                    if found != choices.snapshots {
                        kept.lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .clone_from(&found);
                        choices.snapshots = found;
                        tell(FeedEvent::Snapshot(choices)).await;
                    }
                }
                Err(reason) => {
                    tell(FeedEvent::State(FeedState::Stale { reason })).await;
                }
            }
            // What was told holds for as long as somebody follows it.
            sender.closed().await;
        });
        Ok(feed)
    }

    fn losses(&self, machine: MachineKey, ending: Ending) -> HostFuture<Vec<String>> {
        let watch = Arc::clone(&self.watch);
        Box::pin(async move {
            losses(&watch, &machine, ending)
                .await
                .map_err(HostError::failed)
        })
    }

    fn replaced(&self, command: Command) -> HostFuture<Replaced> {
        let watch = Arc::clone(&self.watch);
        Box::pin(async move {
            let looks = replaced(&watch, command);
            let told = tokio::time::timeout(REPLACED_LIMIT, looks).await;
            told.unwrap_or_else(|_| Err("it did not tell in time".to_owned()))
                .map_err(HostError::failed)
        })
    }

    fn carry_out(
        &self,
        command: Command,
        progress: Progress,
        cancel: Cancel,
    ) -> HostFuture<Outcome> {
        let watch = Arc::clone(&self.watch);
        if let Command::Create(new) = command.clone().plain().0
            && let Some(provider) = &new.provider
        {
            note_provider(provider);
        }
        // Nothing is lost when nobody hears how a check went.
        let needs_us = !matches!(command, Command::Check { .. });
        let work = (self.works).begin(act::title(&watch, &command), needs_us);
        Box::pin(async move {
            let done = act::carry_out(&watch, &work, command, &progress, cancel).await;
            if let Err(reason) = &done {
                work.failed(reason);
            }
            done.map_err(HostError::failed)
        })
    }

    fn open_session(&self, session: SessionKey) -> HostFuture<Option<String>> {
        let option = format!("--session={}", session.session);
        self.show_machine(session.machine, &["open", &option])
    }

    fn can_open(&self) -> bool {
        matches!(self.door, Door::Terminal(_)) || has_tmux()
    }

    fn open_machine(&self, machine: MachineKey) -> HostFuture<Option<String>> {
        self.show_machine(machine, &["open"])
    }

    fn open_shell(&self, machine: MachineKey) -> HostFuture<Option<String>> {
        self.show_machine(machine, &["shell"])
    }

    fn sign_in(&self, provider: String) -> HostFuture<Option<String>> {
        let called = Called {
            name: provider,
            is_name: true,
            only: String::new(),
        };
        self.show(&called, &["login"])
    }

    fn credentials(&self) -> HostFuture<Vec<Credential>> {
        let watch = Arc::clone(&self.watch);
        Box::pin(async move { credentials(&watch).await.map_err(HostError::failed) })
    }

    fn replace_credential(&self, kind: String) -> HostFuture<Option<String>> {
        self.show(
            &of_kind(kind),
            &["credentials", "replace", credentials::THEN_WAIT],
        )
    }

    fn give_credential(&self, kind: String) -> HostFuture<Option<String>> {
        self.show(
            &of_kind(kind),
            &["credentials", "give", credentials::THEN_WAIT],
        )
    }

    fn notes(&self, machine: MachineKey) -> HostFuture<Notes> {
        let watch = Arc::clone(&self.watch);
        Box::pin(async move { notes(&watch, &machine).await.map_err(HostError::failed) })
    }

    fn spawn(&self, task: HostTask) {
        self.runtime.spawn(task);
    }

    fn request_redraw(&self) {
        if let Some(redraw) = self.redraw()() {
            redraw();
        }
    }

    fn connect_redraw(&self, redraw: Redraw) {
        *self.redraw.lock().unwrap_or_else(PoisonError::into_inner) = Some(redraw);
    }
}

fn identifier(session: &SessionKey) -> Option<SessionId> {
    session.session.parse().ok()
}

/// The name of a repository, by its address.
fn project(address: &str) -> Option<String> {
    let address = address.trim_end_matches('/').trim_end_matches(".git");
    let name = address.rsplit(['/', ':']).next()?;
    (!name.is_empty()).then(|| name.to_owned())
}

/// A provider that makes machines, and whether that works now.
#[derive(Clone, Debug)]
struct Maker {
    id: String,
    name: String,
    ready: bool,
}

fn makers(providers: &[Known]) -> Vec<Maker> {
    let makers = providers.iter().filter(|one| !one.info.existing);
    let makers = makers.map(|one| Maker {
        id: one.info.provider_id.clone(),
        name: one.info.display_name.clone(),
        ready: one.info.problem.is_none(),
    });
    makers.collect()
}

/// What the settings say about new machines of each kind at each provider, for work on this
/// repository.
fn configured(settings: &Settings, repository: Option<&str>, makers: &[Maker]) -> Vec<Configured> {
    let profiles = settings.profiles().map(|(name, _)| Some(name));
    let only = makers.iter().filter(|one| one.ready).count() == 1;
    let mut configured = Vec::new();
    for profile in profiles.chain([None]) {
        let place = settings.usual_place(profile, repository);
        let leads_to = settings.providers_of(&place);
        let targets = place.0.iter();
        let targets: Vec<_> = targets
            .flat_map(|name| settings.placement.targets_of(name))
            .collect();
        for maker in makers {
            // It is named only where the settings may lead to another one. Without any, the only
            // one is taken.
            let named = if leads_to.is_empty() {
                !(only && maker.ready)
            } else {
                leads_to.iter().any(|id| *id != maker.id)
            };
            // The general size is not for a target.
            let is_elsewhere = named || place.0.is_some();
            let Ok(placed) = settings.placed(profile, &maker.id, false, is_elsewhere) else {
                continue;
            };
            let mut there = targets.iter().filter(|(_, one)| one.provider == maker.id);
            let size = match (there.next(), there.next()) {
                (None, _) => placed.size,
                (Some((_, target)), None) => match target.size.list() {
                    [] => placed.size,
                    [only] => Some(only.clone()),
                    // Among several, what the work needs decides.
                    _ => None,
                },
                (Some(_), Some(_)) => None,
            };
            configured.push(Configured {
                profile: profile.map(str::to_owned),
                provider: maker.id.clone(),
                size,
                hours: placed.hours.unwrap_or(DEFAULT_HOURS),
                named,
            });
        }
    }
    configured
}

/// Where the provider is kept that was chosen last for a new machine.
fn last_file() -> std::path::PathBuf {
    record::directory().join("last-provider")
}

fn last_provider() -> Option<String> {
    let provider = std::fs::read_to_string(last_file()).ok()?;
    Some(provider.trim().to_owned()).filter(|provider| !provider.is_empty())
}

/// Remember it for the next machine. It is only a suggestion, so nothing fails without it.
fn note_provider(provider: &str) {
    if last_provider().as_deref() != Some(provider) {
        let _ = write_private(&last_file(), provider);
    }
}

fn choices(settings: &Settings, repository: Option<&str>, makers: &[Maker]) -> Choices {
    let mut harnesses = BTreeSet::new();
    let usual = settings.unplaced(None).ok();
    harnesses.extend(usual.and_then(|usual| usual.agent.harness().map(str::to_owned)));
    let own = Choice {
        value: "none".to_owned(),
        label: "Bcode's own agent".to_owned(),
        about: None,
    };
    let profile = settings.profile(None).ok().flatten();
    let place = settings.usual_place(profile.as_deref(), repository);
    let mut leads_to = settings.providers_of(&place).into_iter();
    let usual_provider = leads_to.next().filter(|_| leads_to.next().is_none());
    Choices {
        usual_provider: usual_provider.map(str::to_owned),
        last_provider: None,
        configured: configured(settings, repository, makers),
        project: None,
        profiles: settings
            .profiles()
            .map(|(name, _)| {
                let provider = settings.unplaced(Some(name)).ok();
                let provider = provider.and_then(|placed| placed.provider).map(|id| {
                    let known = makers.iter().find(|one| one.id == id);
                    format!("for {}", known.map_or(&*id, |one| &*one.name))
                });
                let about = provider.into_iter();
                let about: Vec<_> = (about.chain(settings.profile_layers(Some(name)))).collect();
                let choice = Choice::plain(name);
                if about.is_empty() {
                    choice
                } else {
                    choice.about(about.join(", "))
                }
            })
            .collect(),
        usual_profile: settings
            .profiles()
            .find_map(|(name, usual)| usual.then(|| name.to_owned())),
        layers: settings
            .layers
            .iter()
            .map(|(name, layer)| {
                let choice = Choice::plain(name);
                if layer.needs.is_empty() {
                    choice
                } else {
                    choice.about(format!("with {}", layer.needs.join(", ")))
                }
            })
            .collect(),
        harnesses: std::iter::once(own)
            .chain(harnesses.into_iter().map(Choice::plain))
            .collect(),
        snapshots: Vec::new(),
    }
}

/// The snapshots of every provider. One that does not tell is no reason to show less.
async fn snapshots(watch: &Watch) -> Vec<Snapshot> {
    let Ok(providers) = watch.providers().await else {
        return Vec::new();
    };
    let ask = async {
        let (found, _) = crate::care::all(&providers).await;
        let found = found.iter().map(|(provider, one)| Snapshot {
            provider: provider.info.provider_id.clone(),
            name: one.name.clone(),
            ready: one.state == SnapshotState::Ready,
            about: brief(&crate::care::state(one), 200),
        });
        found.collect()
    };
    let told = tokio::time::timeout(SNAPSHOTS_LIMIT, ask).await;
    told.unwrap_or_default()
}

/// A command names a kind of credential in the place of a machine.
const fn of_kind(kind: String) -> Called {
    Called {
        name: kind,
        is_name: true,
        only: String::new(),
    }
}

/// The credentials of machines, with what stops when one is revoked.
async fn credentials(watch: &Watch) -> Result<Vec<Credential>, String> {
    let providers = watch.providers().await?;
    let (listed, problems) = credentials::list(&providers, true, false).await?;
    if listed.is_empty() && !problems.is_empty() {
        return Err(brief(&problems.join("; "), 1000));
    }
    let each = listed.into_iter().map(|one| Credential {
        name: brief(&format!("{} {}", one.title, one.fingerprint), 200),
        state: one.state.words().to_owned(),
        about: {
            let problem = one.problem.as_ref();
            let problem = problem.map_or_else(String::new, |problem| format!("{problem}; "));
            brief(&format!("{problem}{}; {}", one.dates(), one.on()), 1000)
        },
        by_hand: one.by_hand,
        ended: one.state.is_over(),
        loses: one.loses.iter().map(|line| brief(line, 1000)).collect(),
        kind: one.kind,
        fingerprint: one.fingerprint,
    });
    Ok(each.collect())
}

/// What a provider knows about the past of a machine, as far as it offers that.
async fn notes(watch: &Watch, key: &MachineKey) -> Result<Notes, String> {
    let way = watch.way(key).await?;
    let (provider, id) = (way.provider().await?, &way.machine.id);
    let (tells_usage, tells_log) = (
        provider.offered().can(Ability::Usage),
        provider.offered().can(Ability::Logs),
    );
    let used = async {
        if tells_usage {
            Some(provider.usage(id).await)
        } else {
            None
        }
    };
    let log = async {
        if tells_log {
            Some(provider.logs(id, LOG_LINES).await)
        } else {
            None
        }
    };
    let (used, log) = tokio::join!(used, log);
    let mut notes = Notes::default();
    match used {
        Some(Ok(used)) => {
            notes.used.push(amounts(&used.used));
            if !used.per_hour.is_empty() {
                let each = amounts(&used.per_hour);
                notes
                    .used
                    .push(format!("{each} for each hour that it runs"));
            }
        }
        Some(Err(problem)) => notes.problems.push(problem),
        None => {}
    }
    match log {
        Some(Ok(lines)) => notes.log = lines.iter().map(|line| brief(line, 1000)).collect(),
        Some(Err(problem)) => notes.problems.push(problem),
        None => {}
    }
    Ok(notes)
}

/// What a copy, or sending the settings again, would replace.
async fn replaced(watch: &Watch, command: Command) -> Result<Replaced, String> {
    let (command, _) = command.plain();
    let Some(key) = command.machine().cloned() else {
        return Ok(Replaced::default());
    };
    let way = watch.way_now(&key).await?;
    let (provider, machine) = (way.provider().await?, &way.machine);
    // Only looking does not start it. The command does, and refuses what nobody agreed to.
    if crate::rest::unused_since(provider, machine).is_some() {
        return Ok(Replaced::default());
    }
    let looks = async {
        match &command {
            Command::Copy {
                direction,
                from,
                to,
                ..
            } => match direction {
                Direction::There => {
                    copy::replaced_there(provider, machine, &act::here(from)?, to).await
                }
                Direction::Here => {
                    copy::replaced_here(provider, machine, from, &act::here(to)?).await
                }
            },
            Command::Sync { .. } => {
                replaced_by_sync(&Settings::load()?, provider, machine.clone(), false).await
            }
            _ => Ok(Vec::new()),
        }
    };
    let paths: Result<Vec<String>, String> = looks.await;
    watch.let_go(&key, provider);
    let paths = paths?;
    let to_machine = matches!(
        command,
        Command::Copy {
            direction: Direction::There,
            ..
        }
    );
    let lines = if to_machine {
        copy::lost_there(&paths)
    } else {
        crate::ending::replaced(&paths)
    };
    Ok(Replaced { lines, paths })
}

/// What a machine would lose by this.
async fn losses(watch: &Watch, key: &MachineKey, ending: Ending) -> Result<Vec<String>, String> {
    // Whoever only asks what would be lost wakes nothing.
    let way = watch.way_now(key).await?;
    let one = One {
        provider: way.provider().await?,
        machine: way.machine.clone(),
        named: true,
    };
    let ending = match ending {
        Ending::Stop => bcode_machine_models::Ending::Stop,
        Ending::Delete => bcode_machine_models::Ending::Delete,
        Ending::Recover => bcode_machine_models::Ending::Recover,
    };
    let lost = crate::ending::losses(ending, &[one]).await;
    watch.let_go(key, way.provider().await?);
    let mut lines: Vec<_> = lost.iter().flat_map(|lost| lost.losses.lines()).collect();
    let keeps_work = watch.read(|seen| {
        let record = seen.machines.get(key).and_then(|one| one.record.as_ref());
        record.is_some_and(|record| record.work.is_some())
    });
    if keeps_work && ending == bcode_machine_models::Ending::Delete {
        lines.push("the work it saved to go on elsewhere".to_owned());
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn maker(id: &str, ready: bool) -> Maker {
        Maker {
            id: id.to_owned(),
            name: id.to_uppercase(),
            ready,
        }
    }

    fn chosen(text: &str, makers: &[Maker]) -> Choices {
        let table = text.parse::<toml::Table>().expect("toml");
        let settings = Settings::parse(table.into()).expect("settings");
        choices(&settings, Some("github.com/me/web"), makers)
    }

    #[test]
    fn a_size_without_a_provider_is_for_the_only_one() {
        let text = "size = \"small\"";
        let size = |makers: &[Maker]| {
            let one = chosen(text, makers).configured.swap_remove(0);
            (one.named, one.size, one.hours)
        };
        let alone = [maker("one", true), maker("two", false)];
        assert_eq!(size(&alone), (false, Some("small".to_owned()), 2.0));
        // Of several nobody knows whose size it is.
        let both = [maker("one", true), maker("two", true)];
        assert_eq!(size(&both), (true, None, 2.0));
    }

    #[test]
    fn a_configured_place_is_left_to_the_settings_unless_it_may_lead_elsewhere() {
        let targets = "
            [placement.targets.near]
            provider = \"one\"
            size = \"small\"
            [placement.targets.wide]
            provider = \"one\"
            size = [\"small\", \"large\"]
            [placement.targets.far]
            provider = \"two\"
            [placement.groups.same]
            of = [\"near\", \"wide\"]
            [placement.groups.both]
            of = [\"near\", \"far\"]
        ";
        let both = [maker("one", true), maker("two", true)];
        let told = |text: &str| {
            let choices = chosen(&format!("{text}\n{targets}"), &both);
            let last = choices.configured.len() - 2;
            let [one, two] = &choices.configured[last..] else {
                panic!("one of each provider");
            };
            (
                choices.usual_provider,
                [one.named, two.named],
                one.size.clone(),
            )
        };
        let (one, two) = (Some("one".to_owned()), Some("two".to_owned()));
        let small = Some("small".to_owned());
        assert_eq!(told(""), (None, [true, true], None));
        let near = told("target = \"near\"");
        assert_eq!(near, (one.clone(), [false, true], small.clone()));
        // The work decides which of the sizes it is.
        for name in ["wide", "same"] {
            let several = told(&format!("target = \"{name}\""));
            assert_eq!(several, (one.clone(), [false, true], None));
        }
        // The provider is named, and what is configured there goes on to hold.
        let several = told("target = \"both\"");
        assert_eq!(several, (None, [true, true], small));
        let provider = told("provider = \"one\"");
        assert_eq!(provider, (one, [false, true], None));
        // The project that the form is opened in counts, and others do not.
        let project = |name: &str| {
            let text = "provider = \"one\"\n[placement.projects.\"github.com/me/";
            told(&format!("{text}{name}\"]\ntarget = \"far\""))
        };
        assert_eq!(project("web").0, two);
        assert_eq!(project("web").1, [true, false]);
        assert_eq!(project("api").1, [false, true]);
        // A profile comes before both.
        let text = "[profiles.heavy]\ntarget = \"far\"\n\
                    [placement.projects.\"github.com/me/web\"]\ntarget = \"near\"";
        let all = chosen(&format!("{text}\n{targets}"), &both).configured;
        let named: Vec<_> = all.iter().map(|one| one.named).collect();
        assert_eq!(named, [true, false, false, true]);
    }

    #[test]
    fn a_kind_of_machine_tells_its_provider_and_what_is_set_there() {
        let text = "
            hours = 3.0
            [profiles.heavy]
            provider = \"one\"
            size = \"large\"
            layers = [\"docker\"]
            [layers.docker]
            run = \"true\"
        ";
        let choices = chosen(text, &[maker("one", true), maker("two", true)]);
        let about = choices.profiles[0].about.as_deref();
        assert_eq!(about, Some("for ONE, docker"));
        let size = |provider: &str| {
            let heavy = Some("heavy".to_owned());
            let mut all = choices.configured.iter();
            let one = all.find(|one| one.profile == heavy && one.provider == provider);
            let one = one.expect("known");
            // Its own provider is where it goes without a name, so that limits hold.
            assert_eq!(one.named, provider != "one");
            assert!((one.hours - 3.0).abs() < 0.01);
            one.size.clone()
        };
        assert_eq!(size("one").as_deref(), Some("large"));
        assert_eq!(size("two"), None);
    }

    #[test]
    fn the_provider_that_was_chosen_last_is_remembered() {
        note_provider("one");
        note_provider("two");
        assert_eq!(last_provider().as_deref(), Some("two"));
    }

    #[test]
    fn a_project_is_called_like_its_repository() {
        for address in [
            "https://github.com/example/shop",
            "https://github.com/example/shop.git/",
            "git@github.com:example/shop.git",
            "host:shop.git",
        ] {
            assert_eq!(project(address).as_deref(), Some("shop"), "{address}");
        }
        assert_eq!(project(""), None);
    }
}
