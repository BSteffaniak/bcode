//! What the panel needs, from the machines commands and what they reach.
use super::{
    act,
    talk::brief,
    watch::{Called, Watch},
    work::Works,
};
use crate::{
    care::amounts, choose::One, cli::replaced_by_sync, config::Settings, copy, credentials,
};
use bcode_machine_models::{Ability, SnapshotState};
use bcode_machines_ui::{
    Cancel, ComponentTheme, Feed, HostError, HostFuture, HostTask, MachinesHost, Progress, Redraw,
    models::{
        Choice, Choices, Command, Conversation, Credential, Direction, Ending, Fleet, MachineKey,
        Notes, Replaced, SessionKey, Snapshot,
    },
    run::{ExternalCommand, Handoff},
};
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
    works: Arc<Works>,
    runtime: tokio::runtime::Handle,
    theme: Shared<(ComponentTheme, u64)>,
    redraw: Shared<Option<Redraw>>,
    door: Door,
}

impl Host {
    pub fn new(runtime: tokio::runtime::Handle, door: Door) -> Self {
        Self {
            watch: Arc::default(),
            works: Arc::default(),
            runtime,
            theme: Arc::new(Mutex::new((ComponentTheme::default(), 0))),
            redraw: Arc::default(),
            door,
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

/// Show it in another window where that is possible, and otherwise tell how to.
async fn beside(name: &str, words: &[String], command: &str) -> Result<Option<String>, HostError> {
    if std::env::var_os("TMUX").is_none_or(|session| session.is_empty()) {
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
        let id = session
            .session
            .parse()
            .map_err(|_| HostError::failed("this is no session"))?;
        let (sender, feed) = Feed::channel();
        let watch = Arc::clone(&self.watch);
        self.runtime
            .spawn(watch.follow_conversation(session.machine, id, sender, self.redraw()));
        Ok(feed)
    }

    fn refresh(&self, everything: bool) {
        if everything {
            self.watch.look_at_all();
        } else {
            self.watch.renew();
        }
    }

    fn choices(&self) -> HostFuture<Choices> {
        let watch = Arc::clone(&self.watch);
        Box::pin(async move {
            let settings = Settings::load().map_err(HostError::failed)?;
            Ok(Choices {
                snapshots: snapshots(&watch).await,
                ..choices(&settings)
            })
        })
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
    ) -> HostFuture<Option<String>> {
        let watch = Arc::clone(&self.watch);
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
        let called = Called {
            name: kind,
            is_name: true,
            only: String::new(),
        };
        self.show(&called, &["credentials", "replace", credentials::THEN_WAIT])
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

fn choices(settings: &Settings) -> Choices {
    let mut harnesses = BTreeSet::new();
    let usual = settings.unplaced(None).ok();
    harnesses.extend(usual.and_then(|usual| usual.agent.harness().map(str::to_owned)));
    let own = Choice {
        value: "none".to_owned(),
        label: "Bcode's own agent".to_owned(),
        about: None,
    };
    Choices {
        profiles: settings
            .profiles()
            .map(|(name, _)| {
                let layers = settings.profile_layers(Some(name));
                let choice = Choice::plain(name);
                if layers.is_empty() {
                    choice
                } else {
                    choice.about(layers.join(", "))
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

/// The credentials of machines, with what stops when one is revoked.
async fn credentials(watch: &Watch) -> Result<Vec<Credential>, String> {
    let providers = watch.providers().await?;
    let (listed, problems) = credentials::list(&providers, true).await?;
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
                replaced_by_sync(&Settings::load()?, provider, machine.clone()).await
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
