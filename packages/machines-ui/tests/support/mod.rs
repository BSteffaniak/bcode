//! A host whose machines and answers are what a test says.
#![allow(dead_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use bcode_machines_ui::{
    Cancel, ComponentTheme, Feed, FeedEvent, FeedState, HostError, HostFuture, HostTask,
    MachinesHost, MachinesUi, Outcome, Progress, Response, Said, Transcript, TranscriptState,
    models::{
        Abilities, Ability, AgentStatus, Allowance, Ask, AskKind, Checkout, Choice, Choices,
        Command, Configured, Conversation, Credential, Doing, Ending, Entry, Fleet, Life,
        MachineKey, MachineStatus, Notes, ProviderState, ProviderStatus, Question, Reach,
        Relevance, Replaced, Sample, SessionKey, Snapshot, Speaker, Usage,
    },
};
use bmux_keyboard::{KeyCode, parse_key_stroke};
use bmux_tui::{
    event::{Event, EventOutcome, MouseButton, MouseEvent, MouseEventKind, MouseModifiers},
    geometry::{Point, Rect},
    paint::{LocalRect, PaintCx},
    text::Line,
};
use tokio::sync::{mpsc::Sender, oneshot};

/// The time of every test.
pub const NOW: u64 = 1_800_000_000;

type Results<T> = Mutex<Vec<Sender<FeedEvent<T>>>>;

/// What a look at the losses of a machine brought.
type Lost = Result<Vec<String>, HostError>;

/// A command that was given and is not done yet.
pub struct Given {
    pub command: Command,
    pub progress: Progress,
    pub done: oneshot::Sender<Result<Outcome, HostError>>,
}

pub struct FakeHost {
    pub fleet: Results<Fleet>,
    pub conversation: Results<Conversation>,
    /// What a conversation is known to be when it is followed.
    pub known: Mutex<Option<Conversation>>,
    /// Where the panels are remembered.
    pub layout: Option<std::path::PathBuf>,
    pub followed: Mutex<Vec<SessionKey>>,
    /// What draws conversations and what the panel did to it, where the test has one.
    pub drawn: Option<Arc<Mutex<Drawn>>>,
    pub given: Mutex<Vec<Given>>,
    pub opened: Mutex<Vec<String>>,
    pub choices: Mutex<Choices>,
    pub chosen_from: Results<Choices>,
    /// The settings are not read yet.
    pub reading: bool,
    pub losses: Mutex<Lost>,
    /// Tells the losses of the next look, when it is there.
    pub withheld: Mutex<Option<oneshot::Receiver<Lost>>>,
    /// What exists where something is copied or sent to.
    pub replaced: Mutex<Result<Replaced, HostError>>,
    pub notes: Mutex<Result<Notes, HostError>>,
    pub credentials: Mutex<Result<Vec<Credential>, HostError>>,
    pub offline: bool,
    /// Whether there is a place beside the panel where a session can open.
    pub can_open: bool,
    pub theme: Mutex<(ComponentTheme, u64)>,
    runtime: tokio::runtime::Runtime,
}

impl FakeHost {
    pub fn new() -> Self {
        Self {
            fleet: Mutex::default(),
            conversation: Mutex::default(),
            known: Mutex::default(),
            layout: None,
            followed: Mutex::default(),
            drawn: None,
            given: Mutex::default(),
            opened: Mutex::default(),
            choices: Mutex::new(choices()),
            chosen_from: Mutex::default(),
            reading: false,
            losses: Mutex::new(Ok(vec!["shop: 2 commits not pushed".to_owned()])),
            withheld: Mutex::default(),
            replaced: Mutex::new(Ok(Replaced::default())),
            notes: Mutex::new(Ok(Notes {
                used: vec!["6.50 hours".to_owned(), "1.00 hours for each hour that it runs".to_owned()],
                log: vec![
                    "12:04 started".to_owned(),
                    "13:20 the host was restarted for an update, and the machine with it, so that programs ended".to_owned(),
                ],
                problems: Vec::new(),
            })),
            credentials: Mutex::new(Ok(credentials())),
            offline: false,
            can_open: true,
            theme: Mutex::new((ComponentTheme::default(), 0)),
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .build()
                .expect("runtime"),
        }
    }
}

impl MachinesHost for FakeHost {
    fn theme(&self) -> ComponentTheme {
        self.theme.lock().unwrap().0
    }

    fn theme_generation(&self) -> u64 {
        self.theme.lock().unwrap().1
    }

    fn now(&self) -> u64 {
        NOW
    }

    fn layout_file(&self) -> Option<std::path::PathBuf> {
        self.layout.clone()
    }

    fn subscribe_fleet(&self) -> Result<Feed<Fleet>, HostError> {
        if self.offline {
            return Err(HostError::failed("no daemon answers"));
        }
        let (sender, feed) = Feed::channel();
        self.fleet.lock().unwrap().push(sender);
        Ok(feed)
    }

    fn subscribe_conversation(&self, session: SessionKey) -> Result<Feed<Conversation>, HostError> {
        let (sender, feed) = Feed::channel();
        if let Some(known) = self.known.lock().unwrap().clone() {
            sender.try_send(FeedEvent::Snapshot(known)).expect("room");
        }
        self.conversation.lock().unwrap().push(sender);
        self.followed.lock().unwrap().push(session);
        Ok(feed)
    }

    fn open_transcript(&self, session: SessionKey) -> Result<Box<dyn Transcript>, Option<String>> {
        let drawn = self.drawn.as_ref().ok_or(None)?;
        let mut all = drawn.lock().unwrap();
        all.opened.push(session.session);
        Ok(Box::new(Drawer(Arc::clone(drawn), all.opened.len())))
    }

    fn refresh(&self, _everything: bool) {}

    fn subscribe_choices(&self) -> Result<Feed<Choices>, HostError> {
        let (sender, feed) = Feed::channel();
        if !self.reading {
            let choices = self.choices.lock().unwrap().clone();
            let sent = sender.try_send(FeedEvent::Snapshot(everywhere(choices)));
            sent.expect("the feed has room");
        }
        self.chosen_from.lock().unwrap().push(sender);
        Ok(feed)
    }

    fn losses(&self, _machine: MachineKey, _ending: Ending) -> HostFuture<Vec<String>> {
        if let Some(told) = self.withheld.lock().unwrap().take() {
            return Box::pin(async move {
                told.await
                    .unwrap_or_else(|_| Err(HostError::failed("the test ended")))
            });
        }
        let losses = self.losses.lock().unwrap().clone();
        Box::pin(async move { losses })
    }

    fn replaced(&self, _command: Command) -> HostFuture<Replaced> {
        let replaced = self.replaced.lock().unwrap().clone();
        Box::pin(async move { replaced })
    }

    fn carry_out(
        &self,
        command: Command,
        progress: Progress,
        cancel: Cancel,
    ) -> HostFuture<Outcome> {
        let (done, result) = oneshot::channel();
        self.given.lock().unwrap().push(Given {
            command,
            progress,
            done,
        });
        Box::pin(async move {
            tokio::select! {
                result = result => {
                    result.unwrap_or_else(|_| Err(HostError::failed("the test ended")))
                }
                () = cancel.told() => Err(HostError::failed("it was cancelled")),
            }
        })
    }

    fn can_open(&self) -> bool {
        self.can_open
    }

    fn open_session(&self, session: SessionKey) -> HostFuture<Option<String>> {
        self.opened.lock().unwrap().push(session.session);
        Box::pin(async { Ok(None) })
    }

    fn notes(&self, _machine: MachineKey) -> HostFuture<Notes> {
        let notes = self.notes.lock().unwrap().clone();
        Box::pin(async move { notes })
    }

    fn credentials(&self) -> HostFuture<Vec<Credential>> {
        let credentials = self.credentials.lock().unwrap().clone();
        Box::pin(async move { credentials })
    }

    fn replace_credential(&self, kind: String) -> HostFuture<Option<String>> {
        self.opened.lock().unwrap().push(format!("replace {kind}"));
        Box::pin(async { Ok(None) })
    }

    fn give_credential(&self, kind: String) -> HostFuture<Option<String>> {
        self.opened.lock().unwrap().push(format!("give {kind}"));
        Box::pin(async { Ok(None) })
    }

    fn sign_in(&self, provider: String) -> HostFuture<Option<String>> {
        self.opened.lock().unwrap().push(provider);
        Box::pin(async { Ok(None) })
    }

    fn open_machine(&self, machine: MachineKey) -> HostFuture<Option<String>> {
        self.opened
            .lock()
            .unwrap()
            .push(format!("machine {}", machine.id));
        Box::pin(async { Ok(None) })
    }

    fn open_shell(&self, machine: MachineKey) -> HostFuture<Option<String>> {
        self.opened.lock().unwrap().push(machine.id);
        Box::pin(async { Ok(None) })
    }

    fn spawn(&self, task: HostTask) {
        self.runtime.spawn(task);
    }

    fn request_redraw(&self) {}
}

/// A conversation that somebody else draws.
#[derive(Default)]
pub struct Drawn {
    /// The sessions, in the order in which they were opened. Transcripts are numbered by it.
    pub opened: Vec<String>,
    /// The numbers of those that are followed now.
    pub followed: BTreeSet<usize>,
    pub state: Option<TranscriptState>,
    /// Where one was drawn last, on the terminal, and where each was.
    pub area: Rect,
    pub areas: BTreeMap<usize, Rect>,
    /// What it was told, where it uses all of it that is no letter.
    pub told: Vec<String>,
    /// By whom each of it was heard.
    pub heard_by: Vec<usize>,
    pub has_focus: bool,
    pub notice: Option<String>,
    pub is_empty: bool,
    /// What the user said, by its place in the session.
    pub said: BTreeMap<u64, String>,
    /// When it said all of that.
    pub said_at: Option<u64>,
    pub due: Option<Instant>,
}

struct Drawer(Arc<Mutex<Drawn>>, usize);

impl Drop for Drawer {
    fn drop(&mut self) {
        self.0.lock().unwrap().followed.remove(&self.1);
    }
}

impl Transcript for Drawer {
    fn set_followed(&mut self, followed: bool) {
        let mut drawn = self.0.lock().unwrap();
        if followed {
            drawn.followed.insert(self.1);
        } else {
            drawn.followed.remove(&self.1);
        }
    }

    fn state(&self) -> TranscriptState {
        let state = self.0.lock().unwrap().state.clone();
        state.unwrap_or(TranscriptState::Followed)
    }

    fn poll(&mut self, _now: Instant) -> bool {
        false
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.0.lock().unwrap().due
    }

    fn is_empty(&self) -> bool {
        self.0.lock().unwrap().is_empty
    }

    fn said(&self, text: &str) -> Option<Said> {
        let drawn = self.0.lock().unwrap();
        let mut said = drawn.said.iter().rev();
        said.find(|(_, said)| *said == text).map(|(place, _)| Said {
            place: *place,
            at: drawn.said_at,
        })
    }

    fn paint(&mut self, cx: &mut PaintCx<'_, '_>, _now: Instant) {
        let mut drawn = self.0.lock().unwrap();
        drawn.area = cx.clip();
        drawn.areas.insert(self.1, cx.clip());
        drop(drawn);
        let height = cx.area().height;
        for y in 0..height {
            let row = LocalRect::new(0, i64::from(y), cx.area().width, 1);
            cx.write_line(row, &Line::raw(format!("drawn {y} {}", "~".repeat(300))));
        }
    }

    fn event(&mut self, event: &Event, _now: Instant) -> EventOutcome {
        let mut drawn = self.0.lock().unwrap();
        let told = match event {
            Event::Mouse(mouse) => {
                let at = mouse.position;
                format!("{:?} {},{}", mouse.kind, at.x, at.y)
            }
            Event::Key(stroke) => format!("{:?}", stroke.key),
            other => format!("{other:?}"),
        };
        drawn.told.push(told);
        drawn.heard_by.push(self.1);
        match event {
            Event::Key(stroke) if matches!(stroke.key, KeyCode::Char(_)) && !drawn.has_focus => {
                EventOutcome::Ignored
            }
            _ => EventOutcome::Redraw,
        }
    }

    fn has_focus(&self) -> bool {
        self.0.lock().unwrap().has_focus
    }

    fn scroll(&mut self, rows: i64, _now: Instant) {
        self.0.lock().unwrap().told.push(format!("scroll {rows}"));
    }

    fn scroll_to_start(&mut self, _now: Instant) {
        self.0.lock().unwrap().told.push("start".to_owned());
    }

    fn scroll_to_end(&mut self, _now: Instant) {
        self.0.lock().unwrap().told.push("end".to_owned());
    }

    fn take_notice(&mut self) -> Option<String> {
        self.0.lock().unwrap().notice.take()
    }
}

/// The panel with what a user does to it.
pub struct Panel {
    pub host: Arc<FakeHost>,
    pub ui: MachinesUi,
    pub size: (u16, u16),
    pub start: Instant,
    /// Commands that are never done.
    kept: Vec<Given>,
}

impl Panel {
    pub fn new(host: FakeHost, size: (u16, u16)) -> Self {
        let host = Arc::new(host);
        let ui = MachinesUi::new(host.clone());
        Self {
            host,
            ui,
            size,
            start: Instant::now(),
            kept: Vec::new(),
        }
    }

    /// The panel with these machines, after a while.
    pub fn with(fleet: Fleet, size: (u16, u16)) -> Self {
        let mut panel = Self::new(FakeHost::new(), size);
        panel.show(fleet);
        panel.pause();
        panel
    }

    /// Let tasks of the host finish, and draw what they brought.
    pub fn settle(&mut self) {
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(2));
            if self.ui.poll(self.start) {
                self.lines();
            }
        }
        self.lines();
    }

    /// These machines arrive, but no frame shows them yet.
    pub fn arrive(&mut self, fleet: Fleet) {
        for sender in &*self.host.fleet.lock().unwrap() {
            let event = FeedEvent::Snapshot(fleet.clone());
            sender.try_send(event).expect("the feed has room");
        }
        assert!(self.ui.poll(self.start), "a frame is due");
    }

    pub fn show(&mut self, fleet: Fleet) {
        self.publish(FeedEvent::Snapshot(fleet));
    }

    pub fn publish(&mut self, event: FeedEvent<Fleet>) {
        for sender in &*self.host.fleet.lock().unwrap() {
            sender.try_send(event.clone()).expect("the feed has room");
        }
        self.settle();
    }

    /// Something about what can be chosen arrives.
    pub fn tell_choices(&mut self, event: FeedEvent<Choices>) {
        let event = match event {
            FeedEvent::Snapshot(choices) => FeedEvent::Snapshot(everywhere(choices)),
            state => state,
        };
        let sender = self.host.chosen_from.lock().unwrap().last().cloned();
        let sender = sender.expect("the choices are followed");
        sender.try_send(event).expect("the feed has room");
        self.settle();
    }

    pub fn go_offline(&mut self) {
        self.publish(FeedEvent::State(FeedState::Stale {
            reason: "the daemon is gone".to_owned(),
        }));
    }

    /// This is what the conversation is that is followed now, or that is followed next.
    pub fn say(&mut self, conversation: Conversation) {
        let sender = self.host.conversation.lock().unwrap().last().cloned();
        if let Some(sender) = sender.filter(|sender| !sender.is_closed()) {
            let said = FeedEvent::Snapshot(conversation.clone());
            sender.try_send(said).expect("the feed has room");
        }
        *self.host.known.lock().unwrap() = Some(conversation);
        self.settle();
    }

    /// The sessions that are followed now.
    pub fn followed(&self) -> Vec<String> {
        let senders = self.host.conversation.lock().unwrap();
        let sessions = self.host.followed.lock().unwrap();
        let followed = senders.iter().zip(&*sessions);
        let mut followed: Vec<_> = followed
            .filter(|(sender, _)| !sender.is_closed())
            .map(|(_, session)| session.session.clone())
            .collect();
        followed.sort();
        followed
    }

    pub fn lines(&mut self) -> Vec<String> {
        bcode_machines_ui::run::render_text(&mut self.ui, self.size.0, self.size.1, self.start)
    }

    pub fn text(&mut self) -> String {
        self.lines().join("\n")
    }

    /// Let time pass, longer than between the presses of a double click.
    pub fn pause(&mut self) {
        self.start += Duration::from_secs(1);
        self.settle();
    }

    /// Press these keys, separated by spaces.
    pub fn keys(&mut self, keys: &str) -> Response {
        let mut response = Response::default();
        for key in keys.split_whitespace() {
            let stroke = parse_key_stroke(key).expect("a key");
            response = self.ui.handle_event(&Event::Key(stroke), self.start);
        }
        self.settle();
        response
    }

    pub fn paste(&mut self, text: &str) {
        self.ui
            .handle_event(&Event::Paste(text.to_owned()), self.start);
        self.settle();
    }

    /// Where a text is on the screen now.
    pub fn find(&mut self, text: &str) -> Option<Point> {
        self.lines().iter().enumerate().find_map(|(row, line)| {
            let at = line.find(text)?;
            Some(Point::new(
                u16::try_from(bmux_tui::text_width::display_width(&line[..at])).ok()?,
                u16::try_from(row).ok()?,
            ))
        })
    }

    pub fn mouse(&mut self, kind: MouseEventKind, position: Point) -> Response {
        let response = self.ui.handle_event(
            &Event::Mouse(MouseEvent {
                kind,
                position,
                modifiers: MouseModifiers::default(),
            }),
            self.start,
        );
        self.settle();
        response
    }

    /// Click on the first place with this text.
    pub fn click(&mut self, text: &str) {
        let screen = self.text();
        let at = self
            .find(text)
            .unwrap_or_else(|| panic!("no {text:?} in\n{screen}"));
        self.click_at(at);
    }

    /// Click on the last place with this text.
    pub fn click_last(&mut self, text: &str) {
        let lines = self.lines();
        let at = lines.iter().enumerate().rev().find_map(|(row, line)| {
            let at = line.rfind(text)?;
            Some(Point::new(
                u16::try_from(bmux_tui::text_width::display_width(&line[..at])).ok()?,
                u16::try_from(row).ok()?,
            ))
        });
        self.click_at(at.unwrap_or_else(|| panic!("no {text:?} in\n{}", lines.join("\n"))));
    }

    pub fn click_at(&mut self, at: Point) {
        self.lines();
        self.mouse(MouseEventKind::Down(MouseButton::Left), at);
        self.lines();
        self.mouse(MouseEventKind::Up(MouseButton::Left), at);
    }

    /// Everything that was given since the last call.
    pub fn given(&self) -> Vec<Given> {
        std::mem::take(&mut *self.host.given.lock().unwrap())
    }

    /// The same, where none of it will be done.
    pub fn commands(&mut self) -> Vec<Command> {
        let given = self.given();
        let commands = given.iter().map(|given| given.command.clone()).collect();
        self.kept.extend(given);
        commands
    }
}

/// The same with what the settings say, where a test does not: two hours everywhere.
fn everywhere(mut choices: Choices) -> Choices {
    if choices.configured.is_empty() {
        let profiles: Vec<_> = (choices.profiles.iter())
            .map(|one| Some(one.value.clone()))
            .chain([None])
            .collect();
        for profile in profiles {
            for provider in ["boat", "github"] {
                choices.configured.push(Configured {
                    profile: profile.clone(),
                    provider: provider.to_owned(),
                    size: None,
                    hours: 2.0,
                    named: true,
                });
            }
        }
    }
    choices
}

pub fn choices() -> Choices {
    Choices {
        profiles: vec![Choice::plain("rust"), Choice::plain("web")],
        usual_profile: Some("rust".to_owned()),
        usual_provider: None,
        last_provider: None,
        configured: Vec::new(),
        project: Some("shop".to_owned()),
        layers: ["docker", "rust", "node"]
            .map(|layer| Choice::plain(layer).about(format!("installs {layer}")))
            .to_vec(),
        harnesses: vec![Choice::plain("claude-code"), Choice::plain("codex")],
        snapshots: vec![Snapshot {
            provider: "boat".to_owned(),
            name: "base".to_owned(),
            ready: true,
            about: "saved, 3 days ago, 4200 MB".to_owned(),
        }],
    }
}

fn credentials() -> Vec<Credential> {
    vec![
        Credential {
            kind: "github".to_owned(),
            fingerprint: "a1b2c3d4".to_owned(),
            name: "GitHub sign-in a1b2c3d4".to_owned(),
            state: "in use".to_owned(),
            about: "of me, made 2026-12-27; on cart, archive (stopped), far (cannot be reached)"
                .to_owned(),
            ended: false,
            by_hand: false,
            loses: vec![
                "what it gives access to, at once and for good".to_owned(),
                "Git and gh on cart, archive (stopped)".to_owned(),
            ],
        },
        Credential {
            kind: "claude".to_owned(),
            fingerprint: "0f0f0f0f".to_owned(),
            name: "Claude subscription token 0f0f0f0f".to_owned(),
            state: "revoked".to_owned(),
            about: "made 2026-01-02, ended 2026-12-27; on no machine".to_owned(),
            ended: true,
            by_hand: true,
            loses: Vec::new(),
        },
    ]
}

pub fn key(provider: &str, id: &str) -> MachineKey {
    MachineKey {
        provider: provider.to_owned(),
        id: id.to_owned(),
    }
}

/// A running machine without an agent.
pub fn machine(name: &str) -> MachineStatus {
    MachineStatus {
        key: key("boat", name),
        name: name.to_owned(),
        size: Some("4 cpu".to_owned()),
        profile: Some("rust".to_owned()),
        layers: vec!["rust".to_owned(), "docker".to_owned()],
        repository: Some("example/shop".to_owned()),
        stops_at: Some(NOW + 3 * 3_600 + 1_200),
        reach: Reach::Reached,
        usage: Some(usage(35)),
        history: (0..20)
            .map(|step| Sample {
                at: NOW - 1_200 + step * 60,
                load: u32::try_from(20 + (step * 13) % 60).unwrap(),
                memory: u8::try_from(30 + step).unwrap(),
                disk: 35,
            })
            .collect(),
        ..MachineStatus::default()
    }
}

pub const fn usage(disk: u64) -> Usage {
    Usage {
        disk_used: disk << 30,
        disk_total: 100 << 30,
        memory_used: 3 << 30,
        memory_total: 8 << 30,
        load: 41,
    }
}

pub fn agent(id: &str, title: &str, doing: Doing) -> AgentStatus {
    AgentStatus {
        id: id.to_owned(),
        title: title.to_owned(),
        harness: Some("claude-code".to_owned()),
        model: Some("opus".to_owned()),
        directory: Some("~/shop".to_owned()),
        branch: Some(format!("fix/{id}")),
        doing,
        relevance: Relevance::default(),
        activity: None,
        since: Some(NOW - 240),
        asks: Vec::new(),
    }
}

pub fn permission(id: &str) -> Ask {
    Ask {
        id: id.to_owned(),
        kind: AskKind::Permission {
            tool: "shell".to_owned(),
            detail: "cargo publish --dry-run --package shop-cart".to_owned(),
            can_remember: true,
        },
    }
}

pub fn question(id: &str) -> Ask {
    Ask {
        id: id.to_owned(),
        kind: AskKind::Questions {
            questions: vec![
                Question {
                    text: "Which database should the tests use?".to_owned(),
                    options: vec![
                        Choice::plain("SQLite").about("fast and in memory"),
                        Choice::plain("Postgres").about("as in production"),
                    ],
                    several: false,
                    free: true,
                },
                Question {
                    text: "Which checks should run?".to_owned(),
                    options: ["fmt", "clippy", "tests"].map(Choice::plain).to_vec(),
                    several: true,
                    free: false,
                },
            ],
        },
    }
}

/// What can be done with computers that are only listed.
pub fn computers() -> Abilities {
    let why = "it is a computer of your own";
    Abilities {
        missing: [
            Ability::Create,
            Ability::Start,
            Ability::Stop,
            Ability::Extend,
            Ability::Rename,
            Ability::Recover,
            Ability::Copy,
            Ability::Snapshots,
            Ability::Usage,
            Ability::Logs,
            Ability::Check,
            Ability::SignIn,
            Ability::SignOut,
        ]
        .map(|ability| (ability, why.to_owned()))
        .into(),
        ..Abilities::default()
    }
}

pub fn providers() -> Vec<ProviderStatus> {
    vec![
        ProviderStatus {
            id: "boat".to_owned(),
            name: "boat.dev".to_owned(),
            state: ProviderState::Ready,
            lacks_sign_in: false,
            abilities: Abilities::default(),
            existing: false,
            allowance: Some(Allowance {
                left: 38.5,
                unit: "hours".to_owned(),
                per_hour: Some(5.0),
                lasts: Some(7.7),
                renews_at: None,
            }),
        },
        ProviderStatus {
            id: "github".to_owned(),
            name: "GitHub Actions".to_owned(),
            state: ProviderState::NotSetUp("run `gh auth login`".to_owned()),
            lacks_sign_in: false,
            abilities: Abilities::default(),
            existing: false,
            allowance: None,
        },
        ProviderStatus {
            id: "ssh".to_owned(),
            name: "Your computers".to_owned(),
            state: ProviderState::Ready,
            lacks_sign_in: false,
            abilities: computers(),
            existing: true,
            allowance: None,
        },
    ]
}

/// Tell how much each agent matters, as a host does. They come newest first, and each began after those
/// below it had ended.
pub fn weigh(machine: &mut MachineStatus) {
    let mut followed = false;
    for agent in &mut machine.agents {
        agent.relevance = match agent.doing {
            Doing::NeedsAnswer => Relevance::Waits,
            Doing::Silent => Relevance::Silent,
            Doing::Working => Relevance::Works,
            _ if followed => Relevance::Past,
            Doing::Idle => Relevance::Unused,
            _ => Relevance::Ended,
        };
        followed |= agent.doing != Doing::Idle;
    }
    machine.agents.sort_by_key(|agent| agent.relevance);
}

pub fn fleet(mut machines: Vec<MachineStatus>) -> Fleet {
    machines.iter_mut().for_each(weigh);
    Fleet {
        machines,
        providers: providers(),
        observed_at: NOW,
    }
}

/// Machines in every state.
pub fn many() -> Fleet {
    let with = |name: &str, agents: Vec<AgentStatus>| MachineStatus {
        agents,
        ..machine(name)
    };
    let mut asking = agent("cart", "Fix the cart total", Doing::NeedsAnswer);
    asking.asks = vec![permission("p1")];
    let mut deciding = agent("tests", "Speed up the tests", Doing::NeedsAnswer);
    deciding.asks = vec![question("q1")];
    let mut failed = agent("login", "Repair the login page", Doing::Failed);
    failed.activity = Some("the model is overloaded".to_owned());
    let mut works = agent("search", "Add a search field", Doing::Working);
    works.activity = Some("Edit src/search.rs".to_owned());
    let mut silent = agent("docs", "Write the guide", Doing::Silent);
    silent.since = Some(NOW - 1_500);
    silent.activity = Some("cargo doc".to_owned());
    let mut full = with("search", vec![works.clone()]);
    full.usage = Some(usage(93));
    full.checkouts = vec![
        Checkout {
            path: "shop".to_owned(),
            branch: Some("fix/search".to_owned()),
            changed: 3,
            unpushed: 1,
            stashes: 0,
            unread: false,
            pull_request: Some(12),
        },
        Checkout {
            path: "notes".to_owned(),
            branch: Some("main".to_owned()),
            ..Checkout::default()
        },
    ];
    let mut far = with("far", vec![agent("old", "Old work", Doing::Working)]);
    far.reach = Reach::Unreachable("connection timed out".to_owned());
    let mut own = with("tower", Vec::new());
    own.key = key("ssh", "tower");
    own.existing = true;
    own.stops_at = None;
    let mut off = machine("archive");
    off.life = Life::Stopped;
    off.reach = Reach::Unasked;
    off.usage = None;
    off.history = Vec::new();
    let mut starting = machine("fresh");
    starting.life = Life::Starting;
    starting.detail = Some("its disk arrives".to_owned());
    fleet(vec![
        off,
        full,
        with("cart", vec![asking]),
        with("login", vec![failed]),
        own,
        with(
            "duo",
            vec![agent("done", "Review the API", Doing::Finished), works],
        ),
        starting,
        with("tests", vec![deciding]),
        with("docs", vec![silent]),
        far,
    ])
}

pub fn talk() -> Conversation {
    let entry = |at, speaker, text: &str| Entry {
        at: Some(at),
        speaker,
        text: text.to_owned(),
    };
    Conversation {
        entries: vec![
            entry(
                NOW - 900,
                Speaker::Person,
                "Please fix the total of the cart.",
            ),
            entry(
                NOW - 890,
                Speaker::Agent,
                "The total rounds each line. I will sum first and round once at the end, as the \
                 invoice does.",
            ),
            entry(NOW - 880, Speaker::Tool, "Read src/cart.rs"),
            entry(NOW - 870, Speaker::Tool, "Edit src/cart.rs"),
            entry(NOW - 860, Speaker::Problem, "cargo test: 1 failed"),
            entry(
                NOW - 850,
                Speaker::Agent,
                "One test expected the old rounding.\n\nI corrected it.",
            ),
        ],
        earlier: true,
    }
}
