//! The browser view: pages served on per-page localhost origins.
//!
//! * **Host page and page frame.** The browser opens a small host page, which holds the page in
//!   a sandboxed frame. The two have their own loopback listeners, so their own origins, and
//!   their own capability tokens: the page cannot reach, read or address the host page. The
//!   frame's sandbox admits no new window and no navigation of the window around it, and the
//!   host page's `frame-src` keeps the frame on the page's origin, so a page cannot leave.
//! * **Origin isolation.** Every served page gets its own listeners; pages share no storage or
//!   script access. Browsers do not separate cookies by port; the server itself sets none.
//! * **Capability URL.** Paths start with `/t/<token>/`; the token is 32 random bytes, kept
//!   per page and compared in constant time. Requests without it get `404`.
//! * **DNS rebinding.** The `Host` header must name the loopback listener itself.
//! * **Policy.** Every document is served with a strict Content Security Policy: the page's is
//!   derived from the page policy (no script while scripts are off, network denied unless
//!   allowed) and lets only the host page frame it; the host page's admits only its own script,
//!   by its hash. Both add `nosniff`, `no-referrer` and `no-store`. The page's document is
//!   refused to a top-level navigation, and no service worker can be registered.
//! * **Live update.** `/t/<token>/pages/<id>/events` is a Server-Sent Events stream that
//!   announces each new version; the open host page navigates to it.
//! * **Links.** A clicked web, mail or phone link is shown by the host page, for the reader to
//!   open.
//! * **Messages.** Pages that may run scripts get `window.bcode.send(value)`
//!   ([`bcode_page::frame::BRIDGE`]), which asks the host page. It posts the value to
//!   `/t/<token>/pages/<id>/<version>/bridge` on its own origin, which needs the host page's
//!   token, the loopback `Host`, its `Origin` and a bounded JSON body. A posted message is only
//!   a proposal: it queues (boundedly) for the session that owns the page until a client showing
//!   that session takes it ([`PageServer::take_messages`]) and shows it to the reader, who alone
//!   sends it. A page no session owns can propose nothing.
//! * **Owners.** A page is served for its session ([`PageKey`]): pages of two sessions with the
//!   same id have their own origins, versions and messages.
//! * **Bounds.** Request heads are bounded, connections per page are bounded, and the
//!   number of served pages is bounded (the least recently served page stops first).

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bcode_page_models::{
    PageBridgeMessage, PagePolicy, PageRef, ScriptPolicy, TakePageMessagesResponse,
};

/// Most pages served at once.
pub const MAX_SERVED_PAGES: usize = 64;
/// Most versions kept per served page.
pub const MAX_SERVED_VERSIONS: usize = 32;
/// Most concurrent connections per page.
pub const MAX_CONNECTIONS_PER_PAGE: usize = 16;
const MAX_REQUEST_HEAD_BYTES: usize = 8 * 1024;
/// Most bridge messages queued per page, and most one take answers.
pub const MAX_QUEUED_MESSAGES: usize = 32;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const HEARTBEAT: Duration = Duration::from_secs(15);
/// How often a live update stream looks whether its reader is gone, which ends the connection.
const READER_CHECK: Duration = Duration::from_secs(1);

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
    /// Page title, which the messages of this version carry.
    pub title: Option<String>,
}

/// Where the versions of a served page come from. Each numbers them itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageSource {
    /// Renderings clients ask to serve.
    Client,
    /// The page store of the artifact directory.
    Store(PathBuf),
}

/// Identity of a served page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageKey {
    /// The session that owns the page and gets its messages.
    pub session: Option<String>,
    /// Where its versions come from.
    pub source: PageSource,
    /// Page identity.
    pub page_id: String,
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
            title: page.title.clone(),
        })
    }
}

struct Versions {
    by_number: BTreeMap<u32, Arc<ServedVersion>>,
    latest: u32,
}

/// Messages waiting for the session that owns the page that sent them. They outlive the served
/// page, which may stop before the session's client takes them.
type Messages = Mutex<BTreeMap<String, VecDeque<PageBridgeMessage>>>;

struct Page {
    id: String,
    /// The session its messages go to.
    session: Option<String>,
    /// The host page's listener.
    host: Listener,
    /// The listener of the page itself, in the host page's frame.
    frame: Listener,
    messages: Arc<Messages>,
    versions: Mutex<Versions>,
    changed: Condvar,
    stop: AtomicBool,
    connections: AtomicUsize,
}

/// One loopback listener of a page.
struct Listener {
    port: u16,
    token: String,
}

/// Which listener of a page a connection came to.
#[derive(Clone, Copy)]
enum Side {
    /// The host page, live updates and messages.
    Host,
    /// The page's document and assets.
    Frame,
}

impl Page {
    const fn listener(&self, side: Side) -> &Listener {
        match side {
            Side::Host => &self.host,
            Side::Frame => &self.frame,
        }
    }

    /// The URL of version `number` on `side`.
    fn url(&self, side: Side, number: u32) -> String {
        let listener = self.listener(side);
        format!(
            "http://127.0.0.1:{}/t/{}/pages/{}/{number}/",
            listener.port, listener.token, self.id
        )
    }
}

impl Listener {
    /// The names a browser may reach the listener by.
    fn hosts(&self) -> [String; 2] {
        ["127.0.0.1", "localhost"].map(|name| format!("{name}:{}", self.port))
    }

    fn origins(&self) -> [String; 2] {
        self.hosts().map(|host| format!("http://{host}"))
    }
}

/// Served pages, and the messages they sent.
#[derive(Default)]
pub struct PageServer {
    pages: Mutex<Vec<(PageKey, Arc<Page>)>>,
    messages: Arc<Messages>,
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
    /// Serve `version` as version `number` of the page `key` names, replacing one already
    /// served under that number, and start the page's origin on first use. When `number` is
    /// `None`, a served version with the same digest keeps its number; otherwise the next
    /// local number is used. Returns the capability URL of the version's host page.
    ///
    /// # Errors
    ///
    /// Returns an error when the loopback listener cannot start.
    pub fn serve(
        &self,
        key: &PageKey,
        number: Option<u32>,
        version: ServedVersion,
    ) -> std::io::Result<String> {
        let page = {
            let mut pages = self.pages.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(index) = pages.iter().position(|(k, _)| k == key) {
                let entry = pages.remove(index);
                let page = Arc::clone(&entry.1);
                pages.push(entry);
                drop(pages);
                page
            } else {
                let page = start(key, Arc::clone(&self.messages))?;
                pages.push((key.clone(), Arc::clone(&page)));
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
        Ok(page.url(Side::Host, number))
    }

    /// Take the messages the pages of `session` sent, oldest first, at most
    /// [`MAX_QUEUED_MESSAGES`] at once.
    #[must_use]
    pub fn take_messages(&self, session: &str) -> TakePageMessagesResponse {
        let (messages, waiting) = {
            let mut queues = self.messages.lock().unwrap_or_else(PoisonError::into_inner);
            queues.get_mut(session).map_or_else(
                || (Vec::new(), false),
                |queue| {
                    let count = queue.len().min(MAX_QUEUED_MESSAGES);
                    (queue.drain(..count).collect(), !queue.is_empty())
                },
            )
        };
        if !waiting {
            self.forget_empty_queue(session);
        }
        TakePageMessagesResponse {
            messages,
            serving: waiting || self.may_send(session),
        }
    }

    fn forget_empty_queue(&self, session: &str) {
        let mut queues = self.messages.lock().unwrap_or_else(PoisonError::into_inner);
        if queues.get(session).is_some_and(VecDeque::is_empty) {
            queues.remove(session);
        }
    }

    /// Whether a served page of `session` has a version that may run scripts.
    fn may_send(&self, session: &str) -> bool {
        self.pages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|(key, page)| {
                key.session.as_deref() == Some(session)
                    && page
                        .versions
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .by_number
                        .values()
                        .any(|version| version.policy.js == ScriptPolicy::On)
            })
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
    // Unblock the accept loops.
    for listener in [&page.host, &page.frame] {
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], listener.port)),
            Duration::from_millis(200),
        );
    }
}

fn listen() -> std::io::Result<(TcpListener, Listener)> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    Ok((
        listener,
        Listener {
            port,
            token: token()?,
        },
    ))
}

fn start(key: &PageKey, messages: Arc<Messages>) -> std::io::Result<Arc<Page>> {
    let (host_listener, host) = listen()?;
    let (frame_listener, frame) = listen()?;
    let page = Arc::new(Page {
        id: key.page_id.clone(),
        session: key.session.clone(),
        messages,
        host,
        frame,
        versions: Mutex::new(Versions {
            by_number: BTreeMap::new(),
            latest: 0,
        }),
        changed: Condvar::new(),
        stop: AtomicBool::new(false),
        connections: AtomicUsize::new(0),
    });
    let started = accept(&page, host_listener, Side::Host)
        .and_then(|()| accept(&page, frame_listener, Side::Frame));
    if let Err(error) = started {
        stop(&page);
        return Err(error);
    }
    Ok(page)
}

/// A counted connection of a page. Dropping it ends the count, however its thread ends.
struct Connection(Arc<Page>);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Answer the connections of one listener on its own thread until the page stops.
fn accept(page: &Arc<Page>, listener: TcpListener, side: Side) -> std::io::Result<()> {
    let accept = Arc::clone(page);
    std::thread::Builder::new()
        .name(format!("bcode-page-{}", page.listener(side).port))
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
                let connection = Connection(Arc::clone(&accept));
                // Without a thread, the connection is dropped with the closure.
                let _ = std::thread::Builder::new()
                    .name("bcode-page-conn".to_owned())
                    .spawn(move || {
                        let _ = handle(&connection.0, stream, side);
                    });
            }
        })?;
    Ok(())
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
    /// `Sec-Fetch-Dest`: what the browser fetches this for.
    destination: Option<String>,
    /// Whether a browser fetches this as a service worker's script.
    service_worker: bool,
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
    let mut destination = None;
    let mut service_worker = false;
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
            } else if name.eq_ignore_ascii_case("sec-fetch-dest") {
                destination = Some(value.to_ascii_lowercase());
            } else if name.eq_ignore_ascii_case("service-worker") {
                service_worker = true;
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
        service_worker: service_worker || destination.as_deref() == Some("serviceworker"),
        destination,
        content_length,
        body,
    })
}

/// `html` with the bridge in front of the page's own scripts (after a doctype, so the document
/// keeps its rendering mode).
fn with_bridge(html: &str) -> String {
    let bridge = format!("<script>{}</script>", bcode_page::frame::BRIDGE);
    let trimmed = html.trim_start();
    if trimmed
        .get(..9)
        .is_some_and(|start| start.eq_ignore_ascii_case("<!doctype"))
        && let Some(end) = trimmed.find('>')
    {
        format!("{}{bridge}{}", &trimmed[..=end], &trimmed[end + 1..])
    } else {
        format!("{bridge}{html}")
    }
}

/// The body of a bridge post.
#[derive(serde::Deserialize)]
struct BridgePost {
    method: String,
    #[serde(default)]
    payload: serde_json::Value,
}

/// A `POST` to a host page: only bridge posts of versions that may run scripts are accepted.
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
    let version = number.parse::<u32>().ok().and_then(|number| {
        page.versions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .by_number
            .get(&number)
            .filter(|version| version.policy.js == ScriptPolicy::On)
            .cloned()
    });
    match (version, &page.session) {
        (Some(version), Some(session)) => bridge(page, session, &version, stream, request),
        // Also a page no session owns: nobody would get its message.
        _ => respond(stream, 404, "text/plain", &[], b"not found"),
    }
}

/// Queue the message a bridge post of `version` of `page` proposes to `session`.
fn bridge(
    page: &Page,
    session: &str,
    version: &ServedVersion,
    stream: &TcpStream,
    request: &Request,
) -> std::io::Result<()> {
    if !request
        .origin
        .as_ref()
        .is_some_and(|origin| page.host.origins().contains(origin))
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
    let message = PageBridgeMessage {
        page_id: page.id.clone(),
        title: version.title.clone(),
        method: post.method,
        payload,
    };
    if enqueue(&page.messages, session, message) {
        respond(stream, 200, "application/json", &[], b"true")
    } else {
        respond(stream, 503, "text/plain", &[], b"busy")
    }
}

/// Queue `message` for `session`, unless [`MAX_QUEUED_MESSAGES`] of its page already wait.
fn enqueue(messages: &Messages, session: &str, message: PageBridgeMessage) -> bool {
    let mut queues = messages.lock().unwrap_or_else(PoisonError::into_inner);
    let queue = queues.entry(session.to_owned()).or_default();
    let waiting = queue
        .iter()
        .filter(|waiting| waiting.page_id == message.page_id)
        .count();
    let accepted = waiting < MAX_QUEUED_MESSAGES;
    if accepted {
        queue.push_back(message);
    }
    drop(queues);
    accepted
}

/// The host page's script. It follows new versions, shows the links the page asks to open, one
/// after the other, and posts the messages the page proposes. Whatever the page sends is shown as text only.
///
/// The check of the reader's activation only keeps a page from proposing all the time; what
/// protects the session is that a proposal is not sent.
const HOST_SCRIPT: &str = include_str!("host_page.js");

const HOST_STYLE: &str = include_str!("host_page.css");

/// The host page of version `number`, which holds the page in a frame.
///
/// The frame may run scripts with the page's own origin, which is not the host page's; without
/// `allow-popups` and `allow-top-navigation` it opens no window and does not move this one.
/// `allow-forms` lets the page's own `submit` handlers run; its policy (`form-action 'none'`)
/// keeps a form from being sent anywhere.
fn host_page(
    page: &Page,
    stream: &TcpStream,
    request: &Request,
    number: u32,
    version: &ServedVersion,
) -> std::io::Result<()> {
    let escape = |text: &str| {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('"', "&quot;")
    };
    let title = escape(version.title.as_deref().unwrap_or(&page.id));
    let body = format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{title}</title><style>{HOST_STYLE}</style></head><body data-version=\"{number}\">\
         <iframe id=\"page\" title=\"{title}\" sandbox=\"allow-scripts allow-same-origin allow-forms\" \
         referrerpolicy=\"no-referrer\" data-src=\"{}\"></iframe>\
         <div id=\"bar\" role=\"status\" hidden></div><script>{HOST_SCRIPT}</script></body></html>",
        page.url(Side::Frame, number)
    );
    let csp = format!(
        "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; \
         style-src 'unsafe-inline'; script-src '{}'; connect-src 'self'; \
         frame-src http://127.0.0.1:{}",
        bcode_page::script_hash(HOST_SCRIPT),
        page.frame.port
    );
    respond_document(stream, request, csp, &body)
}

/// The page itself: the document of `version` for the host page's frame.
fn document(
    page: &Page,
    stream: &TcpStream,
    request: &Request,
    version: &ServedVersion,
) -> std::io::Result<()> {
    // Opened by itself, the page would have no host page to keep it in place.
    if request.destination.as_deref() == Some("document") {
        return respond(stream, 404, "text/plain", &[], b"not found");
    }
    let html = if version.policy.js == ScriptPolicy::On {
        with_bridge(&version.html)
    } else {
        version.html.clone()
    };
    let links = bcode_page::frame::LINKS;
    let csp = format!(
        "{}; frame-ancestors {}",
        bcode_page::content_security_policy(&version.policy, &[bcode_page::script_hash(links)]),
        page.host.origins().join(" ")
    );
    respond_document(
        stream,
        request,
        csp,
        &format!("{html}<script>{links}</script>"),
    )
}

fn respond_document(
    stream: &TcpStream,
    request: &Request,
    csp: String,
    body: &str,
) -> std::io::Result<()> {
    let body = if request.method == "HEAD" { "" } else { body };
    respond(
        stream,
        200,
        "text/html; charset=utf-8",
        &[
            ("Content-Security-Policy", csp),
            ("Cross-Origin-Opener-Policy", "same-origin".to_owned()),
            ("X-DNS-Prefetch-Control", "off".to_owned()),
        ],
        body.as_bytes(),
    )
}

fn handle(page: &Page, stream: TcpStream, side: Side) -> std::io::Result<()> {
    let Some(request) = read_request(&stream) else {
        return respond(&stream, 400, "text/plain", &[], b"bad request");
    };
    let listener = page.listener(side);
    if !request
        .host
        .as_ref()
        .is_some_and(|host| listener.hosts().contains(host))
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
    if !constant_time_eq(token, &listener.token) {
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
    let on_host = matches!(side, Side::Host);
    if request.method == "POST" {
        return if on_host {
            post(page, &stream, &request, number, asset)
        } else {
            respond(&stream, 404, "text/plain", &[], b"not found")
        };
    }
    // A service worker would outlive the page on an origin that another program may get later.
    if request.service_worker {
        return respond(&stream, 404, "text/plain", &[], b"not found");
    }
    if on_host && rest == "events" {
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
    match (side, asset.is_empty()) {
        (Side::Host, true) => return host_page(page, &stream, &request, number, &version),
        (Side::Frame, true) => return document(page, &stream, &request, &version),
        (Side::Host, false) => return respond(&stream, 404, "text/plain", &[], b"not found"),
        (Side::Frame, false) => {}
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
            && let Some(hex) = text.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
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

/// Whether the reader closed `stream`.
fn reader_is_gone(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return true;
    }
    let gone = match stream.peek(&mut [0]) {
        Ok(read) => read == 0,
        Err(error) => error.kind() != std::io::ErrorKind::WouldBlock,
    };
    stream.set_nonblocking(false).is_err() || gone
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
    let mut last_write = Instant::now();
    loop {
        let latest = page
            .changed
            .wait_timeout_while(
                page.versions.lock().unwrap_or_else(PoisonError::into_inner),
                READER_CHECK,
                |versions| versions.latest == seen && !page.stop.load(Ordering::SeqCst),
            )
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .latest;
        if page.stop.load(Ordering::SeqCst) {
            let _ = stream.shutdown(Shutdown::Both);
            return Ok(());
        }
        if reader_is_gone(&stream) {
            return Ok(());
        }
        if latest == seen {
            if last_write.elapsed() < HEARTBEAT {
                continue;
            }
            stream.write_all(b": keep-alive\n\n")?;
        } else {
            seen = latest;
            stream.write_all(format!("event: version\ndata: {seen}\n\n").as_bytes())?;
        }
        stream.flush()?;
        last_write = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(session: &str, page_id: &str) -> PageKey {
        PageKey {
            session: Some(session.to_owned()),
            source: PageSource::Client,
            page_id: page_id.to_owned(),
        }
    }

    fn get(url: &str, host: Option<&str>) -> (String, String) {
        request("GET", url, host, "", "")
    }

    /// `headers` are complete lines.
    fn request(
        method: &str,
        url: &str,
        host: Option<&str>,
        headers: &str,
        body: &str,
    ) -> (String, String) {
        let rest = url.strip_prefix("http://").unwrap();
        let (authority, path) = rest.split_once('/').unwrap();
        let mut stream = TcpStream::connect(authority).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let host = host.unwrap_or(authority);
        write!(
            stream,
            "{method} /{path} HTTP/1.1\r\nHost: {host}\r\n{headers}\r\n{body}"
        )
        .unwrap();
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
        (head.to_owned(), body.to_owned())
    }

    /// The address of the page's own document, which the host page at `url` frames.
    fn frame(url: &str) -> String {
        let (_, body) = get(url, None);
        let (_, rest) = body.split_once("data-src=\"").expect("a host page");
        rest.split('"').next().unwrap().to_owned()
    }

    fn policy_of(head: &str) -> &str {
        head.lines()
            .find_map(|line| line.strip_prefix("Content-Security-Policy: "))
            .unwrap()
    }

    fn origin(url: &str) -> String {
        url.split("/t/").next().unwrap().to_owned()
    }

    fn token(url: &str) -> &str {
        url.split('/').nth(4).unwrap()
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
            title: Some("Title".to_owned()),
        }
    }

    /// More connections, one after another, than a page serves at once.
    const MANY: usize = 2 * MAX_CONNECTIONS_PER_PAGE;

    #[test]
    fn broken_escapes_are_answered_and_block_no_page() {
        let server = PageServer::default();
        let url = server
            .serve(
                &key("s1", "report"),
                None,
                version("<p>v1</p>", ScriptPolicy::Off),
            )
            .unwrap();
        let page = frame(&url);
        for broken in ["%é", "%aé", "%", "%2", "%zz", "%2é", "é%"] {
            for _ in 0..MANY {
                let (head, _) = get(&format!("{page}{broken}"), None);
                assert!(head.starts_with("HTTP/1.1 404"), "{broken}: {head:?}");
            }
        }
        let (head, _) = get(&format!("{page}img%2Fa.png"), None);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    }

    #[test]
    fn closed_live_updates_make_room_for_new_ones() {
        let server = PageServer::default();
        let url = server
            .serve(
                &key("s1", "report"),
                None,
                version("<p>v1</p>", ScriptPolicy::Off),
            )
            .unwrap();
        let (root, _) = url.trim_end_matches('/').rsplit_once('/').unwrap();
        let (authority, path) = root["http://".len()..].split_once('/').unwrap();
        // Two rounds that each fill the page, then leave.
        for round in 0..2 {
            let deadline = Instant::now() + 10 * READER_CHECK;
            let mut readers = Vec::new();
            while readers.len() < MAX_CONNECTIONS_PER_PAGE {
                assert!(Instant::now() < deadline, "round {round} found no room");
                let mut stream = TcpStream::connect(authority).unwrap();
                let head = format!("GET /{path}/events HTTP/1.1\r\nHost: {authority}\r\n\r\n");
                // A full page answers without reading, which can fail this.
                let _ = stream.write_all(head.as_bytes());
                let mut status = String::new();
                let _ = BufReader::new(&stream).read_line(&mut status);
                if status.starts_with("HTTP/1.1 200") {
                    readers.push(stream);
                } else {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    #[test]
    fn pages_are_served_with_policy_headers_on_their_own_origin() {
        let server = PageServer::default();
        let url = server
            .serve(
                &key("s1", "report"),
                None,
                version("<p>v1</p>", ScriptPolicy::Off),
            )
            .unwrap();
        let other = server
            .serve(
                &key("s1", "other"),
                None,
                version("<p>o</p>", ScriptPolicy::Off),
            )
            .unwrap();
        assert_ne!(origin(&url), origin(&other), "each page has its own origin");
        let (head, body) = get(&url, None);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(body.contains("<title>Title</title>") && !body.contains("<p>v1</p>"));
        assert!(body.contains("sandbox=\"allow-scripts allow-same-origin allow-forms\""));
        let page = frame(&url);
        assert_ne!(origin(&url), origin(&page), "the host page has another one");
        assert_ne!(token(&url), token(&page));
        let host_policy = policy_of(&head);
        for expected in [
            format!("frame-src {}", origin(&page)),
            format!(
                "script-src '{}';",
                bcode_page::script_hash(super::HOST_SCRIPT)
            ),
            "frame-ancestors 'none'".to_owned(),
        ] {
            assert!(host_policy.contains(&expected), "{expected}: {host_policy}");
        }

        let (head, body) = get(&page, None);
        assert!(body.starts_with("<p>v1</p><script>"));
        assert!(
            !body.contains(token(&url)),
            "the page never sees that token"
        );
        let policy = policy_of(&head);
        for expected in [
            "default-src 'none'".to_owned(),
            "frame-src 'none'".to_owned(),
            format!("frame-ancestors {} ", origin(&url)),
            format!(
                "script-src '{}'",
                bcode_page::script_hash(bcode_page::frame::LINKS)
            ),
        ] {
            assert!(policy.contains(&expected), "{expected}: {policy}");
        }
        assert!(head.contains("X-Content-Type-Options: nosniff"));
        assert!(head.contains("Referrer-Policy: no-referrer"));
        let (asset_head, asset) = get(&format!("{page}img/a.png"), None);
        assert!(
            asset_head.contains("Content-Type: image/png"),
            "{asset_head}"
        );
        assert_eq!(asset.as_bytes(), [1, 2, 3]);
        // Each side answers only its own requests.
        for url in [
            format!("{url}img/a.png"),
            page.replace("/1/", "/events"),
            url.replace(token(&url), token(&page)),
        ] {
            assert!(get(&url, None).0.starts_with("HTTP/1.1 404"), "{url}");
        }
        let (head, _) = request("GET", &page, None, "Sec-Fetch-Dest: document\r\n", "");
        assert!(
            head.starts_with("HTTP/1.1 404"),
            "only in the frame: {head}"
        );
        server.shutdown();
    }

    #[test]
    fn requests_need_the_token_and_a_loopback_host() {
        let server = PageServer::default();
        let url = server
            .serve(
                &key("s1", "report"),
                None,
                version("<p>x</p>", ScriptPolicy::On),
            )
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

    /// Post one message from `origin`; the answer's status line.
    fn bridge_post(url: &str, origin: Option<&str>) -> String {
        let body = r#"{"method":"send","payload":"hi"}"#;
        let origin = origin.map_or_else(String::new, |origin| format!("Origin: {origin}\r\n"));
        let headers = format!("Content-Length: {}\r\n{origin}", body.len());
        request("POST", &format!("{url}bridge"), None, &headers, body).0
    }

    /// Post one message as the host page at `url` does.
    fn send(url: &str) -> String {
        bridge_post(url, Some(&origin(url)))
    }

    #[test]
    fn only_the_host_page_can_propose_messages() {
        let server = PageServer::default();
        let url = server
            .serve(
                &key("s1", "ask"),
                None,
                version("<p>x</p>", ScriptPolicy::On),
            )
            .unwrap();
        let page = frame(&url);
        let (_, body) = get(&page, None);
        let bridge = bcode_page::frame::BRIDGE;
        assert!(body.starts_with(&format!("<script>{bridge}</script><p>x</p>")));
        // The page knows only its own origin and token.
        let guessed = url.replace(token(&url), token(&page));
        for answer in [
            bridge_post(&page, Some(&origin(&page))),
            bridge_post(&guessed, Some(&origin(&url))),
            bridge_post(&url, Some(&origin(&page))),
            bridge_post(&url, Some("null")),
            bridge_post(&url, None),
        ] {
            assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");
        }
        assert_eq!(server.take_messages("s1").messages, []);
        assert!(send(&url).starts_with("HTTP/1.1 200"));
        assert_eq!(server.take_messages("s1").messages[0].payload, "\"hi\"");

        // Scripts off: no bridge.
        let off = server
            .serve(
                &key("s1", "off"),
                None,
                version("<p>x</p>", ScriptPolicy::Off),
            )
            .unwrap();
        assert!(!get(&frame(&off), None).1.contains("window.bcode"));
        assert!(send(&off).starts_with("HTTP/1.1 404"));
        server.shutdown();
    }

    #[test]
    fn a_message_reaches_only_the_session_that_owns_the_page() {
        let server = PageServer::default();
        // Page ids start again in every session, and a page the tool opens comes from the store.
        let first = server
            .serve(&key("s1", "page-1"), None, version("1", ScriptPolicy::On))
            .unwrap();
        let second = server
            .serve(&key("s2", "page-1"), None, version("2", ScriptPolicy::On))
            .unwrap();
        let stored = PageKey {
            source: PageSource::Store("/artifacts/s2".into()),
            ..key("s2", "page-1")
        };
        let stored = server
            .serve(&stored, Some(7), version("3", ScriptPolicy::On))
            .unwrap();
        for (url, content) in [(&first, "1"), (&second, "2"), (&stored, "3")] {
            assert!(
                get(&frame(url), None)
                    .1
                    .contains(&format!("</script>{content}<script>")),
                "each keeps its own"
            );
        }
        assert!(send(&stored).starts_with("HTTP/1.1 200"));
        assert!(send(&second).starts_with("HTTP/1.1 200"));
        assert_eq!(
            server.take_messages("s1"),
            TakePageMessagesResponse {
                messages: Vec::new(),
                serving: true
            }
        );
        let taken = server.take_messages("s2");
        assert_eq!(taken.messages.len(), 2);
        assert_eq!(taken.messages[0].title.as_deref(), Some("Title"));
        assert!(server.take_messages("s2").messages.is_empty(), "taken once");
        assert!(!server.take_messages("other").serving);
        server.shutdown();
    }

    #[test]
    fn messages_wait_boundedly_and_outlive_the_served_page() {
        let server = PageServer::default();
        let url = server
            .serve(&key("s1", "ask"), None, version("x", ScriptPolicy::On))
            .unwrap();
        for _ in 0..MAX_QUEUED_MESSAGES {
            assert!(send(&url).starts_with("HTTP/1.1 200"));
        }
        assert!(send(&url).starts_with("HTTP/1.1 503"));
        let other = server
            .serve(&key("s1", "other"), None, version("y", ScriptPolicy::On))
            .unwrap();
        assert!(send(&other).starts_with("HTTP/1.1 200"), "a bound per page");
        server.shutdown();
        let taken = server.take_messages("s1");
        assert_eq!(taken.messages.len(), MAX_QUEUED_MESSAGES);
        assert!(taken.serving, "one more waits");
        let rest = server.take_messages("s1");
        assert_eq!(rest.messages.len(), 1);
        assert!(!rest.serving, "nothing is served or waits any more");
    }

    #[test]
    fn a_page_no_session_owns_is_told_that_nobody_gets_its_message() {
        let server = PageServer::default();
        let nobody = PageKey {
            session: None,
            ..key("", "guide")
        };
        let url = server
            .serve(&nobody, None, version("x", ScriptPolicy::On))
            .unwrap();
        assert!(send(&url).starts_with("HTTP/1.1 404"));
        server.shutdown();
    }

    #[test]
    fn service_workers_are_refused() {
        let server = PageServer::default();
        let url = server
            .serve(
                &key("s1", "sw"),
                None,
                version("<p>x</p>", ScriptPolicy::On),
            )
            .unwrap();
        let asset = format!("{}img/a.png", frame(&url));
        assert!(get(&asset, None).0.starts_with("HTTP/1.1 200"));
        for headers in [
            "Service-Worker: script\r\n",
            "Sec-Fetch-Dest: serviceworker\r\n",
        ] {
            let (head, _) = request("GET", &asset, None, headers, "");
            assert!(head.starts_with("HTTP/1.1 404"), "{headers:?}: {head}");
        }
        server.shutdown();
    }

    #[test]
    fn new_versions_are_announced_over_server_sent_events() {
        let server = PageServer::default();
        let url = server
            .serve(
                &key("s1", "live"),
                None,
                version("<p>1</p>", ScriptPolicy::Off),
            )
            .unwrap();
        let same = server
            .serve(
                &key("s1", "live"),
                None,
                version("<p>1</p>", ScriptPolicy::Off),
            )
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
            .serve(
                &key("s1", "live"),
                None,
                version("<p>2</p>", ScriptPolicy::Off),
            )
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
