#![cfg(all(unix, feature = "renderer-html-actix"))]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Several viewers of the HTML application, over HTTP and its event stream, with a real daemon
//! that runs the fake provider in a process of its own.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bcode_client::BcodeClient;
use bcode_hyperchad::HyperChadAppState;
use bcode_session_models::SessionId;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::time::Instant;

type TestResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const TOKEN: &str = "live-e2e-token";

/// Part of every composer, and of nothing else in a page.
const COMPOSER: &str = "composer-message";

/// Ends only what never happens: a busy machine needs a minute for the turns of a long session.
const PATIENCE: Duration = Duration::from_secs(300);

fn config() -> bcode_config::BcodeConfig {
    let mut config = bcode_config::BcodeConfig::default();
    config.model.provider_plugin_id = Some("bcode.fake-provider".into());
    config.model.model_id = Some("fake-echo".into());
    config.skills.enabled = false;
    config
        .agent
        .entry("build".into())
        .or_default()
        .permission
        .command
        .insert(
            "*".into(),
            serde_json::from_value(serde_json::json!("deny")).unwrap(),
        );
    // The fake provider refuses to cache.
    config.model.prompt_cache.mode =
        serde_json::from_value(serde_json::json!("off")).expect("prompt cache mode");
    // A prompt can name the tool that the fake model calls.
    config
        .model
        .settings
        .insert("fake_prompt_tool_directives".into(), "true".into());
    config
}

fn plugin_ids() -> Vec<String> {
    vec![
        "bcode.fake-provider".into(),
        "bcode.question".into(),
        "bcode.shell".into(),
        "bcode.default-agents".into(),
    ]
}

fn plugins(config: &bcode_config::BcodeConfig) -> TestResult<bcode_plugin::PluginRuntimeHost> {
    Ok(bcode_server::load_embedded_plugins(
        &bcode_config::plugin_selection_with_default_plugin_ids(config, plugin_ids()),
        &[
            bcode_plugin::StaticBundledPlugin::from_definition(
                include_str!("../../../plugins/default-agents-plugin/bcode-plugin.toml"),
                bcode_default_agents_plugin::plugin_definition,
            ),
            bcode_plugin::StaticBundledPlugin::from_definition(
                include_str!("../../../plugins/shell-plugin/bcode-plugin.toml"),
                bcode_shell_plugin::plugin_definition,
            ),
            bcode_plugin::StaticBundledPlugin::from_definition(
                include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
                bcode_fake_provider_plugin::plugin_definition,
            ),
            bcode_plugin::StaticBundledPlugin::from_definition(
                include_str!("../../../plugins/question-plugin/bcode-plugin.toml"),
                bcode_question_plugin::plugin_definition,
            ),
        ],
    )?)
}

fn locations(root: &Path) -> TestResult<bcode_config::StateLocationSet> {
    Ok(bcode_config::resolve_state_location_set_with_environment(
        &bcode_config::StateConfig::default(),
        &bcode_config::StateLocationSelection {
            root: Some(root.join("state")),
            profile: None,
        },
        &bcode_config::ConfigEnvironmentSnapshot::new(BTreeMap::new(), root.to_path_buf()),
    )?)
}

fn endpoint(root: &Path) -> bcode_ipc::IpcEndpoint {
    bcode_ipc::IpcEndpoint::unix_socket(root.join("ipc/test.sock"))
}

#[tokio::test]
#[ignore = "daemon process of the other tests"]
async fn daemon_child() -> TestResult<()> {
    let root = PathBuf::from(std::env::var_os("BCODE_LIVE_E2E_ROOT").ok_or("root required")?);
    let config = config();
    bcode_server::run_embedded_with_locations_and_shutdown(
        endpoint(&root),
        config.clone(),
        plugins(&config)?,
        bcode_model_catalog::ModelCatalogResolver::embedded(),
        plugin_ids(),
        bcode_agent_runtime::CancellationToken::new(),
        Some(locations(&root)?),
    )
    .await?;
    Ok(())
}

struct Daemon(std::process::Child);

impl Daemon {
    fn spawn(root: &Path) -> TestResult<Self> {
        Ok(Self(
            std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "daemon_child", "--ignored", "--nocapture"])
                .env("BCODE_LIVE_E2E_ROOT", root)
                .stdin(std::process::Stdio::null())
                .spawn()?,
        ))
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A daemon, and the application served as `bcode web` serves it.
struct Fixture {
    daemon: Option<Daemon>,
    client: BcodeClient,
    state: HyperChadAppState,
    address: SocketAddr,
    root: tempfile::TempDir,
}

impl Fixture {
    async fn start() -> TestResult<Self> {
        Self::start_through(endpoint, |_| ()).await
    }

    /// Start with an application that reaches the daemon through another endpoint, which `serve`
    /// provides.
    async fn start_through(
        reached_at: fn(&Path) -> bcode_ipc::IpcEndpoint,
        serve: impl FnOnce(PathBuf),
    ) -> TestResult<Self> {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        std::fs::create_dir(root.path().join("state"))?;
        std::fs::create_dir(root.path().join("ipc"))?;
        std::fs::set_permissions(
            root.path().join("ipc"),
            std::fs::Permissions::from_mode(0o700),
        )?;
        let config = config();
        let selection = config.resolved_model_selection();
        let provider_context = bcode_provider_auth::resolve_provider_request_context(
            bcode_provider_auth::ProviderRequestContextResolution {
                config: &config,
                selection: selection.clone(),
            },
        );
        let client = BcodeClient::for_state_location(
            reached_at(root.path()),
            locations(root.path())?.primary(),
        )
        .with_runtime_context(Some(bcode_ipc::ClientRuntimeContext {
            working_directory: Some(root.path().to_path_buf()),
            effective_config_toml: Some(Box::new(bcode_config::encode_effective_config(&config)?)),
            selected_provider_plugin_id: selection.provider_plugin_id,
            selected_model_id: selection.model_id,
            requested_model_id: selection.selected_model_id,
            provider_context,
            ..bcode_ipc::ClientRuntimeContext::default()
        }));
        let daemon = Daemon::spawn(root.path())?;
        serve(root.path().to_path_buf());
        ready(&client).await?;

        let state = HyperChadAppState::new_in_working_directory(
            client.clone(),
            TOKEN,
            root.path().to_path_buf(),
        );
        let (bound, address) = std::sync::mpsc::channel();
        let origins = state.clone();
        let builder = bcode_hyperchad::init(&state)
            .await?
            .with_actix_bind_address("127.0.0.1".to_owned())
            .with_actix_port(0)
            .with_actix_on_bound(move |address| {
                let trusted = origins
                    .clone()
                    .with_browser_origins(&[format!("http://{address}")]);
                if trusted.is_ok() {
                    let _ = bound.send(address);
                }
            });
        let (app, runtime) =
            bcode_hyperchad::build_app_with_runtime(builder).map_err(|error| error.to_string())?;
        bcode_hyperchad::configure_live_updates(&app.renderer, &state);
        // Serves until the test process ends.
        std::thread::spawn(move || {
            let _runtime = runtime;
            app.handle_serve().map_err(|error| error.to_string())
        });
        let address = tokio::task::spawn_blocking(move || address.recv_timeout(PATIENCE)).await??;
        Ok(Self {
            daemon: Some(daemon),
            client,
            state,
            address,
            root,
        })
    }

    async fn session(&self, name: &str) -> TestResult<SessionId> {
        Ok(self
            .client
            // The application lists the sessions of its working directory.
            .create_session_in_working_directory(Some(name.to_owned()), std::env::current_dir()?)
            .await?
            .id)
    }

    /// Kill the daemon, as a crash does.
    fn stop_daemon(&mut self) {
        self.daemon = None;
    }

    async fn start_daemon(&mut self) -> TestResult<()> {
        self.daemon = Some(Daemon::spawn(self.root.path())?);
        self.client.release_idle_connections();
        ready(&self.client).await
    }

    async fn stored_draft(&self, session_id: SessionId) -> TestResult<String> {
        Ok(self
            .state
            .session_snapshot(session_id)
            .await?
            .composer
            .draft)
    }
}

async fn ready(client: &BcodeClient) -> TestResult<()> {
    let deadline = Instant::now() + PATIENCE;
    while let Err(error) = client.verified_server_status().await {
        if Instant::now() >= deadline {
            return Err(format!("the daemon never became ready: {error}").into());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Ok(())
}

/// Send one request and return the head and the body of its answer.
async fn http(
    address: SocketAddr,
    method: &str,
    target: &str,
    full_page: bool,
    body: &str,
) -> TestResult<(String, String)> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    let partial = if full_page {
        ""
    } else {
        "hx-request: true\r\n"
    };
    stream
        .write_all(
            format!(
                "{method} {target} HTTP/1.1\r\nhost: {address}\r\norigin: http://{address}\r\nconnection: close\r\n{partial}\
                 content-type: application/x-www-form-urlencoded\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await?;
    let mut answer = Vec::new();
    tokio::time::timeout(PATIENCE, stream.read_to_end(&mut answer)).await??;
    let answer = String::from_utf8(answer)?;
    let (head, body) = answer.split_once("\r\n\r\n").ok_or("no HTTP head")?;
    Ok((head.to_owned(), body.to_owned()))
}

/// Submit a form of an open page.
async fn post(address: SocketAddr, action: &str, fields: &[(&str, &str)]) -> TestResult<String> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish();
    let target = format!("/actions/{action}?token={TOKEN}");
    let (head, answer) = http(address, "POST", &target, false, &body).await?;
    assert!(head.starts_with("HTTP/1.1 200"), "{action}: {head}");
    assert!(
        head.to_lowercase().contains("x-hyperchad-fragments"),
        "{action} replaces regions, not the page: {head}"
    );
    Ok(answer)
}

async fn send(
    address: SocketAddr,
    session_id: SessionId,
    submission_id: &str,
    text: &str,
) -> TestResult<String> {
    let fields = [
        ("session_id", session_id.to_string()),
        ("submission_id", submission_id.to_owned()),
        ("text", text.to_owned()),
        ("placement", "follow_up".to_owned()),
    ];
    let fields = fields
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect::<Vec<_>>();
    post(address, "submit-message", &fields).await
}

/// The request with which the page that shows `html` says that it is open.
fn liveness_request(html: &str) -> Option<String> {
    html.split("hx-get=\"")
        .filter_map(|rest| rest.split('"').next())
        .filter(|target| target.starts_with("/live/session/"))
        .last()
        .map(|target| target.replace("&amp;", "&"))
}

/// The identity of the last interactions in `html`, which names what they are.
fn interactions(html: &str, session_id: SessionId) -> Option<String> {
    let region = format!("live-interactions-{session_id}-");
    html.split("id=\"")
        .filter_map(|rest| rest.split('"').next())
        .filter(|id| id.starts_with(&region))
        .last()
        .map(ToOwned::to_owned)
}

/// The identity of the interaction that is asked in `html`.
fn interaction_id(html: &str) -> Option<String> {
    let (before, _) = html.split_once("\" name=\"interaction_id\"")?;
    before.rsplit('"').next().map(ToOwned::to_owned)
}

/// Have the fake model ask a question with two options and a custom answer.
async fn ask_colour(viewer: &Viewer) -> TestResult<()> {
    let question = serde_json::json!({"wait": true, "questions": [{
        "header": "Colour", "question": "Which colour?", "required": true,
        "control": "radio", "selection_mode": "single",
        "custom": true, "custom_mode": "exclusive",
        "options": [{"label": "Red", "value": "red"}, {"label": "Blue", "value": "blue"}],
    }]});
    let prompt = format!("tool-call question {question}");
    viewer.send("ask", &prompt).await?;
    Ok(())
}

/// Where the last custom answer in `html` is saved.
fn save_target(html: &str) -> Option<String> {
    html.split("hx-post=\"")
        .filter_map(|rest| rest.split('"').next())
        .filter(|target| target.starts_with("/actions/interaction-value/"))
        .last()
        .map(|target| target.replace("&amp;", "&"))
}

/// The regions that `answer` replaces.
fn replaced(answer: &str) -> Vec<&str> {
    answer
        .split("<!--hyperchad-fragment-->")
        .filter_map(|fragment| fragment.trim_start().lines().next()?.strip_prefix('#'))
        .collect()
}

/// One open page.
struct Viewer {
    address: SocketAddr,
    session_id: SessionId,
    page: String,
    /// What the page asks next to say that it is open.
    next_request: Mutex<String>,
    /// Everything the event stream of the page delivered.
    updates: Arc<Mutex<String>>,
    _stream: tokio::task::JoinSet<()>,
}

impl Viewer {
    /// Open the page that the launch URL for `session_id` names, and its event stream.
    async fn open(fixture: &Fixture, session_id: SessionId) -> TestResult<Self> {
        let url = bcode_hyperchad::build_launch_url(fixture.address, TOKEN, Some(session_id));
        let target = url
            .strip_prefix(&format!("http://{}", fixture.address))
            .ok_or("launch URL names another address")?;
        let query = target.split_once('?').ok_or("no query")?.1;
        let (_, page) = http(fixture.address, "GET", target, true, "").await?;

        // What follows is up to the script of the page, so it has to know the event stream.
        let script = page
            .split("src=\"")
            .find_map(|rest| rest.split('"').next().filter(|src| src.starts_with("/js/")))
            .ok_or("the page has no script")?;
        let (_, script) = http(fixture.address, "GET", script, true, "").await?;
        assert!(script.contains("/$sse"), "the page does not listen");

        let mut connection = tokio::net::TcpStream::connect(fixture.address).await?;
        connection
            .write_all(
                format!(
                    "GET /$sse?{query} HTTP/1.1\r\nhost: {}\r\naccept: text/event-stream\r\n\r\n",
                    fixture.address
                )
                .as_bytes(),
            )
            .await?;
        // The stream receives what is sent after its head arrived.
        let mut buffer = vec![0; 64 * 1024];
        let read = tokio::time::timeout(PATIENCE, connection.read(&mut buffer)).await??;
        if !buffer[..read].starts_with(b"HTTP/1.1 200") {
            return Err("the event stream was refused".into());
        }
        let updates = Arc::new(Mutex::new(String::new()));
        let received = Arc::clone(&updates);
        let mut stream = tokio::task::JoinSet::new();
        stream.spawn(async move {
            while let Ok(read @ 1..) = connection.read(&mut buffer).await {
                received
                    .lock()
                    .expect("updates")
                    .push_str(&String::from_utf8_lossy(&buffer[..read]));
            }
        });
        Ok(Self {
            address: fixture.address,
            session_id,
            next_request: Mutex::new(liveness_request(&page).ok_or("the page does not ask")?),
            page,
            updates,
            _stream: stream,
        })
    }

    async fn post(&self, action: &str, fields: &[(&str, &str)]) -> TestResult<String> {
        post(self.address, action, fields).await
    }

    async fn save_draft(&self, text: &str) -> TestResult<String> {
        self.post(
            &format!("update-draft/{}", self.session_id),
            &[("text", text)],
        )
        .await
    }

    async fn send(&self, submission_id: &str, text: &str) -> TestResult<String> {
        send(self.address, self.session_id, submission_id, text).await
    }

    /// What the page learns when it says that it is still open.
    ///
    /// The request is the one that the page itself has, with what it knows to have seen.
    async fn ask(&self) -> TestResult<String> {
        let target = self.next_request.lock().expect("request").clone();
        let answer = http(self.address, "GET", &target, false, "").await?.1;
        *self.next_request.lock().expect("request") =
            liveness_request(&answer).ok_or("the page stops asking")?;
        Ok(answer)
    }

    fn updates(&self) -> String {
        self.updates.lock().expect("updates").clone()
    }

    fn forget_updates(&self) {
        self.updates.lock().expect("updates").clear();
    }

    async fn wait_for_update(&self, expected: &str) -> TestResult<()> {
        wait_until(expected, || async { Ok(self.updates().contains(expected)) }).await
    }
}

async fn wait_until<F>(what: &str, mut holds: impl FnMut() -> F) -> TestResult<()>
where
    F: Future<Output = TestResult<bool>>,
{
    let deadline = Instant::now() + PATIENCE;
    while !holds().await? {
        if Instant::now() >= deadline {
            return Err(format!("never happened: {what}").into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn viewers_keep_their_drafts_and_follow_the_session_across_a_daemon_restart() -> TestResult<()>
{
    let mut fixture = Fixture::start().await?;
    let session_id = fixture.session("shared session").await?;
    let first = Viewer::open(&fixture, session_id).await?;
    let second = Viewer::open(&fixture, session_id).await?;
    for viewer in [&first, &second] {
        assert!(viewer.page.contains("shared session"));
        assert!(viewer.page.contains(COMPOSER));
    }

    // Two pages, two drafts. Neither answer nor update carries a composer.
    for (viewer, draft) in [(&first, "draft-of-first"), (&second, "draft-of-second")] {
        let answer = viewer.save_draft(draft).await?;
        assert!(answer.contains("draft saved"));
        assert!(!answer.contains(COMPOSER) && !answer.contains(draft));
    }
    assert_eq!(fixture.stored_draft(session_id).await?, "draft-of-second");

    // Sending empties the composer that was sent from, and no other.
    let answer = first.send("first-message", "sent-by-first").await?;
    assert!(answer.contains(COMPOSER));
    assert!(!answer.contains("draft-of-second"));
    for viewer in [&first, &second] {
        viewer.wait_for_update("sent-by-first").await?;
    }
    assert_eq!(fixture.stored_draft(session_id).await?, "draft-of-second");
    second.send("draft-message", "draft-of-second").await?;
    wait_until("a sent draft does not come back", || async {
        Ok(fixture.stored_draft(session_id).await?.is_empty())
    })
    .await?;

    // A message that is not sent stays where it was typed.
    let refused = second.send("empty-message", "   ").await?;
    assert!(refused.contains("prompt cannot be empty") && !refused.contains(COMPOSER));

    fixture.stop_daemon();
    for viewer in [&first, &second] {
        viewer.wait_for_update("Reconnecting to session").await?;
    }
    assert!(first.ask().await?.contains("Reconnecting to session"));
    assert!(
        !first.ask().await?.contains("Reconnecting to session"),
        "a page gets only what it has not seen"
    );
    let failed = second.send("second-message", "sent-by-second").await?;
    assert!(failed.contains("Action failed") && !failed.contains(COMPOSER));
    // More than one attempt fails.
    tokio::time::sleep(Duration::from_secs(2)).await;

    first.forget_updates();
    second.forget_updates();
    fixture.start_daemon().await?;
    // This can happen before the watch is back, which has to show it all the same.
    let answer = second.send("second-message", "sent-by-second").await?;
    assert!(answer.contains(COMPOSER) && !answer.contains("sent-by-second</textarea>"));
    for viewer in [&first, &second] {
        viewer.wait_for_update("session attached").await?;
        viewer.wait_for_update("sent-by-second").await?;
        assert!(
            viewer.updates().contains("sent-by-first"),
            "the restored view is complete"
        );
    }
    let caught_up = first.ask().await?;
    assert!(caught_up.contains("sent-by-second"));
    // The watch can attach once more just then, and pages say that too.
    if !caught_up.contains("session attached") {
        wait_until("the page learns that it is connected", || async {
            Ok(first.ask().await?.contains("session attached"))
        })
        .await?;
    }

    // Events after the restart arrive as before it.
    first.send("third-message", "after-the-restart").await?;
    second.wait_for_update("after-the-restart").await?;
    for viewer in [&first, &second] {
        assert!(!viewer.updates().contains(COMPOSER));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn older_history_is_shown_only_to_the_viewer_that_asked_for_it() -> TestResult<()> {
    let fixture = Fixture::start().await?;
    let session_id = fixture.session("long session").await?;
    let reader = Viewer::open(&fixture, session_id).await?;
    // More turns than a page shows at first, sent several at a time: a single one takes a second.
    for batch in 0..6 {
        let mut sending = tokio::task::JoinSet::new();
        for index in 0..6 {
            let (address, name) = (fixture.address, format!("prompt-{batch}-{index}-end"));
            sending.spawn(async move { send(address, session_id, &name, &name).await });
        }
        while let Some(answer) = sending.join_next().await {
            assert!(answer??.contains(COMPOSER), "a prompt was not accepted");
        }
    }
    let anchor = {
        let state = &fixture.state;
        wait_until("every turn ended and some are older history", || async {
            let snapshot = state.session_snapshot(session_id).await?;
            let queue = snapshot.runtime.submission_queue;
            Ok(snapshot.transcript.has_older_history
                && snapshot.runtime.active_turn_id.is_none()
                && queue.is_some_and(|queue| queue.oldest.is_none()))
        })
        .await?;
        state
            .session_snapshot(session_id)
            .await?
            .transcript
            .source_start_sequence
            .ok_or("no history")?
            .to_string()
    };
    let other = Viewer::open(&fixture, session_id).await?;
    let older_prompt = {
        let prompts =
            (0..6).flat_map(|batch| (0..6).map(move |index| format!("prompt-{batch}-{index}-end")));
        prompts
            .into_iter()
            .filter(|prompt| !other.page.contains(prompt))
            .collect::<Vec<_>>()
    };
    assert!(
        !older_prompt.is_empty(),
        "some prompts are older than the page shows"
    );
    let shows_older = |html: &str| older_prompt.iter().any(|prompt| html.contains(prompt));

    let window = reader
        .post(
            "history-window",
            &[
                ("session_id", &session_id.to_string()),
                ("direction", "older"),
                ("anchor_sequence", &anchor),
            ],
        )
        .await?;
    assert!(shows_older(&window) && window.contains("load newer history"));
    assert!(window.contains(&format!("history-window-{session_id}")));
    assert!(!window.contains(COMPOSER));

    other.send("last-message", "newest-prompt").await?;
    other.wait_for_update("newest-prompt").await?;
    reader.wait_for_update("newest-prompt").await?;
    for viewer in [&reader, &other] {
        // Updates go to the region of the newest messages, which the window is not in.
        let updates = viewer.updates();
        assert!(!updates.contains(&format!("history-window-{session_id}")));
        assert!(updates.contains(&format!("live-transcript-{session_id}")));
    }
    for shown in [other.updates(), other.ask().await?] {
        assert!(!shown.contains("load newer history"), "another page moved");
    }

    // The window still refreshes itself, at the position that its page names.
    let refresh = format!(
        "/live/history/{session_id}?token={TOKEN}&direction=older&anchor_sequence={anchor}&seen=0"
    );
    let (_, refreshed) = http(fixture.address, "GET", &refresh, false, "").await?;
    assert!(shows_older(&refreshed) && !refreshed.contains("newest-prompt"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_are_watched_only_while_viewed_and_a_missing_one_is_refused() -> TestResult<()> {
    let fixture = Fixture::start().await?;
    let older = fixture.session("older session").await?;
    let latest = fixture.session("latest session").await?;
    // A session without messages is not listed.
    send(fixture.address, older, "older-message", "older").await?;
    send(fixture.address, latest, "latest-message", "latest").await?;

    // The launch URL opens the session that it is for, although another one is newer.
    let viewer = Viewer::open(&fixture, older).await?;
    assert!(viewer.page.contains(&format!("composer-{older}")));
    let (head, body) = http(
        fixture.address,
        "GET",
        &format!("/?token={TOKEN}"),
        true,
        "",
    )
    .await?;
    assert!(head.starts_with("HTTP/1.1 303"), "{head}\n{body}");
    assert!(head.contains(&format!("/session/{latest}?")), "{head}");

    assert_eq!(fixture.state.check_session_opens(older).await, Ok(()));
    let missing = fixture.state.check_session_opens(SessionId::new()).await;
    assert!(
        missing.is_err_and(|reason| reason.contains("no longer available")),
        "a session that does not exist is refused with the reason"
    );

    let _other = Viewer::open(&fixture, latest).await?;
    assert_eq!(fixture.state.watched_session_count(), 2);

    // One page keeps saying that it is open. The other says nothing any more.
    let leaving = Instant::now();
    wait_until("the session without a page is forgotten", || async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        viewer.ask().await?;
        Ok(fixture.state.watched_session_count() == 1)
    })
    .await?;
    assert!(
        leaving.elapsed() > Duration::from_secs(10),
        "a short pause keeps the watch"
    );
    drop(viewer);
    wait_until("the last session is forgotten", || async {
        Ok(fixture.state.watched_session_count() == 0)
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_typed_answer_stays_until_its_question_changes() -> TestResult<()> {
    let fixture = Fixture::start().await?;
    let session_id = fixture.session("session with a question").await?;
    let typist = Viewer::open(&fixture, session_id).await?;
    // The event stream of this one is broken: the test never looks at what it delivers.
    let unreached = Viewer::open(&fixture, session_id).await?;
    let before = interactions(&unreached.page, session_id).ok_or("no interactions")?;
    let region = format!("live-interactions-{session_id}");
    typist.ask().await?;

    ask_colour(&unreached).await?;
    typist.wait_for_update("name=\"interaction_id\"").await?;
    let updates = typist.updates();
    let shown = interactions(&updates, session_id).ok_or("no question")?;
    let interaction_id = interaction_id(&updates).ok_or("no interaction id")?;
    typist.forget_updates();

    // From here the user types. Whatever is replaced must not be what the page shows.
    let keeps = |what: &str, answer: &str| {
        let replaced = replaced(answer);
        assert!(!replaced.is_empty(), "{what}: {answer}");
        assert!(
            !replaced.contains(&shown.as_str()) && !replaced.contains(&region.as_str()),
            "{what} replaces the question: {replaced:?}"
        );
    };
    keeps("the first request after the question", &typist.ask().await?);
    keeps("the next request", &typist.ask().await?);
    keeps("saving a draft", &typist.save_draft("a draft").await?);
    let sent = typist.send("meanwhile", "sent-meanwhile").await?;
    assert!(sent.contains(COMPOSER));
    keeps("sending a message", &sent);
    let session = session_id.to_string();
    let answer_with = |kind: &'static str| {
        let fields = [
            ("session_id", session.clone()),
            ("interaction_id", interaction_id.clone()),
            ("kind", kind.to_owned()),
        ];
        let address = fixture.address;
        async move {
            let fields = fields
                .each_ref()
                .map(|(name, value)| (*name, value.as_str()));
            post(address, "interaction", &fields).await
        }
    };
    let failed = answer_with("change").await?;
    assert!(failed.contains("Action failed"), "{failed}");
    keeps("an answer that fails", &failed);
    typist.wait_for_update("sent-meanwhile").await?;
    keeps("the request after all that", &typist.ask().await?);
    assert_eq!(interactions(&typist.updates(), session_id), None);

    // A page that the question did not reach learns of it, in place of what it still shows.
    let caught_up = unreached.ask().await?;
    assert!(replaced(&caught_up).contains(&before.as_str()));
    assert!(caught_up.contains("Which colour?"));
    assert_eq!(interactions(&caught_up, session_id).as_ref(), Some(&shown));
    keeps("the request after catching up", &unreached.ask().await?);

    // So does one that opens later, which then keeps it as well.
    let late = Viewer::open(&fixture, session_id).await?;
    assert_eq!(interactions(&late.page, session_id).as_ref(), Some(&shown));
    keeps("the first request of a page", &late.ask().await?);

    // Pages can return after their watch ended, and name a revision that the new one never had.
    // One that names the question keeps it.
    let request = unreached.next_request.lock().expect("request").clone();
    let returning = |name: &str, value: &str| {
        request
            .split('&')
            .map(|field| match field.split_once('=') {
                Some(("seen", _)) => "seen=0".to_owned(),
                Some((field, _)) if field == name => format!("{field}={value}"),
                _ => field.to_owned(),
            })
            .collect::<Vec<_>>()
            .join("&")
    };
    let target = returning("", "");
    let (_, unchanged) = http(fixture.address, "GET", &target, false, "").await?;
    keeps("returning to the same question", &unchanged);
    // What one that names another question shows is unknown, so the whole region is replaced.
    let target = returning("interactions", "1");
    let (_, changed) = http(fixture.address, "GET", &target, false, "").await?;
    assert!(replaced(&changed).contains(&region.as_str()), "{changed}");
    assert_eq!(interactions(&changed, session_id).as_ref(), Some(&shown));

    // The answer changes the question, for the page that answered and for every other one.
    let cancelled = answer_with("cancel").await?;
    assert!(!cancelled.contains("Action failed"), "{cancelled}");
    let settled = |html: &str| interactions(html, session_id).is_some_and(|now| now != shown);
    wait_until("the question is settled", || async {
        // The answer has it, unless an update was faster or the state took too long to load.
        Ok((settled(&cancelled) || settled(&typist.updates())) && settled(&late.updates()))
    })
    .await?;
    assert!(replaced(&unreached.ask().await?).contains(&shown.as_str()));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_without_updates_keeps_asking_often_after_its_actions() -> TestResult<()> {
    let fixture = Fixture::start().await?;
    let fields = [
        ("submission_id", "started-here"),
        ("text", "first-prompt"),
        ("placement", "follow_up"),
    ];
    // The page at `/` shows no session, and its URL names no event stream.
    let page = post(fixture.address, "submit-message", &fields).await?;
    let request = liveness_request(&page).ok_or("the page does not ask")?;
    let session_id = request
        .strip_prefix("/live/session/")
        .and_then(|rest| rest.split('?').next())
        .ok_or("no session")?
        .parse::<SessionId>()?;

    let draft = post(
        fixture.address,
        &format!("update-draft/{session_id}"),
        &[("text", "a draft")],
    )
    .await?;
    let sent = send(fixture.address, session_id, "second", "second-prompt").await?;
    let refused = send(fixture.address, session_id, "third", " ").await?;
    for answer in [draft, sent, refused] {
        assert_eq!(
            liveness_request(&answer),
            None,
            "an action leaves the page asking as it did"
        );
    }

    let request = Mutex::new(request);
    wait_until("the page shows what was sent from it", || async {
        let target = request.lock().expect("request").clone();
        let answer = http(fixture.address, "GET", &target, false, "").await?.1;
        let next = liveness_request(&answer).ok_or("the page stops asking")?;
        assert!(next.contains("streaming=false"), "{next}");
        *request.lock().expect("request") = next;
        assert!(answer.contains("load delay:1s"), "{answer}");
        Ok(answer.contains("second-prompt"))
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_custom_answer_counts_without_being_set() -> TestResult<()> {
    let fixture = Fixture::start().await?;
    let session_id = fixture.session("session with a custom answer").await?;
    let typist = Viewer::open(&fixture, session_id).await?;
    ask_colour(&typist).await?;
    typist.wait_for_update("name=\"interaction_id\"").await?;
    let updates = typist.updates();
    let shown = interactions(&updates, session_id).ok_or("no question")?;
    let interaction_id = interaction_id(&updates).ok_or("no interaction id")?;
    let save = save_target(&updates).ok_or("the custom answer is not saved")?;
    let act = async |fields: &[(&str, &str)]| {
        let session = session_id.to_string();
        let mut form = vec![
            ("session_id", session.as_str()),
            ("interaction_id", &interaction_id),
        ];
        form.extend(fields);
        typist.post("interaction", &form).await
    };
    typist.forget_updates();
    // Choosing an option leaves the fields alone, except for the answer that it replaces.
    let option = [("kind", "activate"), ("control_id", "question-0.option-1")];
    let chosen = act(&option).await?;
    assert!(!chosen.contains("Action failed"), "{chosen}");
    assert!(save_target(&chosen).is_some(), "{chosen}");
    assert_eq!(interactions(&chosen, session_id), None);
    typist.wait_for_update("◉").await?;
    assert_eq!(
        save_target(&typist.updates()),
        None,
        "no update has a field"
    );
    typist.forget_updates();

    // The browser sends the value of the field alone when its user leaves it.
    let address = fixture.address;
    let saved = http(address, "POST", &save, false, "value=dark+teal")
        .await?
        .1;
    assert_eq!(replaced(&saved), ["action-notice"], "{saved}");
    assert!(!saved.contains("Action failed"), "{saved}");
    // Nothing replaces the question, whose next field or button is being used. The option that
    // the typed answer replaces is not chosen any more.
    wait_until("the option is not chosen", || async {
        let updates = typist.updates();
        Ok(updates
            .rsplit("<!--hyperchad-fragment-->")
            .find(|fragment| fragment.contains("question-0.option-1"))
            .is_some_and(|option| option.contains("○")))
    })
    .await?;
    assert_eq!(save_target(&typist.updates()), None);
    typist.send("meanwhile", "sent-meanwhile").await?;
    typist.wait_for_update("sent-meanwhile").await?;
    assert_eq!(interactions(&typist.updates(), session_id), None);
    assert!(!replaced(&typist.ask().await?).contains(&shown.as_str()));
    // A page that opens now shows it.
    let late = Viewer::open(&fixture, session_id).await?;
    assert!(late.page.contains("dark teal"));
    assert_eq!(interactions(&late.page, session_id), Some(shown));

    // A click on the button leaves the field and submits at almost the same time.
    let saving =
        tokio::spawn(async move { http(address, "POST", &save, false, "value=pale+teal").await });
    tokio::time::sleep(Duration::from_millis(10)).await;
    let submitted = act(&[("kind", "submit")]).await?;
    assert!(!submitted.contains("Action failed"), "{submitted}");
    assert!(!saving.await??.1.contains("Action failed"));
    wait_until("the typed answer is submitted", || async {
        let snapshot = fixture.state.session_snapshot(session_id).await?;
        Ok(snapshot.interactions.iter().any(|interaction| {
            interaction.interaction_id == interaction_id
                && format!("{:?}", interaction.resolution).contains("pale teal")
        }))
    })
    .await
}

fn relayed_endpoint(root: &Path) -> bcode_ipc::IpcEndpoint {
    bcode_ipc::IpcEndpoint::unix_socket(root.join("ipc/relay.sock"))
}

/// What a relay does with a message that it was told to lose.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lose {
    Message,
    Answer,
}

/// Which message is lost, by a text in it.
type Lost = Arc<Mutex<Option<(String, Lose)>>>;

/// Relay every connection to the daemon, and break the one that first carries `lost.0`.
async fn relay(root: PathBuf, lost: Lost) -> TestResult<()> {
    let listener = tokio::net::UnixListener::bind(root.join("ipc/relay.sock"))?;
    loop {
        let (mut client, _) = listener.accept().await?;
        let lost = Arc::clone(&lost);
        let daemon = root.join("ipc/test.sock");
        tokio::spawn(async move {
            let Ok(mut daemon) = tokio::net::UnixStream::connect(daemon).await else {
                return;
            };
            let (mut asked, mut answered) = (vec![0; 256 * 1024], vec![0; 256 * 1024]);
            loop {
                tokio::select! {
                    read = client.read(&mut asked) => {
                        let Ok(read @ 1..) = read else { return };
                        let message = &asked[..read];
                        let losing = lost.lock().expect("lost").take_if(|(text, _)| {
                            message.windows(text.len()).any(|part| part == text.as_bytes())
                        });
                        if matches!(losing, Some((_, Lose::Message))) {
                            return;
                        }
                        if daemon.write_all(message).await.is_err() {
                            return;
                        }
                        if losing.is_some() {
                            // The daemon answers, which means that it has applied the message.
                            let _ = daemon.read(&mut answered).await;
                            return;
                        }
                    }
                    read = daemon.read(&mut answered) => {
                        let Ok(read @ 1..) = read else { return };
                        if client.write_all(&answered[..read]).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
    }
}

/// A question of a page whose connection to the daemon can break.
struct RelayedQuestion {
    fixture: Fixture,
    typist: Viewer,
    interaction_id: String,
    save: String,
    lost: Lost,
}

impl RelayedQuestion {
    async fn ask() -> TestResult<Self> {
        let lost = Lost::default();
        let relayed = Arc::clone(&lost);
        let fixture = Fixture::start_through(relayed_endpoint, move |root| {
            tokio::spawn(relay(root, relayed));
        })
        .await?;
        let session_id = fixture.session("session with a lost answer").await?;
        let typist = Viewer::open(&fixture, session_id).await?;
        ask_colour(&typist).await?;
        typist.wait_for_update("name=\"interaction_id\"").await?;
        let updates = typist.updates();
        Ok(Self {
            fixture,
            typist,
            interaction_id: interaction_id(&updates).ok_or("no interaction id")?,
            save: save_target(&updates).ok_or("the custom answer is not saved")?,
            lost,
        })
    }

    async fn save(&self, text: &str) -> TestResult<String> {
        let body = format!("value={}", text.replace(' ', "+"));
        Ok(http(self.fixture.address, "POST", &self.save, false, &body)
            .await?
            .1)
    }

    async fn press(&self, kind: &str) -> TestResult<String> {
        let session_id = self.typist.session_id.to_string();
        let fields = [
            ("session_id", session_id.as_str()),
            ("interaction_id", &self.interaction_id),
            ("kind", kind),
        ];
        self.typist.post("interaction", &fields).await
    }

    /// Lose the next message with `text` in it.
    fn lose(&self, text: &str, lose: Lose) {
        *self.lost.lock().expect("lost") = Some((text.to_owned(), lose));
    }

    /// Check that an action failed because its message was lost.
    fn assert_lost(&self, answer: &str) {
        assert!(answer.contains("Action failed"), "{answer}");
        assert!(
            self.lost.lock().expect("lost").is_none(),
            "nothing was lost"
        );
    }

    /// How the question was settled, once it is.
    async fn resolution(&self) -> TestResult<String> {
        let settled = Mutex::new(None);
        wait_until("the question is settled", || async {
            let snapshot = self
                .fixture
                .state
                .session_snapshot(self.typist.session_id)
                .await?;
            let resolution = snapshot
                .interactions
                .iter()
                .find(|interaction| interaction.interaction_id == self.interaction_id)
                .and_then(|interaction| interaction.resolution.as_ref());
            *settled.lock().expect("settled") = resolution.map(|it| format!("{it:?}"));
            Ok(resolution.is_some())
        })
        .await?;
        Ok(settled
            .into_inner()
            .expect("settled")
            .ok_or("no resolution")?)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_custom_answer_lost_on_its_way_does_not_block_its_question() -> TestResult<()> {
    for lose in [Lose::Message, Lose::Answer] {
        let question = RelayedQuestion::ask().await?;
        question.lose("dark teal", lose);
        question.assert_lost(&question.save("dark teal").await?);
        let submitted = question.press("submit").await?;
        assert!(!submitted.contains("Action failed"), "{submitted}");
        assert!(question.resolution().await?.contains("dark teal"));
    }
    Ok(())
}

/// Press the button `lost`, whose message does not arrive, then correct the answer and submit it.
async fn correct_after_losing(lost: &str) -> TestResult<()> {
    let question = RelayedQuestion::ask().await?;
    let saved = question.save("dark teal").await?;
    assert!(!saved.contains("Action failed"), "{saved}");
    question.lose(&question.interaction_id, Lose::Message);
    question.assert_lost(&question.press(lost).await?);

    let corrected = question.save("pale teal").await?;
    assert!(!corrected.contains("Action failed"), "{lost}: {corrected}");
    let submitted = question.press("submit").await?;
    assert!(!submitted.contains("Action failed"), "{lost}: {submitted}");
    let resolution = question.resolution().await?;
    assert!(resolution.contains("pale teal"), "{lost}: {resolution}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_submit_is_not_sent_with_the_next_input() -> TestResult<()> {
    Box::pin(correct_after_losing("submit")).await?;

    // Its user can also cancel instead.
    let question = RelayedQuestion::ask().await?;
    question.save("dark teal").await?;
    question.lose(&question.interaction_id, Lose::Message);
    question.assert_lost(&question.press("submit").await?);
    let cancelled = question.press("cancel").await?;
    assert!(!cancelled.contains("Action failed"), "{cancelled}");
    let resolution = question.resolution().await?;
    assert!(!resolution.contains("dark teal"), "{resolution}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_cancel_is_not_sent_with_the_next_input() -> TestResult<()> {
    Box::pin(correct_after_losing("cancel")).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_correction_after_an_unnoticed_submit_says_that_the_question_is_closed() -> TestResult<()>
{
    let question = RelayedQuestion::ask().await?;
    question.save("dark teal").await?;
    question.lose(&question.interaction_id, Lose::Answer);
    question.assert_lost(&question.press("submit").await?);
    let corrected = question.save("pale teal").await?;
    assert!(corrected.contains("already closed"), "{corrected}");
    assert!(question.resolution().await?.contains("dark teal"));
    Ok(())
}

/// The background jobs that the daemon lists, as far as the application can tell.
type Jobs = Arc<Mutex<Vec<bcode_session_models::BackgroundJob>>>;

/// Relay every connection to the daemon, and answer in its place what is asked about `jobs`.
async fn relay_jobs(root: PathBuf, jobs: Jobs) -> TestResult<()> {
    let listener = tokio::net::UnixListener::bind(root.join("ipc/relay.sock"))?;
    loop {
        let (client, _) = listener.accept().await?;
        let jobs = Arc::clone(&jobs);
        let daemon = root.join("ipc/test.sock");
        tokio::spawn(async move {
            let Ok(daemon) = tokio::net::UnixStream::connect(daemon).await else {
                return;
            };
            let (mut asked, answers) = client.into_split();
            let (mut answered, mut requests) = daemon.into_split();
            // Whole messages, so that answers of the relay and of the daemon do not mix.
            let answers = Arc::new(tokio::sync::Mutex::new(answers));
            let own_answers = Arc::clone(&answers);
            let relayed = async move {
                while let Ok(envelope) = bcode_ipc::recv_envelope(&mut answered).await {
                    let sent =
                        bcode_ipc::send_envelope(&mut *answers.lock().await, &envelope).await;
                    if sent.is_err() {
                        return;
                    }
                }
            };
            let asking = async move {
                while let Ok(envelope) = bcode_ipc::recv_envelope(&mut asked).await {
                    let sent = if let Some(answer) = answer_about(&jobs, &envelope) {
                        bcode_ipc::send_envelope(&mut *own_answers.lock().await, &answer).await
                    } else {
                        bcode_ipc::send_envelope(&mut requests, &envelope).await
                    };
                    if sent.is_err() {
                        return;
                    }
                }
            };
            tokio::select! {
                () = relayed => {}
                () = asking => {}
            }
        });
    }
}

/// The answer to a request about `jobs`, or nothing for any other message.
fn answer_about(jobs: &Jobs, envelope: &bcode_ipc::Envelope) -> Option<bcode_ipc::Envelope> {
    use bcode_ipc::{Request, ResponsePayload};
    use bcode_session_models::{BackgroundJobList, BackgroundJobStop, BackgroundJobStopCause};

    if envelope.kind != bcode_ipc::EnvelopeKind::Request {
        return None;
    }
    let mut jobs = jobs.lock().expect("jobs");
    let payload = match bcode_ipc::decode_request(&envelope.payload).ok()? {
        Request::ListBackgroundJobs { .. } => ResponsePayload::BackgroundJobList {
            list: BackgroundJobList {
                jobs: jobs.clone(),
                ..BackgroundJobList::default()
            },
        },
        Request::StopBackgroundJob { job, .. } => {
            let job = jobs.iter_mut().find(|listed| listed.job == job)?;
            end(job);
            job.stop_cause = Some(BackgroundJobStopCause::User);
            ResponsePayload::BackgroundJobStopped {
                result: BackgroundJobStop {
                    job: job.clone(),
                    stopped: true,
                },
            }
        }
        _ => return None,
    };
    drop(jobs);
    bcode_ipc::response_envelope(envelope.request_id, &bcode_ipc::Response::Ok(payload)).ok()
}

fn running_job(id: &str) -> bcode_session_models::BackgroundJob {
    bcode_session_models::BackgroundJob {
        job: bcode_session_models::BackgroundJobRef {
            plugin_id: "bcode.shell".to_owned(),
            job_id: id.to_owned(),
        },
        command: format!("make {id}"),
        state: bcode_session_models::BackgroundJobState::Running,
        holds_turn: false,
        started_at_ms: 1,
        runtime_ms: Some(1),
        exit_code: None,
        signal: None,
        stop_cause: None,
        remaining_processes: 0,
        error: None,
        output_bytes: 0,
        output_truncated: false,
    }
}

const fn end(job: &mut bcode_session_models::BackgroundJob) {
    job.state = bcode_session_models::BackgroundJobState::Exited;
    job.exit_code = Some(3);
}

#[tokio::test(flavor = "multi_thread")]
async fn pages_follow_the_background_jobs_and_stop_one_after_asking() -> TestResult<()> {
    let jobs = Jobs::default();
    let relayed = Arc::clone(&jobs);
    let fixture = Fixture::start_through(relayed_endpoint, move |root| {
        tokio::spawn(relay_jobs(root, relayed));
    })
    .await?;
    let session_id = fixture.session("session with jobs").await?;
    let first = Viewer::open(&fixture, session_id).await?;
    let second = Viewer::open(&fixture, session_id).await?;
    let (region, question) = (
        format!("live-background-jobs-{session_id}"),
        format!("stop-job-question-{session_id}"),
    );
    for id in [&region, &question] {
        assert!(first.page.contains(&format!("id=\"{id}\"")), "{id}");
    }

    // An event of the session is the reason to look for a job that started.
    *jobs.lock().expect("jobs") = vec![running_job("one"), running_job("two")];
    first.send("start", "start the jobs").await?;
    for viewer in [&first, &second] {
        viewer.wait_for_update("make one").await?;
    }
    wait_until("the turn ended", || async {
        let snapshot = fixture.state.session_snapshot(session_id).await?;
        Ok(snapshot.runtime.active_turn_id.is_none()
            && format!("{:?}", snapshot.transcript).contains("start the jobs"))
    })
    .await?;

    // Stopping one asks first, in a region that updates leave alone.
    let session = session_id.to_string();
    let stop = |answer: &'static str| {
        let fields = [
            ("session_id", session.as_str()),
            ("plugin_id", "bcode.shell"),
            ("job_id", "one"),
            (answer, "true"),
        ];
        let first = &first;
        async move { first.post("stop-background-job", &fields).await }
    };
    let asked = stop("asked").await?;
    assert!(asked.contains("Stop this background job?") && asked.contains("make one"));
    assert!(replaced(&asked).contains(&question.as_str()));
    let dismissed = stop("dismiss").await?;
    assert_eq!(replaced(&dismissed), [question.as_str()]);
    assert!(!dismissed.contains("Stop this background job?"));
    assert!(jobs.lock().expect("jobs")[0].is_running());

    for viewer in [&first, &second] {
        viewer.forget_updates();
    }
    let stopped = stop("confirmed").await?;
    assert!(stopped.contains("background job stopped"), "{stopped}");
    assert!(replaced(&stopped).contains(&question.as_str()));
    assert!(!stopped.contains("Stop this background job?"));
    for answer in [&asked, &dismissed, &stopped] {
        assert!(!answer.contains(COMPOSER));
    }
    for viewer in [&first, &second] {
        viewer.wait_for_update("stopped by user").await?;
    }

    // The other job ends, and nothing tells the session.
    assert!(!second.updates().contains("exited 3"));
    end(&mut jobs.lock().expect("jobs")[1]);
    for viewer in [&first, &second] {
        viewer.wait_for_update("exited 3").await?;
        let updates = viewer.updates();
        assert!(updates.contains(&region));
        assert!(!updates.contains(&question) && !updates.contains(COMPOSER));
    }
    // A page whose event stream is broken learns it when it asks.
    let caught_up = second.ask().await?;
    assert!(caught_up.contains("exited 3") && replaced(&caught_up).contains(&region.as_str()));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn another_client_cannot_change_the_web_sessions_permission_rules() -> TestResult<()> {
    let fixture = Fixture::start().await?;
    let session = fixture.session("web permissions").await?;
    let viewer = Viewer::open(&fixture, session).await?;
    let mut changed = config();
    changed
        .agent
        .entry("build".into())
        .or_default()
        .permission
        .command
        .insert(
            "*".into(),
            serde_json::from_value(serde_json::json!("allow"))?,
        );
    let other = BcodeClient::for_state_location(
        endpoint(fixture.root.path()),
        locations(fixture.root.path())?.primary(),
    )
    .with_runtime_context(Some(bcode_ipc::ClientRuntimeContext {
        effective_config_toml: Some(Box::new(bcode_config::encode_effective_config(&changed)?)),
        ..Default::default()
    }));
    let refusal = other
        .set_session_agent(session, "build".into())
        .await
        .unwrap_err()
        .to_string();
    assert!(refusal.contains("permission"), "{refusal}");
    let marker = fixture.root.path().join("web-turn-after-refusal");
    let prompt = format!(
        "tool-call shell.run {}",
        serde_json::json!({"command":format!("touch '{}'",marker.display())})
    );
    let sent = viewer.send("after-refusal", &prompt).await?;
    assert!(!sent.contains("Action failed"), "{sent}");
    wait_until("shell denial", || async {
        Ok(fixture.client.session_history(session).await?.iter().any(|event| matches!(
            &event.kind, bcode_session_models::SessionEventKind::ToolInvocationResultRecorded {record}
            if record.is_error && record.model_output.contains("denied")
        )))
    }).await?;
    assert!(!marker.exists());
    Ok(())
}
