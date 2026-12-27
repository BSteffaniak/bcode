//! Offline loopback transport tests. Production configuration still requires HTTPS.

use super::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::{self, JoinHandle};
use std::time::Instant;

struct Step {
    path: &'static str,
    status: u16,
    response: serde_json::Value,
    check: fn(serde_json::Value),
}

struct Mock {
    broker: Broker,
    worker: JoinHandle<()>,
}
impl Mock {
    fn new(steps: Vec<Step>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
        listener.set_nonblocking(true).expect("bounded accept");
        let url = Url::parse(&format!(
            "http://{}/",
            listener.local_addr().expect("address")
        ))
        .expect("test URL");
        let worker = thread::spawn(move || {
            for step in steps {
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(
                                Instant::now() < deadline,
                                "expected mock request did not arrive"
                            );
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("accept failed: {error}"),
                    }
                };
                stream.set_nonblocking(false).expect("blocking mock stream");
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("read bound");
                stream
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .expect("write bound");
                let (path, body) = read_request(&mut stream);
                assert_eq!(path, step.path);
                (step.check)(body);
                let response = serde_json::to_vec(&step.response).expect("response encoding");
                write!(stream, "HTTP/1.1 {} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    step.status, response.len()).expect("response headers");
                stream.write_all(&response).expect("response body");
            }
        });
        Self {
            broker: Broker {
                url,
                token: "synthetic-lease".to_owned(),
                expires_at: now() + 300,
            },
            worker,
        }
    }
    fn finish(self) {
        self.worker.join().expect("mock request validation");
    }
}

fn read_request(stream: &mut TcpStream) -> (String, serde_json::Value) {
    let mut bytes = Vec::new();
    let header_end = loop {
        let mut chunk = [0; 1024];
        let count = stream.read(&mut chunk).expect("read request");
        assert_ne!(count, 0, "incomplete headers");
        bytes.extend_from_slice(&chunk[..count]);
        assert!(bytes.len() <= LIMIT, "bounded request");
        if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let headers = String::from_utf8(bytes[..header_end].to_vec()).expect("HTTP headers");
    let mut lines = headers.lines();
    let first = lines.next().expect("request line");
    let mut parts = first.split_whitespace();
    assert_eq!(parts.next(), Some("POST"));
    let path = parts.next().expect("route").to_owned();
    let mut length = 0;
    let mut authorization = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = value.trim().parse().expect("body length"),
                "authorization" => authorization.push(value.trim().to_owned()),
                _ => {}
            }
        }
    }
    assert_eq!(authorization, vec!["Bearer synthetic-lease"]);
    assert!(length <= LIMIT);
    while bytes.len() - header_end < length {
        let mut chunk = [0; 1024];
        let count = stream.read(&mut chunk).expect("read body");
        assert_ne!(count, 0, "incomplete body");
        bytes.extend_from_slice(&chunk[..count]);
        assert!(bytes.len() <= LIMIT + header_end);
    }
    let body = &bytes[header_end..header_end + length];
    (
        path,
        if body.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(body).expect("JSON request body")
        },
    )
}

fn gateway_start(mut body: serde_json::Value) -> wire::StartRequest {
    let fields = body.as_object().expect("start object");
    assert_eq!(fields.len(), 6, "exact public start fields");
    for name in fields.keys() {
        assert!(
            [
                "request_id",
                "messages",
                "tools",
                "tool_call_policy",
                "tool_schema_mode",
                "max_output_tokens"
            ]
            .contains(&name.as_str())
        );
    }
    body["scope_id"] = serde_json::json!("mock-scope");
    body["expires_at"] = serde_json::json!(now() + 60);
    let request: wire::StartRequest =
        serde_json::from_value(body).expect("exact server deserialization");
    request
        .validate_public()
        .expect("server semantic validation");
    request
}

fn check_start(body: serde_json::Value) {
    let request = gateway_start(body);
    assert_eq!(request.request_id, "initial");
    assert_eq!(request.tools[0].name, "read");
    assert_eq!(
        request.tool_schema_mode,
        Some(model::ToolSchemaMode::Permissive)
    );
    assert_eq!(
        request.messages[0].content,
        vec![model::ContentBlock::Text {
            text: "read README".to_owned()
        }]
    );
}
fn check_continuation(body: serde_json::Value) {
    // The HTTP body must carry a string tool output, not an ad hoc JSON object.
    assert_eq!(
        body["messages"][2]["content"][0]["result"]["output"],
        "file text"
    );
    let request = gateway_start(body);
    assert_eq!(request.request_id, "continuation");
    let model::ContentBlock::ToolCall { call } = &request.messages[1].content[0] else {
        panic!("call")
    };
    assert_eq!(call.id, "call-1");
    let model::ContentBlock::ToolResult { result } = &request.messages[2].content[0] else {
        panic!("result")
    };
    assert_eq!(result.call_id, call.id);
    assert_eq!(result.output, "file text");
}
fn check_after_0(body: serde_json::Value) {
    assert_eq!(body, serde_json::json!({"after_sequence":0}));
    drop(body);
}
fn check_after_1(body: serde_json::Value) {
    assert_eq!(body, serde_json::json!({"after_sequence":1}));
    drop(body);
}
fn check_empty(body: serde_json::Value) {
    assert!(body.is_null());
    drop(body);
}
fn initial() -> model::ModelTurnRequest {
    serde_json::from_value(serde_json::json!({
        "session_id":"00000000-0000-0000-0000-000000000001", "turn_id":"initial", "model_id":"broker-scoped",
        "messages":[{"role":"user","content":[{"type":"text","text":"read README"}]}],
        "tools":[{"name":"read","description":"Read text","input_schema":{"type":"object"}}],
        "tool_schema_mode":"permissive", "tool_call_policy":{"choice":{"mode":"auto"},"parallel":false}
    })).expect("initial model request")
}
fn page(first: u64, events: Vec<model::ProviderTurnEvent>, terminal: bool) -> serde_json::Value {
    let events: Vec<_> = (first..).zip(events).collect();
    let next_sequence = events
        .last()
        .map_or_else(|| first.saturating_sub(1), |(sequence, _)| *sequence);
    serde_json::to_value(wire::PollResponse {
        events: events
            .into_iter()
            .map(|(sequence, event)| wire::SequencedEvent { sequence, event })
            .collect(),
        next_sequence,
        terminal,
    })
    .expect("page")
}
fn step(
    path: &'static str,
    status: u16,
    response: serde_json::Value,
    check: fn(serde_json::Value),
) -> Step {
    Step {
        path,
        status,
        response,
        check,
    }
}
fn ack(path: &'static str, status: u16) -> Step {
    step(path, status, serde_json::json!({}), check_empty)
}

/// Serve one turn against `broker`, collecting every event it emitted; the invocation is
/// cancelled as the `cancel_after`th arrives.
fn serve(
    plugin: &AuthBrokerProviderPlugin,
    request: &model::ModelTurnRequest,
    broker: Broker,
    cancel_after: Option<usize>,
) -> (
    Result<model::RunTurnResponse, Failure>,
    Vec<model::ProviderTurnEvent>,
) {
    let cancellation = ServiceCancellation::default();
    let emitted = std::sync::Arc::new(Mutex::new(Vec::new()));
    let events = {
        let (cancellation, emitted) = (cancellation.clone(), std::sync::Arc::clone(&emitted));
        TurnEvents::new(move |event| {
            let mut emitted = emitted.lock().expect("events");
            emitted.push(event);
            if cancel_after == Some(emitted.len()) {
                cancellation.cancel();
            }
            drop(emitted);
            Ok(())
        })
    };
    let body = serde_json::to_vec(&start_body(request).expect("start body")).expect("encode");
    let result = futures::executor::block_on(plugin.serve_turn(
        &events,
        &cancellation,
        &request.turn_id,
        body,
        broker,
    ));
    let emitted = std::mem::take(&mut *emitted.lock().expect("events"));
    (result, emitted)
}
const fn stop_reason(response: &model::RunTurnResponse) -> Option<model::StopReason> {
    response.stop_reason
}
fn retained(plugin: &AuthBrokerProviderPlugin) -> Vec<String> {
    plugin
        .state
        .lock()
        .expect("state")
        .turns
        .keys()
        .cloned()
        .collect()
}

/// A tool turn polled across an empty page, then a continuation whose first release fails.
fn round_trip_steps(call: &model::ToolCall) -> Vec<Step> {
    vec![
        step(
            "/v1/turns",
            200,
            serde_json::json!({"turn_id":"turn-1"}),
            check_start,
        ),
        step(
            "/v1/turns/turn-1/poll",
            200,
            page(1, vec![model::ProviderTurnEvent::TurnStarted], false),
            check_after_0,
        ),
        step(
            "/v1/turns/turn-1/poll",
            200,
            page(2, Vec::new(), false),
            check_after_1,
        ),
        step(
            "/v1/turns/turn-1/poll",
            200,
            page(
                2,
                vec![
                    model::ProviderTurnEvent::ToolCallFinished { call: call.clone() },
                    model::ProviderTurnEvent::TurnFinished {
                        stop_reason: model::StopReason::ToolCall,
                    },
                ],
                true,
            ),
            check_after_1,
        ),
        ack("/v1/turns/turn-1/finish", 200),
        step(
            "/v1/turns",
            200,
            serde_json::json!({"turn_id":"turn-2"}),
            check_continuation,
        ),
        step(
            "/v1/turns/turn-2/poll",
            200,
            page(
                1,
                vec![model::ProviderTurnEvent::TurnFinished {
                    stop_reason: model::StopReason::EndTurn,
                }],
                true,
            ),
            check_after_0,
        ),
        ack("/v1/turns/turn-2/finish", 503),
        ack("/v1/turns/turn-2/finish", 200),
    ]
}

#[test]
fn http_tool_round_trip_streams_each_page_and_releases_every_turn() {
    let call = model::ToolCall {
        id: "call-1".to_owned(),
        name: "read".to_owned(),
        arguments: serde_json::json!({"path":"README.md"}),
    };
    let mock = Mock::new(round_trip_steps(&call));
    let plugin = AuthBrokerProviderPlugin::default();
    let mut model_request = initial();
    let (response, events) = serve(&plugin, &model_request, mock.broker.clone(), None);
    assert_eq!(
        stop_reason(&response.expect("tool turn")),
        Some(model::StopReason::ToolCall)
    );
    assert_eq!(
        events,
        vec![
            model::ProviderTurnEvent::TurnStarted,
            model::ProviderTurnEvent::ToolCallFinished { call: call.clone() },
            model::ProviderTurnEvent::TurnFinished {
                stop_reason: model::StopReason::ToolCall,
            },
        ]
    );
    assert_eq!(retained(&plugin), Vec::<String>::new());

    model_request.turn_id = "continuation".to_owned();
    model_request.messages.extend([
        model::ModelMessage {
            role: model::MessageRole::Assistant,
            content: vec![model::ContentBlock::ToolCall { call }],
        },
        model::ModelMessage {
            role: model::MessageRole::Tool,
            content: vec![model::ContentBlock::ToolResult {
                result: model::ToolResult {
                    call_id: "call-1".to_owned(),
                    output: "file text".to_owned(),
                    is_error: false,
                    content: vec![model::ToolResultContent::Text {
                        text: "file text".to_owned(),
                    }],
                },
            }],
        },
    ]);
    // A completed turn whose release is unacknowledged still reports its result, and keeps
    // the broker turn so deactivation retries the release.
    let (response, _) = serve(&plugin, &model_request, mock.broker.clone(), None);
    assert_eq!(
        stop_reason(&response.expect("continuation turn")),
        Some(model::StopReason::EndTurn)
    );
    assert_eq!(retained(&plugin), vec!["turn-2".to_owned()]);
    futures::executor::block_on(plugin.shutdown()).expect("deactivation retries the release");
    assert_eq!(retained(&plugin), Vec::<String>::new());
    mock.finish();
}

#[test]
fn a_turn_with_caching_off_sends_the_broker_no_cache_point() {
    let mock = Mock::new(vec![
        step(
            "/v1/turns",
            200,
            serde_json::json!({"turn_id":"turn-1"}),
            // Exactly the text block is left of the message.
            check_start,
        ),
        step(
            "/v1/turns/turn-1/poll",
            200,
            page(
                1,
                vec![model::ProviderTurnEvent::TurnFinished {
                    stop_reason: model::StopReason::EndTurn,
                }],
                true,
            ),
            check_after_0,
        ),
        ack("/v1/turns/turn-1/finish", 200),
    ]);
    let mut request = initial();
    request.prompt_cache.mode = model::PromptCacheMode::Off;
    request.prompt_cache.cache_tools = true;
    request.messages[0]
        .content
        .push(model::ContentBlock::CachePoint {
            hint: model::PromptCachePoint::default(),
        });
    let plugin = AuthBrokerProviderPlugin::default();
    let (response, _) = serve(&plugin, &request, mock.broker.clone(), None);
    assert_eq!(
        stop_reason(&response.expect("turn")),
        Some(model::StopReason::EndTurn)
    );
    mock.finish();
}

#[test]
fn cancelled_invocation_cancels_and_releases_the_broker_turn() {
    let mock = Mock::new(vec![
        step(
            "/v1/turns",
            200,
            serde_json::json!({"turn_id":"turn-1"}),
            check_start,
        ),
        step(
            "/v1/turns/turn-1/poll",
            200,
            page(1, vec![model::ProviderTurnEvent::TurnStarted], false),
            check_after_0,
        ),
        ack("/v1/turns/turn-1/cancel", 200),
        ack("/v1/turns/turn-1/finish", 200),
    ]);
    let plugin = AuthBrokerProviderPlugin::default();
    let (response, events) = serve(&plugin, &initial(), mock.broker.clone(), Some(1));
    assert_eq!(
        stop_reason(&response.expect("cancelled turn")),
        Some(model::StopReason::Cancelled)
    );
    assert_eq!(
        events,
        vec![model::ProviderTurnEvent::TurnStarted],
        "a cancelled stream takes no more events"
    );
    assert_eq!(retained(&plugin), Vec::<String>::new());
    mock.finish();
}

#[test]
fn broker_turn_error_is_normalized_and_still_released() {
    let mock = Mock::new(vec![
        step(
            "/v1/turns",
            200,
            serde_json::json!({"turn_id":"turn-1"}),
            check_start,
        ),
        step(
            "/v1/turns/turn-1/poll",
            200,
            page(
                1,
                vec![model::ProviderTurnEvent::Error {
                    error: serde_json::from_value(serde_json::json!({
                        "code": "upstream", "category": "network", "message": "private detail"
                    }))
                    .expect("provider error"),
                }],
                true,
            ),
            check_after_0,
        ),
        ack("/v1/turns/turn-1/finish", 200),
    ]);
    let plugin = AuthBrokerProviderPlugin::default();
    let (response, events) = serve(&plugin, &initial(), mock.broker.clone(), None);
    assert!(matches!(response, Err("broker_turn_failed")));
    assert_eq!(events, Vec::new());
    assert_eq!(retained(&plugin), Vec::<String>::new());
    mock.finish();
}

#[test]
fn a_refused_start_can_be_repeated_and_an_uncertain_one_cannot() {
    let refused = |status| {
        step(
            "/v1/turns",
            status,
            serde_json::json!({"code":"capacity_exhausted"}),
            check_start,
        )
    };
    let mock = Mock::new(vec![refused(429), refused(401), refused(503)]);
    let plugin = AuthBrokerProviderPlugin::default();
    let start = |broker: &Broker| serve(&plugin, &initial(), broker.clone(), None).0;
    for _ in 0..2 {
        assert!(matches!(start(&mock.broker), Err("broker_request_refused")));
        assert!(plugin.state.lock().expect("state").starts.is_empty());
    }
    // The broker may have started the turn before this answer.
    assert!(matches!(
        start(&mock.broker),
        Err("broker_request_rejected")
    ));
    assert!(matches!(
        start(&mock.broker),
        Err("broker_start_outcome_unverified")
    ));
    assert!(futures::executor::block_on(plugin.shutdown()).is_err());
    mock.finish();
}

#[test]
fn a_start_that_never_reached_the_broker_leaves_no_reservation() {
    // Nothing listens on the port once its listener is gone.
    let port = TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("free port");
    let broker = Broker {
        url: Url::parse(&format!("http://{port}/")).expect("test URL"),
        token: "synthetic-lease".to_owned(),
        expires_at: now() + 300,
    };
    let plugin = AuthBrokerProviderPlugin::default();
    let (response, _) = serve(&plugin, &initial(), broker, None);
    assert!(matches!(response, Err("broker_unreachable")));
    futures::executor::block_on(plugin.shutdown()).expect("nothing was started");
}

#[test]
fn a_start_whose_connection_the_broker_dropped_stays_uncertain() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let address = listener.local_addr().expect("address");
    std::thread::spawn(move || listener.incoming().for_each(drop));
    let broker = Broker {
        url: Url::parse(&format!("http://{address}/")).expect("test URL"),
        token: "synthetic-lease".to_owned(),
        expires_at: now() + 300,
    };
    let plugin = AuthBrokerProviderPlugin::default();
    let (response, _) = serve(&plugin, &initial(), broker, None);
    assert!(matches!(response, Err("broker_transport_failed")));
    // The broker may have read the request, so the plugin refuses to go.
    assert!(futures::executor::block_on(plugin.shutdown()).is_err());
}

#[test]
fn malformed_poll_surfaces_unverified_cleanup_and_retains_the_turn_for_deactivation() {
    let mock = Mock::new(vec![
        step(
            "/v1/turns",
            200,
            serde_json::json!({"turn_id":"turn-1"}),
            check_start,
        ),
        step(
            "/v1/turns/turn-1/poll",
            200,
            serde_json::json!({"events":[],"next_sequence":3,"terminal":false}),
            check_after_0,
        ),
        step(
            "/v1/turns/turn-1/finish",
            503,
            serde_json::json!({"code":"cleanup_pending"}),
            check_empty,
        ),
        ack("/v1/turns/turn-1/finish", 200),
    ]);
    let plugin = AuthBrokerProviderPlugin::default();
    let (response, _) = serve(&plugin, &initial(), mock.broker.clone(), None);
    assert!(matches!(response, Err("broker_cleanup_unverified")));
    assert_eq!(retained(&plugin), vec!["turn-1".to_owned()]);
    futures::executor::block_on(plugin.shutdown()).expect("deactivation retries cleanup");
    assert_eq!(retained(&plugin), Vec::<String>::new());
    mock.finish();
}

#[test]
fn server_schema_rejects_map_tool_output_before_network() {
    let mut wire = serde_json::json!({
        "scope_id":"test", "expires_at":now()+60, "request_id":"continuation",
        "messages":[{"role":"tool","content":[{"type":"tool_result","result":{
            "call_id":"call-1","output":{"text":"file text"},"is_error":false,"content":[]}}]}],
        "tools":[], "max_output_tokens":null
    });
    assert!(serde_json::from_value::<wire::StartRequest>(wire.clone()).is_err());
    wire["messages"][0]["content"][0]["result"]["output"] = serde_json::json!("file text");
    let decoded = serde_json::from_value::<wire::StartRequest>(wire).expect("string output shape");
    // Correct wire shape alone is insufficient: a result without its matching call fails.
    assert!(decoded.validate_public().is_err());
}
