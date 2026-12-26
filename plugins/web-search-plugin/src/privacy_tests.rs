//! Whole tool calls against a local server: what they send to whom, and what they tell.

use super::*;
use std::io::{Read as _, Write as _};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, PoisonError};

/// Characters that JSON and URLs write differently.
const KEY: &str = "K3y+Secret/value\"0123456789";
const KEYED_PROVIDERS: &[&str] = &[
    "brave",
    "tavily",
    "exa",
    "perplexity",
    "gemini",
    "serper",
    "serpapi",
];
const LONG_TEXT: &str = "Plain words of a page that is long enough to be read without any help. \
    Plain words of a page that is long enough to be read without any help. \
    Plain words of a page that is long enough to be read without any help.";

#[derive(Clone)]
enum Answer {
    /// Accept the request and never answer.
    Hang,
    /// Close the connection without an answer.
    Close,
    /// Answer with this whole HTTP response.
    Raw(String),
}

fn http(status: &str, body: &str) -> Answer {
    Answer::Raw(format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ))
}

type Respond = dyn Fn(&str) -> Answer + Send + Sync;

/// A local HTTP server that records its requests, headers and body included.
struct Server {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start(respond: impl Fn(&str) -> Answer + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let respond: Arc<Respond> = Arc::new(respond);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let recorded = Arc::clone(&recorded);
                let respond = Arc::clone(&respond);
                std::thread::spawn(move || serve(stream, &recorded, respond.as_ref()));
            }
        });
        Self { address, requests }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    fn requests(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn serve(mut stream: TcpStream, recorded: &Mutex<Vec<String>>, respond: &Respond) {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = stream.read(&mut buffer).unwrap_or(0);
        request.extend_from_slice(&buffer[..read]);
        if read == 0 || is_complete(&String::from_utf8_lossy(&request)) {
            break;
        }
    }
    let request = String::from_utf8_lossy(&request).into_owned();
    recorded
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(request.clone());
    match respond(&request) {
        // Until the client gives up.
        Answer::Hang => while stream.read(&mut buffer).is_ok_and(|read| read > 0) {},
        Answer::Close => {}
        Answer::Raw(response) => {
            let _ = stream.write_all(response.as_bytes());
        }
    }
}

fn is_complete(request: &str) -> bool {
    let Some((head, body)) = request.split_once("\r\n\r\n") else {
        return false;
    };
    let length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok());
    body.len() >= length.unwrap_or(0)
}

/// All services at `base`, and no host names.
fn endpoints(base: &str) -> Endpoints {
    let at = |path: &str| format!("{base}{path}");
    Endpoints {
        brave: at("/brave"),
        tavily: at("/tavily"),
        exa: at("/exa"),
        perplexity: at("/perplexity"),
        gemini: at("/gemini"),
        serper: at("/serper"),
        serpapi: at("/serpapi"),
        duckduckgo: at("/duckduckgo"),
        jina: at("/reader/"),
        hosts: BTreeMap::new(),
    }
}

struct Outcome {
    response: ToolInvocationResponse,
    events: String,
}

impl Outcome {
    /// Everything that leaves the plugin.
    fn told(&self) -> String {
        format!("{:?}\n{}", self.response, self.events)
    }

    fn json(&self) -> serde_json::Value {
        assert!(!self.response.is_error, "{}", self.response.output);
        serde_json::from_str(&self.response.output).expect("result is JSON")
    }

    fn notes(&self) -> String {
        self.json()["notes"].to_string()
    }
}

extern "C" fn record_event(payload: *const u8, length: usize, user_data: *mut std::ffi::c_void) {
    // SAFETY: the plugin passes the payload it just encoded, and `user_data` is the `Mutex` that
    // `call` keeps alive for the whole call.
    let (payload, events) = unsafe {
        (
            std::slice::from_raw_parts(payload, length),
            &*user_data.cast::<Mutex<String>>(),
        )
    };
    let mut events = events.lock().unwrap_or_else(PoisonError::into_inner);
    events.push_str(&String::from_utf8_lossy(payload));
    events.push('\n');
}

fn call(
    endpoints: Endpoints,
    config: serde_json::Value,
    keyed: &[&str],
    tool: &str,
    arguments: serde_json::Value,
) -> Outcome {
    call_cancellable(
        endpoints,
        config,
        keyed,
        tool,
        arguments,
        &bcode_plugin_sdk::ServiceCancellation::default(),
    )
}

fn call_cancellable(
    endpoints: Endpoints,
    config: serde_json::Value,
    keyed: &[&str],
    tool: &str,
    arguments: serde_json::Value,
    cancellation: &bcode_plugin_sdk::ServiceCancellation,
) -> Outcome {
    let events = Mutex::new(String::new());
    let context = NativeServiceContext {
        plugin_id: WEB_SEARCH_PLUGIN_ID.to_owned(),
        request: ServiceRequest {
            interface_id: bcode_tool::contract::INTERFACE_ID_STR.to_owned(),
            operation: bcode_tool::contract::OP_INVOKE_TOOL.as_str().to_owned(),
            payload: Vec::new(),
        },
        config: bcode_plugin_sdk::PluginConfigContext {
            config,
            ..bcode_plugin_sdk::PluginConfigContext::default()
        },
        events: ServiceEventEmitter::new(
            Some(record_event),
            std::ptr::from_ref(&events).cast_mut().cast(),
        ),
        cancellation: cancellation.clone(),
        bridge: ServiceBridge::default(),
        host: bcode_plugin_sdk::InvocationHostPort::default(),
        transient_progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
    };
    let credentials = ProviderCredentials {
        keys: keyed
            .iter()
            .map(|provider| ((*provider).to_owned(), KEY.to_owned()))
            .collect(),
    };
    let plugin = WebSearchPlugin {
        endpoints,
        ..WebSearchPlugin::default()
    };
    let mut request = json!({"tool_call_id": "call", "name": tool});
    request["arguments"] = arguments;
    let request = serde_json::from_value(request).expect("request");
    let response = futures::executor::block_on(plugin.invoke_tool(&context, credentials, &request));
    drop(plugin);
    Outcome {
        response,
        events: events.into_inner().unwrap_or_else(PoisonError::into_inner),
    }
}

/// `KEY` in each form in which a text could hold it, and its start, which cutting could leave.
fn assert_no_key(told: &str, what: &str) {
    for form in ["K3y+Sec", "K3y%2BSec", "K3y%2bSec"] {
        assert!(!told.contains(form), "{what} tells the key: {told}");
    }
}

/// Each way in which a service can fail, with the key wherever the service could repeat it.
fn failures() -> Vec<(&'static str, Answer)> {
    let json_key = serde_json::Value::from(KEY).to_string();
    let url_key = "K3y%2BSecret%2Fvalue%220123456789";
    vec![
        ("timeout", Answer::Hang),
        ("closed connection", Answer::Close),
        ("no HTTP", Answer::Raw(format!("nonsense {KEY}\r\n\r\n"))),
        (
            "cut body",
            Answer::Raw(format!(
                "HTTP/1.1 200 OK\r\nContent-Length: 9999\r\n\r\n{KEY}"
            )),
        ),
        (
            "redirect",
            Answer::Raw(format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: /elsewhere?key={url_key}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )),
        ),
        (
            "refused key",
            http(
                "400 Bad Request",
                &format!("bad key {KEY} in ?key={url_key}"),
            ),
        ),
        (
            "unauthorized",
            http("401 Unauthorized", &format!("{{\"error\":{json_key}}}")),
        ),
        (
            "key across the cut",
            http("422 Unprocessable", &format!("{}{KEY}", "x".repeat(990))),
        ),
        (
            "key across the shorter cut",
            http("422 Unprocessable", &format!("{}{KEY}", "x".repeat(490))),
        ),
        (
            "server error",
            http("500 Internal Server Error", &format!("trace {KEY}")),
        ),
        (
            "wrong JSON",
            // Where a list or an object belongs, which the decode error quotes.
            http(
                "200 OK",
                &format!(
                    "{{\"web\":{json_key},\"results\":{json_key},\"choices\":{json_key},\"candidates\":{json_key},\"organic\":{json_key},\"organic_results\":{json_key}}}"
                ),
            ),
        ),
        ("no JSON", http("200 OK", KEY)),
    ]
}

fn assert_key_is_sent_safely(provider: &str, requests: &[String]) {
    for request in requests {
        let line = request.lines().next().unwrap_or_default();
        assert!(
            !line.contains("/elsewhere"),
            "{provider} followed a redirect"
        );
        if provider != "serpapi" {
            assert_no_key(line, provider);
        }
    }
}

#[test]
fn no_failure_of_a_search_provider_tells_its_key() {
    std::thread::scope(|scope| {
        for provider in KEYED_PROVIDERS {
            scope.spawn(move || {
                for (failure, answer) in failures() {
                    let server = Server::start(move |_| answer.clone());
                    let outcome = call(
                        endpoints(&server.url("")),
                        json!({"timeout_ms": 1_000}),
                        &[provider],
                        "web.search",
                        json!({"query": "q", "provider": provider}),
                    );
                    let what = format!("{provider}: {failure}");
                    assert!(outcome.response.is_error, "{what}: {}", outcome.told());
                    assert_no_key(&outcome.told(), &what);
                    let requests = server.requests();
                    assert!(!requests.is_empty(), "{what}");
                    assert_key_is_sent_safely(provider, &requests);
                }
            });
        }
    });
}

#[test]
fn an_unreachable_search_provider_does_not_tell_its_key() {
    // Bound and dropped, so nothing listens there.
    let address = TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("address");
    for provider in KEYED_PROVIDERS {
        let outcome = call(
            endpoints(&format!("http://{address}")),
            json!({}),
            &[provider],
            "web.search",
            json!({"query": "q", "provider": provider}),
        );
        assert!(outcome.response.output.contains("could not connect"));
        assert_no_key(&outcome.told(), provider);
    }
}

#[test]
fn a_successful_search_that_repeats_the_key_does_not_tell_it() {
    let text = serde_json::Value::from(format!("seen {KEY} https://example.com/?k={KEY}"));
    let hit = json!({
        "title": text, "url": "https://example.com", "link": "https://example.com",
        "description": text, "content": text, "snippet": text, "summary": text,
    });
    let body = json!({
        "web": {"results": [hit]}, "results": [hit], "organic": [hit], "organic_results": [hit],
        "choices": [{"message": {"content": text}}],
        "candidates": [{"content": {"parts": [{"text": text}]}}],
    })
    .to_string();
    let server = Server::start(move |_| http("200 OK", &body));
    for provider in KEYED_PROVIDERS {
        let outcome = call(
            endpoints(&server.url("")),
            json!({}),
            &[provider],
            "web.search",
            json!({"query": "q", "provider": provider}),
        );
        assert!(outcome.told().contains("[redacted]"), "{}", outcome.told());
        assert_no_key(&outcome.told(), provider);
    }
}

#[test]
fn no_failure_of_an_extraction_provider_tells_its_key() {
    std::thread::scope(|scope| {
        for (provider, name) in [("gemini", "Gemini"), ("perplexity", "Perplexity")] {
            scope.spawn(move || {
                for (failure, answer) in failures() {
                    let server = Server::start(move |request| {
                        if request.starts_with("GET /page") {
                            http("200 OK", LONG_TEXT)
                        } else {
                            answer.clone()
                        }
                    });
                    let outcome = call(
                        endpoints(&server.url("")),
                        json!({"timeout_ms": 1_000}),
                        &[provider],
                        "web.fetch",
                        json!({"url": server.url("/page"), "prompt": "why?"}),
                    );
                    let what = format!("{provider}: {failure}");
                    assert!(outcome.response.is_error, "{what}: {}", outcome.told());
                    assert_no_key(&outcome.told(), &what);
                    assert!(
                        outcome
                            .response
                            .output
                            .contains(&format!("were sent to {name}")),
                        "{what}: {}",
                        outcome.response.output
                    );
                    assert_key_is_sent_safely(provider, &server.requests());
                }
            });
        }
    });
}

#[test]
fn a_key_written_into_the_settings_is_not_quoted() {
    for config in [
        json!({"providers": {"gemini": {"api_key": KEY}}}),
        json!({"providers": {"gemini": {"api_key": {"backend": KEY}}}}),
    ] {
        for (tool, arguments) in [
            ("web.search", json!({"query": "q"})),
            ("web.fetch", json!({"url": "http://127.0.0.1:1/"})),
            ("web.status", json!({})),
        ] {
            let outcome = call(
                endpoints("http://127.0.0.1:1"),
                config.clone(),
                &[],
                tool,
                arguments,
            );
            assert!(outcome.response.is_error);
            assert_no_key(&outcome.told(), tool);
        }
    }
}

/// Services and pages on one server, with `host` answered by it under a pretended address.
fn with_host(server: &Server, host: &str, pretended: &str) -> Endpoints {
    let mut endpoints = endpoints(&server.url(""));
    let pretended = pretended.parse::<IpAddr>().expect("address");
    endpoints
        .hosts
        .insert(host.to_owned(), (pretended, server.address));
    endpoints
}

const READER_TEXT: &str = "Title: T\n\nMarkdown Content:\nText from the reader";

/// A server whose pages are too short to be read well and whose reader service answers `reader`.
fn short_pages(reader: Answer) -> Server {
    Server::start(move |request| {
        if request.starts_with("GET /reader/") {
            reader.clone()
        } else {
            http("200 OK", "short")
        }
    })
}

fn reader_requests(server: &Server) -> Vec<String> {
    server
        .requests()
        .into_iter()
        .filter(|request| request.starts_with("GET /reader/"))
        .collect()
}

fn fetch(endpoints: Endpoints, config: serde_json::Value, url: &str) -> Outcome {
    call(endpoints, config, &[], "web.fetch", json!({"url": url}))
}

#[test]
fn a_public_page_is_read_through_the_reader_and_says_so() {
    let server = short_pages(http("200 OK", READER_TEXT));
    let url = format!("http://pages.example.com:{}/a", server.address.port());
    let outcome = fetch(
        with_host(&server, "pages.example.com", "93.184.216.34"),
        json!({}),
        &url,
    );
    assert_eq!(outcome.json()["fallback_used"], "jina_reader");
    assert!(
        outcome.json()["text"]
            .to_string()
            .contains("from the reader")
    );
    assert!(
        outcome
            .notes()
            .contains("was sent to the reader service r.jina.ai")
    );
    assert_eq!(reader_requests(&server).len(), 1);
}

#[test]
fn private_addresses_never_reach_the_reader() {
    let server = short_pages(http("200 OK", READER_TEXT));
    let port = server.address.port();
    let public = "93.184.216.34";
    for (host, pretended, url) in [
        (
            "unused.example.com",
            public,
            format!("http://127.0.0.1:{port}/a"),
        ),
        (
            "localhost",
            "127.0.0.1",
            format!("http://localhost:{port}/a"),
        ),
        ("wiki.corp", public, format!("http://wiki.corp:{port}/a")),
        // A public name that leads into the local network.
        (
            "intranet.example.com",
            "10.0.0.7",
            format!("http://intranet.example.com:{port}/a"),
        ),
        (
            "pages.example.com",
            public,
            format!("http://user:pw@pages.example.com:{port}/a"),
        ),
        (
            "pages.example.com",
            public,
            format!("http://pages.example.com:{port}/a?access_token=x"),
        ),
    ] {
        let outcome = fetch(with_host(&server, host, pretended), json!({}), &url);
        assert_eq!(outcome.json()["text"], "short", "{url}");
        assert!(
            outcome.notes().contains("was not sent to a reader service"),
            "{url}"
        );
    }
    assert_eq!(reader_requests(&server), Vec::<String>::new());
}

/// Redirects `/start` to `first` and `/middle` to `/end` on the public host. `PORT` in `first` is
/// the server's port.
fn redirecting(first: &'static str) -> Server {
    Server::start(move |request| {
        let port = request
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .and_then(|host| host.rsplit(':').next())
            .unwrap_or_default();
        let location = if request.starts_with("GET /start") {
            first.replace("PORT", port)
        } else if request.starts_with("GET /middle") {
            format!("http://pages.example.com:{port}/end")
        } else if request.starts_with("GET /reader/") {
            return http("200 OK", READER_TEXT);
        } else {
            return http("200 OK", "short");
        };
        Answer::Raw(format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ))
    })
}

fn fetch_redirected(server: &Server) -> Outcome {
    let mut endpoints = with_host(server, "pages.example.com", "93.184.216.34");
    // A public name of a private host that nothing answers for.
    endpoints.hosts.insert(
        "gone.example.com".to_owned(),
        (
            IpAddr::from([10, 0, 0, 7]),
            SocketAddr::from(([127, 0, 0, 1], 1)),
        ),
    );
    let url = format!("http://pages.example.com:{}/start", server.address.port());
    fetch(endpoints, json!({}), &url)
}

#[test]
fn a_page_redirected_through_a_private_address_never_reaches_the_reader() {
    for first in [
        "http://127.0.0.1:PORT/end",
        // The last address is public again.
        "http://127.0.0.1:PORT/middle",
        "http://pages.example.com:PORT/middle?token=x",
    ] {
        let server = redirecting(first);
        let outcome = fetch_redirected(&server);
        assert_eq!(outcome.json()["text"], "short", "{first}");
        assert!(outcome.json()["final_url"].to_string().contains("/end"));
        assert!(
            outcome.notes().contains("was not sent to a reader service"),
            "{first}"
        );
        assert_eq!(reader_requests(&server), Vec::<String>::new(), "{first}");
    }
}

#[test]
fn a_failed_redirect_to_a_private_address_never_reaches_the_reader() {
    for first in [
        "http://127.0.0.1:1/private",
        "http://gone.example.com:1/private",
        "http://pages.example.com:1/?token=x",
        "file:///etc/hosts",
        "http://10.0.0.1:99999/",
    ] {
        let server = redirecting(first);
        let outcome = fetch_redirected(&server);
        assert!(
            outcome
                .response
                .output
                .contains("was not sent to a reader service"),
            "{first}: {}",
            outcome.response.output
        );
        assert_eq!(reader_requests(&server), Vec::<String>::new(), "{first}");
    }
}

#[test]
fn a_page_redirected_through_public_addresses_is_read_through_the_reader() {
    let server = redirecting("/middle");
    let outcome = fetch_redirected(&server);
    assert_eq!(outcome.json()["fallback_used"], "jina_reader");
    assert_eq!(reader_requests(&server).len(), 1);
}

#[test]
fn the_reader_can_be_turned_off() {
    let server = short_pages(http("200 OK", READER_TEXT));
    let url = format!("http://pages.example.com:{}/a", server.address.port());
    for fetch_config in [
        json!({"reader_service": false}),
        json!({"reader_service": false, "fallbacks": ["plain", "jina_reader"]}),
        json!({"fallbacks": ["plain"]}),
    ] {
        let config = json!({"fetch": fetch_config});
        let endpoints = with_host(&server, "pages.example.com", "93.184.216.34");
        let outcome = fetch(endpoints.clone(), config.clone(), &url);
        assert_eq!(outcome.json()["text"], "short");
        let status = call(endpoints, config, &[], "web.status", json!({}));
        assert_eq!(status.json()["fetch"]["fallbacks"], json!(["plain"]));
    }
    assert_eq!(reader_requests(&server), Vec::<String>::new());
}

#[test]
fn a_failed_reader_is_no_content() {
    for (reader, reason) in [
        (http("451 Unavailable", "reader error page"), "HTTP 451"),
        (http("200 OK", "  "), "no text"),
        (
            http(
                "200 OK",
                "Title: x\n\nWarning: Target URL returned error 403: Forbidden\n\nMarkdown Content:\nreader error page",
            ),
            "403: Forbidden",
        ),
        (Answer::Close, "network request failed"),
    ] {
        let server = short_pages(reader);
        let url = format!("http://pages.example.com:{}/a", server.address.port());
        let outcome = fetch(
            with_host(&server, "pages.example.com", "93.184.216.34"),
            json!({}),
            &url,
        );
        assert_eq!(outcome.json()["text"], "short");
        assert_eq!(outcome.json()["fallback_used"], "plain");
        assert!(outcome.notes().contains(reason), "{}", outcome.notes());
        assert!(!outcome.told().contains("reader error page"));
    }
}

#[test]
fn a_page_and_a_reader_that_both_fail_are_an_error() {
    let server = Server::start(|request| {
        if request.starts_with("GET /reader/") {
            http("500 Internal Server Error", "")
        } else {
            Answer::Close
        }
    });
    let url = format!("http://pages.example.com:{}/a", server.address.port());
    let outcome = fetch(
        with_host(&server, "pages.example.com", "93.184.216.34"),
        json!({}),
        &url,
    );
    assert!(outcome.response.is_error);
    assert!(outcome.response.output.contains("network request failed"));
    assert!(outcome.response.output.contains("r.jina.ai"));
}

fn extraction_server() -> Server {
    let answer = json!({
        "choices": [{"message": {"content": "the answer"}}],
        "candidates": [{"content": {"parts": [{"text": "the answer"}]}}],
    })
    .to_string();
    Server::start(move |request| {
        if request.starts_with("GET /page") {
            http("200 OK", LONG_TEXT)
        } else {
            http("200 OK", &answer)
        }
    })
}

#[test]
fn a_prompt_says_who_received_the_page() {
    for (provider, name) in [("gemini", "Gemini"), ("perplexity", "Perplexity")] {
        let server = extraction_server();
        let outcome = call(
            endpoints(&server.url("")),
            json!({}),
            &[provider],
            "web.fetch",
            json!({"url": server.url("/page?token=hidden"), "prompt": "why?"}),
        );
        assert_eq!(outcome.json()["prompt_response"], "the answer");
        assert!(outcome.notes().contains(&format!("were sent to {name}")));
        let sent = server.requests().pop().expect("extraction request");
        assert!(sent.contains("Plain words of a page"));
        assert!(!sent.contains("hidden"), "{sent}");
    }
}

#[test]
fn page_content_stays_here_without_a_prompt_a_key_or_a_provider() {
    let server = extraction_server();
    let url = server.url("/page");
    for (keyed, arguments) in [
        (&["gemini"][..], json!({"url": url})),
        (
            &["gemini"],
            json!({"url": url, "prompt": "why?", "provider": "none"}),
        ),
        (
            &[],
            json!({"url": url, "prompt": "why?", "provider": "none"}),
        ),
    ] {
        let outcome = call(
            endpoints(&server.url("")),
            json!({}),
            keyed,
            "web.fetch",
            arguments,
        );
        assert_eq!(outcome.json()["text"], LONG_TEXT);
        assert_eq!(outcome.json()["notes"], serde_json::Value::Null);
    }
    assert!(
        server
            .requests()
            .iter()
            .all(|request| request.starts_with("GET /page"))
    );
}

#[cfg(unix)]
mod rendered {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    fn command(directory: &Path, script: &str) -> PathBuf {
        let path = directory.join("render");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).expect("script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
        path
    }

    /// Leaves a child that would write `escaped` after a second, and hangs.
    fn hanging(directory: &Path) -> PathBuf {
        command(
            directory,
            &format!(
                "cd '{}'\n(trap '' TERM; sleep 1; echo > escaped) &\necho > started\nsleep 30",
                directory.display()
            ),
        )
    }

    fn render(
        command: &Path,
        limit_ms: Option<u64>,
        cancellation: &bcode_plugin_sdk::ServiceCancellation,
    ) -> Outcome {
        call_cancellable(
            endpoints("http://127.0.0.1:1"),
            json!({"fetch": {"rendered": {"command": command, "timeout_ms": limit_ms}}}),
            &["gemini"],
            "web.fetch",
            json!({"url": "http://127.0.0.1:1/", "render": true, "timeout_ms": 1}),
            cancellation,
        )
    }

    fn assert_ended_with_children(directory: &Path, started: Instant) {
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(directory.join("started").exists());
        std::thread::sleep(Duration::from_millis(1_500));
        assert!(!directory.join("escaped").exists());
    }

    #[test]
    fn a_hung_command_ends_at_the_time_limit_with_its_children() {
        let directory = tempfile::tempdir().expect("tempdir");
        let started = Instant::now();
        let outcome = render(
            &hanging(directory.path()),
            Some(500),
            &bcode_plugin_sdk::ServiceCancellation::default(),
        );
        assert!(outcome.response.is_error);
        assert!(outcome.response.output.contains("time limit of 500 ms"));
        assert_ended_with_children(directory.path(), started);
    }

    #[test]
    fn a_child_that_holds_the_output_open_does_not_delay_the_page() {
        let directory = tempfile::tempdir().expect("tempdir");
        let started = Instant::now();
        let outcome = render(
            &command(directory.path(), "sleep 30 &\necho done"),
            None,
            &bcode_plugin_sdk::ServiceCancellation::default(),
        );
        assert_eq!(outcome.json()["text"], "done");
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn cancelling_ends_the_command_with_its_children() {
        let directory = tempfile::tempdir().expect("tempdir");
        let command = hanging(directory.path());
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancellation = bcode_plugin_sdk::ServiceCancellation::new(Arc::clone(&cancelled));
        let started = Instant::now();
        let outcome = std::thread::scope(|scope| {
            let call = scope.spawn(|| render(&command, None, &cancellation));
            while !directory.path().join("started").exists() {
                assert!(started.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(5));
            }
            cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
            call.join().expect("call")
        });
        assert_eq!(outcome.response.output, "tool cancelled");
        assert_ended_with_children(directory.path(), started);
    }

    /// `render` gives requests a `timeout_ms` of 1.
    #[test]
    fn the_time_limit_of_requests_does_not_apply_to_rendering() {
        let directory = tempfile::tempdir().expect("tempdir");
        let outcome = render(
            &command(directory.path(), "sleep 0.5\necho slow"),
            None,
            &bcode_plugin_sdk::ServiceCancellation::default(),
        );
        assert_eq!(outcome.json()["text"], "slow");
    }

    #[test]
    fn a_command_returns_the_page_or_its_error() {
        let directory = tempfile::tempdir().expect("tempdir");
        let cancellation = bcode_plugin_sdk::ServiceCancellation::default();
        let page = command(directory.path(), "echo \"<p>rendered $1</p>\"");
        let outcome = render(&page, None, &cancellation);
        assert_eq!(outcome.json()["rendered"], true);
        assert!(
            outcome.json()["text"]
                .to_string()
                .contains("rendered http://127.0.0.1:1/")
        );

        let failing = command(
            directory.path(),
            &format!("echo 'broken {KEY}' >&2\nexit 3"),
        );
        let outcome = render(&failing, None, &cancellation);
        assert!(outcome.response.is_error);
        assert!(outcome.response.output.contains("broken"));
        assert_no_key(&outcome.told(), "render command");
    }
}
