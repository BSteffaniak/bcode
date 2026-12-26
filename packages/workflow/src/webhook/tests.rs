//! The webhook listener over a real loopback socket.

use std::fmt::Write as _;
use std::sync::Arc;

use bcode_workflow_models::{PluginStep, Step, StepKind, TriggerBinding, Workflow};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{WebhookConfig, WebhookError, WebhookListener};
use crate::storage::{MemoryStorage, RunQuery, Storage};
use crate::trigger::TriggerSource;
use crate::{Engine, EngineConfig};

const TOKEN: &str = "s3cret-token";

fn config() -> WebhookConfig {
    WebhookConfig {
        enabled: true,
        bind: "127.0.0.1:0".into(),
        token: Some(TOKEN.into()),
        ..WebhookConfig::default()
    }
}

async fn engine() -> (Engine, Arc<dyn Storage>) {
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let engine = Engine::builder(Arc::clone(&storage), EngineConfig::new("webhooks")).build();
    let mut workflow = Workflow::new("deploy", Vec::new());
    workflow.triggers.push(
        TriggerBinding::new("signal", json!({ "name": "push", "webhook": true }))
            .named("hook")
            .with_input("event.body"),
    );
    let diagnostics = engine
        .bind_triggers(&[TriggerSource::new(workflow)], &[])
        .await
        .expect("bind");
    assert_eq!(diagnostics, Vec::new());
    (engine, storage)
}

/// Send one HTTP/1.1 request and return the status code and JSON body.
async fn post(
    listener: &WebhookListener,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, Value) {
    let mut stream = tokio::net::TcpStream::connect(listener.local_addr())
        .await
        .expect("connect");
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        let _ = write!(request, "{name}: {value}\r\n");
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut response = String::new();
    stream.read_to_string(&mut response).await.expect("read");
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("status");
    let body = response
        .split_once("\r\n\r\n")
        .map_or_default(|(_, body)| body);
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

async fn run_count(storage: &dyn Storage) -> usize {
    storage
        .runs(&RunQuery::default())
        .await
        .expect("runs")
        .len()
}

#[tokio::test]
async fn white_space_around_the_configured_token_is_ignored() {
    let (engine, _) = engine().await;
    let listener = WebhookListener::start(
        engine.clone(),
        &WebhookConfig {
            token: Some(format!(" {TOKEN}\r\n")),
            ..config()
        },
    )
    .await
    .expect("start")
    .expect("enabled");
    for header in [
        ("Authorization", "Bearer s3cret-token"),
        ("X-Bcode-Webhook-Token", TOKEN),
    ] {
        let (status, body) = post(&listener, "/webhooks/push", &[header], "text").await;
        assert_eq!(status, 202, "{body}");
    }
    listener.stop().await;
    let blank = WebhookConfig {
        token: Some(" \n".into()),
        ..config()
    };
    assert!(matches!(
        WebhookListener::start(engine, &blank).await,
        Err(WebhookError::MissingToken)
    ));
}

#[tokio::test]
async fn a_delivery_that_cannot_start_now_asks_the_sender_to_come_back() {
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let engine = Engine::builder(Arc::clone(&storage), EngineConfig::new("webhooks")).build();
    let mut workflow = Workflow::new(
        "deploy",
        vec![Step::new(
            "build".into(),
            StepKind::Plugin(PluginStep {
                plugin: "gone".into(),
                op: "build".into(),
                version: 1,
                config: Value::Null,
            }),
        )],
    );
    workflow
        .triggers
        .push(TriggerBinding::new("signal", json!({ "webhook": true })).named("hook"));
    engine
        .bind_triggers(&[TriggerSource::new(workflow)], &[])
        .await
        .expect("bind");
    let listener = WebhookListener::start(engine, &config())
        .await
        .expect("start")
        .expect("enabled");
    let (status, body) = post(
        &listener,
        "/webhooks/hook",
        &[("X-Bcode-Webhook-Token", TOKEN), ("X-Delivery-Id", "1")],
        "text",
    )
    .await;
    assert_eq!((status, body["error"].as_str()), (503, Some("not_ready")));
    assert!(
        body["message"]
            .as_str()
            .unwrap_or("")
            .contains("gone.build")
    );
    assert_eq!(run_count(&*storage).await, 0);
    listener.stop().await;
}

#[tokio::test]
async fn the_listener_is_off_by_default_and_never_binds_beyond_loopback() {
    let (engine, _) = engine().await;
    assert!(
        WebhookListener::start(engine.clone(), &WebhookConfig::default())
            .await
            .expect("disabled")
            .is_none()
    );
    for bind in ["0.0.0.0:0", "192.0.2.1:8787", "[::]:0"] {
        let refused = WebhookListener::start(
            engine.clone(),
            &WebhookConfig {
                bind: bind.into(),
                ..config()
            },
        )
        .await;
        assert!(
            matches!(refused, Err(WebhookError::NotLoopback(_))),
            "{bind}: {refused:?}"
        );
    }
    let tokenless = WebhookListener::start(
        engine.clone(),
        &WebhookConfig {
            token: None,
            ..config()
        },
    )
    .await;
    assert!(matches!(tokenless, Err(WebhookError::MissingToken)));
    let config: WebhookConfig = serde_json::from_value(json!({})).expect("defaults");
    assert!(!config.enabled);
}

#[tokio::test]
async fn only_requests_with_the_token_are_admitted_once_per_delivery() {
    let (engine, storage) = engine().await;
    let listener = WebhookListener::start(engine, &config())
        .await
        .expect("start")
        .expect("enabled");
    let json_body = r#"{"ref":"refs/heads/main"}"#;

    for headers in [
        vec![("Content-Type", "application/json")],
        vec![
            ("Content-Type", "application/json"),
            ("Authorization", "Bearer wrong-token!"),
        ],
        vec![("X-Bcode-Webhook-Token", "s3cret-tokeN")],
    ] {
        let (status, body) = post(&listener, "/webhooks/push", &headers, json_body).await;
        assert_eq!(
            (status, body["error"].as_str()),
            (401, Some("unauthorized"))
        );
    }
    assert_eq!(run_count(&*storage).await, 0);

    let authorized = [
        ("Content-Type", "application/json"),
        ("Authorization", "Bearer s3cret-token"),
        ("X-GitHub-Delivery", "delivery-1"),
        ("X-GitHub-Event", "push"),
    ];
    let (status, body) = post(&listener, "/webhooks/push", &authorized, json_body).await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["deliveries"][0]["binding"], "deploy#hook");
    assert_eq!(body["deliveries"][0]["outcome"]["type"], "admitted");
    let (status, body) = post(&listener, "/webhooks/deploy%23hook", &authorized, json_body).await;
    assert_eq!(status, 202);
    assert_eq!(body["deliveries"][0]["outcome"]["type"], "existing");
    assert_eq!(run_count(&*storage).await, 1);

    let (status, _) = post(
        &listener,
        "/webhooks/push",
        &[("X-Bcode-Webhook-Token", TOKEN), ("X-Delivery-Id", "2")],
        "plain text",
    )
    .await;
    assert_eq!(status, 202);
    assert_eq!(run_count(&*storage).await, 2);

    let (status, _) = post(&listener, "/webhooks/nothing", &authorized, json_body).await;
    assert_eq!(status, 404);
    let (status, body) = post(
        &listener,
        "/webhooks/push",
        &[
            ("Content-Type", "application/json"),
            ("Authorization", "Bearer s3cret-token"),
        ],
        "{not json",
    )
    .await;
    assert_eq!(
        (status, body["error"].as_str()),
        (400, Some("invalid_json"))
    );
    listener.stop().await;
}

#[test]
fn debug_output_leaves_the_token_out() {
    let config = WebhookConfig {
        token: Some("marker-value".into()),
        ..config()
    };
    let printed = format!("{config:?}");
    assert!(!printed.contains("marker-value"), "{printed}");
    assert!(printed.contains("[REDACTED]"), "{printed}");
}
