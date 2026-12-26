//! What a page proposes becomes a message only when the reader sends it: from the host page's
//! request, through a real daemon with the page plugin, into the composer and the session.
use std::io::{Read as _, Write as _};
use std::time::Duration;

use bcode_client::BcodeClient;
use bcode_page_models::{PageBridgeMessage, PagePolicy, ScriptPolicy, TakePageMessagesResponse};
use bcode_session_models::{SessionEventKind, SessionId};
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::event::Event;
use bmux_tui_runtime::{Program, RuntimeEvent};

use super::tests::root_test_model_with_history;
use super::{BcodeRuntimeMessage, BcodeRuntimeModel};
use crate::effects::TuiEffect;
use crate::page_bridge::Polled;
use crate::page_proposals::QUIET;

const WAIT: Duration = Duration::from_secs(30);
const PROVIDER: &str = "bcode.fake-provider";
const MODEL: &str = "fake-echo";

fn message(model: &mut BcodeRuntimeModel, message: BcodeRuntimeMessage) {
    model
        .update(RuntimeEvent::Message(message))
        .expect("update");
}

fn key(model: &mut BcodeRuntimeModel, key: KeyCode) {
    model
        .update(RuntimeEvent::Terminal(Event::Key(KeyStroke::simple(key))))
        .expect("key");
}

/// Leave the keyboard alone until a waiting proposal may come.
async fn quiet(model: &mut BcodeRuntimeModel) {
    tokio::time::sleep(QUIET + Duration::from_millis(50)).await;
    message(model, BcodeRuntimeMessage::PageProposalDue);
}

fn submissions(model: &mut BcodeRuntimeModel) -> Vec<TuiEffect> {
    let (effects, _) = model.chat.pending_effects.drain_runtime();
    effects
        .into_iter()
        .map(|entry| entry.effect)
        .filter(|effect| matches!(effect, TuiEffect::SubmitMessage { .. }))
        .collect()
}

/// `text` as a page of the shown session proposes it.
fn proposed(model: &mut BcodeRuntimeModel, text: &str) {
    model.page_bridge.follow(model.chat.attached_session_id());
    model.page_bridge.check();
    let poll = model.page_bridge.start().expect("a poll");
    let response = TakePageMessagesResponse {
        messages: vec![PageBridgeMessage {
            page_id: "ask".to_owned(),
            title: Some("Ask".to_owned()),
            method: "send".to_owned(),
            payload: serde_json::to_string(text).expect("json"),
        }],
        serving: false,
    };
    message(
        model,
        BcodeRuntimeMessage::PageBridgeMessages(Box::new(Polled::for_test(poll, Some(response)))),
    );
}

#[tokio::test]
async fn a_page_message_waits_in_the_composer_and_never_touches_a_draft() {
    let mut model = root_test_model_with_history(SessionId::new(), &[]);
    key(&mut model, KeyCode::Char('m'));
    key(&mut model, KeyCode::Char('e'));
    proposed(&mut model, "do it");
    quiet(&mut model).await;
    assert_eq!(model.chat.app.composer().text(), "me");
    assert!(model.chat.app.status().contains("Page Ask wrote a message"));

    // Sending the draft, and a key after it, does not send the page's message.
    key(&mut model, KeyCode::Enter);
    key(&mut model, KeyCode::Enter);
    let [TuiEffect::SubmitMessage { request }] = &submissions(&mut model)[..] else {
        panic!("one submission");
    };
    assert_eq!(request.message, "me");
    assert_eq!(model.chat.app.composer().text(), "");

    quiet(&mut model).await;
    assert_eq!(model.chat.app.composer().text(), "[page ask sent]\ndo it");
    assert!(submissions(&mut model).is_empty(), "nothing submits it");

    // Clearing it discards it.
    model.chat.app.replace_composer_with("");
    quiet(&mut model).await;
    assert_eq!(model.chat.app.composer().text(), "");
    assert!(submissions(&mut model).is_empty());
}

/// One HTTP exchange with a served page; the whole answer.
fn http(method: &str, url: &str, headers: &str, body: &str) -> String {
    let (authority, path) = url
        .strip_prefix("http://")
        .and_then(|rest| rest.split_once('/'))
        .expect("a URL");
    let mut stream = std::net::TcpStream::connect(authority).expect("the page is served");
    write!(
        stream,
        "{method} /{path} HTTP/1.1\r\nHost: {authority}\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    )
    .expect("request");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("answer");
    answer
}

struct Daemon {
    client: BcodeClient,
    shutdown: bcode_agent_runtime::CancellationToken,
    server: tokio::task::JoinHandle<()>,
}

/// A daemon with the page plugin that keeps everything in `root`.
async fn start_daemon(root: &std::path::Path) -> Daemon {
    let run = root.join("run");
    std::fs::create_dir(&run).expect("socket directory");
    std::fs::set_permissions(
        &run,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700),
    )
    .expect("private socket directory");
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(run.join("bcode.sock"));
    let locations = bcode_config::resolve_state_location_set_with_environment(
        &bcode_config::StateConfig::default(),
        &bcode_config::StateLocationSelection {
            root: Some(root.join("state")),
            profile: None,
        },
        &bcode_config::ConfigEnvironmentSnapshot::new(
            std::collections::BTreeMap::new(),
            root.to_path_buf(),
        ),
    )
    .expect("locations");
    let mut config = bcode_config::BcodeConfig::default();
    config.skills.enabled = false;
    config.model.provider_plugin_id = Some(PROVIDER.to_owned());
    config.model.model_id = Some(MODEL.to_owned());
    // The fake provider rejects prompt-cache hints.
    config.model.prompt_cache.mode =
        serde_json::from_value(serde_json::json!("off")).expect("prompt cache mode");
    let ids = vec![
        bcode_page_models::PAGE_PLUGIN_ID.to_owned(),
        PROVIDER.to_owned(),
    ];
    let selection = bcode_config::plugin_selection_with_default_plugin_ids(&config, ids.clone());
    let plugins = bcode_server::load_embedded_plugins(
        &selection,
        &[
            bcode_plugin::StaticBundledPlugin::from_definition(
                include_str!("../../../plugins/page-plugin/bcode-plugin.toml"),
                bcode_page_plugin::plugin_definition,
            ),
            bcode_plugin::StaticBundledPlugin::from_definition(
                include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
                bcode_fake_provider_plugin::plugin_definition,
            ),
        ],
    )
    .expect("plugins");
    let context = bcode_ipc::ClientRuntimeContext {
        working_directory: Some(root.to_path_buf()),
        effective_config_toml: Some(Box::new(
            bcode_config::encode_effective_config(&config).expect("config"),
        )),
        selected_provider_plugin_id: Some(PROVIDER.to_owned()),
        selected_model_id: Some(MODEL.to_owned()),
        ..bcode_ipc::ClientRuntimeContext::default()
    };
    let client = BcodeClient::for_state_location(endpoint.clone(), locations.primary())
        .with_runtime_context(Some(context));
    let shutdown = bcode_agent_runtime::CancellationToken::new();
    let server = tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            Box::pin(bcode_server::run_embedded_with_locations_and_shutdown(
                endpoint,
                config,
                plugins,
                bcode_model_catalog::ModelCatalogResolver::embedded(),
                ids,
                shutdown,
                Some(locations),
            ))
            .await
            .expect("daemon");
        }
    });
    tokio::time::timeout(WAIT, async {
        while client.ping().await.is_err() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the daemon answers");
    Daemon {
        client,
        shutdown,
        server,
    }
}

/// Everything `session` was sent, whether a turn took it or not.
async fn user_messages(client: &BcodeClient, session: SessionId) -> Vec<String> {
    client
        .session_history(session)
        .await
        .expect("history")
        .into_iter()
        .filter_map(|event| match event.kind {
            SessionEventKind::SubmissionAccepted { submission } => Some(submission.text),
            SessionEventKind::UserMessage { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

/// Serve a scripted page for `session` as `o` does; the URL of its host page.
async fn serve_page(client: &BcodeClient, session: SessionId) -> String {
    use bcode_page_models::contract;
    let mut page = bcode_page::fence_page_ref(
        &bcode_page::fence::page_fences("```page id=ask title=Ask\n<p>x</p>\n```\n")[0],
        &PagePolicy::default(),
    );
    page.policy.js = ScriptPolicy::On;
    let payload = bcode_plugin_sdk::endpoint_request_payload::<contract::client::ServeEndpoint>(
        &contract::client::ServeRequest {
            request: contract::ServePageRequest {
                page: serde_json::to_value(&page).expect("page"),
                session_id: Some(session.to_string()),
            },
        },
    )
    .expect("payload");
    let response = client
        .invoke_plugin_service(
            bcode_page_models::PAGE_PLUGIN_ID.to_owned(),
            contract::INTERFACE_ID_STR.to_owned(),
            contract::OP_SERVE.as_str().to_owned(),
            payload,
        )
        .await
        .expect("served");
    assert!(response.error.is_none(), "{:?}", response.error);
    bcode_plugin_sdk::decode_endpoint_response_payload::<contract::client::ServeEndpoint>(
        &response.payload,
    )
    .expect("response")
    .url
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_click_in_a_served_page_reaches_the_session_only_through_the_reader() {
    let private = <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700);
    let root = tempfile::Builder::new()
        .permissions(private)
        .tempdir()
        .expect("directory");
    let daemon = start_daemon(root.path()).await;
    let client = &daemon.client;
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let session = client
            .create_session_in_working_directory(None, root.path().to_path_buf())
            .await
            .expect("session");
        sessions.push(session.id);
    }
    let (session, other) = (sessions[0], sessions[1]);
    let url = serve_page(client, session).await;
    let origin = url.split("/t/").next().expect("origin");

    // What the host page posts when the reader clicks a button that calls `bcode.send`.
    let post = http(
        "POST",
        &format!("{url}bridge"),
        &format!("Origin: {origin}\r\nContent-Type: application/json\r\n"),
        r#"{"method":"send","payload":"ship it"}"#,
    );
    assert!(post.starts_with("HTTP/1.1 200"), "{post}");

    // A terminal that shows another session gets nothing.
    let mut elsewhere = root_test_model_with_history(other, &[]);
    elsewhere.page_bridge.follow(Some(other));
    let polled = elsewhere
        .page_bridge
        .start()
        .expect("a poll")
        .run(client.clone())
        .await;
    message(
        &mut elsewhere,
        BcodeRuntimeMessage::PageBridgeMessages(Box::new(polled)),
    );
    quiet(&mut elsewhere).await;
    assert_eq!(elsewhere.chat.app.composer().text(), "");
    drop(elsewhere);

    // The terminal that shows the page's session collects it, also when the reader has moved on
    // to another session: it is offered once they are back, and never sent.
    let mut model = root_test_model_with_history(session, &[]);
    model.page_bridge.follow(Some(session));
    let polled = model
        .page_bridge
        .start()
        .expect("a poll")
        .run(client.clone())
        .await;
    model.chat.mark_attached(other);
    message(
        &mut model,
        BcodeRuntimeMessage::PageBridgeMessages(Box::new(polled)),
    );
    quiet(&mut model).await;
    assert_eq!(model.chat.app.composer().text(), "");
    model.chat.mark_attached(session);
    message(&mut model, BcodeRuntimeMessage::PageProposalDue);
    quiet(&mut model).await;
    assert_eq!(model.chat.app.composer().text(), "[page ask sent]\nship it");
    assert!(submissions(&mut model).is_empty());
    for session in [session, other] {
        assert_eq!(user_messages(client, session).await, Vec::<String>::new());
    }

    // The reader sends it.
    key(&mut model, KeyCode::Enter);
    let submitted = submissions(&mut model);
    drop(model);
    assert_eq!(submitted.len(), 1);
    let sent = submitted
        .into_iter()
        .next()
        .expect("one submission")
        .run_for_test(client.clone())
        .await;
    let crate::effects::TuiEffectResult::SubmitMessage { result, .. } = sent else {
        panic!("the submission answers");
    };
    result.expect("the daemon takes the message");
    tokio::time::timeout(WAIT, async {
        while user_messages(client, session).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the session has the message");
    assert_eq!(
        user_messages(client, session).await,
        ["[page ask sent]\nship it"]
    );
    assert_eq!(user_messages(client, other).await, Vec::<String>::new());

    daemon.shutdown.cancel();
    let _ = tokio::time::timeout(WAIT, daemon.server).await;
}
