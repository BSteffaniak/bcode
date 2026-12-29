//! Taking machines to a broker that they cannot reach by themselves.
//!
//! It runs on this computer as a service of its own, for as long as the broker has no public
//! address. Each machine has the broker's port as if the broker ran there, and what comes to it goes
//! through the connection that `bcode machine` has to it. A broker that runs on another machine is
//! brought to this computer in the same way.
use crate::{
    at::{MARK, service_name},
    link::{self, Current},
    place::{self, Place},
    plugins::{self, Plugins},
    record::{Access, Broker, Placed, Route, Routes, Store, read, write},
    service::{Manager, Service, State},
};
use bcode_machines_plugin::there::login;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, BufReader},
    net::TcpListener,
    process::Command,
    sync::watch,
    task::JoinHandle,
};

const SERVICE: &str = "bcode-broker-links";
/// How often to look for machines that came or went.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// How long to wait before a machine is tried again, at first and at most.
const FIRST_PAUSE: Duration = Duration::from_secs(2);
const LONGEST_PAUSE: Duration = Duration::from_mins(1);
/// How long to wait before one that is off is looked at again, where that takes a process each time.
const OFF_PAUSE: Duration = Duration::from_mins(3);
/// How often to look meanwhile whether a daemon runs, which can be asked without one.
const DAEMON_EVERY: Duration = Duration::from_secs(5);
/// How long a machine may take to answer. Reaching one can take a while.
const ANSWER_LIMIT: Duration = Duration::from_mins(2);
/// Machines that take longer give the port up by themselves.
const DETACH_LIMIT: Duration = Duration::from_secs(30);
/// How often to try to end what could not be ended when it was asked for.
const SETTLE_EVERY: Duration = Duration::from_mins(1);
/// Longer lines are taken as several.
const MOST_LINE: u64 = 4096;
/// Greetings of a login shell are shorter.
const MOST_GREETING: u64 = 256 * 1024;
/// The broker itself, among the links to machines.
pub const TO_BROKER: &str = "";

/// How each link is, for `status`.
pub type Links = BTreeMap<String, LinkState>;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LinkState {
    pub is_up: bool,
    /// Why it is not.
    pub detail: Option<String>,
}

/// The service that keeps the links.
pub fn service(store: &Store) -> Result<Service, String> {
    let directory = store.directory.to_str().ok_or("unsupported path")?;
    Ok(Service {
        name: service_name(SERVICE, &store.directory),
        about: "Looks after the way and the access of your machines to your Bcode auth broker"
            .to_owned(),
        program: crate::at::program()?,
        arguments: ["broker", "keep-links", "--directory", directory]
            .map(str::to_owned)
            .to_vec(),
        log: store.directory.join("links.log"),
    })
}

/// Have the keeper run for this broker, whether or not it needs links: it also ends what could not be
/// ended at once. Returns what the user should know.
pub fn ensure(store: &Store, broker: &Broker) -> Result<Option<String>, String> {
    match Manager::here() {
        Ok(manager) => manager.install(&service(store)?),
        // Machines get to it all the same.
        Err(_) if broker.port.is_none() => Ok(Some(
            "nothing can keep it running here, so when the broker does not answer as an access is \
             to be ended, `bcode broker status` has to end it later"
                .to_owned(),
        )),
        Err(error) => Err(error),
    }
}

/// End the keeper with its links.
pub fn end(store: &Store) -> Result<(), String> {
    // Where there is no manager, there is no service either.
    if let Ok(manager) = Manager::here() {
        manager.remove(&service(store)?.name)?;
    }
    Ok(())
}

/// What the links are doing, shared by all of them.
struct Shared {
    states: Mutex<Links>,
    file: std::path::PathBuf,
}

impl Shared {
    fn note(&self, name: &str, state: Option<LinkState>) {
        let mut states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        let before = states.clone();
        match state {
            Some(state) => drop(states.insert(name.to_owned(), state)),
            None => drop(states.remove(name)),
        }
        if *states != before
            && let Err(error) = write(&self.file, &*states)
        {
            eprintln!("{error}");
        }
    }
}

/// Keep all links, and end what is still to be ended, until this process is asked to end.
pub async fn run(directory: &Path) -> Result<(), String> {
    let store = Store {
        directory: directory.to_owned(),
    };
    let shared = Arc::new(Shared {
        states: Mutex::default(),
        file: store.links_file(),
    });
    write(&shared.file, &Links::new())?;
    tokio::select! {
        ended = keep(&store, &shared) => ended,
        () = settle(&store) => Ok(()),
        () = crate::serve::asked_to_end() => Ok(()),
        () = crate::serve::updated(crate::at::program()?) => {
            eprintln!("Bcode was updated, so the links start again with it");
            Ok(())
        }
    }
}

/// End what is still to be ended, again and again.
async fn settle(store: &Store) {
    loop {
        let due = |route: &Route| route.access != Access::Given;
        if store.routes().is_ok_and(|routes| routes.values().any(due))
            // Another command that has the broker does so itself.
            && let Ok(locked) = store.lock(Duration::ZERO).await
        {
            let _ = crate::access::settle(store, &locked).await;
        }
        tokio::time::sleep(SETTLE_EVERY).await;
    }
}

async fn keep(store: &Store, shared: &Arc<Shared>) -> Result<(), String> {
    let broker = store.broker()?.ok_or("there is no broker")?;
    let _to_broker = match broker.port {
        Some(port) => to_broker(&broker, port, shared).await?,
        None => None,
    };
    let mut links = BTreeMap::<String, (Route, Aborting)>::new();
    loop {
        // Unreadable while it is replaced, or damaged; those that are up stay up.
        // Machines get to a broker with a public address by themselves.
        if let Some(port) = broker.port
            && let Ok(routes) = store.routes()
        {
            follow(&mut links, &wanted(&broker, routes), port, shared);
        }
        tokio::time::sleep(LOOK_EVERY).await;
        // It has moved. The next start sees where to.
        let now = store.broker()?;
        if now.is_none_or(|now| now.placed != broker.placed || now.port != broker.port) {
            return Ok(());
        }
    }
}

/// A task that ends with its owner.
struct Aborting(JoinHandle<()>);

impl Drop for Aborting {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A broker that runs elsewhere, at the port on this computer until this ends.
pub struct Brought {
    held: Aborting,
    linked: Aborting,
}

impl Brought {
    /// Give the port up. It is free once this returns.
    pub async fn end(mut self) {
        for task in [&mut self.linked.0, &mut self.held.0] {
            task.abort();
            let _ = task.await;
        }
    }
}

/// Bring a broker to this computer while no keeper runs, such as to try it.
pub async fn bring(store: &Store, broker: &Broker) -> Result<Option<Brought>, String> {
    let Some(port) = broker.port else {
        return Ok(None);
    };
    let shared = Arc::new(Shared {
        states: Mutex::default(),
        file: store.links_file(),
    });
    to_broker(broker, port, &shared).await
}

/// Bring a broker that runs elsewhere to the port on this computer.
async fn to_broker(
    broker: &Broker,
    port: u16,
    shared: &Arc<Shared>,
) -> Result<Option<Brought>, String> {
    if broker.placed == Placed::Here {
        return Ok(None);
    }
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|error| format!("the port {port} cannot be used: {error}"))?;
    let (current, held) = watch::channel::<Current>(None);
    let held = Aborting(tokio::spawn(link::hold(listener, held)));
    let (placed, shared) = (broker.placed.clone(), Arc::clone(shared));
    let linked = Aborting(tokio::spawn(async move {
        let mut pause = Pause::default();
        loop {
            let ended = link_to_broker(&placed, port, &shared, &current).await;
            let ended = ended.map_err(Broken::Because);
            pause.after(ended, TO_BROKER, &shared).await;
        }
    }));
    Ok(Some(Brought { held, linked }))
}

async fn link_to_broker(
    placed: &Placed,
    port: u16,
    shared: &Shared,
    current: &watch::Sender<Current>,
) -> Result<(), String> {
    let plugins = Plugins::beside().await?;
    let place = Place {
        plugins: &plugins,
        placed,
    };
    let command = place.at(&["dial", &port.to_string()], false).await?;
    let mut pipe = open(command).await?;
    shared.note(TO_BROKER, Some(UP));
    link::offer(&mut pipe, current).await
}

/// The machines that need a link. One where the broker runs has it already.
fn wanted(broker: &Broker, mut routes: Routes) -> Routes {
    routes.retain(|_, route| {
        let is_there = matches!(&broker.placed, Placed::Machine { plugin_id, id, .. }
            if *plugin_id == route.plugin_id && *id == route.machine);
        route.access == Access::Given && !route.sleeps && !is_there
    });
    routes
}

/// Have machines give up the broker's port. One that does not answer does so by itself later.
pub async fn detach(plugins: &Plugins, routes: &Routes) {
    let one = async |route: &Route| {
        let (plugin_id, machine) = (&*route.plugin_id, &*route.machine);
        if !place::machine_runs(plugins, plugin_id, machine).await? {
            return Ok::<_, String>(());
        }
        let reach = place::machine_reach(plugins, plugin_id, machine, false).await?;
        let mut command = Command::new(reach.program);
        command
            .args(reach.arguments)
            .arg(login("bcode broker at detach"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let _ = command.status().await;
        Ok(())
    };
    let all = futures_util::future::join_all(routes.values().map(one));
    let _ = tokio::time::timeout(DETACH_LIMIT, all).await;
}

/// Begin links that are new, and end those that are not wanted any more.
fn follow(
    links: &mut BTreeMap<String, (Route, Aborting)>,
    routes: &Routes,
    port: u16,
    shared: &Arc<Shared>,
) {
    let mut gone = Routes::new();
    links.retain(|name, (route, _)| {
        let stays = routes.get(name) == Some(route);
        if !stays {
            shared.note(name, None);
            gone.insert(name.clone(), route.clone());
        }
        stays
    });
    if !gone.is_empty() {
        tokio::spawn(async move {
            if let Ok(plugins) = Plugins::beside().await {
                detach(&plugins, &gone).await;
            }
        });
    }
    for (name, route) in routes {
        links.entry(name.clone()).or_insert_with(|| {
            let task = to_machine(name.clone(), route.clone(), port, Arc::clone(shared));
            (route.clone(), Aborting(tokio::spawn(task)))
        });
    }
}

async fn to_machine(name: String, route: Route, port: u16, shared: Arc<Shared>) {
    let mut pause = Pause::default();
    loop {
        let ended = link_to_machine(&name, &route, port, &shared).await;
        pause.after(ended, &name, &shared).await;
    }
}

const IS_OFF: &str = "the machine is off";

/// Why a link is not up.
enum Broken {
    /// The machine is off, and each look takes a process of its own.
    Off,
    Because(String),
}

impl From<String> for Broken {
    fn from(why: String) -> Self {
        Self::Because(why)
    }
}

async fn link_to_machine(
    name: &str,
    route: &Route,
    port: u16,
    shared: &Shared,
) -> Result<(), Broken> {
    let plugins = Plugins::beside().await?;
    // Reaching one that is off could start it.
    if !place::machine_runs(&plugins, &route.plugin_id, &route.machine).await? {
        let off = Err(Broken::Because(IS_OFF.to_owned()));
        return if plugins.are_apart() {
            Err(Broken::Off)
        } else {
            off
        };
    }
    let reach = place::machine_reach(&plugins, &route.plugin_id, &route.machine, false).await?;
    let mut command = Command::new(reach.program);
    command.args(reach.arguments).arg(login(&attach(port)));
    let mut pipe = open(command).await?;
    shared.note(name, Some(UP));
    link::dial(&mut pipe, ([127, 0, 0, 1], port).into()).await?;
    Ok(())
}

/// What a machine runs.
fn attach(port: u16) -> String {
    format!("{}; exec bcode broker at attach {port}", place::HAS_BROKER)
}

const UP: LinkState = LinkState {
    is_up: true,
    detail: None,
};

/// The time between a link that ended and the next one.
struct Pause {
    next: Duration,
    begun: tokio::time::Instant,
}

impl Default for Pause {
    fn default() -> Self {
        Self {
            next: FIRST_PAUSE,
            begun: tokio::time::Instant::now(),
        }
    }
}

impl Pause {
    /// Note why the link ended, and wait until it is time for another one.
    async fn after(&mut self, ended: Result<(), Broken>, name: &str, shared: &Shared) {
        let is_off = matches!(ended, Err(Broken::Off));
        let detail = match ended {
            Ok(()) => "the connection ended".to_owned(),
            Err(Broken::Off) => IS_OFF.to_owned(),
            Err(Broken::Because(why)) => why,
        };
        let state = LinkState {
            is_up: false,
            detail: Some(detail),
        };
        shared.note(name, Some(state));
        // One that held for a while ended for a new reason.
        if self.begun.elapsed() > LONGEST_PAUSE {
            self.next = FIRST_PAUSE;
        }
        let pause = tokio::time::sleep(self.take(is_off));
        if is_off {
            tokio::select! {
                () = pause => {}
                () = until(DAEMON_EVERY, plugins::is_running) => {}
            }
        } else {
            pause.await;
        }
        self.begun = tokio::time::Instant::now();
    }

    /// How long to wait now. The next one is longer, but one that was off is a new beginning.
    fn take(&mut self, is_off: bool) -> Duration {
        if is_off {
            self.next = FIRST_PAUSE;
            return OFF_PAUSE;
        }
        let now = self.next;
        self.next = (now * 2).min(LONGEST_PAUSE);
        now
    }
}

/// Wait until this is so, and look for it again and again.
async fn until(every: Duration, is_so: impl AsyncFn() -> bool) {
    loop {
        tokio::time::sleep(every).await;
        if is_so().await {
            return;
        }
    }
}

type Pipe = tokio::io::Join<BufReader<tokio::process::ChildStdout>, tokio::process::ChildStdin>;

/// A command's input and output from where its Bcode began to answer, with the command.
struct Open {
    pipe: Pipe,
    _child: tokio::process::Child,
}

impl AsyncRead for Open {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.pipe).poll_read(context, buffer)
    }
}

impl tokio::io::AsyncWrite for Open {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.pipe).poll_write(context, buffer)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.pipe).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.pipe).poll_shutdown(context)
    }
}

async fn open(mut command: Command) -> Result<Open, String> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Nobody is there to be asked.
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("SSH_ASKPASS", "false")
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| error.to_string())?;
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err("the connection could not be begun".to_owned());
    };
    let words = tokio::spawn(last_line(stderr));
    let mut output = BufReader::new(stdout);
    let begin = async {
        let (mut line, mut all) = (Vec::new(), 0);
        loop {
            line.clear();
            // A machine could send a line that never ends.
            let mut rest = (&mut output).take(MOST_GREETING - all);
            let length = rest.read_until(b'\n', &mut line).await.unwrap_or(0);
            all += length as u64;
            if length == 0 {
                return false;
            }
            if line.trim_ascii() == MARK.as_bytes() {
                return true;
            }
        }
    };
    match tokio::time::timeout(ANSWER_LIMIT, begin).await {
        Ok(true) => Ok(Open {
            pipe: tokio::io::join(output, stdin),
            _child: child,
        }),
        Ok(false) => {
            drop(child);
            let words = tokio::time::timeout(Duration::from_secs(1), words).await;
            let words = words.ok().and_then(Result::ok).flatten();
            Err(words.unwrap_or_else(|| "the connection ended before it began".to_owned()))
        }
        Err(_) => Err("it does not answer".to_owned()),
    }
}

/// Read what a connection complains about, so that it never waits for that. Returns the last line.
pub async fn last_line(output: impl AsyncRead + Unpin) -> Option<String> {
    let mut lines = BufReader::new(output);
    let (mut line, mut last) = (Vec::new(), None);
    while (&mut lines)
        .take(MOST_LINE)
        .read_until(b'\n', &mut line)
        .await
        .is_ok_and(|length| length > 0)
    {
        let text = crate::plugins::printable(&String::from_utf8_lossy(&line));
        if !text.is_empty() {
            last = Some(text);
        }
        line.clear();
    }
    last
}

/// How the links are, as the keeper noted it last. None when it does not run.
pub fn links(store: &Store) -> Option<Links> {
    let name = service(store).ok()?.name;
    let state = Manager::here().and_then(|manager| manager.state(&name));
    let runs = state.is_ok_and(|state| state == State::Running);
    runs.then(|| read(&store.links_file()).ok().flatten().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_daemon_that_starts_ends_the_pause() {
        let looks = std::cell::Cell::new(0);
        let is_so = async || {
            looks.set(looks.get() + 1);
            looks.get() == 3
        };
        until(Duration::from_millis(1), is_so).await;
        assert_eq!(looks.get(), 3);
    }

    #[test]
    fn one_that_is_off_is_looked_at_less_often_than_one_that_fails() {
        let mut pause = Pause::default();
        assert_eq!(
            [(); 2].map(|()| pause.take(false)),
            [FIRST_PAUSE, FIRST_PAUSE * 2]
        );
        while pause.next < LONGEST_PAUSE {
            pause.take(false);
        }
        assert!(pause.take(true) > LONGEST_PAUSE);
        assert_eq!(pause.take(false), FIRST_PAUSE);
    }

    #[tokio::test]
    async fn an_access_to_a_broker_with_a_public_address_is_ended_later() {
        use crate::access::tests::{admits, end_box, fake, set_up_with_box};
        let directory = tempfile::tempdir().expect("directory");
        let (broker, origin) = fake().await;
        let store = set_up_with_box(directory.path(), &origin, &broker);
        assert_eq!(store.broker().expect("read").expect("broker").port, None);
        broker.lock().expect("broker").is_away = true;
        assert!(end_box(&store).await.later.is_some());
        assert!(admits(&broker));

        broker.lock().expect("broker").is_away = false;
        let ended = async {
            while !store.routes().expect("routes").is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::select! {
            stopped = run(directory.path()) => panic!("the keeper ended: {stopped:?}"),
            ended = tokio::time::timeout(Duration::from_secs(30), ended) => ended.expect("ended"),
        }
        assert!(!admits(&broker));
        assert!(links_noted(&store).is_empty());
    }

    fn links_noted(store: &Store) -> Links {
        read(&store.links_file()).expect("read").expect("noted")
    }

    #[tokio::test]
    async fn a_machine_says_what_its_bcode_lacks() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().expect("directory");
        let program = directory.path().join("bcode");
        let said = async || {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", &attach(1)]);
            command.env(
                "PATH",
                format!("{}:/usr/bin:/bin", directory.path().display()),
            );
            open(command).await.err().expect("no broker")
        };
        let none = said().await;
        assert!(none.starts_with("there is no Bcode on it"), "{none}");
        // A release and a later build can have the same number.
        let text = "#!/bin/sh\n[ \"$*\" = --version ] && echo 'bcode v0.0.1-alpha.1'\n";
        let new = directory.path().join("new");
        std::fs::write(&new, text).expect("program");
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).expect("mode");
        std::fs::rename(&new, &program).expect("program");
        let older = said().await;
        assert!(
            older.starts_with("its Bcode, bcode v0.0.1-alpha.1, has no `bcode broker`"),
            "{older}"
        );
    }

    #[tokio::test]
    async fn a_line_without_an_end_does_not_fill_the_memory() {
        let endless = tokio::io::repeat(b'x').take(64 * 1024 * 1024);
        let last = last_line(endless.chain(&b"\nwhy\n"[..])).await;
        assert_eq!(last.as_deref(), Some("why"));
        let mut command = Command::new("sh");
        command.args(["-c", "exec cat /dev/zero"]);
        assert!(open(command).await.is_err());
    }

    #[tokio::test]
    async fn a_broker_that_was_tried_leaves_its_port_to_the_keeper() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let (_current, held) = watch::channel::<Current>(None);
        let brought = Brought {
            held: Aborting(tokio::spawn(link::hold(listener, held))),
            linked: Aborting(tokio::spawn(std::future::pending())),
        };
        let _waiting = tokio::net::TcpStream::connect(address).await.expect("held");
        brought.end().await;
        TcpListener::bind(address).await.expect("free again");
    }
}
