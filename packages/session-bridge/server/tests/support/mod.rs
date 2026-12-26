//! A real in-process daemon with the fake provider, and a bridge serving it, shared by the
//! bridge's end-to-end tests.

// Each test binary uses part of this support.
#![allow(dead_code)]

use std::time::Duration;

use bcode_client::BcodeClient;
use bcode_session_bridge::models::{BridgeEvent, ToolInvocation, VersionRange};
use bcode_session_bridge::{BridgeClient, BridgeEvents};
use bcode_session_bridge_server::{BridgeOptions, serve};

pub const WAIT: Duration = Duration::from_secs(30);

pub struct Daemon {
    pub directory: tempfile::TempDir,
    pub client: BcodeClient,
    served: Served,
}

impl Daemon {
    pub async fn stop(self) {
        self.served.stop().await;
    }

    pub fn workspace(&self) -> String {
        self.directory.path().display().to_string()
    }
}

/// A daemon serving a state root the caller owns, so another daemon can serve it after this
/// one stops.
pub struct Served {
    pub client: BcodeClient,
    shutdown: bcode_agent_runtime::CancellationToken,
    server: tokio::task::JoinHandle<()>,
}

impl Served {
    pub async fn stop(self) {
        self.shutdown.cancel();
        let _ = tokio::time::timeout(WAIT, self.server).await;
    }
}

/// The state location of `root`'s `state` directory, as the daemon resolves it.
pub fn state_location(root: &std::path::Path) -> bcode_config::StateLocation {
    bcode_config::resolve_state_location_set_with_environment(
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
    .expect("locations")
    .primary()
    .clone()
}

fn config() -> bcode_config::BcodeConfig {
    let mut config = bcode_config::BcodeConfig::default();
    config.model.provider_plugin_id = Some("bcode.fake-provider".into());
    config.model.model_id = Some("fake-echo".into());
    config.skills.enabled = false;
    // The fake provider rejects prompt-cache hints.
    config.model.prompt_cache.mode =
        serde_json::from_value(serde_json::json!("off")).expect("prompt cache mode");
    // Messages may carry `tool-call` lines among other text, as a re-triage turn does.
    config
        .model
        .settings
        .insert("fake_prompt_tool_directives".into(), "true".into());
    config
}

fn plugin_ids() -> Vec<String> {
    vec![
        "bcode.fake-provider".into(),
        "bcode.sdk-session-import".into(),
    ]
}

/// Start a daemon with the fake provider, SDK session import, and `extra` plugins.
pub async fn start_daemon(extra: Vec<(bcode_plugin::StaticBundledPlugin, &str)>) -> Daemon {
    let directory = private_temporary_directory();
    // The daemon only binds sockets inside a private directory.
    let ipc_directory = directory.path().join("ipc");
    private_directory(&ipc_directory);
    let endpoint = bcode_ipc::IpcEndpoint::unix_socket(ipc_directory.join("bridge.sock"));
    let served = serve_daemon(directory.path(), endpoint, extra, true).await;
    Daemon {
        client: served.client.clone(),
        directory,
        served,
    }
}

/// A temporary directory that only this user can use, whatever the umask is: the daemon refuses
/// a socket anywhere below a directory that others can write to.
pub fn private_temporary_directory() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    builder.tempdir().expect("directory")
}

/// Create `path` readable only by this user, as the daemon requires of its socket directory.
pub fn private_directory(path: &std::path::Path) {
    std::fs::create_dir_all(path).expect("ipc directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("private ipc directory");
    }
}

/// Serve `root`'s state at `endpoint` with SDK session import and `extra` plugins, and with
/// the fake model provider when `provider` is set. Without it, the configured model's
/// provider is missing, as in a provider outage.
pub async fn serve_daemon(
    root: &std::path::Path,
    endpoint: bcode_ipc::IpcEndpoint,
    extra: Vec<(bcode_plugin::StaticBundledPlugin, &str)>,
    provider: bool,
) -> Served {
    let location = state_location(root);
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
    let config = config();
    let mut ids = plugin_ids();
    if !provider {
        ids.retain(|id| id != "bcode.fake-provider");
    }
    ids.extend(extra.iter().map(|(_, id)| (*id).to_owned()));
    let selection = bcode_config::plugin_selection_with_default_plugin_ids(&config, ids.clone());
    let context = bcode_ipc::ClientRuntimeContext {
        working_directory: Some(root.to_path_buf()),
        effective_config_toml: Some(Box::new(
            bcode_config::encode_effective_config(&config).expect("config"),
        )),
        selected_provider_plugin_id: Some("bcode.fake-provider".into()),
        selected_model_id: Some("fake-echo".into()),
        ..bcode_ipc::ClientRuntimeContext::default()
    };
    let client = BcodeClient::for_state_location(endpoint.clone(), &location)
        .with_runtime_context(Some(context));
    let mut static_plugins = vec![bcode_plugin::StaticBundledPlugin::from_definition(
        include_str!("../../../../../plugins/sdk-session-import-plugin/bcode-plugin.toml"),
        bcode_sdk_session_import_plugin::plugin_definition,
    )];
    if provider {
        static_plugins.push(bcode_plugin::StaticBundledPlugin::from_definition(
            include_str!("../../../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
            bcode_fake_provider_plugin::plugin_definition,
        ));
    }
    static_plugins.extend(extra.into_iter().map(|(plugin, _)| plugin));
    let plugins =
        bcode_server::load_embedded_plugins(&selection, &static_plugins).expect("plugins");
    let shutdown = bcode_agent_runtime::CancellationToken::new();
    let server = tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            let result = bcode_server::run_embedded_with_locations_and_shutdown(
                endpoint,
                config,
                plugins,
                bcode_model_catalog::ModelCatalogResolver::embedded(),
                ids,
                shutdown,
                Some(locations),
            )
            .await;
            if let Err(error) = result {
                eprintln!("embedded daemon failed: {error}");
            }
        }
    });
    tokio::time::timeout(WAIT, async {
        while client.ping().await.is_err() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("daemon answers");
    Served {
        client,
        shutdown,
        server,
    }
}

pub fn options(versions: VersionRange) -> BridgeOptions {
    BridgeOptions {
        versions,
        bcode_version: "test".into(),
        executable: "/opt/bcode/bin/bcode".into(),
    }
}

/// Serve a bridge for `daemon` that accepts `bridge_versions`, and connect an application that
/// speaks `app_versions`.
pub async fn connect(
    daemon: &Daemon,
    bridge_versions: VersionRange,
    app_versions: VersionRange,
) -> Result<(BridgeClient, BridgeEvents), bcode_session_bridge::BridgeClientError> {
    let (app_side, bridge_side) = tokio::io::duplex(1024 * 1024);
    let (bridge_read, bridge_write) = tokio::io::split(bridge_side);
    tokio::spawn(serve(
        bridge_read,
        bridge_write,
        daemon.client.clone(),
        options(bridge_versions),
    ));
    let (app_read, app_write) = tokio::io::split(app_side);
    BridgeClient::connect(app_read, app_write, "test-app", app_versions).await
}

pub async fn bridge(daemon: &Daemon) -> (BridgeClient, BridgeEvents) {
    connect(daemon, VersionRange::supported(), VersionRange::supported())
        .await
        .expect("bridge")
}

/// The next event matching `select`, skipping others.
pub async fn next_event<T>(
    events: &mut BridgeEvents,
    mut select: impl FnMut(BridgeEvent) -> Option<T>,
) -> T {
    tokio::time::timeout(WAIT, async {
        loop {
            let event = events.recv().await.expect("bridge open");
            if let Some(selected) = select(event) {
                return selected;
            }
        }
    })
    .await
    .expect("event arrives")
}

pub async fn invocation(events: &mut BridgeEvents) -> ToolInvocation {
    next_event(events, |event| match event {
        BridgeEvent::ToolInvoke(invocation) => Some(invocation),
        _ => None,
    })
    .await
}
