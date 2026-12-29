//! A stand-in for the service: its sprites, its limits and its own time.
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{BufRead as _, BufReader, Read as _, Write as _},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

/// A token that must not be seen anywhere.
pub const TOKEN: &str = "fm2_MARKER-first";
/// The one that the service makes from it.
pub const NARROW: &str = "fm2_MARKER-narrow";
/// The one for SSH, which the service makes from that.
pub const BOUND: &str = "fm2_MARKER-bound";

/// The one that only reads usage.
pub const USAGE: &str = "fm2_MARKER-usage";

/// What happens to a request instead of the usual.
#[derive(Clone, Debug)]
pub enum Fault {
    /// This answer: status, seconds to wait, and body. Nothing is done.
    Say(u16, Option<u64>, Value),
    /// It is done, but the connection ends without an answer.
    Lose,
    /// None, so that the next one is for a later request.
    Spare,
}

#[derive(Clone, Debug)]
pub struct Sprite {
    pub id: String,
    pub status: &'static str,
    pub labels: Vec<String>,
    pub made_at: u64,
    pub config: Value,
    /// When it was last used, in the service's time.
    pub used_at: u64,
    /// How many more questions a deleted one answers.
    pub lingers: u32,
    /// Whether its memory is lost while it sleeps.
    pub forgets: bool,
    pub last_start: Value,
    pub is_spent: bool,
}

#[derive(Default)]
pub struct World {
    pub sprites: BTreeMap<String, Sprite>,
    pub now: u64,
    pub made: u32,
    /// How many sprites are on a page.
    pub page: usize,
    /// Of requests that begin so, the next ones.
    pub faults: VecDeque<(&'static str, Fault)>,
    /// Each request, with its body.
    pub asked: Vec<String>,
    pub tokens: BTreeMap<String, String>,
    pub deletes_after: u32,
    /// How many more lists show a deleted one, as if nothing had happened.
    pub lists_after: u32,
    behind: Option<Value>,
    /// Whether a copy does not get the labels of its source.
    pub drops_labels: bool,
    /// Whether nothing can be installed.
    pub lacks_tools: bool,
    /// Why a suspend ends the programs of a sprite.
    pub keeps_no_memory: Option<&'static str>,
    /// Whether usage is counted completely.
    pub counted_all: bool,
    /// What each token's organization is called, if not the usual.
    pub organizations: BTreeMap<String, &'static str>,
}

impl World {
    pub fn add(&mut self, name: &str, status: &'static str) -> String {
        self.made += 1;
        let id = format!("0191d3a4-0000-7000-8000-{:012}", self.made);
        let sprite = Sprite {
            id: id.clone(),
            status,
            labels: vec!["machine=managed".to_owned()],
            made_at: self.now,
            config: json!({ "max_cpus": 4, "max_ram_gb": 8, "max_disk_gb": 100 }),
            used_at: self.now,
            lingers: 0,
            forgets: false,
            last_start: Value::Null,
            is_spent: false,
        };
        self.sprites.insert(name.to_owned(), sprite);
        format!("{name}--{id}")
    }

    /// Have so many seconds pass, in which nobody uses any.
    pub fn wait(&mut self, seconds: u64) {
        self.now += seconds;
        for sprite in self.sprites.values_mut() {
            if sprite.status == "running" && self.now - sprite.used_at >= 30 {
                sprite.status = "suspended";
            }
        }
    }

    pub fn get(&self, name: &str) -> &Sprite {
        &self.sprites[name]
    }

    pub fn changed(&self) -> Vec<String> {
        let asked = self.asked.iter().filter(|line| !line.starts_with("GET "));
        asked.cloned().collect()
    }

    fn shown(&self, name: &str) -> Value {
        let sprite = &self.sprites[name];
        let made = date(sprite.made_at) + Duration::from_micros(458_785);
        let mut config = sprite.config.clone();
        config["init"] = json!("auto");
        config["ephemeral_disk"] = json!(false);
        for size in ["max_ram_gb", "max_disk_gb"] {
            config[size] = json!(config[size].as_f64());
        }
        json!({
            "type": "sprite",
            "org_id": "my-org",
            // The same for all.
            "external_group_id": "my-org",
            "created_at_ms": made.timestamp_millis(),
            "updated_at": made.to_rfc3339_opts(SecondsFormat::Micros, true),
            "last_warming_at": null,
            "version": null,
            "id": sprite.id,
            "name": name,
            "organization": "my-org",
            "status": sprite.status,
            "vm_snapshot": { "machine": { "vcpu_count": 2, "mem_size_mib": 4096 }, "status": "running" },
            "labels": sprite.labels,
            "config": config,
            "created_at": made.to_rfc3339_opts(SecondsFormat::Micros, true),
            "last_start": sprite.last_start,
            "last_error": (sprite.status == "error").then_some("image_publish_failed"),
            "spend_limit": { "reached": sprite.is_spent },
        })
    }

    fn wake(&mut self, name: &str) -> Value {
        let now = self.now;
        let sprite = self.sprites.get_mut(name).expect("sprite");
        let from = sprite.status;
        // It says so of one that was only kept warm, too.
        let resumed = from != "cold" && !sprite.forgets;
        sprite.used_at = now;
        if from != "running" {
            sprite.status = "running";
            let from = match from {
                "warm" => "warm_stopped",
                "cold" => "stopped",
                other => other,
            };
            sprite.last_start = json!({ "at_ms": date(now).timestamp_millis(), "from": from, "reason": null, "resumed": resumed });
        }
        let kind = if resumed { "sprite_resumed" } else { "vm" };
        json!({ "type": kind, "from": from })
    }

    fn list(&mut self, query: &str, token: &str) -> (u16, String) {
        let asked = |wanted: &str| {
            let mut pairs = query.split('&').filter_map(|pair| pair.split_once('='));
            pairs.find(|(key, _)| *key == wanted).map(|(_, it)| it)
        };
        let prefix = asked("prefix").unwrap_or_default();
        let from: usize = asked("continuation_token").map_or(0, |it| it.parse().expect("page"));
        let names = self.sprites.keys().filter(|name| name.starts_with(prefix));
        let names: Vec<_> = names.collect();
        let until = names.len().min(from + self.page);
        let shown = names[from..until].iter().map(|name| self.shown(name));
        let mut sprites: Vec<_> = shown.collect();
        if self.lists_after > 0 {
            self.lists_after -= 1;
            sprites.extend(self.behind.clone());
        }
        let has_more = until < names.len();
        let page = json!({
            "name": self.organizations.get(token).unwrap_or(&"my-org"),
            "sprites": sprites,
            "has_more": has_more,
            "next_continuation_token": has_more.then(|| until.to_string()),
        });
        (200, page.to_string())
    }

    fn create(&mut self, body: &Value, token: &str) -> (u16, String) {
        let name = body["name"].as_str().expect("name").to_owned();
        if self.sprites.contains_key(&name) {
            let told = json!({ "error": "name taken", "code": "already_exists" });
            return (409, told.to_string());
        }
        // One that is limited labels them itself, and may not do more.
        for (field, what) in [
            ("labels", "sprite labels"),
            (
                "external_group_id",
                "a sprite's cluster or provider parameters",
            ),
        ] {
            if token == NARROW && !body[field].is_null() {
                let told = json!({ "error": format!("this token cannot choose {what}") });
                return (403, told.to_string());
            }
        }
        self.add(&name, "running");
        let at = date(self.now + 2).timestamp_millis();
        let sprite = self.sprites.get_mut(&name).expect("sprite");
        sprite.config = body["config"].clone();
        sprite.last_start =
            json!({ "at_ms": at, "from": "stopped", "reason": null, "resumed": false });
        (201, self.shown(&name).to_string())
    }

    fn change(&mut self, name: &str, what: &str, body: &Value) -> (u16, String) {
        if self.sprites[name].is_spent {
            let told = json!({ "code": "sprite_spend_limit_reached", "message": "no more" });
            return (403, told.to_string());
        }
        let last = match what {
            "start" => self.wake(name),
            "stop" => {
                assert_eq!(body["cold"], true, "its memory would stay");
                self.sprites.get_mut(name).expect("sprite").status = "cold";
                json!({ "type": "sprite_stopped", "status": "stopped", "reason": null })
            }
            "suspend" => {
                let reason = self.keeps_no_memory;
                let (status, told) = match reason {
                    None => ("suspended", "suspended"),
                    Some("suspend_failed") => ("cold", "stopped"),
                    Some(_) => ("warm", "warm_stopped"),
                };
                self.sprites.get_mut(name).expect("sprite").status = status;
                json!({ "type": "sprite_stopped", "status": told, "reason": reason })
            }
            "exec" => {
                self.wake(name);
                let installs = body["argv"].to_string().contains("apt-get");
                let status = i32::from(installs && self.lacks_tools);
                json!({ "type": "exec", "exit_status": status, "stdout": "" })
            }
            "checkpoint" => json!({ "type": "info", "data": "  ID: v1" }),
            "fork" => {
                let new = body["new_sprite_name"].as_str().expect("name").to_owned();
                self.add(&new, "cold");
                let source = self.sprites[name].clone();
                let sprite = self.sprites.get_mut(&new).expect("sprite");
                sprite.config = source.config;
                sprite.labels = source.labels;
                if self.drops_labels {
                    sprite.labels.clear();
                }
                json!({ "type": "fork", "sprite_name": new })
            }
            other => panic!("nobody does {other}"),
        };
        let first = json!({ "type": "sprite_status", "accepted": what });
        (200, format!("{first}\n{last}\n"))
    }

    fn answer(&mut self, method: &str, path: &str, token: &str, body: &Value) -> (u16, String) {
        if !self.tokens.contains_key(token) {
            let told = json!({ "error": format!("authentication failed for {token}") });
            return (401, told.to_string());
        }
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let parts: Vec<_> = path.trim_start_matches("/v1/").split('/').collect();
        if let ["sprites", name, ..] = parts[..]
            && !self.sprites.contains_key(name)
        {
            let error = json!({ "code": "not_found", "message": "no such sprite", "details": {} });
            return (404, json!({ "error": error }).to_string());
        }
        match (method, &parts[..]) {
            ("GET", ["sprites"]) => self.list(query, token),
            ("POST", ["sprites"]) => self.create(body, token),
            ("GET", ["sprites", name]) => {
                let shown = self.shown(name).to_string();
                let sprite = self.sprites.get_mut(*name).expect("sprite");
                if sprite.status == "deleting" {
                    sprite.lingers -= 1;
                    if sprite.lingers == 0 {
                        self.sprites.remove(*name);
                    }
                }
                (200, shown)
            }
            ("PUT", ["sprites", name]) => {
                let sprite = self.sprites.get_mut(*name).expect("sprite");
                for (what, value) in body["config"].as_object().expect("config") {
                    sprite.config[what] = value.clone();
                }
                // Not told in the documentation, so nothing may depend on it.
                (200, "{\"type\":\"something\"}\n".to_owned())
            }
            ("DELETE", ["sprites", name]) => {
                let lingers = self.deletes_after;
                self.behind = Some(self.shown(name));
                let sprite = self.sprites.get_mut(*name).expect("sprite");
                sprite.status = "deleting";
                sprite.lingers = lingers;
                if lingers == 0 {
                    self.sprites.remove(*name);
                }
                (204, String::new())
            }
            ("POST", ["sprites", name, what]) => self.change(name, what, body),
            ("GET", ["usage", _]) if token == NARROW => {
                let told = "token does not allow this request: resource_unspecified";
                (403, json!({ "error": told }).to_string())
            }
            ("GET", ["usage", _]) => {
                let one = json!({
                    "cpu_time_sec": 3600.0,
                    "reserved_memory_byte_sec": 2.0 * 3600.0 * 1_073_741_824.0,
                    "hot_storage_byte_sec": 0.0,
                    "storage_byte_sec": 0.0,
                    "storage_write_requests": 1000,
                });
                (
                    200,
                    json!({ "usage": [one], "partial": !self.counted_all }).to_string(),
                )
            }
            ("GET", ["tokens", "self"]) => (200, json!({ "id": self.tokens[token] }).to_string()),
            ("POST", ["tokens"]) if !body["ttl"].is_null() => {
                assert_eq!(body["name_prefix"], "bcode-");
                let key = body["ssh_key"].as_str().expect("key");
                assert!(key.starts_with("ssh-ed25519 "), "{key}");
                (201, json!({ "id": "narrow:1", "token": BOUND }).to_string())
            }
            ("POST", ["tokens"]) => {
                if token == NARROW {
                    let told = json!({ "error": "token does not allow this request" });
                    return (403, told.to_string());
                }
                let (id, new) = if body["privileges"] == json!(["usage.read"]) {
                    assert!(body["policy"].is_null());
                    ("usage", USAGE)
                } else {
                    ("narrow", NARROW)
                };
                self.tokens.insert(new.to_owned(), id.to_owned());
                (201, json!({ "id": id, "token": new }).to_string())
            }
            ("DELETE", ["tokens", id]) => {
                let below = format!("{id}:");
                self.tokens
                    .retain(|_, known| known != id && !known.starts_with(&below));
                (204, String::new())
            }
            _ => panic!("nobody answers {method} {path}"),
        }
    }
}

/// The service's time as a date.
fn date(seconds: u64) -> DateTime<Utc> {
    let first = DateTime::parse_from_rfc3339("2026-12-27T02:37:00Z").expect("date");
    first.to_utc() + Duration::from_secs(seconds)
}

/// The service on a port of this computer.
#[derive(Clone)]
pub struct Fake {
    pub address: String,
    world: Arc<Mutex<World>>,
}

impl Fake {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("port");
        let address = format!("http://{}", listener.local_addr().expect("address"));
        let world = World {
            page: 50,
            tokens: [
                (TOKEN.to_owned(), "first".to_owned()),
                (NARROW.to_owned(), "narrow".to_owned()),
                (USAGE.to_owned(), "usage".to_owned()),
            ]
            .into(),
            ..World::default()
        };
        let world = Arc::new(Mutex::new(world));
        let served = world.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                serve(stream, &served);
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

fn serve(stream: TcpStream, world: &Mutex<World>) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut words = line.split(' ');
    let (Some(method), Some(path)) = (words.next(), words.next()) else {
        return;
    };
    let mut headers = BTreeMap::new();
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).expect("header");
        let Some((name, value)) = header.trim().split_once(": ") else {
            break;
        };
        headers.insert(name.to_ascii_lowercase(), value.to_owned());
    }
    let length = headers.get("content-length");
    let length = length.map_or(0, |length| length.parse().expect("length"));
    let mut body = vec![0; length];
    reader.read_exact(&mut body).expect("body");
    let text = String::from_utf8(body).expect("text");
    let body: Value = serde_json::from_str(&text).unwrap_or_default();
    // Another version is another service.
    assert_eq!(headers["sprites-api-version"], "2026-12-01");
    let token = headers["authorization"]
        .strip_prefix("Bearer ")
        .expect("token");

    let mut world = world.lock().expect("world");
    let request = format!("{method} {path}");
    world
        .asked
        .push(format!("{request} {text}").trim_end().to_owned());
    let fault = (world.faults.iter()).position(|(wanted, _)| request.starts_with(wanted));
    let fault = fault.and_then(|at| world.faults.remove(at));
    let mut wait = String::new();
    let (status, text) = match fault {
        Some((_, Fault::Say(status, seconds, body))) => {
            if let Some(seconds) = seconds {
                wait = format!("Retry-After: {seconds}\r\n");
            }
            let text = body
                .as_str()
                .map_or_else(|| body.to_string(), str::to_owned);
            (status, text)
        }
        Some((_, Fault::Lose)) => {
            world.answer(method, path, token, &body);
            return;
        }
        None | Some((_, Fault::Spare)) => world.answer(method, path, token, &body),
    };
    let now = date(world.now).to_rfc2822();
    drop(world);
    let length = text.len();
    let answer = format!(
        "HTTP/1.1 {status} OK\r\nDate: {now}\r\n{wait}Content-Length: {length}\r\nConnection: close\r\n\r\n{text}"
    );
    // Whoever asked may be gone.
    let _ = reader.get_mut().write_all(answer.as_bytes());
}
