#![cfg(all(unix, feature = "renderer-html-actix"))]
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! End-to-end verification of web session controls, slash commands, terminal <-> web model sync,
//! server session-requirement refusal, browser control fencing, and real headless Chrome browser
//! execution against a real isolated daemon.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use bcode_client::BcodeClient;
use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandExecution, CommandList, CommandOwner,
    CommandSessionRequirement, CommandSurface, CommandWorkspaceRequirement, InvokeCommandRequest,
    InvokeCommandResponse, SlashCommandContribution,
};
use bcode_hyperchad::HyperChadAppState;
use bcode_plugin_sdk::__shared::author::{self, Call, Declarations, Plugin};
use bcode_plugin_sdk::activation;
use bcode_session_models::{SessionEventKind, SessionId};
use bcode_session_view::{SessionView, execute_session_view_action};
use bcode_session_view_models::SessionViewAction;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::time::Instant;

type TestResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const TOKEN: &str = "web-controls-e2e-token";
const PATIENCE: Duration = Duration::from_secs(120);

const COMMANDS_FIXTURE_MANIFEST: &str = r#"
id = "test.web-commands"
name = "Web commands fixture"
version = "0.0.1"
[[services]]
interface_id = "commands/v1"
invocation_operations = ["invoke"]
[runtime]
type = "native"
abi_version = 5
library = "libtest_web_commands.dylib"
"#;

const EXTERNAL_PROVIDER_MANIFEST: &str = r#"
id = "test.external-provider"
name = "External Fixture Provider"
version = "0.0.1"
[[services]]
interface_id = "model-provider/v1"
name = "External Fixture Provider"
[runtime]
type = "native"
abi_version = 5
library = "libtest_external_provider.dylib"
"#;

fn external_source(
    source_id: &str,
    application: &str,
    path: &str,
) -> bcode_provider_auth_models::external::AuthExternalSource {
    use bcode_provider_auth_models::external::{
        AuthExternalCredential, AuthExternalLocation, AuthExternalSource, AuthLiteralTokenPolicy,
    };
    AuthExternalSource {
        source_id: source_id.into(),
        application: application.into(),
        method_id: "api_key".into(),
        location: AuthExternalLocation {
            relative_path: path.into(),
            root_override: None,
        },
        discriminator: Some(("/type".into(), "api".into())),
        required_absent_pointers: vec![],
        credentials: vec![AuthExternalCredential {
            credential_id: "api_key".into(),
            pointer: "/key".into(),
            optional: false,
        }],
        account_pointer: None,
        literal_policy: AuthLiteralTokenPolicy {
            reject_command_prefix: false,
            reject_dollar_expansions: false,
            reject_whitespace_or_control: true,
            reject_environment_identifier: false,
        },
        expiry: None,
    }
}

fn external_auth_declaration() -> bcode_provider_auth_models::AuthProviderContribution {
    use bcode_provider_auth_models::{
        AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION, AuthMethodContribution,
        AuthProviderContribution, AuthProviderPurpose, AuthSecretField, AuthSecretValidation,
    };
    AuthProviderContribution {
        purpose: AuthProviderPurpose::Bcode,
        schema_version: AUTH_PROVIDER_CONTRIBUTION_SCHEMA_VERSION,
        provider_id: "external-fixture".into(),
        display_name: "External Fixture".into(),
        methods: vec![AuthMethodContribution::SecretFields {
            method_id: "api_key".into(),
            display_name: "API Key".into(),
            supports_verification: false,
            supports_revocation: false,
            fields: vec![AuthSecretField {
                credential_id: "api_key".into(),
                prompt: "Key".into(),
                storage_key: "KEY".into(),
                optional: false,
                invocation_env: vec![],
                validation: AuthSecretValidation::default(),
                discovery_sources: vec![],
            }],
        }],
        external_sources: vec![
            external_source("conn-alpha", "Connection Alpha", ".conn-alpha/auth.json"),
            external_source("conn-beta", "Connection Beta", ".conn-beta/auth.json"),
        ],
    }
}

#[derive(Default)]
struct ExternalProviderPlugin;

impl Plugin for ExternalProviderPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_model::contract::v1::ModelProvider>()
            .extend::<activation::point::Point>();
    }
}

impl activation::point::Behavior for ExternalProviderPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        std::future::ready(activation::contributions(
            &[],
            &[external_auth_declaration()],
        ))
    }
}

impl bcode_model::contract::v1::ModelProvider for ExternalProviderPlugin {
    fn capabilities(
        &self,
        _cx: &Call,
        _request: bcode_model::ProviderCapabilitiesRequest,
    ) -> impl Future<Output = author::Result<bcode_model::ProviderCapabilities>> + Send {
        std::future::ready(Ok(serde_json::from_value(serde_json::json!({
            "provider_id": "external-fixture",
            "display_name": "External Fixture Provider",
            "capabilities": [],
            "feature_support": bcode_model::ModelFeatureSupport::default(),
        }))
        .unwrap()))
    }

    fn models(
        &self,
        _cx: &Call,
        _request: bcode_model::ModelListRequest,
    ) -> impl Future<Output = author::Result<bcode_model::ModelList>> + Send {
        std::future::ready(Ok(serde_json::from_value(serde_json::json!({
            "models": [{
                "model_id": "shared-model",
                "display_name": "Shared Model",
                "capabilities": [],
                "feature_support": bcode_model::ModelFeatureSupport::default(),
            }]
        }))
        .unwrap()))
    }

    fn validate_config(
        &self,
        _cx: &Call,
        _request: bcode_model::ValidateConfigRequest,
    ) -> impl Future<Output = author::Result<bcode_model::ValidateConfigResponse>> + Send {
        std::future::ready(Err(bcode_plugin_sdk::model_provider_service::unsupported()))
    }

    fn startup_model_choices(
        &self,
        _cx: &Call,
        _request: bcode_model::StartupRecommendationRequest,
    ) -> impl Future<Output = author::Result<bcode_model::StartupModelChoicesResponse>> + Send {
        std::future::ready(Ok(bcode_model::StartupModelChoicesResponse {
            choices: vec![bcode_model::StartupRecommendation {
                provider_plugin_id: "test.external-provider".into(),
                model_id: "shared-model".into(),
                settings: BTreeMap::new(),
            }],
            routing_settings: Vec::new(),
        }))
    }

    fn run_turn(
        &self,
        _cx: &Call,
        _request: bcode_model::ModelTurnRequest,
        _events: bcode_plugin_sdk::__shared::typed_dispatch::TypedServiceEventSink<
            bcode_model::ProviderTurnEvent,
        >,
        _cancellation: bcode_plugin_sdk::__shared::ServiceCancellation,
    ) -> impl Future<Output = author::Result<bcode_model::RunTurnResponse>> + Send {
        std::future::ready(Ok(bcode_model::RunTurnResponse::stopped(
            bcode_model::StopReason::EndTurn,
        )))
    }

    bcode_plugin_sdk::unsupported_model_operations!(
        startup_readiness,
        startup_recommendation,
        history_capabilities,
        list_history_page,
        load_history_snapshot,
        context_management_capabilities,
        compact_context,
        verify_image_upload,
        verify_model,
        native_web_search,
        auth_usage,
        auth_prime,
        auth_reset_credits,
        auth_reset_credit_consume,
        normalize_usage,
    );
}

fn external_provider_definition() -> bcode_plugin_sdk::__shared::definition::PluginDefinition {
    static SERVICES: &[bcode_plugin_sdk::__shared::ServiceInterfaceDescriptor] =
        &[bcode_model::contract::SERVICE_DESCRIPTOR];
    static PACKAGES: &[&str] = &[bcode_model::bpdl::SERVICE_PACKAGES];
    bcode_plugin_sdk::definition::declared_plugin_definition::<ExternalProviderPlugin>(
        EXTERNAL_PROVIDER_MANIFEST,
        SERVICES,
        PACKAGES,
    )
    .expect("external provider fixture definition")
}

#[derive(Default)]
struct WebCommandsPlugin;

impl Plugin for WebCommandsPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_command::contract::v1::Commands>()
            .extend::<activation::point::Point>();
    }
}

impl activation::point::Behavior for WebCommandsPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<activation::ActivationContributions>> + Send {
        let make =
            |id: &str, session: CommandSessionRequirement, takes_args: bool| CommandContribution {
                id: id.to_owned(),
                title: id.to_owned(),
                description: Some(format!("Fixture command {id}")),
                category: None,
                surfaces: BTreeSet::from([CommandSurface::Slash]),
                slash: Some(SlashCommandContribution {
                    name: id.to_owned(),
                    aliases: BTreeSet::new(),
                }),
                arguments: if takes_args {
                    vec![bcode_command::CommandArgumentContribution {
                        name: bcode_command::arguments::RAW_ARGUMENTS.to_owned(),
                        kind: bcode_command::CommandArgumentKind::String,
                        required: false,
                        description: Some("text".to_owned()),
                    }]
                } else {
                    Vec::new()
                },
                session,
                execution: CommandExecution::Normal,
                caller_execution: false,
                workspace: CommandWorkspaceRequirement::None,
                owner: CommandOwner::Plugin {
                    plugin_id: "test.web-commands".to_owned(),
                },
                action: CommandAction::Plugin {
                    plugin_id: "test.web-commands".to_owned(),
                    command_id: id.to_owned(),
                },
            };
        let contributions = vec![
            make("ping", CommandSessionRequirement::Required, true),
            make("only-tui", CommandSessionRequirement::Required, false),
            make(
                "bad-model-effect",
                CommandSessionRequirement::Required,
                false,
            ),
            make("open-other", CommandSessionRequirement::Required, false),
            make("no-session", CommandSessionRequirement::Absent, false),
        ];
        std::future::ready(activation::contributions(&contributions, &[]))
    }
}

impl bcode_command::contract::v1::Commands for WebCommandsPlugin {
    fn list(&self, _cx: &Call) -> impl Future<Output = author::Result<CommandList>> + Send {
        std::future::ready(Ok(CommandList {
            commands: Vec::new(),
        }))
    }

    fn invoke(
        &self,
        _cx: &Call,
        request: InvokeCommandRequest,
    ) -> impl Future<Output = author::Result<InvokeCommandResponse>> + Send {
        let response = match request.command_id.as_str() {
            "ping" => {
                let raw = request
                    .args
                    .get(bcode_command::arguments::RAW_ARGUMENTS)
                    .map_or("world", String::as_str);
                let mut response = InvokeCommandResponse::new(true, Some(format!("pong: {raw}")));
                response.effects.push(CommandEffect::CopyText {
                    text: format!("copied:{raw}"),
                });
                response
            }
            "only-tui" => {
                let mut response = InvokeCommandResponse::new(true, None);
                response.effects.push(CommandEffect::OpenPluginSurface {
                    surface_kind: "demo-tui-screen".to_owned(),
                    instance_id: "demo".to_owned(),
                    options: serde_json::Value::Null,
                });
                response
            }
            "bad-model-effect" => {
                let mut response =
                    InvokeCommandResponse::new(true, Some("requested invalid model".into()));
                response.updated_provider = Some("bcode.nonexistent-provider".to_owned());
                response.updated_model = Some("nonexistent-model".to_owned());
                response
            }
            "open-other" => {
                let mut response = InvokeCommandResponse::new(true, None);
                response.effects.push(CommandEffect::open_session(
                    SessionId::new(),
                    bcode_command::SessionOpenFocus::Default,
                ));
                response
            }
            "no-session" => InvokeCommandResponse::new(true, Some("ran without session".into())),
            other => InvokeCommandResponse::new(false, Some(format!("unknown {other}"))),
        };
        std::future::ready(Ok(response))
    }
}

fn web_commands_definition() -> bcode_plugin_sdk::__shared::definition::PluginDefinition {
    static SERVICES: &[bcode_plugin_sdk::__shared::ServiceInterfaceDescriptor] =
        &[bcode_command::contract::SERVICE_DESCRIPTOR];
    static PACKAGES: &[&str] = &[bcode_command::bpdl::SERVICE_PACKAGES];
    bcode_plugin_sdk::definition::declared_plugin_definition::<WebCommandsPlugin>(
        COMMANDS_FIXTURE_MANIFEST,
        SERVICES,
        PACKAGES,
    )
    .expect("web commands fixture definition")
}

fn config() -> bcode_config::BcodeConfig {
    let mut config = bcode_config::BcodeConfig::default();
    config.model.provider_plugin_id = Some("bcode.fake-provider".into());
    config.model.model_id = Some("fake-echo".into());
    config.skills.enabled = false;
    config.model.prompt_cache.mode =
        serde_json::from_value(serde_json::json!("off")).expect("prompt cache mode");
    config
}

fn plugin_ids() -> Vec<String> {
    vec![
        "bcode.fake-provider".into(),
        "bcode.default-agents".into(),
        "test.web-commands".into(),
        "test.external-provider".into(),
    ]
}

fn plugins(config: &bcode_config::BcodeConfig) -> TestResult<bcode_plugin::PluginRuntimeHost> {
    Ok(bcode_server::load_embedded_plugins(
        &bcode_config::plugin_selection_with_default_plugin_ids(config, plugin_ids()),
        &[
            bcode_plugin::StaticBundledPlugin::from_definition(
                include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
                bcode_fake_provider_plugin::plugin_definition,
            ),
            bcode_plugin::StaticBundledPlugin::from_definition(
                include_str!("../../../plugins/default-agents-plugin/bcode-plugin.toml"),
                bcode_default_agents_plugin::plugin_definition,
            ),
            bcode_plugin::StaticBundledPlugin::from_definition(
                COMMANDS_FIXTURE_MANIFEST,
                web_commands_definition,
            ),
            bcode_plugin::StaticBundledPlugin::from_definition(
                EXTERNAL_PROVIDER_MANIFEST,
                external_provider_definition,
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
#[ignore = "daemon process of web_controls_e2e"]
async fn controls_daemon_child() -> TestResult<()> {
    let root =
        PathBuf::from(std::env::var_os("BCODE_WEB_CONTROLS_E2E_ROOT").ok_or("root required")?);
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
            Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "controls_daemon_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("BCODE_WEB_CONTROLS_E2E_ROOT", root)
                .env("HOME", root)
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

struct Fixture {
    _daemon: Daemon,
    client: BcodeClient,
    address: SocketAddr,
    root: tempfile::TempDir,
}

impl Fixture {
    async fn start() -> TestResult<Self> {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        std::fs::create_dir(root.path().join("state"))?;
        std::fs::create_dir(root.path().join("ipc"))?;
        std::fs::create_dir(root.path().join(".conn-alpha"))?;
        std::fs::create_dir(root.path().join(".conn-beta"))?;
        std::fs::write(
            root.path().join(".conn-alpha/auth.json"),
            r#"{"type":"api","key":"alpha-secret-token"}"#,
        )?;
        std::fs::write(
            root.path().join(".conn-beta/auth.json"),
            r#"{"type":"api","key":"beta-secret-token"}"#,
        )?;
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
            working_directory: Some(root.path().canonicalize()?),
            effective_config_toml: Some(Box::new(bcode_config::encode_effective_config(&config)?)),
            selected_provider_plugin_id: selection.provider_plugin_id,
            selected_model_id: selection.model_id,
            requested_model_id: selection.selected_model_id,
            provider_context,
            ..bcode_ipc::ClientRuntimeContext::default()
        }));
        let daemon = Daemon::spawn(root.path())?;
        let deadline = Instant::now() + PATIENCE;
        while let Err(error) = client.verified_server_status().await {
            if Instant::now() >= deadline {
                return Err(format!("daemon never became ready: {error}").into());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let state = HyperChadAppState::new_in_working_directory(
            client.clone(),
            TOKEN,
            root.path().canonicalize()?,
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
        std::thread::spawn(move || {
            let _runtime = runtime;
            app.handle_serve().map_err(|error| error.to_string())
        });
        let address = tokio::task::spawn_blocking(move || address.recv_timeout(PATIENCE)).await??;
        Ok(Self {
            _daemon: daemon,
            client,
            address,
            root,
        })
    }

    async fn create_session(&self, name: &str) -> TestResult<SessionId> {
        Ok(self
            .client
            .create_session_in_working_directory(
                Some(name.to_owned()),
                self.root.path().canonicalize()?,
            )
            .await?
            .id)
    }
}

async fn http_request(
    address: SocketAddr,
    method: &str,
    target: &str,
    content_type: Option<&str>,
    body: &str,
) -> TestResult<(String, String)> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    let ct_header = content_type.map_or_else(String::new, |ct| format!("Content-Type: {ct}\r\n"));
    let request = format!(
        "{method} {target} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nOrigin: http://{address}\r\n{ct_header}Content-Length: {}\r\n\r\n{body}",
        body.len(),
    );
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let response = String::from_utf8(raw)?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    Ok((head.to_owned(), decode_http_body(head, body)))
}

fn decode_http_body(head: &str, body: &str) -> String {
    if !head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        return body.to_owned();
    }
    let mut remaining = body;
    let mut out = String::new();
    while let Some((size_hex, rest)) = remaining.split_once("\r\n") {
        let Ok(size) = usize::from_str_radix(size_hex.trim(), 16) else {
            break;
        };
        if size == 0 {
            break;
        }
        let Some(chunk) = rest.get(..size) else {
            break;
        };
        out.push_str(chunk);
        remaining = rest.get(size + 2..).unwrap_or("");
    }
    out
}

async fn get_json(address: SocketAddr, path: &str) -> TestResult<serde_json::Value> {
    let (_, body) = http_request(address, "GET", path, None, "").await?;
    Ok(serde_json::from_str(&body)?)
}

async fn post_json(
    address: SocketAddr,
    path: &str,
    payload: &serde_json::Value,
) -> TestResult<serde_json::Value> {
    let (_, body) = http_request(
        address,
        "POST",
        path,
        Some("application/json"),
        &payload.to_string(),
    )
    .await?;
    Ok(serde_json::from_str(&body)?)
}

async fn post_form(address: SocketAddr, path: &str, fields: &[(&str, &str)]) -> TestResult<String> {
    let encoded: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields.iter().copied())
        .finish();
    let (_, body) = http_request(
        address,
        "POST",
        path,
        Some("application/x-www-form-urlencoded"),
        &encoded,
    )
    .await?;
    Ok(body)
}

async fn verify_html_controls_rendered(
    address: SocketAddr,
    session_id: SessionId,
) -> TestResult<()> {
    let (_, html) = http_request(
        address,
        "GET",
        &format!("/session/{session_id}?token={TOKEN}"),
        None,
        "",
    )
    .await?;
    for id in [
        "session-model-select",
        "session-agent-select",
        "session-effort-select",
        "session-rename-input",
        "session-compact-submit",
        "/ping",
    ] {
        assert!(html.contains(id), "expected {id} in HTML page");
    }
    assert!(
        !html.contains("/no-session"),
        "Absent-session command must not be offered in web session"
    );
    Ok(())
}

async fn verify_bidirectional_model_sync(
    fixture: &Fixture,
    session_id: SessionId,
) -> TestResult<()> {
    let mut terminal_conn = fixture.client.connect("terminal-sync-test").await?;
    let attached = terminal_conn
        .attach_session_recent_with_input_history(session_id, 64)
        .await?;
    let mut terminal_view = SessionView::new();
    terminal_view.apply_history(&attached.history);

    let obs = get_json(
        fixture.address,
        &format!("/api/session-view/{session_id}?token={TOKEN}"),
    )
    .await?;
    let models = obs["controls"]["models"].as_array().ok_or("models array")?;
    let target_model = models
        .iter()
        .find(|m| {
            m["available"] == true && m["model_id"].as_str().is_some_and(|id| id != "fake-echo")
        })
        .ok_or("expected second available model on fake-provider")?;
    let target_provider = target_model["provider_plugin_id"]
        .as_str()
        .ok_or("provider_plugin_id")?
        .to_owned();
    let target_model_id = target_model["model_id"]
        .as_str()
        .ok_or("model_id")?
        .to_owned();

    let selection_key = format!("{target_provider}\x1f{target_model_id}\x1f\x1f");
    let _ = post_form(
        fixture.address,
        &format!("/actions/set-model?token={TOKEN}"),
        &[
            ("session_id", &session_id.to_string()),
            ("selection", &selection_key),
        ],
    )
    .await?;
    let terminal_saw_model = tokio::time::timeout(Duration::from_secs(10), async {
        while let Ok(event) = terminal_conn.recv_event().await {
            if let bcode_ipc::Event::Session(session_event) = &event {
                terminal_view.apply_event(session_event);
                if let SessionEventKind::ModelChanged { model, .. } = &session_event.kind
                    && model == &target_model_id
                {
                    return true;
                }
            }
        }
        false
    })
    .await?;
    assert!(
        terminal_saw_model,
        "terminal attached to the same session must observe model changed in web"
    );

    execute_session_view_action(
        &fixture.client,
        SessionViewAction::SetModel {
            session_id,
            provider_plugin_id: Some("bcode.fake-provider".into()),
            model_id: "fake-echo".into(),
            external_auth_binding: None,
        },
    )
    .await?;
    let obs_after_terminal = get_json(
        fixture.address,
        &format!("/api/session-view/{session_id}?token={TOKEN}"),
    )
    .await?;
    assert_eq!(
        obs_after_terminal["snapshot"]["runtime"]["requested_model_id"],
        "fake-echo"
    );
    let (_, html_after_terminal) = http_request(
        fixture.address,
        "GET",
        &format!("/session/{session_id}?token={TOKEN}"),
        None,
        "",
    )
    .await?;
    assert!(html_after_terminal.contains("fake-echo"));
    Ok(())
}

async fn send_fenced_control(
    address: SocketAddr,
    session_id: SessionId,
    action: serde_json::Value,
) -> TestResult<(serde_json::Value, serde_json::Value)> {
    let obs = get_json(
        address,
        &format!("/api/session-view/{session_id}?token={TOKEN}"),
    )
    .await?;
    let res = post_json(
        address,
        &format!("/api/session-view/control?token={TOKEN}"),
        &serde_json::json!({
            "session_id": session_id,
            "epoch": obs["epoch"],
            "revision": obs["revision"],
            "action": action,
        }),
    )
    .await?;
    Ok((obs, res))
}

async fn verify_browser_api_controls_and_fencing(
    address: SocketAddr,
    session_id: SessionId,
) -> TestResult<()> {
    let (_, rejected_model) = send_fenced_control(
        address,
        session_id,
        serde_json::json!({
            "type": "set_model",
            "provider_plugin_id": "bcode.fake-provider",
            "model_id": "nonexistent-model"
        }),
    )
    .await?;
    assert_eq!(rejected_model["error"], "stale_control");

    let (_, res) = send_fenced_control(
        address,
        session_id,
        serde_json::json!({"type": "set_agent", "agent_id": "plan"}),
    )
    .await?;
    assert_eq!(res["outcome"]["type"], "none");

    let (obs, res) = send_fenced_control(
        address,
        session_id,
        serde_json::json!({"type": "set_reasoning", "effort": "high"}),
    )
    .await?;
    assert_eq!(obs["snapshot"]["runtime"]["agent_id"], "plan");
    assert_eq!(res["outcome"]["type"], "none");

    let (obs, res) = send_fenced_control(
        address,
        session_id,
        serde_json::json!({"type": "rename_session", "name": "Renamed From Web"}),
    )
    .await?;
    assert_eq!(obs["snapshot"]["runtime"]["reasoning_effort"], "high");
    assert_eq!(res["outcome"]["type"], "session_renamed");

    let (obs, res) = send_fenced_control(
        address,
        session_id,
        serde_json::json!({"type": "compact_context"}),
    )
    .await?;
    assert_eq!(obs["snapshot"]["title"], "Renamed From Web");
    assert_eq!(res["outcome"]["type"], "context_compacted");
    Ok(())
}

async fn verify_plugin_and_terminal_only_commands(
    address: SocketAddr,
    session_id: SessionId,
) -> TestResult<()> {
    let (_, res) = send_fenced_control(
        address,
        session_id,
        serde_json::json!({"type": "run_command", "input": "/ping from-web"}),
    )
    .await?;
    assert_eq!(res["command"]["success"], true);
    assert!(
        res["command"]["message"]
            .as_str()
            .ok_or("command message")?
            .contains("pong: from-web"),
        "{res}"
    );
    assert_eq!(res["command"]["clipboard"], "copied:from-web");

    let (_, res) = send_fenced_control(
        address,
        session_id,
        serde_json::json!({"type": "run_command", "input": "/only-tui"}),
    )
    .await?;
    assert_eq!(res["command"]["needs_terminal"], true);

    let (_, res) = send_fenced_control(
        address,
        session_id,
        serde_json::json!({"type": "run_command", "input": "/bad-model-effect"}),
    )
    .await?;
    assert_eq!(
        res["command"]["success"], false,
        "failed plugin model update must not report success: {res}"
    );

    let (_, res) = send_fenced_control(
        address,
        session_id,
        serde_json::json!({"type": "run_command", "input": "/open-other"}),
    )
    .await?;
    assert_eq!(res["command"]["success"], false, "{res}");
    assert_eq!(
        res["command"]["needs_terminal"], true,
        "OpenSession without web navigation must report needs_terminal: {res}"
    );

    let theme_html = post_form(
        address,
        &format!("/actions/submit-message?token={TOKEN}"),
        &[
            ("session_id", &session_id.to_string()),
            ("submission_id", &SessionId::new().to_string()),
            ("text", "/theme"),
            ("placement", "steering"),
        ],
    )
    .await?;
    assert!(
        theme_html.to_ascii_lowercase().contains("terminal"),
        "expected terminal-only notice for /theme"
    );
    Ok(())
}

async fn verify_thinking_subcommands_and_summary_preservation(
    fixture: &Fixture,
    session_id: SessionId,
) -> TestResult<()> {
    for dialog_only in ["/thinking", "/thinking effort", "/thinking summary"] {
        let (_, res) = send_fenced_control(
            fixture.address,
            session_id,
            serde_json::json!({"type": "run_command", "input": dialog_only}),
        )
        .await?;
        assert_eq!(
            res["command"]["needs_terminal"], true,
            "{dialog_only} must report needs_terminal: {res}"
        );
    }

    // Set non-default summary via /thinking summary detailed -> preserves effort (high).
    let (_, res) = send_fenced_control(
        fixture.address,
        session_id,
        serde_json::json!({"type": "run_command", "input": "/thinking summary detailed"}),
    )
    .await?;
    assert_eq!(res["command"]["success"], true, "{res}");
    let status = fixture.client.session_model_status(session_id).await?;
    assert_eq!(status.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(status.reasoning_summary.as_deref(), Some("detailed"));

    // Changing effort via browser API control MUST preserve reasoning_summary.
    let (_, res) = send_fenced_control(
        fixture.address,
        session_id,
        serde_json::json!({"type": "set_reasoning", "effort": "low"}),
    )
    .await?;
    assert_eq!(res["outcome"]["type"], "none");
    let status = fixture.client.session_model_status(session_id).await?;
    assert_eq!(status.reasoning_effort.as_deref(), Some("low"));
    assert_eq!(
        status.reasoning_summary.as_deref(),
        Some("detailed"),
        "browser API set_reasoning must preserve reasoning_summary"
    );

    // Changing effort via HTML form MUST also preserve reasoning_summary.
    let _ = post_form(
        fixture.address,
        &format!("/actions/set-reasoning?token={TOKEN}"),
        &[
            ("session_id", &session_id.to_string()),
            ("effort", "medium"),
        ],
    )
    .await?;
    let status = fixture.client.session_model_status(session_id).await?;
    assert_eq!(status.reasoning_effort.as_deref(), Some("medium"));
    assert_eq!(status.reasoning_summary.as_deref(), Some("detailed"));
    Ok(())
}

async fn wait_for_external_connection_choices(
    address: SocketAddr,
    session_id: SessionId,
    alpha: &str,
    beta: &str,
) -> TestResult<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let obs = get_json(
            address,
            &format!("/api/session-view/{session_id}?token={TOKEN}"),
        )
        .await?;
        let models = obs["controls"]["models"].as_array().ok_or("models array")?;
        let has_binding = |binding: &str| {
            models.iter().any(|m| {
                m["provider_plugin_id"] == "test.external-provider"
                    && m["model_id"] == "shared-model"
                    && m["external_auth_binding"] == binding
                    && m["available"] == true
            })
        };
        if has_binding(alpha) && has_binding(beta) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(format!("expected both external auth connections ({alpha}, {beta}) in controls").into())
}

async fn verify_external_connection_models_and_terminal_sync(
    fixture: &Fixture,
    session_id: SessionId,
) -> TestResult<()> {
    use bcode_provider_auth_models::external::ExternalAuthApplication as _;

    let candidates = fixture.client.discover_external_auth().await?;
    assert!(
        candidates.len() >= 2,
        "expected two external auth candidates, found {candidates:?}"
    );
    let mut grants = Vec::new();
    for candidate in candidates {
        grants.push(fixture.client.approve_external_auth(candidate).await?);
    }
    let alpha = grants[0].binding_id.clone();
    let beta = grants[1].binding_id.clone();
    assert_ne!(alpha, beta);
    wait_for_external_connection_choices(fixture.address, session_id, &alpha, &beta).await?;

    // Select connection alpha from web API -> verify alpha is marked current.
    let (_, res) = send_fenced_control(
        fixture.address,
        session_id,
        serde_json::json!({
            "type": "set_model",
            "provider_plugin_id": "test.external-provider",
            "model_id": "shared-model",
            "external_auth_binding": alpha,
        }),
    )
    .await?;
    assert_eq!(res["outcome"]["type"], "none", "{res}");
    let obs = get_json(
        fixture.address,
        &format!("/api/session-view/{session_id}?token={TOKEN}"),
    )
    .await?;
    let models = obs["controls"]["models"].as_array().ok_or("models array")?;
    assert!(
        models
            .iter()
            .any(|m| m["external_auth_binding"] == alpha && m["current"] == true)
    );
    assert!(
        models
            .iter()
            .any(|m| m["external_auth_binding"] == beta && m["current"] == false)
    );

    // Switch to connection beta from terminal -> verify web reflects beta as current.
    execute_session_view_action(
        &fixture.client,
        SessionViewAction::SetModel {
            session_id,
            provider_plugin_id: Some("test.external-provider".into()),
            model_id: "shared-model".into(),
            external_auth_binding: Some(beta.clone()),
        },
    )
    .await?;
    let obs = get_json(
        fixture.address,
        &format!("/api/session-view/{session_id}?token={TOKEN}"),
    )
    .await?;
    let models = obs["controls"]["models"].as_array().ok_or("models array")?;
    assert!(
        models
            .iter()
            .any(|m| m["external_auth_binding"] == beta && m["current"] == true)
    );
    assert!(
        models
            .iter()
            .any(|m| m["external_auth_binding"] == alpha && m["current"] == false)
    );

    // Switch back to fake-echo for subsequent checks.
    execute_session_view_action(
        &fixture.client,
        SessionViewAction::SetModel {
            session_id,
            provider_plugin_id: Some("bcode.fake-provider".into()),
            model_id: "fake-echo".into(),
            external_auth_binding: None,
        },
    )
    .await?;
    Ok(())
}

async fn verify_unknown_slash_confirmation_flow(
    fixture: &Fixture,
    session_id: SessionId,
) -> TestResult<()> {
    // Bare "/" and "/ some text" must BOTH require confirmation and never reach the model.
    for slash_text in ["/", "/ some text"] {
        let html = post_form(
            fixture.address,
            &format!("/actions/submit-message?token={TOKEN}"),
            &[
                ("session_id", &session_id.to_string()),
                ("submission_id", &SessionId::new().to_string()),
                ("text", slash_text),
                ("placement", "steering"),
            ],
        )
        .await?;
        assert!(
            html.contains("slash-confirmation-panel"),
            "{slash_text:?} must ask for confirmation before sending"
        );
    }

    let sub_id = SessionId::new().to_string();
    let unknown_html = post_form(
        fixture.address,
        &format!("/actions/submit-message?token={TOKEN}"),
        &[
            ("session_id", &session_id.to_string()),
            ("submission_id", &sub_id),
            ("text", "/unknown-cmd hello"),
            ("placement", "steering"),
        ],
    )
    .await?;
    assert!(
        unknown_html.contains("slash-confirmation-panel"),
        "unknown slash command must ask for confirmation"
    );
    let mut inspect_conn = fixture.client.connect("inspect-before-confirm").await?;
    let history_before_confirm = inspect_conn
        .attach_session_recent_with_input_history(session_id, 64)
        .await?
        .history;
    assert!(
        !history_before_confirm.iter().any(|event| matches!(
            &event.kind,
            SessionEventKind::UserMessage { .. }
                | SessionEventKind::SubmissionAccepted { .. }
                | SessionEventKind::SubmissionActivated { .. }
        )),
        "no slash command or unconfirmed unknown slash should have been sent to the model"
    );

    let confirm_html = post_form(
        fixture.address,
        &format!("/actions/submit-message?token={TOKEN}"),
        &[
            ("session_id", &session_id.to_string()),
            ("submission_id", &sub_id),
            ("text", "/unknown-cmd hello"),
            ("placement", "steering"),
            ("confirm_unknown_slash", "true"),
        ],
    )
    .await?;
    assert!(
        !confirm_html.contains("slash-confirmation-panel"),
        "confirmed unknown slash must not re-prompt for confirmation: {confirm_html}"
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut saw_user_msg = false;
    while Instant::now() < deadline {
        let mut poll_conn = fixture.client.connect("inspect-after-confirm").await?;
        let history = poll_conn
            .attach_session_recent_with_input_history(session_id, 64)
            .await?
            .history;
        if history.iter().any(|event| {
            matches!(
                &event.kind,
                SessionEventKind::UserMessage { text, .. }
                    | SessionEventKind::SubmissionActivated { text, .. }
                    if text.contains("/unknown-cmd hello")
            )
        }) {
            saw_user_msg = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        saw_user_msg,
        "confirmed unknown slash text must be sent as a normal message; response was: {confirm_html}"
    );
    Ok(())
}

#[tokio::test]
async fn web_controls_commands_and_terminal_sync_end_to_end() -> TestResult<()> {
    let fixture = Fixture::start().await?;
    let session_id = fixture.create_session("Controls E2E").await?;
    verify_html_controls_rendered(fixture.address, session_id).await?;
    verify_bidirectional_model_sync(&fixture, session_id).await?;
    verify_browser_api_controls_and_fencing(fixture.address, session_id).await?;
    verify_thinking_subcommands_and_summary_preservation(&fixture, session_id).await?;
    verify_external_connection_models_and_terminal_sync(&fixture, session_id).await?;
    verify_plugin_and_terminal_only_commands(fixture.address, session_id).await?;
    verify_unknown_slash_confirmation_flow(&fixture, session_id).await?;
    Ok(())
}

const CHROME_CDP_DRIVER: &str = r#"
const { spawn } = require('node:child_process');
const chromePath = process.env.CHROME_PATH;
const targetUrl = process.env.TARGET_URL;
const userDataDir = process.env.CHROME_PROFILE;

const chrome = spawn(chromePath, [
  '--headless=new',
  '--no-sandbox',
  '--disable-gpu',
  '--disable-dev-shm-usage',
  '--remote-debugging-port=0',
  `--user-data-dir=${userDataDir}`,
  'about:blank',
], { stdio: ['ignore', 'pipe', 'pipe'] });

async function waitForWsUrl() {
  return await new Promise((resolve, reject) => {
    let stderr = '';
    const timer = setTimeout(() => reject(new Error('Chrome did not expose DevTools URL: ' + stderr)), 20000);
    chrome.stderr.on('data', chunk => {
      stderr += chunk.toString('utf8');
      const match = stderr.match(/DevTools listening on (ws:\/\/[^\s]+)/);
      if (match) {
        clearTimeout(timer);
        resolve(match[1]);
      }
    });
    chrome.on('exit', code => {
      clearTimeout(timer);
      reject(new Error(`Chrome exited early with ${code}: ${stderr}`));
    });
  });
}

async function run() {
  const browserWs = await waitForWsUrl();
  const baseUrl = browserWs.replace(/^ws:\/\//, 'http://').replace(/\/devtools\/.*$/, '');
  const targets = await (await fetch(`${baseUrl}/json/list`)).json();
  const page = targets.find(t => t.type === 'page') || targets[0];
  if (!page?.webSocketDebuggerUrl) throw new Error('No page target');

  const ws = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    ws.addEventListener('open', resolve, { once: true });
    ws.addEventListener('error', reject, { once: true });
  });

  let nextId = 1;
  const pending = new Map();
  ws.addEventListener('message', event => {
    const msg = JSON.parse(event.data);
    if (msg.id && pending.has(msg.id)) {
      const { resolve, reject } = pending.get(msg.id);
      pending.delete(msg.id);
      if (msg.error) reject(new Error(msg.error.message));
      else resolve(msg.result);
    }
  });
  const send = (method, params = {}) => new Promise((resolve, reject) => {
    const id = nextId++;
    pending.set(id, { resolve, reject });
    ws.send(JSON.stringify({ id, method, params }));
  });
  const evalJs = async expression => {
    const res = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
    if (res.exceptionDetails) throw new Error(res.exceptionDetails.text || JSON.stringify(res.exceptionDetails));
    return res.result?.value;
  };
  const waitFor = async (predicate, label, timeoutMs = 15000) => {
    const start = Date.now();
    while (Date.now() - start < timeoutMs) {
      if (await evalJs(predicate)) return;
      await new Promise(r => setTimeout(r, 100));
    }
    const text = await evalJs('document.body.innerText');
    throw new Error(`Timed out waiting for ${label}. Body:\n${text.slice(0, 1200)}`);
  };

  await send('Page.enable');
  await send('Page.navigate', { url: targetUrl });
  await waitFor(`Boolean(document.getElementById('session-model-select'))`, 'session controls panel');

  // 1. Change model in real Chrome DOM to fake-cache-explicit (which has no reasoning effort),
  //    verify runtime summary updates and unavailable reasoning effort reason is displayed.
  const switchedTo = await evalJs(`(() => {
    const select = document.getElementById('session-model-select');
    const opt = Array.from(select.options).find(o => !o.disabled && o.value.includes('fake-cache-explicit'));
    if (!opt) return null;
    select.value = opt.value;
    document.getElementById('session-model-submit').click();
    return opt.value;
  })()`);
  if (!switchedTo) throw new Error('Expected fake-cache-explicit option');
  await waitFor(`document.getElementById('runtime-summary')?.innerText.includes('fake-cache-explicit')`, 'model switched to fake-cache-explicit');
  await waitFor(`Boolean(document.getElementById('session-effort-unavailable'))`, 'effort unavailable reason shown');

  // Switch back to fake-echo so reasoning effort choices are available, then set effort to high.
  await evalJs(`(() => {
    const select = document.getElementById('session-model-select');
    const opt = Array.from(select.options).find(o => !o.disabled && o.value.includes('fake-echo'));
    select.value = opt.value;
    document.getElementById('session-model-submit').click();
  })()`);
  await waitFor(`document.getElementById('runtime-summary')?.innerText.includes('fake-echo') && Boolean(document.getElementById('session-effort-select'))`, 'model switched back to fake-echo with effort select');

  // 2. Change agent to plan.
  await evalJs(`(() => {
    const select = document.getElementById('session-agent-select');
    select.value = 'plan';
    document.getElementById('session-agent-submit').click();
  })()`);
  await waitFor(`document.getElementById('runtime-summary')?.innerText.includes('agent plan')`, 'agent switched to plan');

  // 3. Change reasoning effort to high.
  await evalJs(`(() => {
    const select = document.getElementById('session-effort-select');
    select.value = 'high';
    document.getElementById('session-effort-submit').click();
  })()`);
  await waitFor(`document.getElementById('runtime-summary')?.innerText.includes('effort high')`, 'effort switched to high');

  // 4. Rename session, then wait for external rename from a second client to refresh the input via SSE.
  await evalJs(`(() => {
    const input = document.getElementById('session-rename-input');
    input.value = 'Renamed In Chrome';
    document.getElementById('session-rename-submit').click();
  })()`);
  await waitFor(`document.body.innerText.includes('Renamed In Chrome')`, 'renamed title');
  await waitFor(`document.getElementById('session-rename-input')?.value === 'Renamed By Terminal'`, 'external rename reflected in rename input');

  // 5. Compact context.
  await evalJs(`document.getElementById('session-compact-submit').click()`);
  await waitFor(`document.body.innerText.toLowerCase().includes('compact')`, 'compact feedback');

  // 6. HTML composer slash completion: type /pi, select matching /ping completion, then execute it.
  await evalJs(`(() => {
    const box = document.getElementById('composer-message');
    box.value = '/pi';
    box.dispatchEvent(new Event('input', { bubbles: true }));
  })()`);
  await waitFor(`Boolean(document.querySelector('#composer-slash-completions button[data-slash-insert="ping"]'))`, 'slash completion for /ping');
  await evalJs(`document.querySelector('#composer-slash-completions button[data-slash-insert="ping"]').click()`);
  await waitFor(`document.getElementById('composer-message')?.value === '/ping '`, 'slash completion inserted /ping ');
  await evalJs(`(() => {
    const box = document.getElementById('composer-message');
    box.value = box.value + 'chrome-hi';
    box.form.querySelector('button[type="submit"]').click();
  })()`);
  await waitFor(`document.body.innerText.includes('pong: chrome-hi')`, '/ping command output');

  // 7. Terminal-only command /theme reports terminal requirement.
  await evalJs(`(() => {
    const box = document.getElementById('composer-message');
    box.value = '/theme';
    box.form.querySelector('button[type="submit"]').click();
  })()`);
  await waitFor(`document.body.innerText.toLowerCase().includes('only available in the terminal')`, '/theme terminal notice');

  // 8. Unknown slash command /mystery asks confirmation, then sends when confirmed.
  await evalJs(`(() => {
    const box = document.getElementById('composer-message');
    box.value = '/mystery browser-text';
    box.form.querySelector('button[type="submit"]').click();
  })()`);
  await waitFor(`Boolean(document.getElementById('slash-confirm-send-button'))`, 'unknown slash confirmation');
  await evalJs(`document.getElementById('slash-confirm-send-button').click()`);
  await waitFor(`document.body.innerText.includes('/mystery browser-text') && !document.getElementById('slash-confirm-send-button')`, 'confirmed message sent');

  ws.close();
}

run()
  .then(() => { chrome.kill('SIGKILL'); process.exit(0); })
  .catch(err => { console.error(err); chrome.kill('SIGKILL'); process.exit(1); });
"#;

#[tokio::test]
async fn real_chrome_browser_exercises_html_session_controls_and_commands() -> TestResult<()> {
    let chrome = [
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ]
    .into_iter()
    .find(|path| Path::new(path).exists());
    let Some(chrome) = chrome else {
        eprintln!("skipping real Chrome browser test: Chrome/Chromium not installed");
        return Ok(());
    };
    let node_ok = Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());
    if !node_ok {
        eprintln!("skipping real Chrome browser test: node not installed");
        return Ok(());
    }

    let fixture = Fixture::start().await?;
    let session_id = fixture.create_session("Chrome E2E").await?;
    let url = format!(
        "http://{}/session/{session_id}?token={TOKEN}",
        fixture.address
    );

    let profile = tempfile::tempdir()?;
    let external_client = fixture.client.clone();
    let external_rename = tokio::spawn(async move {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if let Ok(mut conn) = external_client.connect("external-rename-watcher").await
                && let Ok(recent) = conn
                    .attach_session_recent_with_input_history(session_id, 1)
                    .await
                && recent.session.title() == Some("Renamed In Chrome")
            {
                let _ = execute_session_view_action(
                    &external_client,
                    SessionViewAction::RenameSession {
                        session_id,
                        name: Some("Renamed By Terminal".to_owned()),
                    },
                )
                .await;
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    });
    let output = tokio::task::spawn_blocking(move || {
        Command::new("node")
            .args(["-e", CHROME_CDP_DRIVER])
            .env("CHROME_PATH", chrome)
            .env("TARGET_URL", url)
            .env("CHROME_PROFILE", profile.path())
            .output()
    })
    .await??;
    let _ = external_rename.await;

    assert!(
        output.status.success(),
        "Chrome browser test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let mut inspect_conn = fixture.client.connect("chrome-inspect").await?;
    let summary = inspect_conn
        .attach_session_recent_with_input_history(session_id, 64)
        .await?;
    assert_eq!(summary.session.title(), Some("Renamed By Terminal"));
    assert_eq!(summary.runtime_selection.agent_id.as_deref(), Some("plan"));
    assert_eq!(
        summary.runtime_selection.reasoning_effort.as_deref(),
        Some("high")
    );
    assert!(summary.history.iter().any(|event| {
        matches!(
            &event.kind,
            SessionEventKind::UserMessage { text, .. }
                | SessionEventKind::SubmissionActivated { text, .. }
                if text.contains("/mystery browser-text")
        )
    }));
    Ok(())
}
