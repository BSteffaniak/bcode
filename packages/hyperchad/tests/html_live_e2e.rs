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

const PATIENCE: Duration = Duration::from_secs(60);

fn config() -> bcode_config::BcodeConfig {
    let mut config = bcode_config::BcodeConfig::default();
    config.model.provider_plugin_id = Some("bcode.fake-provider".into());
    config.model.model_id = Some("fake-echo".into());
    config.skills.enabled = false;
    // The fake provider refuses to cache.
    config.model.prompt_cache.mode =
        serde_json::from_value(serde_json::json!("off")).expect("prompt cache mode");
    config
}

fn plugin_ids() -> Vec<String> {
    vec!["bcode.fake-provider".into()]
}

fn plugins(config: &bcode_config::BcodeConfig) -> TestResult<bcode_plugin::PluginRuntimeHost> {
    Ok(bcode_server::load_embedded_plugins(
        &bcode_config::plugin_selection_with_default_plugin_ids(config, plugin_ids()),
        &[bcode_plugin::StaticBundledPlugin::from_definition(
            include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
            bcode_fake_provider_plugin::plugin_definition,
        )],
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
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir()?;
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
            endpoint(root.path()),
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

/// One open page.
struct Viewer {
    address: SocketAddr,
    session_id: SessionId,
    page: String,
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

    /// What the page learns when it says that it is still open, having seen nothing yet.
    async fn ask(&self) -> TestResult<String> {
        let target = format!("/live/session/{}?token={TOKEN}&seen=0", self.session_id);
        Ok(http(self.address, "GET", &target, false, "").await?.1)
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

    // A message that is not sent stays where it was typed.
    let refused = second.send("empty-message", "   ").await?;
    assert!(refused.contains("prompt cannot be empty") && !refused.contains(COMPOSER));

    fixture.stop_daemon();
    for viewer in [&first, &second] {
        viewer.wait_for_update("Reconnecting to session").await?;
    }
    assert!(first.ask().await?.contains("Reconnecting to session"));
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
    assert!(caught_up.contains("sent-by-second") && caught_up.contains("session attached"));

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
