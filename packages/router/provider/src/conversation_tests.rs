//! One set of conversations, run through every route against local fakes.
//!
//! Each fake renders the same neutral answer in the format of its backend, so
//! every route must give the client the same result, streamed or not.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use brouter_api_models::ChatCompletionRequest;
use brouter_config_models::{BrouterConfig, ProviderConfig, ProviderKind};
use brouter_provider_models::{ModelCapability, ModelId, ProviderId, RouteableModel};
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};

use crate::answer::{ByteStream, collect_answer, openai_stream};
use crate::{ProviderClient, ProviderError, ProviderRegistry, anthropic, openai_codex};

const ROUTES: [ProviderKind; 3] = [
    ProviderKind::OpenAiCompatible,
    ProviderKind::Anthropic,
    ProviderKind::OpenaiCodex,
];

/// Neutral answer: what the backend says and what the client must see.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Answer {
    text: String,
    refusal: String,
    /// Id, name and arguments of each call.
    calls: Vec<(String, String, String)>,
    finish: String,
    /// All prompt tokens, cached ones among them, and completion tokens.
    usage: Option<(u64, u64, u64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    Complete,
    /// The backend reports an error after the first text.
    Error,
    /// The connection breaks after the first text.
    Broken,
}

struct Conversation {
    name: &'static str,
    request: Value,
    answer: Answer,
    ending: Ending,
    /// Routes that must refuse the request, with a word of the message.
    refused_by: Vec<(ProviderKind, &'static str)>,
    /// Parts of the upstream request, by JSON pointer.
    upstream: Vec<(ProviderKind, &'static str, Value)>,
}

impl Conversation {
    fn new(name: &'static str, request: Value) -> Self {
        Self {
            name,
            request,
            answer: Answer {
                text: "Grüße, 世界 🙂".to_string(),
                finish: "stop".to_string(),
                usage: Some((12, 5, 7)),
                ..Answer::default()
            },
            ending: Ending::Complete,
            refused_by: Vec::new(),
            upstream: Vec::new(),
        }
    }

    fn sends(mut self, route: ProviderKind, pointer: &'static str, value: Value) -> Self {
        self.upstream.push((route, pointer, value));
        self
    }

    fn refused(mut self, route: ProviderKind, word: &'static str) -> Self {
        self.refused_by.push((route, word));
        self
    }
}

fn user(content: &str) -> Value {
    json!({"messages": [{"role": "user", "content": content}]})
}

fn weather_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "weather",
            "description": "Get weather",
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}},
        },
    })
}

fn call(id: &str, arguments: &str) -> (String, String, String) {
    (id.to_string(), "weather".to_string(), arguments.to_string())
}

fn openai_call((id, name, arguments): &(String, String, String)) -> Value {
    json!({
        "id": id,
        "type": "function",
        "function": {"name": name, "arguments": arguments},
    })
}

#[allow(clippy::too_many_lines)]
fn conversations() -> Vec<Conversation> {
    use ProviderKind::{Anthropic, OpenAiCompatible as Compatible, OpenaiCodex as Codex};

    let calls = vec![
        call("call_1", r#"{"city":"Köln"}"#),
        call("call_2", r#"{"city":"東京"}"#),
    ];
    let mut set = vec![
        Conversation::new("text", user("hello"))
            .sends(Anthropic, "/messages/0/content/0/text", json!("hello"))
            .sends(Codex, "/input/0/content/0/text", json!("hello"))
            .sends(Compatible, "/messages/0/content", json!("hello")),
        Conversation::new(
            "developer message",
            json!({"messages": [
                {"role": "system", "content": "be brief"},
                {"role": "developer", "content": [
                    {"type": "text", "text": "be kind", "cache_control": {"type": "ephemeral"}},
                ]},
                {"role": "user", "content": "hello"},
            ]}),
        )
        .sends(
            Anthropic,
            "/system",
            json!([
                {"type": "text", "text": "be brief"},
                {"type": "text", "text": "be kind", "cache_control": {"type": "ephemeral"}},
            ]),
        )
        .sends(Codex, "/instructions", json!("be brief\n\nbe kind"))
        .sends(Compatible, "/messages/1/role", json!("developer")),
        Conversation::new(
            "image",
            json!({"messages": [{"role": "user", "content": [
                {"type": "text", "text": "what is this"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD", "detail": "low"}},
                {"type": "image_url", "image_url": {"url": "https://example.test/a.png"}},
            ]}]}),
        )
        .sends(
            Anthropic,
            "/messages/0/content/1/source",
            json!({"type": "base64", "media_type": "image/png", "data": "QUJD"}),
        )
        .sends(
            Anthropic,
            "/messages/0/content/2/source",
            json!({"type": "url", "url": "https://example.test/a.png"}),
        )
        .sends(
            Codex,
            "/input/0/content/1",
            json!({"type": "input_image", "image_url": "data:image/png;base64,QUJD", "detail": "low"}),
        ),
        Conversation::new(
            "tool results",
            json!({
                "reasoning_effort": "high",
                "tools": [weather_tool()],
                "messages": [
                    {"role": "user", "content": "weather?"},
                    {"role": "assistant", "content": null,
                     "tool_calls": calls.iter().map(openai_call).collect::<Vec<_>>()},
                    {"role": "tool", "tool_call_id": "call_1", "content": "rain"},
                    {"role": "tool", "tool_call_id": "call_2", "content": "sun"},
                ],
            }),
        )
        // Anthropic refuses thinking here, as the client has no thinking blocks.
        .sends(Anthropic, "/thinking", Value::Null)
        .sends(Anthropic, "/max_tokens", json!(64_000))
        .sends(
            Anthropic,
            "/messages/1/content/1",
            json!({"type": "tool_use", "id": "call_2", "name": "weather", "input": {"city": "東京"}}),
        )
        .sends(
            Anthropic,
            "/messages/2/content",
            json!([
                {"type": "tool_result", "tool_use_id": "call_1",
                 "content": [{"type": "text", "text": "rain"}]},
                {"type": "tool_result", "tool_use_id": "call_2",
                 "content": [{"type": "text", "text": "sun"}]},
            ]),
        )
        .sends(Codex, "/input/1/type", json!("function_call"))
        .sends(
            Codex,
            "/input/4",
            json!({"type": "function_call_output", "call_id": "call_2", "output": "sun"}),
        ),
        Conversation::new(
            "blank text beside a tool call",
            json!({
                "tools": [weather_tool()],
                "messages": [
                    {"role": "user", "content": "weather?"},
                    {"role": "assistant", "content": " \n", "tool_calls": [openai_call(&calls[0])]},
                    {"role": "tool", "tool_call_id": "call_1", "content": "\n"},
                ],
            }),
        )
        .sends(
            Anthropic,
            "/messages/1/content",
            json!([{"type": "tool_use", "id": "call_1", "name": "weather", "input": {"city": "Köln"}}]),
        )
        .sends(
            Anthropic,
            "/messages/2/content",
            json!([{"type": "tool_result", "tool_use_id": "call_1"}]),
        )
        .sends(Codex, "/input/1/type", json!("function_call"))
        .sends(Codex, "/input/2/output", json!("\n")),
        Conversation::new(
            "native Anthropic blocks",
            json!({"messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "url", "url": "https://example.test/a.png"}},
                {"type": "document", "title": "a", "cache_control": {"type": "ephemeral"},
                 "source": {"type": "text", "media_type": "text/plain", "data": "b"}},
            ]}]}),
        )
        .sends(
            Anthropic,
            "/messages/0/content",
            json!([
                {"type": "image", "source": {"type": "url", "url": "https://example.test/a.png"}},
                {"type": "document", "title": "a", "cache_control": {"type": "ephemeral"},
                 "source": {"type": "text", "media_type": "text/plain", "data": "b"}},
            ]),
        )
        .refused(Codex, "image_url"),
        Conversation::new(
            "json schema",
            json!({
                "messages": [{"role": "user", "content": "hello"}],
                "response_format": {"type": "json_schema", "json_schema": {
                    "name": "reply", "strict": true, "schema": {"type": "object"},
                }},
            }),
        )
        .sends(
            Anthropic,
            "/output_config/format",
            json!({"type": "json_schema", "schema": {"type": "object"}}),
        )
        .sends(
            Codex,
            "/text/format",
            json!({"type": "json_schema", "name": "reply", "strict": true,
                   "schema": {"type": "object"}}),
        ),
        Conversation::new(
            "json object",
            json!({
                "messages": [{"role": "user", "content": "hello"}],
                "response_format": {"type": "json_object"},
            }),
        )
        .refused(Anthropic, "json_object")
        .sends(Codex, "/text/format", json!({"type": "json_object"})),
        Conversation::new(
            "stop sequence",
            json!({"messages": [{"role": "user", "content": "hello"}], "stop": "END"}),
        )
        .refused(Codex, "stop")
        .sends(Anthropic, "/stop_sequences", json!(["END"])),
        Conversation::new(
            "several choices",
            json!({"messages": [{"role": "user", "content": "hello"}], "n": 2}),
        )
        .refused(Codex, "`n`")
        .refused(Anthropic, "`n`"),
        Conversation::new(
            "audio",
            json!({"messages": [{"role": "user", "content": [
                {"type": "input_audio", "input_audio": {"data": "QUJD", "format": "wav"}},
            ]}]}),
        )
        .refused(Codex, "input_audio")
        .refused(Anthropic, "input_audio"),
    ];

    let mut parallel = Conversation::new(
        "parallel tools",
        json!({
            "messages": [{"role": "user", "content": "weather?"}],
            "tools": [weather_tool()],
            "tool_choice": "required",
            "parallel_tool_calls": true,
        }),
    )
    .sends(Anthropic, "/tool_choice", json!({"type": "any"}))
    .sends(Anthropic, "/tools/0/input_schema/type", json!("object"))
    .sends(Codex, "/tool_choice", json!("required"))
    .sends(Codex, "/tools/0/name", json!("weather"));
    parallel.answer.finish = "tool_calls".to_string();
    parallel.answer.calls.clone_from(&calls);
    set.push(parallel);

    let mut named = Conversation::new(
        "one named tool without arguments",
        json!({
            "messages": [{"role": "user", "content": "weather?"}],
            "reasoning_effort": "high",
            "tools": [weather_tool()],
            "tool_choice": {"type": "function", "function": {"name": "weather"}},
            "parallel_tool_calls": false,
        }),
    )
    .sends(
        Anthropic,
        "/tool_choice",
        json!({"type": "tool", "name": "weather", "disable_parallel_tool_use": true}),
    )
    .sends(Anthropic, "/thinking", Value::Null)
    .sends(
        Codex,
        "/tool_choice",
        json!({"type": "function", "name": "weather"}),
    )
    .sends(Codex, "/parallel_tool_calls", json!(false));
    named.answer.text.clear();
    named.answer.finish = "tool_calls".to_string();
    named.answer.calls = vec![call("call_1", "{}")];
    set.push(named);

    for field in ["max_tokens", "max_completion_tokens"] {
        let mut request = user("hello");
        request[field] = json!(100);
        request["reasoning_effort"] = json!("high");
        let mut limit = Conversation::new("output limit", request)
            .sends(Codex, "/max_tokens", Value::Null)
            .sends(Codex, "/max_completion_tokens", Value::Null)
            .sends(Codex, "/max_output_tokens", Value::Null)
            .sends(Anthropic, "/max_tokens", json!(100))
            .sends(Anthropic, "/thinking", Value::Null);
        limit.answer.finish = "length".to_string();
        set.push(limit);
    }

    let mut refusal = Conversation::new("refusal", user("hello"));
    refusal.answer.text.clear();
    refusal.answer.refusal = "I cannot do that".to_string();
    refusal.answer.finish = "content_filter".to_string();
    set.push(refusal);

    let mut no_usage = Conversation::new("no usage", user("hello"));
    no_usage.answer.usage = None;
    set.push(no_usage);

    for (name, ending) in [
        ("error in the middle", Ending::Error),
        ("broken connection", Ending::Broken),
    ] {
        let mut conversation = Conversation::new(name, user("hello"));
        conversation.ending = ending;
        set.push(conversation);
    }
    set
}

#[tokio::test]
async fn every_route_serves_every_conversation() {
    for conversation in conversations() {
        for route in ROUTES {
            for stream in [false, true] {
                let what = format!("{} / {route:?} / stream {stream}", conversation.name);
                let (result, upstream) = run(&conversation, route, stream).await;
                if let Some((_, word)) = conversation
                    .refused_by
                    .iter()
                    .find(|(refusing, _)| *refusing == route)
                {
                    let error = result.expect_err(&what);
                    assert_eq!(error.status, 400, "{what}");
                    assert!(error.message.contains(word), "{what}: {}", error.message);
                    assert_eq!(upstream, None, "{what}");
                    continue;
                }
                let upstream = upstream.expect("the request should reach the upstream");
                for (_, pointer, value) in conversation
                    .upstream
                    .iter()
                    .filter(|(expected, ..)| *expected == route)
                {
                    let sent = upstream.pointer(pointer).unwrap_or(&Value::Null);
                    assert_eq!(sent, value, "{what}: {pointer} of {upstream}");
                }
                if conversation.ending == Ending::Complete {
                    assert_eq!(result.expect(&what), conversation.answer, "{what}");
                } else {
                    assert_eq!(result.expect_err(&what).status, 502, "{what}");
                }
            }
        }
    }
}

#[tokio::test]
async fn converted_streams_survive_a_cut_at_every_byte() {
    for route in [ProviderKind::Anthropic, ProviderKind::OpenaiCodex] {
        for conversation in conversations() {
            if !matches!(conversation.name, "parallel tools" | "refusal") {
                continue;
            }
            let events = render_stream(route, &conversation.answer, Ending::Complete);
            let bytes = events.as_bytes();
            // From here on the last event is complete, though not its blank line.
            let complete = events.trim_end().len();
            for cut in 0..=bytes.len() {
                let parts = vec![bytes[..cut].to_vec(), bytes[cut..].to_vec()];
                let (client, error) = convert(route, parts.clone()).await;
                assert!(error.is_none(), "{route:?} split at {cut}: {error:?}");
                let answer = read_stream(&client).expect("split stream should be complete");
                assert_eq!(answer, conversation.answer, "{route:?} split at {cut}");
                assert_eq!(
                    collect(route, parts).await.expect("answer should collect"),
                    conversation.answer,
                    "{route:?} collected, split at {cut}"
                );

                let start = vec![bytes[..cut].to_vec()];
                let (client, error) = convert(route, start.clone()).await;
                assert_eq!(error.is_none(), cut >= complete, "{route:?} ends at {cut}");
                assert_eq!(read_stream(&client).is_ok(), cut >= complete);
                assert_eq!(collect(route, start).await.is_ok(), cut >= complete);
            }
        }
    }
}

#[test]
fn anthropic_output_limit_does_not_shrink_in_a_tool_loop() {
    let first = json!({
        "reasoning_effort": "high",
        "tools": [weather_tool()],
        "messages": [{"role": "user", "content": "weather?"}],
    });
    let mut second = first.clone();
    second["messages"] = json!([
        {"role": "user", "content": "weather?"},
        {"role": "assistant", "content": null, "tool_calls": [openai_call(&call("call_1", "{}"))]},
        {"role": "tool", "tool_call_id": "call_1", "content": "rain"},
    ]);
    for (known, expected) in [(Some(64_000), 64_000), (None, 12_288), (Some(0), 12_288)] {
        let mut model = model();
        model.metadata.max_output_tokens = known;
        for (request, thinks) in [(&first, true), (&second, false)] {
            let body = anthropic::request_body(&model, &chat_request(request, false), false)
                .expect("request should translate");
            assert_eq!(body["max_tokens"], expected, "{body}");
            assert_eq!(body["thinking"]["budget_tokens"] == 8_192, thinks, "{body}");
        }
    }
}

#[tokio::test]
async fn omitted_fields_do_not_make_a_request_unsupported() {
    let mut request = user("hello");
    request["stop"] = json!("END");
    let request = chat_request(&request, false);
    let model = model();
    let mut provider = provider(ProviderKind::OpenaiCodex, String::new());
    assert!(matches!(
        openai_codex::request_body(&provider, &model, &request),
        Err(ProviderError::UnsupportedRequest { .. })
    ));
    provider.controls.omit_request_fields = vec!["stop".to_string()];
    openai_codex::request_body(&provider, &model, &request).expect("request should translate");
}

#[tokio::test]
async fn best_effort_requests_give_up_unsupported_options() {
    let conversation = Conversation::new("json object", {
        let mut request = user("hello");
        request["response_format"] = json!({"type": "json_object"});
        request
    });
    let (url, _) = spawn_upstream(ProviderKind::Anthropic, &conversation).await;
    let response = ProviderClient::new()
        .chat_completions_best_effort(
            &registry(ProviderKind::Anthropic, url),
            &model(),
            &chat_request(&conversation.request, false),
        )
        .await
        .expect("request should be served without the format");
    assert_eq!(read_completion(&response.body), conversation.answer);
}

#[tokio::test]
async fn anthropic_time_limit_ends_with_the_first_answer() {
    async fn slow(State(events): State<String>) -> Response {
        let half = events.len() / 2;
        let parts = [
            events.as_bytes()[..half].to_vec(),
            events.as_bytes()[half..].to_vec(),
        ];
        let body = stream::iter(parts).then(|part| async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            Ok::<_, std::io::Error>(part)
        });
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            Body::from_stream(body),
        )
            .into_response()
    }
    let conversation = Conversation::new("text", user("hello"));
    let events = render_stream(
        ProviderKind::Anthropic,
        &conversation.answer,
        Ending::Complete,
    );
    let url = serve(Router::new().fallback(slow).with_state(events)).await;
    let mut provider = provider(ProviderKind::Anthropic, url);
    provider.timeout_ms = Some(200);
    let mut config = BrouterConfig::default();
    config.providers.insert("fake".to_string(), provider);
    let response = ProviderClient::new()
        .chat_completions_response(
            &ProviderRegistry::from_config(&config),
            &model(),
            &chat_request(&conversation.request, true),
        )
        .await
        .expect("stream should start");
    let (client, error) = drain(response.stream).await;
    assert!(error.is_none(), "{error:?}");
    assert_eq!(read_stream(&client).expect("answer"), conversation.answer);
}

#[tokio::test]
async fn upstream_errors_reach_the_client_in_openai_format() {
    async fn overloaded() -> Response {
        let body = json!({
            "type": "error",
            "error": {"type": "overloaded_error", "message": "Overloaded"},
        });
        (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            body.to_string(),
        )
            .into_response()
    }
    let url = serve(Router::new().fallback(overloaded)).await;
    let registry = registry(ProviderKind::Anthropic, url);
    let client = ProviderClient::new();
    let expected = json!({"error": {
        "type": "overloaded_error", "message": "Overloaded", "code": 503,
    }});
    let response = client
        .chat_completions(&registry, &model(), &chat_request(&user("hello"), false))
        .await
        .expect("status should be passed on");
    assert_eq!((response.status, response.body), (503, expected.clone()));
    let response = client
        .chat_completions_response(&registry, &model(), &chat_request(&user("hello"), true))
        .await
        .expect("status should be passed on");
    assert_eq!(response.status, 503);
    let (body, _) = drain(response.stream).await;
    assert_eq!(
        serde_json::from_str::<Value>(&body).expect("JSON"),
        expected
    );
}

// --- Client side -----------------------------------------------------------

#[derive(Debug)]
struct Failure {
    status: u64,
    message: String,
}

impl From<ProviderError> for Failure {
    fn from(error: ProviderError) -> Self {
        Self {
            status: error.status().into(),
            message: error.to_string(),
        }
    }
}

async fn run(
    conversation: &Conversation,
    route: ProviderKind,
    stream: bool,
) -> (Result<Answer, Failure>, Option<Value>) {
    let (url, received) = spawn_upstream(route, conversation).await;
    let request = chat_request(&conversation.request, stream);
    let result = if stream {
        match send_streamed(route, &url, &request).await {
            Ok(upstream) => {
                let (client, error) = drain(upstream).await;
                let answer = read_stream(&client);
                if route != ProviderKind::OpenAiCompatible {
                    assert_eq!(answer.is_ok(), error.is_none(), "{client} {error:?}");
                }
                // A passed-through stream reports a broken connection as such.
                error.map_or(answer, |error| Err(error.into()))
            }
            Err(error) => Err(error.into()),
        }
    } else {
        send(route, &url, &request)
            .await
            .map(|body| read_completion(&body))
            .map_err(Failure::from)
    };
    let received = received.lock().expect("lock").clone();
    (result, received)
}

async fn send(
    route: ProviderKind,
    url: &str,
    request: &ChatCompletionRequest,
) -> Result<Value, ProviderError> {
    let response = if route == ProviderKind::OpenaiCodex {
        let provider = provider(route, String::new());
        openai_codex::answer(codex_builder(&provider, url, request)?, &provider, &model()).await?
    } else {
        ProviderClient::new()
            .chat_completions(&registry(route, url.to_string()), &model(), request)
            .await?
    };
    if response.status == 200 {
        return Ok(response.body);
    }
    // A backend that fails before a buffered answer ends reports a status.
    Err(ProviderError::Upstream {
        status: response.status,
        error_type: String::new(),
        message: response.body["error"]["message"].to_string(),
    })
}

async fn send_streamed(
    route: ProviderKind,
    url: &str,
    request: &ChatCompletionRequest,
) -> Result<ByteStream, ProviderError> {
    let response = if route == ProviderKind::OpenaiCodex {
        let provider = provider(route, String::new());
        let builder = codex_builder(&provider, url, request)?;
        openai_codex::streamed_answer(builder, &provider, &model()).await?
    } else {
        ProviderClient::new()
            .chat_completions_response(&registry(route, url.to_string()), &model(), request)
            .await?
    };
    assert_eq!(response.status, 200);
    Ok(response.stream)
}

/// The Codex route with its fixed address and its credentials replaced.
fn codex_builder(
    provider: &ProviderConfig,
    url: &str,
    request: &ChatCompletionRequest,
) -> Result<reqwest::RequestBuilder, ProviderError> {
    let body = openai_codex::request_body(provider, &model(), request)?;
    let auth = openai_codex::CodexAuth {
        access_token: "token".to_string(),
        refresh_token: None,
        expires_at: None,
        account_id: None,
        profile: String::new(),
        vault: std::path::PathBuf::new(),
    };
    Ok(openai_codex::codex_request(
        &reqwest::Client::new(),
        url,
        &body,
        request,
        &auth,
    ))
}

async fn drain(mut stream: ByteStream) -> (String, Option<ProviderError>) {
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(chunk) => bytes.extend_from_slice(&chunk),
            Err(error) => return (String::from_utf8(bytes).expect("UTF-8"), Some(error)),
        }
    }
    (String::from_utf8(bytes).expect("UTF-8"), None)
}

fn in_memory(parts: Vec<Vec<u8>>) -> ByteStream {
    stream::iter(parts.into_iter().map(|part| Ok(Bytes::from(part)))).boxed()
}

async fn convert(route: ProviderKind, parts: Vec<Vec<u8>>) -> (String, Option<ProviderError>) {
    let model = "upstream-model".to_string();
    drain(match route {
        ProviderKind::Anthropic => {
            openai_stream(in_memory(parts), anthropic::Decoder::default(), model)
        }
        _ => openai_stream(in_memory(parts), openai_codex::Decoder::default(), model),
    })
    .await
}

async fn collect(route: ProviderKind, parts: Vec<Vec<u8>>) -> Result<Answer, ProviderError> {
    let model = "upstream-model";
    let body = match route {
        ProviderKind::Anthropic => {
            collect_answer(in_memory(parts), anthropic::Decoder::default(), model).await?
        }
        _ => collect_answer(in_memory(parts), openai_codex::Decoder::default(), model).await?,
    };
    Ok(read_completion(&body))
}

/// Reads a chat completion and checks its shape.
fn read_completion(body: &Value) -> Answer {
    assert_eq!(body["object"], "chat.completion");
    assert!(body["id"].is_string() && body["created"].is_u64());
    assert_eq!(body["model"], "upstream-model");
    let choice = &body["choices"][0];
    let message = &choice["message"];
    assert_eq!(message["role"], "assistant");
    assert!(message["content"].is_string() || message["content"].is_null());
    Answer {
        text: string(&message["content"]),
        refusal: string(&message["refusal"]),
        calls: message["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|call| {
                assert_eq!(call["type"], "function");
                (
                    string(&call["id"]),
                    string(&call["function"]["name"]),
                    string(&call["function"]["arguments"]),
                )
            })
            .collect(),
        finish: string(&choice["finish_reason"]),
        usage: read_usage(body),
    }
}

/// Reads an event stream as strictly as a client may.
fn read_stream(body: &str) -> Result<Answer, Failure> {
    let mut answer = Answer::default();
    let mut id = None;
    let mut done = false;
    for event in body.split_terminator("\n\n") {
        assert!(!done, "nothing may follow [DONE]");
        let data = event
            .strip_prefix("data: ")
            .expect("event should have data");
        if data == "[DONE]" {
            done = true;
            continue;
        }
        let chunk = serde_json::from_str::<Value>(data).expect("chunk should be JSON");
        if let Some(error) = chunk.get("error") {
            return Err(Failure {
                status: error["code"].as_u64().expect("error should have a code"),
                message: string(&error["message"]),
            });
        }
        assert_eq!(chunk["object"], "chat.completion.chunk");
        assert_eq!(chunk["model"], "upstream-model");
        assert!(chunk["created"].is_u64());
        assert_eq!(id.get_or_insert_with(|| chunk["id"].clone()), &chunk["id"]);
        if chunk["usage"].is_object() {
            answer.usage = read_usage(&chunk);
        }
        let Some(choice) = chunk["choices"].get(0) else {
            continue;
        };
        assert_eq!(answer.finish, "", "nothing may follow the finish reason");
        let delta = &choice["delta"];
        answer.text += &string(&delta["content"]);
        answer.refusal += &string(&delta["refusal"]);
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            let index = usize::try_from(call["index"].as_u64().expect("index")).expect("index");
            let function = &call["function"];
            if call["id"].is_string() {
                assert_eq!(index, answer.calls.len(), "calls should be dense");
                assert_eq!(call["type"], "function");
                let name = string(&function["name"]);
                answer
                    .calls
                    .push((string(&call["id"]), name, String::new()));
            } else {
                assert!(function["name"].is_null(), "a name may come only once");
            }
            answer.calls[index].2 += &string(&function["arguments"]);
        }
        answer.finish = string(&choice["finish_reason"]);
    }
    if done && !answer.finish.is_empty() {
        Ok(answer)
    } else {
        Err(Failure {
            status: 502,
            message: "incomplete".to_string(),
        })
    }
}

fn read_usage(body: &Value) -> Option<(u64, u64, u64)> {
    let usage = body.get("usage").filter(|usage| usage.is_object())?;
    let count = |value: &Value| value.as_u64().expect("usage should be a number");
    let (prompt, completion) = (
        count(&usage["prompt_tokens"]),
        count(&usage["completion_tokens"]),
    );
    assert_eq!(count(&usage["total_tokens"]), prompt + completion);
    let cached = count(&usage["prompt_tokens_details"]["cached_tokens"]);
    Some((prompt, cached, completion))
}

fn string(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

fn chat_request(request: &Value, stream: bool) -> ChatCompletionRequest {
    let mut request = request.clone();
    request["model"] = json!("brouter/auto");
    request["stream"] = json!(stream);
    serde_json::from_value(request).expect("request should be valid")
}

pub fn model() -> RouteableModel {
    RouteableModel {
        id: ModelId::new("model"),
        provider: ProviderId::new("fake"),
        upstream_model: "upstream-model".to_string(),
        context_window: 200_000,
        input_cost_per_million: 0.0,
        output_cost_per_million: 0.0,
        quality: 90,
        capabilities: vec![ModelCapability::Chat],
        attributes: BTreeMap::new(),
        display_badges: Vec::new(),
        max_estimated_cost: None,
        metadata: brouter_catalog_models::ResolvedModelMetadata {
            max_output_tokens: Some(64_000),
            ..brouter_catalog_models::ResolvedModelMetadata::default()
        },
    }
}

fn provider(kind: ProviderKind, base_url: String) -> ProviderConfig {
    let mut provider = serde_json::from_value::<ProviderConfig>(json!({})).expect("defaults");
    provider.kind = Some(kind);
    provider.base_url = Some(base_url);
    provider
}

fn registry(kind: ProviderKind, base_url: String) -> ProviderRegistry {
    let mut config = BrouterConfig::default();
    config
        .providers
        .insert("fake".to_string(), provider(kind, base_url));
    ProviderRegistry::from_config(&config)
}

// --- Fake backends ---------------------------------------------------------

#[derive(Clone)]
struct Upstream {
    route: ProviderKind,
    answer: Answer,
    ending: Ending,
    received: Arc<Mutex<Option<Value>>>,
}

async fn spawn_upstream(
    route: ProviderKind,
    conversation: &Conversation,
) -> (String, Arc<Mutex<Option<Value>>>) {
    let received = Arc::new(Mutex::new(None));
    let upstream = Upstream {
        route,
        answer: conversation.answer.clone(),
        ending: conversation.ending,
        received: Arc::clone(&received),
    };
    let app = Router::new().fallback(respond).with_state(upstream);
    (serve(app).await, received)
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener should bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{address}")
}

async fn respond(State(upstream): State<Upstream>, body: String) -> Response {
    let request = serde_json::from_str::<Value>(&body).expect("request should be JSON");
    let stream = request["stream"] == true;
    *upstream.received.lock().expect("lock") = Some(request);
    let (kind, text) = if stream {
        let text = render_stream(upstream.route, &upstream.answer, upstream.ending);
        ("text/event-stream", text)
    } else {
        let mut text = render_body(upstream.route, &upstream.answer).to_string();
        if upstream.ending != Ending::Complete {
            text.truncate(40);
        }
        ("application/json", text)
    };
    // Without streaming, a failure in the middle is always a broken body.
    let is_broken =
        upstream.ending == Ending::Broken || (upstream.ending == Ending::Error && !stream);
    let mut parts = vec![Ok(Bytes::from(text))];
    if is_broken {
        parts.push(Err(std::io::Error::other("broken")));
    }
    let body = stream::iter(parts).then(|part| async move {
        // Lets the server send what came before the break.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        part
    });
    ([(header::CONTENT_TYPE, kind)], Body::from_stream(body)).into_response()
}

fn render_body(route: ProviderKind, answer: &Answer) -> Value {
    if route == ProviderKind::Anthropic {
        let mut content = vec![json!({"type": "thinking", "thinking": "hm", "signature": "s"})];
        if !answer.text.is_empty() {
            // Two blocks, as the API may split a text.
            let (start, rest) = halves(&answer.text);
            content.push(json!({"type": "text", "text": start}));
            content.push(json!({"type": "text", "text": rest}));
        }
        for (id, name, arguments) in &answer.calls {
            let input = serde_json::from_str::<Value>(arguments).expect("arguments");
            content.push(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
        }
        let mut body = json!({
            "id": "msg_1", "type": "message", "role": "assistant", "content": content,
            "stop_reason": anthropic_stop_reason(answer),
            "stop_details": anthropic_stop_details(answer),
        });
        if let Some(usage) = anthropic_usage(answer) {
            body["usage"] = usage;
        }
        return body;
    }
    let mut body = json!({
        "id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": "upstream-model",
        "choices": [{"index": 0, "finish_reason": answer.finish, "message": {
            "role": "assistant", "content": answer.text, "refusal": answer.refusal,
            "tool_calls": answer.calls.iter().map(openai_call).collect::<Vec<_>>(),
        }}],
    });
    if let Some(usage) = openai_usage(answer) {
        body["usage"] = usage;
    }
    body
}

fn render_stream(route: ProviderKind, answer: &Answer, ending: Ending) -> String {
    let events = match route {
        ProviderKind::OpenAiCompatible => compatible_events(answer),
        ProviderKind::Anthropic => anthropic_events(answer),
        ProviderKind::OpenaiCodex => codex_events(answer),
    };
    let mut output = String::new();
    // Enough events to be within the text.
    let count = if ending == Ending::Complete {
        events.len()
    } else {
        4
    };
    for event in &events[..count] {
        push(&mut output, event);
    }
    match (route, ending) {
        (ProviderKind::OpenAiCompatible, Ending::Complete) => output += "data: [DONE]\n\n",
        (_, Ending::Complete | Ending::Broken) => {}
        (ProviderKind::Anthropic, Ending::Error) => push(
            &mut output,
            &json!({"type": "error", "error": {"type": "api_error", "message": "failed"}}),
        ),
        (ProviderKind::OpenaiCodex, Ending::Error) => push(
            &mut output,
            &json!({"type": "response.failed", "response": {
                "status": "failed", "error": {"code": "server_error", "message": "failed"},
            }}),
        ),
        (ProviderKind::OpenAiCompatible, Ending::Error) => push(
            &mut output,
            &json!({"error": {"message": "failed", "type": "server_error", "code": 502}}),
        ),
    }
    output
}

fn push(output: &mut String, event: &Value) {
    if let Some(kind) = event["type"].as_str() {
        writeln!(output, "event: {kind}").expect("string");
    }
    write!(output, "data: {event}\n\n").expect("string");
}

fn halves(text: &str) -> (String, String) {
    let half = text.chars().count() / 2;
    (
        text.chars().take(half).collect(),
        text.chars().skip(half).collect(),
    )
}

fn openai_usage(answer: &Answer) -> Option<Value> {
    answer.usage.map(|(prompt, cached, completion)| {
        json!({
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "total_tokens": prompt + completion,
            "prompt_tokens_details": {"cached_tokens": cached},
        })
    })
}

fn compatible_events(answer: &Answer) -> Vec<Value> {
    let chunk = |delta: &Value, finish: &Value| {
        json!({
            "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
            "model": "upstream-model",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        })
    };
    let mut events = vec![chunk(&json!({"role": "assistant"}), &Value::Null)];
    let (start, rest) = halves(&answer.text);
    events.push(chunk(&json!({"content": start}), &Value::Null));
    events.push(chunk(&json!({"content": rest}), &Value::Null));
    events.push(chunk(&json!({"refusal": answer.refusal}), &Value::Null));
    for (index, call) in answer.calls.iter().enumerate() {
        let mut call = openai_call(call);
        call["index"] = json!(index);
        events.push(chunk(&json!({"tool_calls": [call]}), &Value::Null));
    }
    events.push(chunk(&json!({}), &json!(answer.finish)));
    if let Some(usage) = openai_usage(answer) {
        let mut last = chunk(&json!({}), &Value::Null);
        last["choices"] = json!([]);
        last["usage"] = usage;
        events.push(last);
    }
    events
}

fn anthropic_stop_reason(answer: &Answer) -> &'static str {
    match answer.finish.as_str() {
        "length" => "max_tokens",
        "tool_calls" => "tool_use",
        "content_filter" => "refusal",
        _ => "end_turn",
    }
}

fn anthropic_stop_details(answer: &Answer) -> Value {
    if answer.refusal.is_empty() {
        Value::Null
    } else {
        json!({"type": "refusal", "explanation": answer.refusal})
    }
}

fn anthropic_usage(answer: &Answer) -> Option<Value> {
    answer.usage.map(|(prompt, cached, completion)| {
        json!({
            "input_tokens": prompt - cached - 1,
            "cache_creation_input_tokens": 1,
            "cache_read_input_tokens": cached,
            "output_tokens": completion,
        })
    })
}

fn anthropic_events(answer: &Answer) -> Vec<Value> {
    let mut start = json!({"id": "msg_1", "type": "message", "role": "assistant", "content": []});
    let mut end = json!({
        "type": "message_delta",
        "delta": {
            "stop_reason": anthropic_stop_reason(answer),
            "stop_details": anthropic_stop_details(answer),
        },
    });
    if let Some(mut usage) = anthropic_usage(answer) {
        end["usage"] = json!({"output_tokens": usage["output_tokens"]});
        usage["output_tokens"] = json!(1);
        start["usage"] = usage;
    }
    let mut events = vec![
        json!({"type": "message_start", "message": start}),
        json!({"type": "ping"}),
    ];
    let mut index = 0;
    let mut block = |start: Value, deltas: Vec<Value>| {
        events.push(json!({"type": "content_block_start", "index": index, "content_block": start}));
        for delta in deltas {
            events.push(json!({"type": "content_block_delta", "index": index, "delta": delta}));
        }
        events.push(json!({"type": "content_block_stop", "index": index}));
        index += 1;
    };
    if !answer.text.is_empty() {
        let (start, rest) = halves(&answer.text);
        block(
            json!({"type": "text", "text": ""}),
            vec![
                json!({"type": "text_delta", "text": start}),
                json!({"type": "text_delta", "text": rest}),
            ],
        );
    }
    for (id, name, arguments) in &answer.calls {
        let (start, rest) = halves(arguments);
        // A call without arguments sends no input, or only an empty one.
        let deltas = if arguments == "{}" {
            vec![json!({"type": "input_json_delta", "partial_json": ""})]
        } else {
            vec![
                json!({"type": "input_json_delta", "partial_json": start}),
                json!({"type": "input_json_delta", "partial_json": rest}),
            ]
        };
        block(
            json!({"type": "tool_use", "id": id, "name": name, "input": {}}),
            deltas,
        );
    }
    events.push(end);
    events.push(json!({"type": "message_stop"}));
    events
}

fn codex_events(answer: &Answer) -> Vec<Value> {
    let mut events = vec![
        json!({"type": "response.created", "response": {"id": "resp_1"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "reasoning"}}),
    ];
    if !answer.text.is_empty() {
        let (start, rest) = halves(&answer.text);
        for delta in [&start, &rest] {
            events.push(json!({
                "type": "response.output_text.delta", "output_index": 1, "delta": delta,
            }));
        }
        events.push(json!({
            "type": "response.output_item.done", "output_index": 1,
            "item": {"type": "message", "content": [{"type": "output_text", "text": answer.text}]},
        }));
    }
    if !answer.refusal.is_empty() {
        // This backend sends the refusal only with the finished item.
        events.push(json!({
            "type": "response.output_item.done", "output_index": 1,
            "item": {"type": "message", "content": [{"type": "refusal", "refusal": answer.refusal}]},
        }));
    }
    for (offset, (id, name, arguments)) in answer.calls.iter().enumerate() {
        let index = offset + 2;
        let mut item = json!({
            "type": "function_call", "call_id": id, "name": name, "arguments": "",
        });
        events.push(json!({
            "type": "response.output_item.added", "output_index": index, "item": item,
        }));
        // Only the first call streams its arguments.
        if offset == 0 {
            let (start, rest) = halves(arguments);
            for delta in [&start, &rest] {
                events.push(json!({
                    "type": "response.function_call_arguments.delta",
                    "output_index": index, "delta": delta,
                }));
            }
            events.push(json!({
                "type": "response.function_call_arguments.done",
                "output_index": index, "arguments": arguments,
            }));
        }
        item["arguments"] = json!(arguments);
        events.push(json!({
            "type": "response.output_item.done", "output_index": index, "item": item,
        }));
    }
    let (kind, status, reason) = match answer.finish.as_str() {
        "length" => (
            "response.incomplete",
            "incomplete",
            json!("max_output_tokens"),
        ),
        "content_filter" => ("response.incomplete", "incomplete", json!("content_filter")),
        _ => ("response.completed", "completed", Value::Null),
    };
    let mut response = json!({
        "id": "resp_1", "status": status, "incomplete_details": {"reason": reason},
    });
    if let Some((prompt, cached, completion)) = answer.usage {
        response["usage"] = json!({
            "input_tokens": prompt,
            "input_tokens_details": {"cached_tokens": cached},
            "output_tokens": completion,
        });
    }
    events.push(json!({"type": kind, "response": response}));
    events
}
