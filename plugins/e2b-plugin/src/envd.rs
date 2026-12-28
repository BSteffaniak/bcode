//! Programs on a machine, by the protocol of the service's `envd` there: Connect with JSON.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Client, Response, header};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};

/// How often a stream says that it is still there, in seconds.
const ALIVE: u64 = 50;
/// After such a silence, a stream is lost.
const SILENCE: Duration = Duration::from_secs(3 * ALIVE);
const CONNECTING: Duration = Duration::from_secs(20);
/// How long one small request may take.
const ASKING: Duration = Duration::from_mins(1);
/// Larger messages than any that `envd` sends.
const MOST_BYTES: usize = 64 << 20;
/// Marks the last message of a stream.
const LAST: u8 = 0b10;

/// Why a program on a machine cannot be followed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Broken {
    /// The connection ended. Nobody knows what became of the program.
    Lost(String),
    /// It was refused, with the reason's name.
    Refused(String, String),
}

impl std::fmt::Display for Broken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Lost(why) => write!(formatter, "the connection to the machine was lost: {why}"),
            Self::Refused(_, why) => write!(formatter, "the machine refused it: {why}"),
        }
    }
}

fn lost(error: &reqwest::Error) -> Broken {
    Broken::Lost(
        if error.is_connect() {
            "it cannot be reached"
        } else if error.is_timeout() {
            "it did not answer in time"
        } else {
            "it ended in between"
        }
        .to_owned(),
    )
}

fn refused(body: &Value) -> Broken {
    let text = |name: &str| body[name].as_str().unwrap_or_default().to_owned();
    match (&*text("code"), text("message")) {
        // The way there failed, or the machine went away.
        ("unavailable" | "aborted" | "canceled" | "deadline_exceeded", why) => Broken::Lost(why),
        (code, why) if why.is_empty() => Broken::Refused(code.to_owned(), code.to_owned()),
        (code, why) => Broken::Refused(code.to_owned(), why),
    }
}

/// What a program did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    /// It runs, with this number.
    Started(u64),
    /// It printed this, also in a terminal.
    Output(Vec<u8>),
    /// It complained.
    Error(Vec<u8>),
    /// It ended with this status.
    Ended(u8),
}

/// The size of a terminal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Window {
    pub columns: u16,
    pub rows: u16,
}

impl Window {
    fn told(self) -> Value {
        json!({ "size": { "cols": self.columns, "rows": self.rows } })
    }
}

/// The way to the programs of one machine.
#[derive(Clone)]
pub struct Envd {
    client: Client,
    address: String,
}

impl Envd {
    /// # Errors
    /// Fails when no connection can be prepared.
    pub fn new(address: String, id: &str, token: Option<&str>) -> Result<Self, String> {
        let failed = |_| "could not prepare a connection to the machine".to_owned();
        let mut headers = header::HeaderMap::new();
        let mut add = |name: &'static str, value: &str, is_secret: bool| {
            let mut value = header::HeaderValue::from_str(value)
                .map_err(|_| "the service gave an unexpected answer".to_owned())?;
            value.set_sensitive(is_secret);
            headers.insert(name, value);
            Ok::<_, String>(())
        };
        add("connect-protocol-version", "1", false)?;
        add("e2b-sandbox-id", id, false)?;
        add("e2b-sandbox-port", "49983", false)?;
        if let Some(token) = token {
            add("x-access-token", token, true)?;
        }
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECTING)
            .tcp_keepalive(Duration::from_secs(15))
            .default_headers(headers)
            .build()
            .map_err(failed)?;
        Ok(Self { client, address })
    }

    fn method(&self, name: &str) -> String {
        format!("{}/process.Process/{name}", self.address)
    }

    async fn ask(&self, name: &str, body: &Value) -> Result<(), Broken> {
        let request = self.client.post(self.method(name)).timeout(ASKING);
        let response = request.json(body).send().await;
        let response = response.map_err(|error| lost(&error))?;
        accepted(response).await.map(drop)
    }

    /// Run a shell command line, in a terminal when there is a window for it.
    pub async fn start(
        &self,
        command: &str,
        window: Option<Window>,
        environment: &BTreeMap<String, String>,
    ) -> Result<Events, Broken> {
        let mut body = json!({
            "process": { "cmd": "/bin/sh", "args": ["-c", command], "envs": environment },
            "stdin": window.is_none(),
        });
        if let Some(window) = window {
            body["pty"] = window.told();
        }
        let text = body.to_string();
        let length = u32::try_from(text.len());
        let length =
            length.map_err(|_| Broken::Refused(String::new(), "it is too long".to_owned()))?;
        let mut message = vec![0];
        message.extend(length.to_be_bytes());
        message.extend(text.into_bytes());
        let request = self
            .client
            .post(self.method("Start"))
            .header(header::CONTENT_TYPE, "application/connect+json")
            .header("keepalive-ping-interval", ALIVE)
            .body(message)
            .send();
        let response = tokio::time::timeout(ASKING, request).await;
        let response = response
            .map_err(|_| Broken::Lost("it did not answer in time".to_owned()))?
            .map_err(|error| lost(&error))?;
        Ok(Events {
            response: accepted(response).await?,
            rest: Vec::new(),
        })
    }

    pub async fn input(&self, program: u64, terminal: bool, bytes: &[u8]) -> Result<(), Broken> {
        let kind = if terminal { "pty" } else { "stdin" };
        let input = json!({ kind: STANDARD.encode(bytes) });
        self.ask(
            "SendInput",
            &json!({ "process": { "pid": program }, "input": input }),
        )
        .await
    }

    pub async fn end_input(&self, program: u64) -> Result<(), Broken> {
        self.ask("CloseStdin", &json!({ "process": { "pid": program } }))
            .await
    }

    pub async fn resize(&self, program: u64, window: Window) -> Result<(), Broken> {
        self.ask(
            "Update",
            &json!({ "process": { "pid": program }, "pty": window.told() }),
        )
        .await
    }

    /// End a program. One in a terminal is killed, as its shell would only ask again otherwise.
    pub async fn end(&self, program: u64, terminal: bool) -> Result<(), Broken> {
        let signal = if terminal {
            "SIGNAL_SIGKILL"
        } else {
            "SIGNAL_SIGTERM"
        };
        let body = json!({ "process": { "pid": program }, "signal": signal });
        self.ask("SendSignal", &body).await
    }

    /// Run a command without input to its end, and return its status.
    pub async fn status(&self, command: &str) -> Result<u8, Broken> {
        let mut events = self.start(command, None, &BTreeMap::new()).await?;
        loop {
            match events.next().await? {
                Event::Started(program) => self.end_input(program).await?,
                Event::Ended(status) => return Ok(status),
                Event::Output(_) | Event::Error(_) => {}
            }
        }
    }
}

async fn accepted(response: Response) -> Result<Response, Broken> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let text = response.text().await.unwrap_or_default();
    match serde_json::from_str::<Value>(&text) {
        Ok(body) if body["code"].is_string() => Err(refused(&body)),
        // Something on the way answered.
        _ if status.is_server_error() => Err(Broken::Lost(status.to_string())),
        _ => Err(Broken::Refused(String::new(), status.to_string())),
    }
}

/// What a program does, as it happens.
pub struct Events {
    response: Response,
    /// What has come of the next messages.
    rest: Vec<u8>,
}

impl Events {
    /// The next thing it does. It can be asked again after waiting for it was given up.
    pub async fn next(&mut self) -> Result<Event, Broken> {
        loop {
            while let Some((flags, body)) = self.message()? {
                if flags & LAST != 0 {
                    let error = &body["error"];
                    return Err(if error.is_null() {
                        Broken::Lost("it ended before the command did".to_owned())
                    } else {
                        refused(error)
                    });
                }
                if let Some(event) = event(&body["event"])? {
                    return Ok(event);
                }
            }
            let chunk = tokio::time::timeout(SILENCE, self.response.chunk()).await;
            let chunk = chunk
                .map_err(|_| Broken::Lost("nothing came for too long".to_owned()))?
                .map_err(|error| lost(&error))?;
            let Some(chunk) = chunk else {
                return Err(Broken::Lost("it ended before the command did".to_owned()));
            };
            self.rest.extend_from_slice(&chunk);
        }
    }

    /// The next whole message, with its flags.
    fn message(&mut self) -> Result<Option<(u8, Value)>, Broken> {
        let Some((&[flags, a, b, c, d], rest)) = self.rest.split_first_chunk::<5>() else {
            return Ok(None);
        };
        let length = usize::try_from(u32::from_be_bytes([a, b, c, d])).unwrap_or(usize::MAX);
        if length > MOST_BYTES || flags & 1 != 0 {
            return Err(unexpected());
        }
        let Some(body) = rest.get(..length) else {
            return Ok(None);
        };
        let body = serde_json::from_slice(body).map_err(|_| unexpected())?;
        self.rest.drain(..5 + length);
        Ok(Some((flags, body)))
    }
}

fn unexpected() -> Broken {
    Broken::Lost("an answer was not understood".to_owned())
}

/// Nothing for what only says that the stream is there, or is not known here.
fn event(event: &Value) -> Result<Option<Event>, Broken> {
    if let Some(start) = event.get("start") {
        return Ok(Some(Event::Started(
            start["pid"].as_u64().unwrap_or_default(),
        )));
    }
    if let Some(data) = event.get("data") {
        for (name, is_error) in [("stdout", false), ("stderr", true), ("pty", false)] {
            if let Some(text) = data[name].as_str() {
                let bytes = STANDARD.decode(text).map_err(|_| unexpected())?;
                return Ok(Some(if is_error {
                    Event::Error(bytes)
                } else {
                    Event::Output(bytes)
                }));
            }
        }
    }
    Ok(event.get("end").map(|end| Event::Ended(status(end))))
}

/// The status of a program that ended. What is 0 is left out of a message.
fn status(end: &Value) -> u8 {
    let code = end["exitCode"].as_i64().unwrap_or_default();
    let words = end["status"].as_str().unwrap_or_default();
    if let Some(signal) = words.strip_prefix("signal: ") {
        // As shells tell it.
        return 128
            + match signal.split(' ').next().unwrap_or_default() {
                "hangup" => 1,
                "interrupt" => 2,
                "quit" => 3,
                "aborted" => 6,
                "killed" => 9,
                "segmentation" => 11,
                "broken" => 13,
                "terminated" => 15,
                _ => 0,
            };
    }
    match u8::try_from(code) {
        // It says so apart when a command could not even begin.
        Ok(0) if end["error"].as_str().is_some_and(|error| !error.is_empty()) => 1,
        Ok(code) => code,
        Err(_) => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_ends_as_a_shell_would_tell_it() {
        for (end, expected) in [
            (json!({ "exited": true, "status": "exit status 0" }), 0),
            (
                json!({ "exitCode": 3, "exited": true, "status": "exit status 3" }),
                3,
            ),
            (json!({ "exitCode": -1, "status": "signal: killed" }), 137),
            (
                json!({ "exitCode": -1, "status": "signal: segmentation fault (core dumped)" }),
                139,
            ),
            (json!({ "error": "no such file" }), 1),
        ] {
            assert_eq!(status(&end), expected, "{end}");
        }
    }
}
