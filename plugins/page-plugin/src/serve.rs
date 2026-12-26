//! The browser view: pages served on per-page localhost origins.
//!
//! * **Origin isolation.** Every served page gets its own loopback listener (its own port,
//!   so its own origin); pages share no storage or script access. Browsers do not separate
//!   cookies by port; the server itself sets none.
//! * **Capability URL.** Paths start with `/t/<token>/`; the token is 32 random bytes, kept
//!   per page and compared in constant time. Requests without it get `404`.
//! * **DNS rebinding.** The `Host` header must name the loopback listener itself.
//! * **Policy.** Every document is served with a strict Content Security Policy derived
//!   from the page policy (no script while scripts are off, network denied unless allowed),
//!   plus `nosniff`, `no-referrer` and `no-store`. The host's live-update script is admitted
//!   by its hash only.
//! * **Live update.** `/t/<token>/pages/<id>/events` is a Server-Sent Events stream that
//!   announces each new version; the open document navigates to it.
//! * **Bridge.** Pages that may run scripts get `window.bcode.send(value)`: a shim (admitted
//!   by its hash) posts the value to `/t/<token>/pages/<id>/<version>/bridge` on the page's
//!   own origin.
//!   Posts need the token, the loopback `Host`, a matching `Origin` when one is sent, and a
//!   bounded JSON body; they queue (boundedly) until the client takes them
//!   ([`PageServer::take_messages`]) and delivers them to the session.
//! * **Bounds.** Request heads are bounded, connections per page are bounded, and the
//!   number of served pages is bounded (the least recently served page stops first).

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use bcode_page_models::{PagePolicy, PageRef};

/// Most pages served at once.
pub const MAX_SERVED_PAGES: usize = 64;
/// Most versions kept per served page.
pub const MAX_SERVED_VERSIONS: usize = 32;
/// Most concurrent connections per page.
pub const MAX_CONNECTIONS_PER_PAGE: usize = 16;
const MAX_REQUEST_HEAD_BYTES: usize = 8 * 1024;
/// Most queued bridge messages per page.
pub const MAX_QUEUED_MESSAGES: usize = 32;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const HEARTBEAT: Duration = Duration::from_secs(15);

/// One servable version of a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServedVersion {
    /// Sanitized document HTML.
    pub html: String,
    /// Assets by relative path: media type and bytes.
    pub assets: BTreeMap<String, (String, Vec<u8>)>,
    /// Effective policy.
    pub policy: PagePolicy,
    /// Content identity (sanitized HTML digest).
    pub digest: String,
}

impl ServedVersion {
    /// A version of the [`PageRef`] rendering `page`, if it carries HTML. It has no separate
    /// assets, so libraries `page` references instead of inlining are not served.
    #[must_use]
    pub fn of_page_ref(page: &PageRef, policy: PagePolicy) -> Option<Self> {
        Some(Self {
            html: page.html.clone()?,
            assets: BTreeMap::new(),
            policy,
            digest: page.html_digest.clone(),
        })
    }
}

struct Versions {
    by_number: BTreeMap<u32, Arc<ServedVersion>>,
    latest: u32,
}

struct Page {
    id: String,
    title: Mutex<Option<String>>,
    token: String,
    port: u16,
    messages: Mutex<std::collections::VecDeque<bcode_page_models::PageBridgeMessage>>,
    versions: Mutex<Versions>,
    changed: Condvar,
    stop: AtomicBool,
    connections: AtomicUsize,
}

/// Served pages by scope and page id.
#[derive(Default)]
pub struct PageServer {
    pages: Mutex<Vec<(String, Arc<Page>)>>,
}

impl std::fmt::Debug for PageServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageServer").finish_non_exhaustive()
    }
}

fn token() -> std::io::Result<String> {
    use rand::TryRngCore as _;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(std::io::Error::other)?;
    Ok(hex::encode(bytes))
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

impl PageServer {
    /// Serve `version` as version `number` of page `page_id` in `scope`, replacing one already
    /// served under that number, and start the page's origin on first use. When `number` is
    /// `None`, a served version with the same digest keeps its number; otherwise the next
    /// local number is used. Returns the capability URL of the version.
    ///
    /// # Errors
    ///
    /// Returns an error when the loopback listener cannot start.
    pub fn serve(
        &self,
        scope: &str,
        page_id: &str,
        number: Option<u32>,
        version: ServedVersion,
    ) -> std::io::Result<String> {
        let key = format!("{scope}\u{0}{page_id}");
        let page = {
            let mut pages = self.pages.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(index) = pages.iter().position(|(k, _)| *k == key) {
                let entry = pages.remove(index);
                let page = Arc::clone(&entry.1);
                pages.push(entry);
                drop(pages);
                page
            } else {
                let page = start(page_id)?;
                pages.push((key, Arc::clone(&page)));
                let mut evicted = Vec::new();
                while pages.len() > MAX_SERVED_PAGES {
                    evicted.push(pages.remove(0).1);
                }
                drop(pages);
                for old in evicted {
                    stop(&old);
                }
                page
            }
        };
        let number = {
            let mut versions = page.versions.lock().unwrap_or_else(PoisonError::into_inner);
            let existing = versions
                .by_number
                .iter()
                .find(|(_, served)| served.digest == version.digest && number.is_none())
                .map(|(number, _)| *number);
            let number = existing
                .or(number)
                .unwrap_or_else(|| versions.latest.saturating_add(1));
            versions.by_number.insert(number, Arc::new(version));
            while versions.by_number.len() > MAX_SERVED_VERSIONS {
                let first = *versions.by_number.keys().next().unwrap_or(&0);
                versions.by_number.remove(&first);
            }
            let announce = number > versions.latest;
            if announce {
                versions.latest = number;
            }
            drop(versions);
            if announce {
                page.changed.notify_all();
            }
            number
        };
        Ok(format!(
            "http://127.0.0.1:{}/t/{}/pages/{}/{number}/",
            page.port, page.token, page.id
        ))
    }

    /// Name the page `page_id` of `scope` (bridge messages carry the title). Ignored unless the
    /// page is already served.
    pub fn set_title(&self, scope: &str, page_id: &str, title: Option<String>) {
        let key = format!("{scope}\u{0}{page_id}");
        let pages = self.pages.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, page)) = pages.iter().find(|(k, _)| *k == key) {
            *page.title.lock().unwrap_or_else(PoisonError::into_inner) = title;
        }
    }

    /// Take the bridge messages pages of `scope` sent, oldest first per page.
    #[must_use]
    pub fn take_messages(&self, scope: &str) -> Vec<bcode_page_models::PageBridgeMessage> {
        let prefix = format!("{scope}\u{0}");
        let pages = self.pages.lock().unwrap_or_else(PoisonError::into_inner);
        pages
            .iter()
            .filter(|(key, _)| key.starts_with(&prefix))
            .flat_map(|(_, page)| {
                page.messages
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .drain(..)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Stop every served page.
    pub fn shutdown(&self) {
        let pages = std::mem::take(&mut *self.pages.lock().unwrap_or_else(PoisonError::into_inner));
        for (_, page) in pages {
            stop(&page);
        }
    }
}

impl Drop for PageServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn stop(page: &Page) {
    page.stop.store(true, Ordering::SeqCst);
    page.changed.notify_all();
    // Unblock the accept loop.
    let _ = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], page.port)),
        Duration::from_millis(200),
    );
}

fn start(page_id: &str) -> std::io::Result<Arc<Page>> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    let page = Arc::new(Page {
        id: page_id.to_owned(),
        title: Mutex::new(None),
        messages: Mutex::new(std::collections::VecDeque::new()),
        token: token()?,
        port,
        versions: Mutex::new(Versions {
            by_number: BTreeMap::new(),
            latest: 0,
        }),
        changed: Condvar::new(),
        stop: AtomicBool::new(false),
        connections: AtomicUsize::new(0),
    });
    let accept = Arc::clone(&page);
    std::thread::Builder::new()
        .name(format!("bcode-page-{port}"))
        .spawn(move || {
            for stream in listener.incoming() {
                if accept.stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                if accept.connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS_PER_PAGE {
                    accept.connections.fetch_sub(1, Ordering::SeqCst);
                    let _ = respond(&stream, 503, "text/plain", &[], b"busy");
                    continue;
                }
                let page = Arc::clone(&accept);
                let spawned = std::thread::Builder::new()
                    .name("bcode-page-conn".to_owned())
                    .spawn(move || {
                        let _ = handle(&page, stream);
                        page.connections.fetch_sub(1, Ordering::SeqCst);
                    });
                if spawned.is_err() {
                    accept.connections.fetch_sub(1, Ordering::SeqCst);
                }
            }
        })?;
    Ok(page)
}

fn respond(
    mut stream: &TcpStream,
    status: u16,
    content_type: &str,
    headers: &[(&str, String)],
    body: &[u8],
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        421 => "Misdirected Request",
        _ => "Service Unavailable",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Connection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\nCross-Origin-Resource-Policy: same-origin\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

struct Request {
    method: String,
    path: String,
    host: Option<String>,
    origin: Option<String>,
    content_length: Option<usize>,
    body: Vec<u8>,
}

fn read_request(stream: &TcpStream) -> Option<Request> {
    stream.set_read_timeout(Some(REQUEST_TIMEOUT)).ok()?;
    let mut reader = BufReader::new(stream.take(MAX_REQUEST_HEAD_BYTES as u64));
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut host = None;
    let mut origin = None;
    let mut content_length = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 {
            return None;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            let (name, value) = (name.trim(), value.trim());
            if name.eq_ignore_ascii_case("host") {
                host = Some(value.to_ascii_lowercase());
            } else if name.eq_ignore_ascii_case("origin") {
                origin = Some(value.to_ascii_lowercase());
            } else if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().ok();
            }
        }
    }
    let mut body = Vec::new();
    if method == "POST"
        && let Some(length) = content_length
        && length <= bcode_page_models::MAX_BRIDGE_PAYLOAD_BYTES + 256
    {
        // The head reader is bounded; the body is read from the stream directly.
        let buffered = reader.buffer().to_vec();
        body.extend_from_slice(&buffered[..buffered.len().min(length)]);
        let mut rest = stream.take((length - body.len()) as u64);
        rest.read_to_end(&mut body).ok()?;
    }
    Some(Request {
        method,
        path,
        host,
        origin,
        content_length,
        body,
    })
}

/// The bridge shim of pages that may run scripts (its CSP hash admits it).
pub const BRIDGE_SHIM: &str = "(function(){if(window.bcode)return;var post=function(m,v){return fetch(\"./bridge\",{method:\"POST\",headers:{\"Content-Type\":\"application/json\"},body:JSON.stringify({method:m,payload:v===undefined?null:v})}).then(function(r){return r.ok;});};window.bcode=Object.freeze({send:function(v){return post(\"send\",v);}});})();";

/// `html` with the bridge shim inserted before the page's own scripts (after a doctype, so
/// the document keeps its rendering mode).
fn with_bridge_shim(html: &str) -> String {
    let shim = format!("<script>{BRIDGE_SHIM}</script>");
    let trimmed = html.trim_start();
    if trimmed
        .get(..9)
        .is_some_and(|start| start.eq_ignore_ascii_case("<!doctype"))
        && let Some(end) = trimmed.find('>')
    {
        format!("{}{shim}{}", &trimmed[..=end], &trimmed[end + 1..])
    } else {
        format!("{shim}{html}")
    }
}

/// The body of a bridge post.
#[derive(serde::Deserialize)]
struct BridgePost {
    method: String,
    #[serde(default)]
    payload: serde_json::Value,
}

/// A `POST` to a page: only bridge posts of versions that may run scripts are accepted.
fn post(
    page: &Page,
    stream: &TcpStream,
    request: &Request,
    number: &str,
    asset: &str,
) -> std::io::Result<()> {
    if asset != "bridge" {
        return respond(
            stream,
            405,
            "text/plain",
            &[("Allow", "GET".to_owned())],
            b"",
        );
    }
    let scripted = number.parse::<u32>().is_ok_and(|number| {
        page.versions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .by_number
            .get(&number)
            .is_some_and(|version| version.policy.js == bcode_page_models::ScriptPolicy::On)
    });
    if !scripted {
        return respond(stream, 404, "text/plain", &[], b"not found");
    }
    bridge(page, stream, request)
}

/// Queue a bridge post of `page`.
fn bridge(page: &Page, stream: &TcpStream, request: &Request) -> std::io::Result<()> {
    let own_origin = [
        format!("http://127.0.0.1:{}", page.port),
        format!("http://localhost:{}", page.port),
    ];
    if request
        .origin
        .as_ref()
        .is_some_and(|origin| !own_origin.contains(origin))
    {
        return respond(stream, 404, "text/plain", &[], b"not found");
    }
    if request
        .content_length
        .is_none_or(|length| length > bcode_page_models::MAX_BRIDGE_PAYLOAD_BYTES + 256)
    {
        return respond(stream, 400, "text/plain", &[], b"bad request");
    }
    let Ok(post) = serde_json::from_slice::<BridgePost>(&request.body) else {
        return respond(stream, 400, "text/plain", &[], b"bad request");
    };
    let payload = post.payload.to_string();
    if bcode_page_models::PageId::new(page.id.clone()).is_err() {
        return respond(stream, 400, "text/plain", &[], b"bad request");
    }
    if post.method != "send" || payload.len() > bcode_page_models::MAX_BRIDGE_PAYLOAD_BYTES {
        return respond(stream, 400, "text/plain", &[], b"bad request");
    }
    let mut messages = page.messages.lock().unwrap_or_else(PoisonError::into_inner);
    if messages.len() >= MAX_QUEUED_MESSAGES {
        drop(messages);
        return respond(stream, 503, "text/plain", &[], b"busy");
    }
    messages.push_back(bcode_page_models::PageBridgeMessage {
        page_id: page.id.clone(),
        title: page
            .title
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
        method: post.method,
        payload,
    });
    drop(messages);
    respond(stream, 200, "application/json", &[], b"true")
}

/// The live-update script of version `number` (its CSP hash admits it).
#[must_use]
pub fn live_script(number: u32) -> String {
    format!(
        "(function(){{var s=new EventSource(\"../events\");s.addEventListener(\"version\",function(e){{if(e.data!==\"{number}\"){{location.href=\"../\"+e.data+\"/\";}}}});}})();"
    )
}

fn handle(page: &Page, stream: TcpStream) -> std::io::Result<()> {
    let Some(request) = read_request(&stream) else {
        return respond(&stream, 400, "text/plain", &[], b"bad request");
    };
    let expected = [
        format!("127.0.0.1:{}", page.port),
        format!("localhost:{}", page.port),
    ];
    if !request
        .host
        .as_ref()
        .is_some_and(|host| expected.contains(host))
    {
        return respond(&stream, 421, "text/plain", &[], b"wrong host");
    }
    if !matches!(request.method.as_str(), "GET" | "HEAD" | "POST") {
        return respond(
            &stream,
            405,
            "text/plain",
            &[("Allow", "GET, POST".to_owned())],
            b"",
        );
    }
    let path = request.path.split(['?', '#']).next().unwrap_or("");
    let Some(rest) = path.strip_prefix("/t/") else {
        return respond(&stream, 404, "text/plain", &[], b"not found");
    };
    let (token, rest) = rest.split_once('/').unwrap_or((rest, ""));
    if !constant_time_eq(token, &page.token) {
        return respond(&stream, 404, "text/plain", &[], b"not found");
    }
    let Some(rest) = rest
        .strip_prefix("pages/")
        .and_then(|rest| rest.strip_prefix(page.id.as_str()))
        .and_then(|rest| rest.strip_prefix('/'))
    else {
        return respond(&stream, 404, "text/plain", &[], b"not found");
    };
    let (number, asset) = rest.split_once('/').unwrap_or((rest, ""));
    if request.method == "POST" {
        return post(page, &stream, &request, number, asset);
    }
    if rest == "events" {
        return events(page, stream);
    }
    let versions = page.versions.lock().unwrap_or_else(PoisonError::into_inner);
    let number = if number == "latest" {
        versions.latest
    } else {
        number.parse::<u32>().unwrap_or(0)
    };
    let Some(version) = versions.by_number.get(&number).cloned() else {
        drop(versions);
        return respond(&stream, 404, "text/plain", &[], b"no such version");
    };
    drop(versions);
    if asset.is_empty() {
        let script = live_script(number);
        let mut hashes = vec![bcode_page::script_hash(&script)];
        let html = if version.policy.js == bcode_page_models::ScriptPolicy::On {
            hashes.push(bcode_page::script_hash(BRIDGE_SHIM));
            with_bridge_shim(&version.html)
        } else {
            version.html.clone()
        };
        let csp = bcode_page::content_security_policy(&version.policy, &hashes);
        let body = format!("{html}<script>{script}</script>");
        let body = if request.method == "HEAD" {
            String::new()
        } else {
            body
        };
        return respond(
            &stream,
            200,
            "text/html; charset=utf-8",
            &[
                ("Content-Security-Policy", csp),
                ("Cross-Origin-Opener-Policy", "same-origin".to_owned()),
            ],
            body.as_bytes(),
        );
    }
    let asset = bcode_page::html::normalize_relative(&percent_decode(asset));
    match version.assets.get(&asset) {
        Some((content_type, bytes)) => respond(
            &stream,
            200,
            content_type,
            &[(
                "Content-Security-Policy",
                "default-src 'none'; sandbox".to_owned(),
            )],
            if request.method == "HEAD" { &[] } else { bytes },
        ),
        None => respond(&stream, 404, "text/plain", &[], b"no such asset"),
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&text[index + 1..index + 3], 16)
        {
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn events(page: &Page, mut stream: TcpStream) -> std::io::Result<()> {
    stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\n\
          X-Content-Type-Options: nosniff\r\nConnection: keep-alive\r\n\r\n",
    )?;
    let mut seen = page
        .versions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .latest;
    stream.write_all(format!("event: version\ndata: {seen}\n\n").as_bytes())?;
    stream.flush()?;
    loop {
        let latest = page
            .changed
            .wait_timeout_while(
                page.versions.lock().unwrap_or_else(PoisonError::into_inner),
                HEARTBEAT,
                |versions| versions.latest == seen && !page.stop.load(Ordering::SeqCst),
            )
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .latest;
        if page.stop.load(Ordering::SeqCst) {
            let _ = stream.shutdown(Shutdown::Both);
            return Ok(());
        }
        if latest == seen {
            stream.write_all(b": keep-alive\n\n")?;
        } else {
            seen = latest;
            stream.write_all(format!("event: version\ndata: {seen}\n\n").as_bytes())?;
        }
        stream.flush()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_page_models::ScriptPolicy;

    fn get(url: &str, host: Option<&str>) -> (String, String) {
        let rest = url.strip_prefix("http://").unwrap();
        let (authority, path) = rest.split_once('/').unwrap();
        let mut stream = TcpStream::connect(authority).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let host = host.unwrap_or(authority);
        write!(stream, "GET /{path} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
        (head.to_owned(), body.to_owned())
    }

    fn version(html: &str, js: ScriptPolicy) -> ServedVersion {
        ServedVersion {
            html: html.to_owned(),
            assets: BTreeMap::from([(
                "img/a.png".to_owned(),
                ("image/png".to_owned(), vec![1, 2, 3]),
            )]),
            policy: PagePolicy {
                js,
                ..PagePolicy::default()
            },
            digest: bcode_page::sha256_hex(html.as_bytes()),
        }
    }

    #[test]
    fn pages_are_served_with_policy_headers_on_their_own_origin() {
        let server = PageServer::default();
        let url = server
            .serve(
                "s1",
                "report",
                None,
                version("<p>v1</p>", ScriptPolicy::Off),
            )
            .unwrap();
        let other = server
            .serve("s1", "other", None, version("<p>o</p>", ScriptPolicy::Off))
            .unwrap();
        let port = |url: &str| {
            url.split(':')
                .nth(2)
                .unwrap()
                .split('/')
                .next()
                .unwrap()
                .to_owned()
        };
        assert_ne!(port(&url), port(&other), "each page has its own origin");
        let (head, body) = get(&url, None);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(body.starts_with("<p>v1</p><script>"));
        let csp = head
            .lines()
            .find_map(|line| line.strip_prefix("Content-Security-Policy: "))
            .unwrap();
        assert!(csp.contains("default-src 'none'"));
        assert!(csp.contains(&format!(
            "script-src '{}'",
            bcode_page::script_hash(&live_script(1))
        )));
        assert!(!csp.contains("unsafe-inline' ") || csp.contains("style-src"));
        assert!(head.contains("X-Content-Type-Options: nosniff"));
        assert!(head.contains("Referrer-Policy: no-referrer"));
        let (asset_head, asset) = get(&format!("{url}img/a.png"), None);
        assert!(
            asset_head.contains("Content-Type: image/png"),
            "{asset_head}"
        );
        assert_eq!(asset.as_bytes(), [1, 2, 3]);
        server.shutdown();
    }

    #[test]
    fn requests_need_the_token_and_a_loopback_host() {
        let server = PageServer::default();
        let url = server
            .serve("s1", "report", None, version("<p>x</p>", ScriptPolicy::On))
            .unwrap();
        let wrong_token = url.replace("/t/", "/t/0");
        assert!(get(&wrong_token, None).0.starts_with("HTTP/1.1 404"));
        assert!(
            get(&url, Some("evil.example"))
                .0
                .starts_with("HTTP/1.1 421")
        );
        let no_token = url.split("/t/").next().unwrap().to_owned() + "/pages/report/1/";
        assert!(get(&no_token, None).0.starts_with("HTTP/1.1 404"));
        server.shutdown();
    }

    #[test]
    fn new_versions_are_announced_over_server_sent_events() {
        let server = PageServer::default();
        let url = server
            .serve("s1", "live", None, version("<p>1</p>", ScriptPolicy::Off))
            .unwrap();
        let same = server
            .serve("s1", "live", None, version("<p>1</p>", ScriptPolicy::Off))
            .unwrap();
        assert_eq!(url, same, "identical content keeps its version");
        let events = url.replace("/1/", "/events");
        let rest = events.strip_prefix("http://").unwrap();
        let (authority, path) = rest.split_once('/').unwrap();
        let mut stream = TcpStream::connect(authority).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(stream, "GET /{path} HTTP/1.1\r\nHost: {authority}\r\n\r\n").unwrap();
        let mut reader = BufReader::new(stream);
        let mut text = String::new();
        while !text.contains("data: 1\n\n") {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            text.push_str(&line);
        }
        let v2 = server
            .serve("s1", "live", None, version("<p>2</p>", ScriptPolicy::Off))
            .unwrap();
        assert!(v2.ends_with("/2/"));
        let mut line = String::new();
        while !line.starts_with("data: 2") {
            line.clear();
            reader.read_line(&mut line).unwrap();
        }
        server.shutdown();
    }
}
