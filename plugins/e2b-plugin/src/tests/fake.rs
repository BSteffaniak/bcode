//! A stand-in for a service: its machines with their programs, which run on this computer, and its ways
//! to lose requests, answers and connections.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::DateTime;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{BufRead as _, BufReader, Read, Write as _},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{ChildStdin, Command, Stdio},
    sync::{Arc, Mutex, MutexGuard, mpsc},
};

/// A key and a token that must not be seen anywhere.
pub const KEY: &str = "mtm_MARKER-key";
pub const TOKEN: &str = "MARKER-access";

/// What happens to a request instead of the usual.
#[derive(Clone, Debug)]
pub enum Fault {
    /// This answer: status, seconds to wait, and body. Nothing is done.
    Say(u16, Option<u64>, Value),
    /// It is done, but the connection ends without an answer.
    LoseAnswer,
    /// The connection ends before anything is done.
    LoseQuestion,
    /// Of what a program prints, only so many bytes come through. Then the connection ends.
    Cut(usize),
}

#[derive(Clone, Debug)]
pub struct Machine {
    pub state: &'static str,
    pub metadata: BTreeMap<String, String>,
    pub ends: u64,
    pub started: u64,
    pub ran: u64,
    /// Its programs do not answer, and did not when it was paused.
    pub hangs: bool,
    /// What it was asked for with.
    pub asked: Value,
}

#[derive(Default)]
pub struct World {
    pub machines: BTreeMap<String, Machine>,
    /// Answers to requests that were made once, by their name.
    once: BTreeMap<String, String>,
    pub page: usize,
    /// Of requests that begin so, the next ones.
    pub faults: VecDeque<(&'static str, Fault)>,
    /// Each request, with its body.
    pub asked: Vec<String>,
    /// The size of each piece of input that a program was sent.
    pub parts: Vec<usize>,
    /// Programs that run, by their number.
    programs: BTreeMap<u64, Option<ChildStdin>>,
    /// What somebody else does to a machine while the next program begins there.
    pub meanwhile: Option<fn(&mut Machine)>,
    /// The home directory of all machines.
    pub home: PathBuf,
}

pub fn now() -> u64 {
    crate::place::now()
}

fn date(at: u64) -> String {
    let at = DateTime::from_timestamp(i64::try_from(at).expect("time"), 0);
    at.expect("time").to_rfc3339()
}

impl World {
    pub fn add(&mut self, state: &'static str, metadata: &[(&str, &str)]) -> String {
        let id = format!("i{:019}", self.machines.len() + 1);
        let pairs = metadata
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
        let machine = Machine {
            state,
            metadata: pairs.collect(),
            ends: now() + 3600,
            started: now() - 7200,
            ran: 3600,
            hangs: false,
            asked: Value::Null,
        };
        self.machines.insert(id.clone(), machine);
        id
    }

    /// One that Bcode made.
    pub fn ours(&mut self, state: &'static str, name: &str) -> String {
        self.add(state, &[("machine", "managed"), ("name", name)])
    }

    pub fn changed(&self) -> Vec<&str> {
        let all = self.asked.iter().map(String::as_str);
        all.filter(|line| !line.starts_with("GET ")).collect()
    }

    fn shown(&self, id: &str, whole: bool) -> Value {
        let machine = &self.machines[id];
        let mut shown = json!({
            "sandboxID": id,
            "templateID": "tpl1",
            "alias": "base",
            "state": machine.state,
            "metadata": machine.metadata,
            "startedAt": date(machine.started),
            "endAt": date(machine.ends),
            "cpuCount": 2, "memoryMB": 2048, "diskSizeMB": 20480,
        });
        if whole {
            shown["envdAccessToken"] = json!(TOKEN);
            shown["domain"] = Value::Null;
        }
        shown
    }

    fn list(&self, query: &str) -> (u16, String, Option<String>) {
        let asked = |wanted: &str| {
            let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
            let found = pairs.find(|(name, _)| *name == wanted);
            found.map(|(_, value)| {
                value
                    .replace("%3D", "=")
                    .replace("%26", "&")
                    .replace("%2C", ",")
            })
        };
        let states = asked("state").unwrap_or_else(|| "running".to_owned());
        let labels = asked("metadata").unwrap_or_default();
        let labels: Vec<_> = labels
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .collect();
        let fits = |machine: &Machine| {
            states.split(',').any(|state| state == machine.state)
                && labels.iter().all(|(name, value)| {
                    machine.metadata.get(*name).map(String::as_str) == Some(*value)
                })
        };
        let all = self.machines.iter().filter(|(_, machine)| fits(machine));
        let from: usize = asked("nextToken").map_or(0, |from| from.parse().expect("page"));
        let found: Vec<_> = all.map(|(id, _)| self.shown(id, false)).collect();
        let until = found.len().min(from + self.page);
        let next = (until < found.len()).then(|| until.to_string());
        (200, json!(found[from..until]).to_string(), next)
    }

    fn create(&mut self, body: &Value, once: &str) -> (u16, String) {
        if let Some(made) = self.once.get(once) {
            return (201, self.shown(made, true).to_string());
        }
        let metadata = body["metadata"].as_object().expect("metadata");
        let pairs: Vec<_> = metadata
            .iter()
            .map(|(name, value)| (&**name, value.as_str().expect("text")))
            .collect();
        let id = self.add("running", &pairs);
        let machine = self.machines.get_mut(&id).expect("machine");
        machine.started = now();
        machine.ends = now() + body["timeout"].as_u64().expect("timeout");
        machine.asked = body.clone();
        self.once.insert(once.to_owned(), id.clone());
        (201, self.shown(&id, true).to_string())
    }

    fn change(&mut self, id: &str, what: &str, body: &Value) -> (u16, String) {
        let machine = self.machines.get_mut(id).expect("machine");
        let ends = body["timeout"].as_u64().map(|time| now() + time);
        match what {
            "timeout" if machine.state == "paused" => {
                return (
                    409,
                    json!({ "code": 409, "message": "it is paused" }).to_string(),
                );
            }
            "timeout" => machine.ends = ends.expect("timeout"),
            "pause" if machine.state == "paused" => {
                return (
                    409,
                    json!({ "code": 409, "message": "already paused" }).to_string(),
                );
            }
            "pause" if machine.hangs && body["memory"] == false => {
                let why = "the sandbox guest agent is not responding";
                return (503, json!({ "code": 503, "message": why }).to_string());
            }
            "pause" => machine.state = "paused",
            "connect" => {
                let is_paused = machine.state == "paused";
                if is_paused && machine.hangs && body["memory"] != false {
                    let reason = "sandbox_snapshot_guest_agent_unresponsive";
                    let told = json!({ "code": 409, "message": "no", "error_code": reason });
                    return (409, told.to_string());
                }
                // It starts from its disk then, and else is only given more time.
                machine.hangs &= !is_paused;
                machine.state = "running";
                machine.ends = ends
                    .expect("timeout")
                    .max(if is_paused { 0 } else { machine.ends });
                return (201, self.shown(id, true).to_string());
            }
            other => panic!("nobody does {other}"),
        }
        (204, String::new())
    }

    fn answer(&mut self, request: &Request) -> (u16, String, Option<String>) {
        let plain = |(status, text): (u16, String)| (status, text, None);
        let (path, query) = request.path.split_once('?').unwrap_or((&request.path, ""));
        if path == "/pricing.json" {
            let sandboxes = json!({
                "vcpu_hour": 0.5, "gib_ram_hour": 0.125, "paused_storage_gb_month": 3,
            });
            let list = json!({ "credit_eur": 0.01, "currency": "EUR", "sandboxes": sandboxes });
            return (200, list.to_string(), None);
        }
        if request.headers.get("x-api-key").map(String::as_str) != Some(KEY) {
            let given = request.headers.get("x-api-key");
            let told = json!({ "code": 401, "message": format!("no key {given:?}") });
            return (401, told.to_string(), None);
        }
        let parts: Vec<_> = path.trim_start_matches('/').split('/').collect();
        let id = match parts[..] {
            ["v1" | "v2", "sandboxes", id, ..] | ["sandboxes", id, ..] => Some(id),
            _ => None,
        };
        if id.is_some_and(|id| !self.machines.contains_key(id)) {
            let told = json!({ "code": 404, "message": "there is none" });
            return (404, told.to_string(), None);
        }
        match (&*request.method, &parts[..]) {
            ("GET", ["v2", "sandboxes"]) => self.list(query),
            ("POST", ["v2", "sandboxes"]) => {
                plain(self.create(&request.json(), &request.headers["idempotency-key"]))
            }
            ("GET", ["sandboxes", id]) => (200, self.shown(id, true).to_string(), None),
            ("DELETE", ["sandboxes", id]) => {
                self.machines.remove(*id);
                (204, String::new(), None)
            }
            (
                "POST",
                ["sandboxes", id, what @ ("timeout" | "pause")]
                | ["v2", "sandboxes", id, what @ "connect"],
            ) => plain(self.change(id, what, &request.json())),
            ("PATCH", ["v1", "sandboxes", id]) => {
                let name = request.json()["name"].as_str().expect("name").to_owned();
                let machine = self.machines.get_mut(*id).expect("machine");
                machine.metadata.insert("name".to_owned(), name);
                (200, self.shown(id, false).to_string(), None)
            }
            ("GET", ["v1", "sandboxes", id, "usage"]) => {
                let ran = self.machines[*id].ran * 1000;
                let used = json!({ "runningMs": ran, "pausedMs": 0, "credits": { "total": 1.25 } });
                (200, used.to_string(), None)
            }
            ("GET", ["v1", "billing", "balance"]) => (
                200,
                json!({ "credits": 250.5, "hold": null }).to_string(),
                None,
            ),
            (method, _) => panic!("nobody answers {method} {path}"),
        }
    }
}

struct Request {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl Request {
    fn read(reader: &mut BufReader<TcpStream>) -> Option<Self> {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let mut words = line.split(' ');
        let (method, path) = (words.next()?.to_owned(), words.next()?.to_owned());
        let mut headers = BTreeMap::new();
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).ok()?;
            let Some((name, value)) = header.trim().split_once(": ") else {
                break;
            };
            headers.insert(name.to_ascii_lowercase(), value.to_owned());
        }
        let length = headers.get("content-length");
        let mut body = vec![0; length.map_or(0, |length| length.parse().expect("length"))];
        reader.read_exact(&mut body).ok()?;
        Some(Self {
            method,
            path,
            headers,
            body,
        })
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_default()
    }
}

/// The service on a port of this computer.
#[derive(Clone)]
pub struct Fake {
    pub address: String,
    world: Arc<Mutex<World>>,
}

impl Fake {
    pub fn start(home: PathBuf) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("port");
        let address = format!("http://{}", listener.local_addr().expect("address"));
        let world = Arc::new(Mutex::new(World {
            page: 100,
            home,
            ..World::default()
        }));
        let served = world.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let served = served.clone();
                std::thread::spawn(move || serve(stream, &served));
            }
        });
        Self { address, world }
    }

    pub fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().expect("world")
    }

    pub fn fail(&self, request: &'static str, fault: Fault) {
        self.world().faults.push_back((request, fault));
    }
}

fn say(stream: &mut TcpStream, status: u16, more: &str, text: &str) {
    let length = text.len();
    let answer = format!(
        "HTTP/1.1 {status} X\r\n{more}Content-Length: {length}\r\nConnection: close\r\n\r\n{text}"
    );
    // Whoever asked may be gone.
    let _ = stream.write_all(answer.as_bytes());
}

fn serve(stream: TcpStream, shared: &Mutex<World>) {
    let mut reader = BufReader::new(stream);
    let Some(request) = Request::read(&mut reader) else {
        return;
    };
    let stream = reader.get_mut();
    let line = format!("{} {}", request.method, request.path);
    let mut world = shared.lock().expect("world");
    let is_program = request.path.starts_with("/envd/");
    let body = if is_program {
        ""
    } else {
        std::str::from_utf8(&request.body).expect("text")
    };
    world
        .asked
        .push(format!("{line} {body}").trim_end().to_owned());
    let fault = (world.faults.iter()).position(|(wanted, _)| line.contains(wanted));
    let fault = fault
        .and_then(|at| world.faults.remove(at))
        .map(|(_, fault)| fault);
    let is_lost = match &fault {
        Some(Fault::Say(status, wait, body)) => {
            let wait = wait.map_or_else(String::new, |wait| format!("Retry-After: {wait}\r\n"));
            return say(stream, *status, &wait, &body.to_string());
        }
        Some(Fault::LoseQuestion) => return,
        Some(Fault::LoseAnswer) => true,
        Some(Fault::Cut(_)) | None => false,
    };
    if is_program {
        let id = request.path.split('/').nth(2).expect("machine").to_owned();
        let machine = world.machines.get_mut(&id).expect("machine");
        if machine.state == "paused" {
            // As at Minitap, whoever asks its programs wakes it, for five minutes.
            machine.state = "running";
            machine.ends = now() + 300;
        }
        if machine.hangs {
            drop(world);
            return say(stream, 502, "", "nobody answers");
        }
        assert_eq!(request.headers["x-access-token"], TOKEN);
        let what = request.path.rsplit('/').next().expect("method");
        if what == "Start" {
            if let Some(change) = world.meanwhile.take() {
                change(world.machines.get_mut(&id).expect("machine"));
            }
            drop(world);
            let most = match fault {
                Some(Fault::Cut(most)) => most,
                _ => usize::MAX,
            };
            return run(stream, shared, &request.body[5..], most);
        }
        let (status, told) = instruct(&mut world, what, &request.json());
        drop(world);
        if !is_lost {
            say(stream, status, "", &told.to_string());
        }
        return;
    }
    let (status, text, next) = world.answer(&request);
    drop(world);
    if !is_lost {
        let next = next.map_or_else(String::new, |next| format!("X-Next-Token: {next}\r\n"));
        say(stream, status, &next, &text);
    }
}

/// Do something with a program that runs.
fn instruct(world: &mut World, what: &str, body: &Value) -> (u16, Value) {
    let number = body["process"]["pid"].as_u64().expect("number");
    let Some(input) = world.programs.get_mut(&number) else {
        return (
            404,
            json!({ "code": "not_found", "message": "no such program" }),
        );
    };
    match what {
        "SendInput" => {
            let kind = &body["input"];
            let text = kind["stdin"].as_str().or_else(|| kind["pty"].as_str());
            let bytes = STANDARD.decode(text.expect("input")).expect("base64");
            world.parts.push(bytes.len());
            // A program that reads nothing blocks this, and with it everybody, as in no service. The
            // tests have none.
            let _ = input.as_mut().map(|input| input.write_all(&bytes));
        }
        "CloseStdin" => *input = None,
        "SendSignal" => {
            let number = number.to_string();
            let signal = match body["signal"].as_str() {
                Some("SIGNAL_SIGTERM") => "-TERM",
                Some("SIGNAL_SIGKILL") => "-KILL",
                other => panic!("no signal: {other:?}"),
            };
            let killed = Command::new("kill").args([signal, &number]).status();
            killed.expect("kill");
        }
        "Update" => {}
        other => panic!("nobody does {other}"),
    }
    (200, json!({}))
}

fn message(stream: &mut TcpStream, flags: u8, body: &Value) -> bool {
    let text = body.to_string();
    let length = u32::try_from(text.len()).expect("length");
    let mut bytes = vec![flags];
    bytes.extend(length.to_be_bytes());
    bytes.extend(text.into_bytes());
    // In two pieces, as they may arrive.
    let (first, second) = bytes.split_at(bytes.len() / 2);
    stream.write_all(first).is_ok() && stream.write_all(second).is_ok()
}

/// Run a program and tell what it does, until `most` bytes were told.
fn run(stream: &mut TcpStream, shared: &Mutex<World>, body: &[u8], most: usize) {
    let body: Value = serde_json::from_slice(body).expect("start");
    let arguments = body["process"]["args"].as_array().expect("arguments");
    let arguments = arguments.iter().map(|one| one.as_str().expect("text"));
    let home = shared.lock().expect("world").home.clone();
    let environment = body["process"]["envs"].as_object().expect("environment");
    let environment = environment
        .iter()
        .map(|(name, value)| (name, value.as_str().expect("text")));
    // What is installed there comes before what this computer has.
    let path = std::env::var("PATH").expect("PATH");
    let path = format!("{}:{path}", home.join(".local/bin").display());
    let mut child = Command::new(body["process"]["cmd"].as_str().expect("program"))
        .args(arguments)
        .envs(environment)
        .env("HOME", &home)
        .env("PATH", path)
        .env_remove("XDG_STATE_HOME")
        .current_dir(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("program");
    let number = u64::from(child.id());
    let input = child.stdin.take();
    (shared.lock().expect("world").programs).insert(number, input);
    let head =
        "HTTP/1.1 200 OK\r\nContent-Type: application/connect+json\r\nConnection: close\r\n\r\n";
    let _ = stream.write_all(head.as_bytes());
    message(
        stream,
        0,
        &json!({ "event": { "start": { "pid": number } } }),
    );
    message(stream, 0, &json!({ "event": { "keepalive": {} } }));
    let (sender, printed) = mpsc::channel();
    let output = if body["pty"].is_null() {
        "stdout"
    } else {
        "pty"
    };
    pass(
        "stderr",
        child.stderr.take().expect("errors"),
        sender.clone(),
    );
    pass(output, child.stdout.take().expect("output"), sender);
    let mut left = most;
    let mut is_whole = true;
    for (kind, bytes) in printed {
        let now = bytes.len().min(left);
        left -= now;
        let data = json!({ kind: STANDARD.encode(&bytes[..now]) });
        is_whole = message(stream, 0, &json!({ "event": { "data": data } })) && now == bytes.len();
        if !is_whole {
            break;
        }
    }
    let input = (shared.lock().expect("world").programs).remove(&number);
    drop(input);
    if !is_whole {
        let _ = child.kill();
        let _ = child.wait();
        return;
    }
    let status = child.wait().expect("ended");
    let end = status.code().map_or_else(
        || json!({ "exitCode": -1, "status": "signal: terminated" }),
        // What is 0 is left out, as on the wire.
        |code| match code {
            0 => json!({ "exited": true, "status": "exit status 0" }),
            code => {
                json!({ "exitCode": code, "exited": true, "status": format!("exit status {code}") })
            }
        },
    );
    message(stream, 0, &json!({ "event": { "end": end } }));
    message(stream, 0b10, &json!({}));
}

fn pass(
    kind: &'static str,
    mut from: impl Read + Send + 'static,
    to: mpsc::Sender<(&'static str, Vec<u8>)>,
) {
    std::thread::spawn(move || {
        let mut piece = vec![0; 32 << 10];
        while let Ok(read @ 1..) = from.read(&mut piece) {
            if to.send((kind, piece[..read].to_vec())).is_err() {
                return;
            }
        }
    });
}
