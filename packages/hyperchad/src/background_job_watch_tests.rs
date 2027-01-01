//! Background-job watching in `live_sessions`: a slow or silent plugin must not delay live
//! assistant text, late answers for closed or other sessions change nothing, and queued work
//! lifecycle changes (`WorkSubmissionChanged`) trigger a fresh background-job read.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bcode_client::BcodeClient;
use bcode_ipc::{Envelope, EnvelopeKind, EnvelopeReceiver, Event, IpcEndpoint, LocalIpcStream};
use bcode_plugin_sdk::background_job::view_contract;
use bcode_session_models::{
    BackgroundJob, BackgroundJobList, BackgroundJobRef, BackgroundJobState, ClientId,
    PromptSubmission, SessionEvent, SessionEventKind, SessionHistoryDirection, SessionHistoryQuery,
    SessionId, SessionLiveEvent, SessionLiveEventKind, SubmissionId, SubmissionPlacement,
    SubmissionTarget, SubmissionWork, TextStreamOperation, TextStreamUpdate, TurnAdmissionMetadata,
    TurnId, WorkSubmissionChange,
};
use bcode_session_view_models::{
    ReasoningPresentationPolicy, StreamingPresentationPolicy, TranscriptViewItemKind,
};
use bmux_plugin_sdk::ServiceInterfaceDescriptor;
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use tokio::sync::{broadcast, mpsc, watch};

use super::live_sessions::{
    LiveSessions, WatchContext, keep_live, keep_live_with_jobs, keep_live_with_lease,
};
use super::{LatestSnapshotUpdates, RenderSubscriptionScope};

const SILENT_PLUGIN_ID: &str = "bcode.silent-jobs";
const SILENT_MANIFEST: &str = "id='bcode.silent-jobs'\nname='Silent Jobs'\nversion='0.0.1'\n[[services]]\nclass='control'\ninterface_id='background-job-view/v1'\nname='Job view'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";

static SILENT_LIST_CALLS: AtomicUsize = AtomicUsize::new(0);
static SILENT_RELEASE: Mutex<Option<watch::Receiver<bool>>> = Mutex::new(None);

/// Cancels the embedded daemon and releases any pending silent-plugin calls even if the test
/// panics.
struct ShutdownGuard {
    shutdown: bcode_agent_runtime::CancellationToken,
    release_silent: Option<watch::Sender<bool>>,
}

impl ShutdownGuard {
    const fn new(shutdown: bcode_agent_runtime::CancellationToken) -> Self {
        Self {
            shutdown,
            release_silent: None,
        }
    }

    const fn with_silent_release(
        shutdown: bcode_agent_runtime::CancellationToken,
        release_silent: watch::Sender<bool>,
    ) -> Self {
        Self {
            shutdown,
            release_silent: Some(release_silent),
        }
    }
}

impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        if let Some(release) = &self.release_silent {
            release.send_replace(true);
        }
        self.shutdown.cancel();
    }
}

#[derive(Default)]
struct SilentJobs;

impl Plugin for SilentJobs {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn view_contract::v1::BackgroundJobView>();
    }
}

impl view_contract::v1::BackgroundJobView for SilentJobs {
    async fn list(
        &self,
        _cx: &Call,
        _request: view_contract::ListRequest,
    ) -> author::Result<view_contract::ListResponse> {
        SILENT_LIST_CALLS.fetch_add(1, Ordering::SeqCst);
        let release = SILENT_RELEASE.lock().expect("silent release").clone();
        if let Some(mut release) = release {
            let _ = release.wait_for(|done| *done).await;
        }
        Err(author::Error::new(1, "silent plugin shut down"))
    }

    fn read(
        &self,
        _cx: &Call,
        _request: view_contract::ReadRequest,
    ) -> impl Future<Output = author::Result<view_contract::ReadResponse>> + Send {
        std::future::ready(Ok(view_contract::ReadResponse { output: None }))
    }

    fn stop(
        &self,
        _cx: &Call,
        _request: view_contract::StopRequest,
    ) -> impl Future<Output = author::Result<view_contract::StopResponse>> + Send {
        std::future::ready(Ok(view_contract::StopResponse {
            job: None,
            stopped: false,
            refused: None,
        }))
    }
}

fn silent_jobs_plugin() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(SILENT_MANIFEST, || {
        static SERVICES: &[ServiceInterfaceDescriptor] = &[view_contract::SERVICE_DESCRIPTOR];
        static PACKAGES: &[&str] = &[bcode_plugin_sdk::background_job::bpdl::SERVICE_PACKAGES];
        bcode_plugin_sdk::definition::declared_plugin_definition::<SilentJobs>(
            SILENT_MANIFEST,
            SERVICES,
            PACKAGES,
        )
        .expect("silent jobs fixture definition")
    })
}

fn fake_echo_config() -> bcode_config::BcodeConfig {
    let mut config = bcode_config::BcodeConfig::default();
    config.model.provider_plugin_id = Some("bcode.fake-provider".into());
    config.model.model_id = Some("fake-echo".into());
    config.skills.enabled = false;
    config.model.prompt_cache.mode =
        serde_json::from_value(serde_json::json!("off")).expect("prompt cache mode");
    config
}

fn client_with_fake_echo(
    endpoint: IpcEndpoint,
    locations: &bcode_config::StateLocationSet,
    working_directory: &Path,
) -> BcodeClient {
    let config = fake_echo_config();
    let selection = config.resolved_model_selection();
    let provider_context = bcode_provider_auth::resolve_provider_request_context(
        bcode_provider_auth::ProviderRequestContextResolution {
            config: &config,
            selection: selection.clone(),
        },
    );
    BcodeClient::for_state_location(endpoint, locations.primary()).with_runtime_context(Some(
        bcode_ipc::ClientRuntimeContext {
            working_directory: Some(working_directory.to_path_buf()),
            effective_config_toml: Some(Box::new(
                bcode_config::encode_effective_config(&config).expect("encode config"),
            )),
            selected_provider_plugin_id: selection.provider_plugin_id,
            selected_model_id: selection.model_id,
            requested_model_id: selection.selected_model_id,
            provider_context,
            ..bcode_ipc::ClientRuntimeContext::default()
        },
    ))
}

fn embedded_daemon_with_silent_jobs(
    directory: &Path,
    endpoint: IpcEndpoint,
    shutdown: bcode_agent_runtime::CancellationToken,
) -> (bcode_config::StateLocationSet, impl Future<Output = ()>) {
    let locations = bcode_config::resolve_state_location_set_with_environment(
        &bcode_config::StateConfig::default(),
        &bcode_config::StateLocationSelection {
            root: Some(directory.join("state")),
            profile: None,
        },
        &bcode_config::ConfigEnvironmentSnapshot::new(BTreeMap::new(), directory.to_path_buf()),
    )
    .expect("state locations");
    let config = fake_echo_config();
    let plugin_ids = vec![
        "bcode.fake-provider".to_owned(),
        SILENT_PLUGIN_ID.to_owned(),
    ];
    let plugins = bcode_server::load_embedded_plugins(
        &bcode_config::plugin_selection_with_default_plugin_ids(&config, plugin_ids.clone()),
        &[
            bcode_plugin::StaticBundledPlugin::from_definition(
                include_str!("../../../plugins/fake-provider-plugin/bcode-plugin.toml"),
                bcode_fake_provider_plugin::plugin_definition,
            ),
            silent_jobs_plugin(),
        ],
    )
    .expect("load embedded plugins");
    let state_locations = locations.clone();
    let server = async move {
        bcode_server::run_embedded_with_locations_and_shutdown(
            endpoint,
            config,
            plugins,
            bcode_model_catalog::ModelCatalogResolver::embedded(),
            plugin_ids,
            shutdown,
            Some(state_locations),
        )
        .await
        .expect("embedded daemon must run and shut down cleanly");
    };
    (locations, server)
}

async fn wait_daemon_ready(client: &BcodeClient) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while client.verified_server_status().await.is_err() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("daemon readiness");
}

fn watch_context(
    client: BcodeClient,
    sessions: &Arc<LiveSessions>,
    updates: &Arc<LatestSnapshotUpdates>,
) -> WatchContext {
    WatchContext {
        client,
        sessions: Arc::clone(sessions),
        renderer_tx: Arc::new(Mutex::new(Some(Arc::clone(updates)))),
        interaction_controllers: Arc::default(),
        reasoning_presentation_policy: ReasoningPresentationPolicy::All,
        streaming_presentation_policy: StreamingPresentationPolicy::immediate(),
    }
}

fn has_assistant_text(
    snapshot: &bcode_session_view_models::SessionViewSnapshot,
    text: &str,
) -> bool {
    snapshot.transcript.items.iter().any(|item| {
        matches!(
            &item.kind,
            TranscriptViewItemKind::AssistantMessage { message } if message.text.contains(text)
        )
    })
}

fn running_job(id: &str) -> BackgroundJob {
    BackgroundJob {
        job: BackgroundJobRef {
            plugin_id: "bcode.shell".to_owned(),
            job_id: id.to_owned(),
        },
        command: format!("make {id}"),
        state: BackgroundJobState::Running,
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

fn listed_job_ids(snapshot: &bcode_session_view_models::SessionViewSnapshot) -> Vec<String> {
    snapshot
        .runtime
        .background_jobs
        .as_ref()
        .map_or_default(|list| list.jobs.iter().map(|job| job.job.job_id.clone()).collect())
}

async fn wait_loaded(live: &super::live_sessions::LiveSession, timeout: Duration, label: &str) {
    tokio::time::timeout(timeout, async {
        while !live.state().loaded {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect(label);
}

async fn wait_job_ids(
    live: &super::live_sessions::LiveSession,
    expected: &[&str],
    timeout: Duration,
    label: &str,
) {
    tokio::time::timeout(timeout, async {
        while listed_job_ids(&live.state().snapshot) != expected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect(label);
}

async fn drain_updates(updates: &LatestSnapshotUpdates) {
    while tokio::time::timeout(Duration::from_millis(50), updates.next())
        .await
        .is_ok()
    {}
}

async fn wait_silent_plugin_unavailable(live: &super::live_sessions::LiveSession) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if live
                .state()
                .snapshot
                .runtime
                .background_jobs
                .as_ref()
                .is_some_and(|list| {
                    list.unavailable_plugins
                        .iter()
                        .any(|plugin| plugin == SILENT_PLUGIN_ID)
                })
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("timed-out plugin result must be applied when it arrives");
}

async fn wait_text_update(
    updates: &LatestSnapshotUpdates,
    scope: &RenderSubscriptionScope,
    marker: &str,
    timeout: Duration,
    label: &str,
) -> super::ScopedSnapshotUpdate {
    tokio::time::timeout(timeout, async {
        loop {
            let update = updates.next().await;
            if update.scope == *scope && has_assistant_text(&update.state.snapshot, marker) {
                return update;
            }
        }
    })
    .await
    .expect(label)
}

async fn wait_job_update(
    updates: &LatestSnapshotUpdates,
    expected: &[&str],
    timeout: Duration,
    label: &str,
) -> super::ScopedSnapshotUpdate {
    tokio::time::timeout(timeout, async {
        loop {
            let update = updates.next().await;
            if listed_job_ids(&update.state.snapshot) == expected {
                return update;
            }
        }
    })
    .await
    .expect(label)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_plugin_does_not_delay_assistant_text_and_reads_one_request_at_a_time() {
    SILENT_LIST_CALLS.store(0, Ordering::SeqCst);
    let (release_tx, release_rx) = watch::channel(false);
    *SILENT_RELEASE.lock().expect("silent release") = Some(release_rx);

    let directory = test_socket_dir();
    let endpoint = IpcEndpoint::unix_socket(directory.path().join("daemon.sock"));
    let shutdown = bcode_agent_runtime::CancellationToken::new();
    let (locations, server) =
        embedded_daemon_with_silent_jobs(directory.path(), endpoint.clone(), shutdown.clone());
    let client = client_with_fake_echo(endpoint, &locations, directory.path());

    let exercised = async {
        let _shutdown_guard = ShutdownGuard::with_silent_release(shutdown, release_tx);
        wait_daemon_ready(&client).await;
        let session_id = client
            .create_session_in_working_directory(None, directory.path().to_path_buf())
            .await
            .expect("session")
            .id;

        let sessions = Arc::new(LiveSessions::default());
        let updates = Arc::new(LatestSnapshotUpdates::default());
        let context = watch_context(client.clone(), &sessions, &updates);
        let scope = RenderSubscriptionScope(format!("session-{session_id}"));

        let live = keep_live(|| context.clone(), &sessions, session_id, || scope.clone());
        wait_loaded(
            &live,
            Duration::from_secs(4),
            "watch must attach without waiting for the silent plugin",
        )
        .await;
        assert!(live.state().snapshot.runtime.background_jobs.is_none());

        tokio::time::timeout(Duration::from_secs(2), async {
            while SILENT_LIST_CALLS.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("background job list request started");

        let marker = "assistant-text-while-plugin-hangs";
        client
            .submit_prompt(
                session_id,
                SubmissionId("prompt-1".to_owned()),
                marker.to_owned(),
                SubmissionPlacement::FollowUp,
                TurnAdmissionMetadata::default(),
            )
            .await
            .expect("submit prompt");

        let after_submit = Instant::now();
        let text_update = wait_text_update(
            &updates,
            &scope,
            marker,
            Duration::from_secs(4),
            "assistant text must reach the page without waiting for the silent plugin",
        )
        .await;
        assert!(after_submit.elapsed() < Duration::from_secs(4));
        assert!(
            text_update.state.snapshot.runtime.background_jobs.is_none(),
            "assistant text must reach the page while the silent plugin request is still blocked"
        );
        assert!(live.state().snapshot.runtime.background_jobs.is_none());
        assert!(has_assistant_text(&live.state().snapshot, marker));
        live.refresh();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(SILENT_LIST_CALLS.load(Ordering::SeqCst), 1);

        wait_silent_plugin_unavailable(&live).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while SILENT_LIST_CALLS.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("coalesced follow-up read starts after first finishes");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(SILENT_LIST_CALLS.load(Ordering::SeqCst), 2);
    };
    tokio::join!(server, exercised);
}

/// One scripted response to `ListBackgroundJobs`.
#[derive(Clone)]
struct ScriptedJobAnswer {
    list: BackgroundJobList,
    gate: Option<(watch::Sender<bool>, watch::Receiver<bool>)>,
}

/// Per-session script controlling how the test relay answers `ListBackgroundJobs`.
#[derive(Default)]
struct GatedJobAnswer {
    /// Queued answers consumed in order; the last entry is reused once the queue reaches length 1.
    script: Mutex<VecDeque<ScriptedJobAnswer>>,
}

impl GatedJobAnswer {
    fn list_of(jobs: Vec<BackgroundJob>) -> BackgroundJobList {
        BackgroundJobList {
            jobs,
            ..BackgroundJobList::default()
        }
    }

    fn immediate(jobs: Vec<BackgroundJob>) -> Self {
        Self {
            script: Mutex::new(VecDeque::from([ScriptedJobAnswer {
                list: Self::list_of(jobs),
                gate: None,
            }])),
        }
    }

    fn hold(&self, jobs: Vec<BackgroundJob>) -> (watch::Receiver<bool>, watch::Sender<bool>) {
        let (started_tx, started_rx) = watch::channel(false);
        let (release_tx, release_rx) = watch::channel(false);
        let mut script = self.script.lock().expect("script");
        script.clear();
        script.push_back(ScriptedJobAnswer {
            list: Self::list_of(jobs),
            gate: Some((started_tx, release_rx)),
        });
        drop(script);
        (started_rx, release_tx)
    }

    fn push_list(&self, list: BackgroundJobList) {
        self.script
            .lock()
            .expect("script")
            .push_back(ScriptedJobAnswer { list, gate: None });
    }

    fn push_immediate(&self, jobs: Vec<BackgroundJob>) {
        self.push_list(Self::list_of(jobs));
    }

    fn push_held_list(
        &self,
        list: BackgroundJobList,
    ) -> (watch::Receiver<bool>, watch::Sender<bool>) {
        let (started_tx, started_rx) = watch::channel(false);
        let (release_tx, release_rx) = watch::channel(false);
        self.script
            .lock()
            .expect("script")
            .push_back(ScriptedJobAnswer {
                list,
                gate: Some((started_tx, release_rx)),
            });
        (started_rx, release_tx)
    }

    fn push_held(&self, jobs: Vec<BackgroundJob>) -> (watch::Receiver<bool>, watch::Sender<bool>) {
        self.push_held_list(Self::list_of(jobs))
    }

    fn next_answer(&self) -> Option<ScriptedJobAnswer> {
        let mut script = self.script.lock().expect("script");
        if script.len() > 1 {
            script.pop_front()
        } else {
            script.front().cloned()
        }
    }
}

/// One-shot gate that pauses the next matching request in the relay when armed.
#[derive(Default)]
struct OneShotGate {
    pending: Mutex<Option<(watch::Sender<bool>, watch::Receiver<bool>)>>,
}

impl OneShotGate {
    fn arm(&self) -> (watch::Receiver<bool>, watch::Sender<bool>) {
        let (started_tx, started_rx) = watch::channel(false);
        let (release_tx, release_rx) = watch::channel(false);
        *self.pending.lock().expect("one-shot gate") = Some((started_tx, release_rx));
        (started_rx, release_tx)
    }

    async fn wait_if_armed(&self) {
        let pair = self.pending.lock().expect("one-shot gate").take();
        if let Some((started, mut release)) = pair {
            started.send_replace(true);
            let _ = release.wait_for(|released| *released).await;
        }
    }
}

type SessionJobAnswers = Arc<Mutex<BTreeMap<SessionId, Arc<GatedJobAnswer>>>>;

/// Gate that pauses catalog list requests in the relay until released.
struct CatalogGate {
    started: watch::Sender<bool>,
    release: watch::Receiver<bool>,
}

impl CatalogGate {
    fn new() -> (Arc<Self>, watch::Receiver<bool>, watch::Sender<bool>) {
        let (started_tx, started_rx) = watch::channel(false);
        let (release_tx, release_rx) = watch::channel(false);
        (
            Arc::new(Self {
                started: started_tx,
                release: release_rx,
            }),
            started_rx,
            release_tx,
        )
    }

    async fn wait(&self) {
        self.started.send_replace(true);
        let mut release = self.release.clone();
        let _ = release.wait_for(|released| *released).await;
    }
}

async fn send_scripted_job_reply(
    scripted: Option<ScriptedJobAnswer>,
    request_id: u64,
    to_client: Arc<tokio::sync::Mutex<tokio::io::WriteHalf<LocalIpcStream>>>,
) {
    let list = if let Some(scripted) = scripted {
        if let Some((started, mut release)) = scripted.gate {
            started.send_replace(true);
            let _ = release.wait_for(|released| *released).await;
        }
        scripted.list
    } else {
        BackgroundJobList::default()
    };
    let response = bcode_ipc::Response::Ok(bcode_ipc::ResponsePayload::BackgroundJobList { list });
    if let Ok(reply) = bcode_ipc::response_envelope(request_id, &response) {
        let _ = bcode_ipc::send_envelope(&mut *to_client.lock().await, &reply).await;
    }
}

#[derive(Clone, Default)]
struct RelayControls {
    catalog_gate: Option<Arc<CatalogGate>>,
    attach_gate: Option<Arc<OneShotGate>>,
    injected: Option<broadcast::Sender<Event>>,
}

async fn relay_client_requests(
    mut from_client: tokio::io::ReadHalf<LocalIpcStream>,
    mut to_daemon: tokio::io::WriteHalf<LocalIpcStream>,
    to_client: Arc<tokio::sync::Mutex<tokio::io::WriteHalf<LocalIpcStream>>>,
    answers_by_session: SessionJobAnswers,
    catalog_gate: Option<Arc<CatalogGate>>,
    attach_gate: Option<Arc<OneShotGate>>,
    is_attached: watch::Sender<bool>,
) {
    let mut incoming = EnvelopeReceiver::default();
    let mut pending_replies = tokio::task::JoinSet::new();
    while let Ok(envelope) = incoming.recv(&mut from_client).await {
        if envelope.kind == EnvelopeKind::Request {
            match bcode_ipc::decode_request(&envelope.payload) {
                Ok(bcode_ipc::Request::ListBackgroundJobs { session_id }) => {
                    let scripted = answers_by_session
                        .lock()
                        .expect("answers")
                        .get(&session_id)
                        .and_then(|answer| answer.next_answer());
                    pending_replies.spawn(send_scripted_job_reply(
                        scripted,
                        envelope.request_id,
                        Arc::clone(&to_client),
                    ));
                    continue;
                }
                Ok(bcode_ipc::Request::AttachSessionProjectionWindow { .. }) => {
                    if let Some(gate) = &attach_gate {
                        gate.wait_if_armed().await;
                    }
                    if bcode_ipc::send_envelope(&mut to_daemon, &envelope)
                        .await
                        .is_err()
                    {
                        return;
                    }
                    is_attached.send_replace(true);
                    continue;
                }
                Ok(
                    bcode_ipc::Request::ListSessions { .. }
                    | bcode_ipc::Request::ListSessionsWithScope { .. }
                    | bcode_ipc::Request::ListSessionsPageWithScope { .. },
                ) => {
                    if let Some(gate) = &catalog_gate {
                        gate.wait().await;
                    }
                }
                _ => {}
            }
        }
        if bcode_ipc::send_envelope(&mut to_daemon, &envelope)
            .await
            .is_err()
        {
            return;
        }
    }
}

async fn relay_gated_jobs(
    client: LocalIpcStream,
    daemon: IpcEndpoint,
    answers_by_session: SessionJobAnswers,
    controls: RelayControls,
) {
    let Ok(daemon) = LocalIpcStream::connect(&daemon).await else {
        return;
    };
    let (from_client, to_client) = tokio::io::split(client);
    let (mut from_daemon, to_daemon) = tokio::io::split(daemon);
    let to_client = Arc::new(tokio::sync::Mutex::new(to_client));
    let (is_attached, mut attachment) = watch::channel(false);
    let daemon_to_client = Arc::clone(&to_client);
    let mut injected = controls.injected.as_ref().map(broadcast::Sender::subscribe);
    let relay_from_daemon = async move {
        let mut incoming = EnvelopeReceiver::default();
        loop {
            tokio::select! {
                envelope = incoming.recv(&mut from_daemon) => {
                    let Ok(envelope) = envelope else { return };
                    if bcode_ipc::send_envelope(&mut *daemon_to_client.lock().await, &envelope)
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                event = async {
                    let _ = attachment.wait_for(|attached| *attached).await;
                    match &mut injected {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let Ok(event) = event else { return };
                    let envelope: Envelope =
                        bcode_ipc::event_envelope(&event).expect("encode injected event");
                    if bcode_ipc::send_envelope(&mut *daemon_to_client.lock().await, &envelope)
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    };
    let relay_from_client = relay_client_requests(
        from_client,
        to_daemon,
        to_client,
        answers_by_session,
        controls.catalog_gate,
        controls.attach_gate,
        is_attached,
    );
    tokio::select! {
        () = relay_from_daemon => {}
        () = relay_from_client => {}
    }
}

async fn assert_late_answer_for_closed_session_changes_nothing(
    direct_client: &BcodeClient,
    directory: &Path,
    answers_by_session: &SessionJobAnswers,
    sessions: &Arc<LiveSessions>,
    updates: &LatestSnapshotUpdates,
    context: &WatchContext,
) {
    let session_c = direct_client
        .create_session_in_working_directory(Some("C".to_owned()), directory.to_path_buf())
        .await
        .expect("session C")
        .id;
    let answer_c = Arc::new(GatedJobAnswer::default());
    let (mut started_c, release_c) = answer_c.hold(vec![running_job("after-close-job")]);
    answers_by_session
        .lock()
        .expect("answers")
        .insert(session_c, Arc::clone(&answer_c));
    let scope_c = RenderSubscriptionScope(format!("session-{session_c}"));
    let short_lease = Duration::from_millis(250);
    let live_c = keep_live_with_lease(
        || context.clone(),
        sessions,
        session_c,
        || scope_c.clone(),
        short_lease,
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !live_c.state().loaded || !*started_c.borrow() {
            keep_live_with_lease(
                || context.clone(),
                sessions,
                session_c,
                || scope_c.clone(),
                short_lease,
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("session C loaded and started its job read");
    assert!(*started_c.borrow_and_update());

    tokio::time::timeout(Duration::from_secs(5), async {
        while sessions.loaded_revision(session_c) != 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("session C watch closed after lease ended");
    let c_revision_after_close = live_c.state().revision;
    assert_eq!(
        listed_job_ids(&live_c.state().snapshot),
        Vec::<String>::new()
    );
    drain_updates(updates).await;

    release_c.send_replace(true);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(live_c.state().revision, c_revision_after_close);
    assert_eq!(
        listed_job_ids(&live_c.state().snapshot),
        Vec::<String>::new()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), updates.next())
            .await
            .is_err(),
        "late answer for a closed watch must not publish any update"
    );
}

fn test_socket_dir() -> tempfile::TempDir {
    let directory = tempfile::tempdir().expect("directory");
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
        .expect("permissions");
    directory
}

fn spawn_gated_relay(
    relay_endpoint: &IpcEndpoint,
    daemon_endpoint: IpcEndpoint,
    answers: SessionJobAnswers,
) -> tokio::task::JoinSet<()> {
    spawn_gated_relay_with_catalog_gate(relay_endpoint, daemon_endpoint, answers, None)
}

fn spawn_gated_relay_with_catalog_gate(
    relay_endpoint: &IpcEndpoint,
    daemon_endpoint: IpcEndpoint,
    answers: SessionJobAnswers,
    catalog_gate: Option<Arc<CatalogGate>>,
) -> tokio::task::JoinSet<()> {
    spawn_gated_relay_full(relay_endpoint, daemon_endpoint, answers, catalog_gate, None)
}

fn spawn_gated_relay_with_controls(
    relay_endpoint: &IpcEndpoint,
    daemon_endpoint: IpcEndpoint,
    answers: SessionJobAnswers,
    controls: RelayControls,
) -> tokio::task::JoinSet<()> {
    let listener = bcode_ipc::LocalIpcListener::bind(relay_endpoint).expect("relay listener");
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        while let Ok(stream) = listener.accept().await {
            connections.spawn(relay_gated_jobs(
                stream,
                daemon_endpoint.clone(),
                Arc::clone(&answers),
                controls.clone(),
            ));
        }
    });
    tasks
}

fn spawn_gated_relay_full(
    relay_endpoint: &IpcEndpoint,
    daemon_endpoint: IpcEndpoint,
    answers: SessionJobAnswers,
    catalog_gate: Option<Arc<CatalogGate>>,
    injected: Option<broadcast::Sender<Event>>,
) -> tokio::task::JoinSet<()> {
    spawn_gated_relay_with_controls(
        relay_endpoint,
        daemon_endpoint,
        answers,
        RelayControls {
            catalog_gate,
            attach_gate: None,
            injected,
        },
    )
}

async fn assert_late_answer_for_other_session_changes_nothing(
    direct_client: &BcodeClient,
    directory: &Path,
    answers_by_session: &SessionJobAnswers,
    sessions: &Arc<LiveSessions>,
    updates: &LatestSnapshotUpdates,
    context: &WatchContext,
) -> (Arc<super::live_sessions::LiveSession>, u64) {
    let session_a = direct_client
        .create_session_in_working_directory(Some("A".to_owned()), directory.to_path_buf())
        .await
        .expect("session A")
        .id;
    let session_b = direct_client
        .create_session_in_working_directory(Some("B".to_owned()), directory.to_path_buf())
        .await
        .expect("session B")
        .id;
    let answer_a = Arc::new(GatedJobAnswer::default());
    let (mut started_a_other, release_a_other) = answer_a.hold(vec![running_job("late-from-a")]);
    let answer_b = Arc::new(GatedJobAnswer::immediate(vec![running_job("job-of-b")]));
    {
        let mut map = answers_by_session.lock().expect("answers");
        map.insert(session_a, Arc::clone(&answer_a));
        map.insert(session_b, Arc::clone(&answer_b));
    }

    let scope_a = RenderSubscriptionScope(format!("session-{session_a}"));
    let scope_b = RenderSubscriptionScope(format!("session-{session_b}"));
    let live_a = keep_live_with_lease(
        || context.clone(),
        sessions,
        session_a,
        || scope_a.clone(),
        Duration::from_secs(5),
    );
    wait_loaded(&live_a, Duration::from_secs(5), "session A loaded").await;
    tokio::time::timeout(
        Duration::from_secs(5),
        started_a_other.wait_for(|started| *started),
    )
    .await
    .expect("session A job read in flight")
    .expect("started channel");

    let live_b = keep_live_with_lease(
        || context.clone(),
        sessions,
        session_b,
        || scope_b.clone(),
        Duration::from_secs(10),
    );
    wait_job_ids(
        &live_b,
        &["job-of-b"],
        Duration::from_secs(5),
        "session B shows its own job",
    )
    .await;
    let b_revision_before = live_b.state().revision;
    drain_updates(updates).await;

    release_a_other.send_replace(true);
    wait_job_ids(
        &live_a,
        &["late-from-a"],
        Duration::from_secs(5),
        "session A applied its own late answer",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(live_b.state().revision, b_revision_before);
    assert_eq!(listed_job_ids(&live_b.state().snapshot), ["job-of-b"]);
    while let Ok(update) = tokio::time::timeout(Duration::from_millis(50), updates.next()).await {
        assert_ne!(
            update.scope, scope_b,
            "late answer for session A must not publish to session B's page"
        );
    }
    (live_b, b_revision_before)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_background_job_answer_for_closed_or_other_session_changes_nothing() {
    let directory = test_socket_dir();
    let daemon_endpoint = IpcEndpoint::unix_socket(directory.path().join("daemon.sock"));
    let relay_endpoint = IpcEndpoint::unix_socket(directory.path().join("relay.sock"));
    let shutdown = bcode_agent_runtime::CancellationToken::new();
    let (locations, server) = super::browser_api::browser_consumers::embedded_test_daemon(
        directory.path(),
        daemon_endpoint.clone(),
        shutdown.clone(),
    );
    let direct_client =
        BcodeClient::for_state_location(daemon_endpoint.clone(), locations.primary());
    let relayed_client =
        BcodeClient::for_state_location(relay_endpoint.clone(), locations.primary());

    let exercised = async {
        let _shutdown_guard = ShutdownGuard::new(shutdown);
        wait_daemon_ready(&direct_client).await;

        let answers_by_session: SessionJobAnswers = Arc::default();
        let _relay = spawn_gated_relay(
            &relay_endpoint,
            daemon_endpoint.clone(),
            Arc::clone(&answers_by_session),
        );
        let sessions = Arc::new(LiveSessions::default());
        let updates = Arc::new(LatestSnapshotUpdates::default());
        let context = watch_context(relayed_client.clone(), &sessions, &updates);

        let (live_b, b_revision_before) = assert_late_answer_for_other_session_changes_nothing(
            &direct_client,
            directory.path(),
            &answers_by_session,
            &sessions,
            &updates,
            &context,
        )
        .await;
        assert_late_answer_for_closed_session_changes_nothing(
            &direct_client,
            directory.path(),
            &answers_by_session,
            &sessions,
            &updates,
            &context,
        )
        .await;
        assert_eq!(live_b.state().revision, b_revision_before);
    };
    tokio::join!(server, exercised);
}

async fn relay_jobs_and_injected_events(
    client: LocalIpcStream,
    daemon: IpcEndpoint,
    jobs: Arc<Mutex<Vec<BackgroundJob>>>,
    mut injected: broadcast::Receiver<Event>,
    attached: mpsc::UnboundedSender<()>,
) {
    let Ok(daemon) = LocalIpcStream::connect(&daemon).await else {
        return;
    };
    let (mut from_client, to_client) = tokio::io::split(client);
    let (mut from_daemon, mut to_daemon) = tokio::io::split(daemon);
    let to_client = Arc::new(tokio::sync::Mutex::new(to_client));
    let (is_attached, mut attachment) = tokio::sync::watch::channel(false);

    let to_client_requests = Arc::clone(&to_client);
    let requests = async move {
        let mut incoming = EnvelopeReceiver::default();
        while let Ok(envelope) = incoming.recv(&mut from_client).await {
            if envelope.kind == EnvelopeKind::Request {
                match bcode_ipc::decode_request(&envelope.payload) {
                    Ok(bcode_ipc::Request::ListBackgroundJobs { .. }) => {
                        let list = BackgroundJobList {
                            jobs: jobs.lock().expect("jobs").clone(),
                            ..BackgroundJobList::default()
                        };
                        let response = bcode_ipc::Response::Ok(
                            bcode_ipc::ResponsePayload::BackgroundJobList { list },
                        );
                        if let Ok(reply) =
                            bcode_ipc::response_envelope(envelope.request_id, &response)
                            && bcode_ipc::send_envelope(
                                &mut *to_client_requests.lock().await,
                                &reply,
                            )
                            .await
                            .is_err()
                        {
                            return;
                        }
                        continue;
                    }
                    Ok(bcode_ipc::Request::AttachSessionProjectionWindow { .. }) => {
                        if bcode_ipc::send_envelope(&mut to_daemon, &envelope)
                            .await
                            .is_err()
                        {
                            return;
                        }
                        is_attached.send_replace(true);
                        let _ = attached.send(());
                        continue;
                    }
                    _ => {}
                }
            }
            if bcode_ipc::send_envelope(&mut to_daemon, &envelope)
                .await
                .is_err()
            {
                return;
            }
        }
    };

    let answers = async move {
        let mut incoming = EnvelopeReceiver::default();
        loop {
            tokio::select! {
                envelope = incoming.recv(&mut from_daemon) => {
                    let Ok(envelope) = envelope else { return };
                    if bcode_ipc::send_envelope(&mut *to_client.lock().await, &envelope)
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                event = async {
                    let _ = attachment.wait_for(|attached| *attached).await;
                    injected.recv().await
                } => {
                    let Ok(event) = event else { return };
                    let envelope: Envelope =
                        bcode_ipc::event_envelope(&event).expect("encode injected event");
                    if bcode_ipc::send_envelope(&mut *to_client.lock().await, &envelope)
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    };

    tokio::select! {
        () = requests => {}
        () = answers => {}
    }
}

fn work_submission_event(
    session_id: SessionId,
    sequence: u64,
    submission_id: &str,
    work: SubmissionWork,
) -> Event {
    let submission = PromptSubmission {
        id: SubmissionId(submission_id.to_owned()),
        client_id: ClientId::new(),
        text: "/work".to_owned(),
        admission: TurnAdmissionMetadata::default(),
        requested_placement: SubmissionPlacement::FollowUp,
        target: SubmissionTarget::OwnTurn {
            turn_id: TurnId::from_accepted_event(session_id, sequence),
        },
        execution_descriptor: None,
        redirected_from: None,
        steering_refusal: None,
        work: Some(Box::new(work)),
    };
    Event::Session(SessionEvent {
        schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
        sequence,
        timestamp_ms: 1,
        session_id,
        provenance: None,
        kind: SessionEventKind::WorkSubmissionChanged {
            submission_id: SubmissionId(submission_id.to_owned()),
            change: Box::new(WorkSubmissionChange::Accepted {
                submission: Box::new(submission),
            }),
        },
    })
}

async fn latest_sequence(client: &BcodeClient, session_id: SessionId) -> u64 {
    let page = client
        .session_history_page(
            session_id,
            SessionHistoryQuery {
                cursor: None,
                limit: 1,
                direction: SessionHistoryDirection::Backward,
            },
        )
        .await
        .expect("history");
    page.events[0].sequence
}

fn spawn_event_relay(
    relay_endpoint: &IpcEndpoint,
    daemon_endpoint: IpcEndpoint,
    jobs: Arc<Mutex<Vec<BackgroundJob>>>,
    injected: broadcast::Sender<Event>,
    attached: mpsc::UnboundedSender<()>,
) -> tokio::task::JoinSet<()> {
    let listener = bcode_ipc::LocalIpcListener::bind(relay_endpoint).expect("relay listener");
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        while let Ok(stream) = listener.accept().await {
            connections.spawn(relay_jobs_and_injected_events(
                stream,
                daemon_endpoint.clone(),
                Arc::clone(&jobs),
                injected.subscribe(),
                attached.clone(),
            ));
        }
    });
    tasks
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn work_submission_changed_refreshes_background_jobs() {
    let directory = test_socket_dir();
    let daemon_endpoint = IpcEndpoint::unix_socket(directory.path().join("daemon.sock"));
    let relay_endpoint = IpcEndpoint::unix_socket(directory.path().join("relay.sock"));
    let shutdown = bcode_agent_runtime::CancellationToken::new();
    let (locations, server) = super::browser_api::browser_consumers::embedded_test_daemon(
        directory.path(),
        daemon_endpoint.clone(),
        shutdown.clone(),
    );
    let direct_client =
        BcodeClient::for_state_location(daemon_endpoint.clone(), locations.primary());
    let relayed_client =
        BcodeClient::for_state_location(relay_endpoint.clone(), locations.primary());

    let exercised = async {
        let _shutdown_guard = ShutdownGuard::new(shutdown);
        wait_daemon_ready(&direct_client).await;
        let session_id = direct_client
            .create_session_in_working_directory(None, directory.path().to_path_buf())
            .await
            .expect("session")
            .id;

        let jobs: Arc<Mutex<Vec<BackgroundJob>>> = Arc::default();
        let (injected, _) = broadcast::channel(8);
        let (attached_tx, mut attached_rx) = mpsc::unbounded_channel();
        let _relay = spawn_event_relay(
            &relay_endpoint,
            daemon_endpoint.clone(),
            Arc::clone(&jobs),
            injected.clone(),
            attached_tx,
        );

        let sessions = Arc::new(LiveSessions::default());
        let updates = Arc::new(LatestSnapshotUpdates::default());
        let context = watch_context(relayed_client.clone(), &sessions, &updates);
        let scope = RenderSubscriptionScope(format!("session-{session_id}"));
        let live = keep_live(|| context.clone(), &sessions, session_id, || scope.clone());
        tokio::time::timeout(Duration::from_secs(5), attached_rx.recv())
            .await
            .expect("attached")
            .expect("attached signal");
        tokio::time::timeout(Duration::from_secs(5), async {
            while live.state().snapshot.runtime.background_jobs.is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("initial empty background job list loaded");
        assert_eq!(listed_job_ids(&live.state().snapshot), Vec::<String>::new());

        let sequence = latest_sequence(&direct_client, session_id).await;
        let skill_work: SubmissionWork = serde_json::from_value(serde_json::json!({
            "skill": {
                "skill_id": "review",
                "arguments": "",
            }
        }))
        .expect("skill work");
        *jobs.lock().expect("jobs") = vec![running_job("after-skill")];
        injected
            .send(work_submission_event(
                session_id,
                sequence + 1,
                "queued-skill",
                skill_work,
            ))
            .expect("inject queued skill");
        wait_job_ids(
            &live,
            &["after-skill"],
            Duration::from_secs(2),
            "queued skill WorkSubmissionChanged must refresh background jobs",
        )
        .await;

        *jobs.lock().expect("jobs") =
            vec![running_job("after-skill"), running_job("after-compact")];
        injected
            .send(work_submission_event(
                session_id,
                sequence + 2,
                "queued-compaction",
                SubmissionWork::Compaction,
            ))
            .expect("inject queued compaction");
        wait_job_ids(
            &live,
            &["after-skill", "after-compact"],
            Duration::from_secs(2),
            "queued compaction WorkSubmissionChanged must refresh background jobs",
        )
        .await;
    };
    tokio::join!(server, exercised);
}

async fn navigate_text(router: &hyperchad::router::Router, path: &str) -> String {
    format!(
        "{:?}",
        router
            .navigate(hyperchad::router::RouteRequest::from_path(
                path,
                hyperchad::router::RequestInfo::default(),
            ))
            .await
            .expect("route")
            .expect("route content")
    )
}

fn rendered_live_regions(
    state: &super::HyperChadAppState,
    update: &super::ScopedSnapshotUpdate,
) -> String {
    format!(
        "{:?}",
        bcode_hyperchad_ui::pages::home::live_regions(
            &update.state.snapshot,
            &update.state.sessions,
            &state.presentation_context(true),
        )
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn populated_initial_page_keeps_jobs_until_delayed_first_watch_read_arrives() {
    let directory = test_socket_dir();
    let daemon_endpoint = IpcEndpoint::unix_socket(directory.path().join("daemon.sock"));
    let relay_endpoint = IpcEndpoint::unix_socket(directory.path().join("relay.sock"));
    let shutdown = bcode_agent_runtime::CancellationToken::new();
    let (locations, server) = super::browser_api::browser_consumers::embedded_test_daemon(
        directory.path(),
        daemon_endpoint.clone(),
        shutdown.clone(),
    );
    let direct_client =
        BcodeClient::for_state_location(daemon_endpoint.clone(), locations.primary());
    let relayed_client =
        BcodeClient::for_state_location(relay_endpoint.clone(), locations.primary());

    let exercised = async {
        let _shutdown_guard = ShutdownGuard::new(shutdown);
        wait_daemon_ready(&direct_client).await;
        let session_id = direct_client
            .create_session_in_working_directory(None, directory.path().to_path_buf())
            .await
            .expect("session")
            .id;

        // First ListBackgroundJobs serves initial page SSR; second is the watch's first async
        // read and stays delayed until released.
        let scripted = Arc::new(GatedJobAnswer::default());
        scripted.push_immediate(vec![running_job("already-running")]);
        let (mut watch_read_started, release_watch_read) =
            scripted.push_held(vec![running_job("after-watch-read")]);
        let answers: SessionJobAnswers =
            Arc::new(Mutex::new(BTreeMap::from([(session_id, scripted)])));
        let _relay = spawn_gated_relay(&relay_endpoint, daemon_endpoint.clone(), answers);

        let state = super::HyperChadAppState::new_in_working_directory(
            relayed_client,
            "jobs-token",
            directory.path().to_path_buf(),
        );
        let updates = Arc::new(LatestSnapshotUpdates::default());
        *state.renderer_tx.lock().expect("renderer_tx") = Some(Arc::clone(&updates));
        let router = super::router_from_state(state.clone());

        let scope = state.render_scope(session_id);
        let initial_page = navigate_text(
            &router,
            &format!(
                "/session/{session_id}?token=jobs-token&hyperchad-event-scope={}",
                scope.0
            ),
        )
        .await;
        assert!(initial_page.contains("make already-running"));
        assert!(initial_page.contains("Stop…"));

        // Confirm the watch's first async job read is in flight and still delayed.
        tokio::time::timeout(
            Duration::from_secs(5),
            watch_read_started.wait_for(|started| *started),
        )
        .await
        .expect("watch first job read started")
        .expect("watch_read_started channel");

        // The first live update published before the delayed read returns must keep the displayed
        // job list and its Stop control instead of replacing the region with empty content.
        let first_update = tokio::time::timeout(Duration::from_secs(5), updates.next())
            .await
            .expect("first live update");
        assert!(first_update.state.loaded);
        assert_eq!(
            listed_job_ids(&first_update.state.snapshot),
            ["already-running"]
        );
        let rendered = rendered_live_regions(&state, &first_update);
        assert!(rendered.contains("make already-running"));
        assert!(rendered.contains("Stop…"));

        let liveness = navigate_text(
            &router,
            &format!("/live/session/{session_id}?token=jobs-token&seen_revision=0"),
        )
        .await;
        assert!(liveness.contains("make already-running"));
        assert!(liveness.contains("Stop…"));

        // Once the delayed watch read finishes, the page updates to the fresh job list.
        release_watch_read.send_replace(true);
        let refreshed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let update = updates.next().await;
                if listed_job_ids(&update.state.snapshot) == ["after-watch-read"] {
                    return update;
                }
            }
        })
        .await
        .expect("watch applies delayed first job read");
        let refreshed_regions = rendered_live_regions(&state, &refreshed);
        assert!(refreshed_regions.contains("make after-watch-read"));
        assert!(!refreshed_regions.contains("make already-running"));
    };
    tokio::join!(server, exercised);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_seed_during_catalog_read_is_preserved_on_publish() {
    let directory = test_socket_dir();
    let daemon_endpoint = IpcEndpoint::unix_socket(directory.path().join("daemon.sock"));
    let relay_endpoint = IpcEndpoint::unix_socket(directory.path().join("relay.sock"));
    let shutdown = bcode_agent_runtime::CancellationToken::new();
    let (locations, server) = super::browser_api::browser_consumers::embedded_test_daemon(
        directory.path(),
        daemon_endpoint.clone(),
        shutdown.clone(),
    );
    let direct_client =
        BcodeClient::for_state_location(daemon_endpoint.clone(), locations.primary());
    let relayed_client =
        BcodeClient::for_state_location(relay_endpoint.clone(), locations.primary());

    let exercised = async {
        let _shutdown_guard = ShutdownGuard::new(shutdown);
        wait_daemon_ready(&direct_client).await;
        let session_id = direct_client
            .create_session_in_working_directory(None, directory.path().to_path_buf())
            .await
            .expect("session")
            .id;

        let answer = Arc::new(GatedJobAnswer::default());
        let (mut job_read_started, release_job_read) =
            answer.hold(vec![running_job("after-watch-read")]);
        let answers: SessionJobAnswers =
            Arc::new(Mutex::new(BTreeMap::from([(session_id, answer)])));
        let (catalog_gate, mut catalog_started, release_catalog) = CatalogGate::new();
        let _relay = spawn_gated_relay_with_catalog_gate(
            &relay_endpoint,
            daemon_endpoint.clone(),
            answers,
            Some(catalog_gate),
        );

        let sessions = Arc::new(LiveSessions::default());
        let updates = Arc::new(LatestSnapshotUpdates::default());
        let context = watch_context(relayed_client.clone(), &sessions, &updates);
        let scope = RenderSubscriptionScope(format!("session-{session_id}"));

        // Start an unseeded watch and wait until publish_attached is paused awaiting the catalog
        // response while the async background-job read is still pending.
        let live = keep_live(|| context.clone(), &sessions, session_id, || scope.clone());
        tokio::time::timeout(
            Duration::from_secs(5),
            job_read_started.wait_for(|started| *started),
        )
        .await
        .expect("background job read started")
        .expect("job_read_started channel");
        tokio::time::timeout(
            Duration::from_secs(5),
            catalog_started.wait_for(|started| *started),
        )
        .await
        .expect("catalog list request paused in publish_attached")
        .expect("catalog_started channel");
        assert!(!live.state().loaded);

        // Another page opens the session concurrently and seeds the existing watch with its
        // displayed job list while publish_attached is awaiting the catalog response.
        let seeded = BackgroundJobList {
            jobs: vec![running_job("seeded-during-catalog")],
            ..BackgroundJobList::default()
        };
        keep_live_with_jobs(
            || context.clone(),
            &sessions,
            session_id,
            || scope.clone(),
            Some(seeded),
            0,
        );

        // Release the catalog response while the background-job read remains pending: publication
        // must atomically preserve the seeded job list rather than wiping it out.
        release_catalog.send_replace(true);
        let first_update = tokio::time::timeout(Duration::from_secs(5), updates.next())
            .await
            .expect("first published update");
        assert!(first_update.state.loaded);
        assert_eq!(
            listed_job_ids(&first_update.state.snapshot),
            ["seeded-during-catalog"]
        );
        assert_eq!(
            listed_job_ids(&live.state().snapshot),
            ["seeded-during-catalog"]
        );

        // Once the pending job read completes, the fresh list replaces the seeded one.
        release_job_read.send_replace(true);
        wait_job_ids(
            &live,
            &["after-watch-read"],
            Duration::from_secs(5),
            "pending job read replaces seeded list once it arrives",
        )
        .await;
    };
    tokio::join!(server, exercised);
}

fn assistant_stream_event(session_id: SessionId, text: &str) -> Event {
    Event::SessionLive(SessionLiveEvent {
        session_id,
        kind: SessionLiveEventKind::AssistantTextStreamUpdated {
            output_position: None,
            turn_id: "turn".to_owned(),
            segment_id: "segment".to_owned(),
            segment_order: 0,
            update: TextStreamUpdate {
                generation: 0,
                first_revision: 1,
                revision: 1,
                operation: TextStreamOperation::Append {
                    expected_offset: 0,
                    text: text.to_owned(),
                },
            },
        },
    })
}

fn app_with_updates(
    client: BcodeClient,
    working_directory: &Path,
) -> (
    super::HyperChadAppState,
    Arc<LatestSnapshotUpdates>,
    hyperchad::router::Router,
) {
    let state = super::HyperChadAppState::new_in_working_directory(
        client,
        "jobs-token",
        working_directory.to_path_buf(),
    );
    let updates = Arc::new(LatestSnapshotUpdates::default());
    *state.renderer_tx.lock().expect("renderer_tx") = Some(Arc::clone(&updates));
    let router = super::router_from_state(state.clone());
    (state, updates, router)
}

async fn wait_flag(rx: &mut watch::Receiver<bool>, label: &str) {
    tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|flag| *flag))
        .await
        .expect(label)
        .expect("watch channel");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn second_page_populated_jobs_survive_intervening_text_update_on_existing_watch() {
    let directory = test_socket_dir();
    let daemon_endpoint = IpcEndpoint::unix_socket(directory.path().join("daemon.sock"));
    let relay_endpoint = IpcEndpoint::unix_socket(directory.path().join("relay.sock"));
    let shutdown = bcode_agent_runtime::CancellationToken::new();
    let (locations, server) = super::browser_api::browser_consumers::embedded_test_daemon(
        directory.path(),
        daemon_endpoint.clone(),
        shutdown.clone(),
    );
    let direct_client =
        BcodeClient::for_state_location(daemon_endpoint.clone(), locations.primary());
    let relayed_client =
        BcodeClient::for_state_location(relay_endpoint.clone(), locations.primary());

    let exercised = async {
        let _shutdown_guard = ShutdownGuard::new(shutdown);
        wait_daemon_ready(&direct_client).await;
        let session_id = direct_client
            .create_session_in_working_directory(None, directory.path().to_path_buf())
            .await
            .expect("session")
            .id;

        // 1: page 1 SSR -> empty, 2: watch initial read -> empty (notified), 3: page 2 SSR ->
        // running job, 4: watch refresh triggered by page 2 -> delayed until released.
        let scripted = Arc::new(GatedJobAnswer::default());
        scripted.push_immediate(Vec::new());
        let (mut initial_read_seen, release_initial_read) = scripted.push_held(Vec::new());
        release_initial_read.send_replace(true);
        scripted.push_immediate(vec![running_job("started-before-page-2")]);
        let (mut refresh_started, release_refresh) =
            scripted.push_held(vec![running_job("after-delayed-refresh")]);
        let answers: SessionJobAnswers =
            Arc::new(Mutex::new(BTreeMap::from([(session_id, scripted)])));
        let (injected, _) = broadcast::channel(8);
        let _relay = spawn_gated_relay_full(
            &relay_endpoint,
            daemon_endpoint.clone(),
            answers,
            None,
            Some(injected.clone()),
        );

        let (state, updates, router) = app_with_updates(relayed_client, directory.path());
        let scope = state.render_scope(session_id);
        let page_path = format!(
            "/session/{session_id}?token=jobs-token&hyperchad-event-scope={}",
            scope.0
        );
        assert!(
            !navigate_text(&router, &page_path)
                .await
                .contains("started-before-page-2")
        );
        let first_update = tokio::time::timeout(Duration::from_secs(5), updates.next())
            .await
            .expect("existing watch loaded");
        assert!(first_update.state.loaded);
        assert_eq!(
            listed_job_ids(&first_update.state.snapshot),
            Vec::<String>::new()
        );
        wait_flag(&mut initial_read_seen, "initial watch read completed").await;
        drain_updates(&updates).await;

        let second_page = navigate_text(&router, &page_path).await;
        assert!(second_page.contains("make started-before-page-2"));
        assert!(second_page.contains("Stop…"));
        wait_flag(&mut refresh_started, "watch refresh started after page 2").await;

        let marker = "intervening-assistant-text";
        injected
            .send(assistant_stream_event(session_id, marker))
            .expect("inject assistant text");
        let text_update = wait_text_update(
            &updates,
            &scope,
            marker,
            Duration::from_secs(5),
            "intervening assistant text update published",
        )
        .await;
        assert_eq!(
            listed_job_ids(&text_update.state.snapshot),
            ["started-before-page-2"]
        );
        let rendered = rendered_live_regions(&state, &text_update);
        assert!(rendered.contains(marker));
        assert!(rendered.contains("make started-before-page-2"));
        assert!(rendered.contains("Stop…"));

        release_refresh.send_replace(true);
        let refreshed = wait_job_update(
            &updates,
            &["after-delayed-refresh"],
            Duration::from_secs(5),
            "delayed watch refresh applies fresh jobs",
        )
        .await;
        let refreshed_regions = rendered_live_regions(&state, &refreshed);
        assert!(refreshed_regions.contains("make after-delayed-refresh"));
        assert!(!refreshed_regions.contains("make started-before-page-2"));
    };
    tokio::join!(server, exercised);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_empty_refresh_clears_second_page_seeded_jobs_without_intervening_event() {
    let directory = test_socket_dir();
    let daemon_endpoint = IpcEndpoint::unix_socket(directory.path().join("daemon.sock"));
    let relay_endpoint = IpcEndpoint::unix_socket(directory.path().join("relay.sock"));
    let shutdown = bcode_agent_runtime::CancellationToken::new();
    let (locations, server) = super::browser_api::browser_consumers::embedded_test_daemon(
        directory.path(),
        daemon_endpoint.clone(),
        shutdown.clone(),
    );
    let direct_client =
        BcodeClient::for_state_location(daemon_endpoint.clone(), locations.primary());
    let relayed_client =
        BcodeClient::for_state_location(relay_endpoint.clone(), locations.primary());

    let exercised = async {
        let _shutdown_guard = ShutdownGuard::new(shutdown);
        wait_daemon_ready(&direct_client).await;
        let session_id = direct_client
            .create_session_in_working_directory(None, directory.path().to_path_buf())
            .await
            .expect("session")
            .id;

        // 1: page 1 SSR -> empty, 2: watch initial read -> empty (notified), 3: page 2 SSR ->
        // running job, 4: watch refresh triggered by page 2 -> delayed empty list.
        let scripted = Arc::new(GatedJobAnswer::default());
        scripted.push_immediate(Vec::new());
        let (mut initial_read_seen, release_initial_read) = scripted.push_held(Vec::new());
        release_initial_read.send_replace(true);
        scripted.push_immediate(vec![running_job("stale-after-exit")]);
        let (mut refresh_started, release_refresh) = scripted.push_held(Vec::new());
        let answers: SessionJobAnswers =
            Arc::new(Mutex::new(BTreeMap::from([(session_id, scripted)])));
        let _relay = spawn_gated_relay(&relay_endpoint, daemon_endpoint.clone(), answers);

        let (state, updates, router) = app_with_updates(relayed_client, directory.path());
        let scope = state.render_scope(session_id);
        let page_path = format!(
            "/session/{session_id}?token=jobs-token&hyperchad-event-scope={}",
            scope.0
        );
        let liveness_path = format!("/live/session/{session_id}?token=jobs-token&seen_revision=0");

        assert!(
            !navigate_text(&router, &page_path)
                .await
                .contains("stale-after-exit")
        );
        let first_update = tokio::time::timeout(Duration::from_secs(5), updates.next())
            .await
            .expect("existing watch loaded");
        assert!(first_update.state.loaded);
        assert_eq!(
            listed_job_ids(&first_update.state.snapshot),
            Vec::<String>::new()
        );
        wait_flag(&mut initial_read_seen, "initial watch read completed").await;
        drain_updates(&updates).await;

        let second_page = navigate_text(&router, &page_path).await;
        assert!(second_page.contains("make stale-after-exit"));
        assert!(second_page.contains("Stop…"));
        wait_flag(&mut refresh_started, "watch refresh started after page 2").await;
        assert!(
            navigate_text(&router, &liveness_path)
                .await
                .contains("make stale-after-exit")
        );

        // Without any intervening event, the fresh empty read must publish and clear the seeded
        // job and Stop control from both live updates and liveness polls.
        release_refresh.send_replace(true);
        let cleared = wait_job_update(
            &updates,
            &[],
            Duration::from_secs(5),
            "empty refresh must publish to clear seeded job",
        )
        .await;
        let cleared_regions = rendered_live_regions(&state, &cleared);
        assert!(!cleared_regions.contains("make stale-after-exit"));
        assert!(!cleared_regions.contains("Stop…"));

        let liveness_after = navigate_text(&router, &liveness_path).await;
        assert!(!liveness_after.contains("make stale-after-exit"));
        assert!(!liveness_after.contains("Stop…"));
    };
    tokio::join!(server, exercised);
}

fn unavailable_plugin_list(plugin_id: &str) -> BackgroundJobList {
    BackgroundJobList {
        unavailable_plugins: vec![plugin_id.to_owned()],
        ..BackgroundJobList::default()
    }
}

async fn wait_unavailable_plugin(
    live: &super::live_sessions::LiveSession,
    plugin_id: &str,
    timeout: Duration,
    label: &str,
) {
    tokio::time::timeout(timeout, async {
        while !live
            .state()
            .snapshot
            .runtime
            .background_jobs
            .as_ref()
            .is_some_and(|list| {
                list.jobs.is_empty()
                    && list
                        .unavailable_plugins
                        .iter()
                        .any(|plugin| plugin == plugin_id)
            })
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect(label);
}

async fn open_initial_watched_page(
    router: &hyperchad::router::Router,
    state: &super::HyperChadAppState,
    updates: &LatestSnapshotUpdates,
    session_id: SessionId,
    initial_read_seen: &mut watch::Receiver<bool>,
    expected_jobs: &[&str],
) -> (String, Arc<super::live_sessions::LiveSession>, u64) {
    let scope = state.render_scope(session_id);
    let page_path = format!(
        "/session/{session_id}?token=jobs-token&hyperchad-event-scope={}",
        scope.0
    );
    let _ = navigate_text(router, &page_path).await;
    let first_update = tokio::time::timeout(Duration::from_secs(5), updates.next())
        .await
        .expect("existing watch loaded");
    assert!(first_update.state.loaded);
    wait_flag(initial_read_seen, "initial watch read completed").await;
    let live = state.keep_live(session_id);
    wait_job_ids(&live, expected_jobs, Duration::from_secs(5), "initial jobs").await;
    drain_updates(updates).await;
    let revision = live.state().revision;
    (page_path, live, revision)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_unavailable_watch_read_during_page_load_recovers_running_job() {
    let directory = test_socket_dir();
    let daemon_endpoint = IpcEndpoint::unix_socket(directory.path().join("daemon.sock"));
    let relay_endpoint = IpcEndpoint::unix_socket(directory.path().join("relay.sock"));
    let shutdown = bcode_agent_runtime::CancellationToken::new();
    let (locations, server) = super::browser_api::browser_consumers::embedded_test_daemon(
        directory.path(),
        daemon_endpoint.clone(),
        shutdown.clone(),
    );
    let direct_client =
        BcodeClient::for_state_location(daemon_endpoint.clone(), locations.primary());
    let relayed_client =
        BcodeClient::for_state_location(relay_endpoint.clone(), locations.primary());

    let exercised = async {
        let _shutdown_guard = ShutdownGuard::new(shutdown);
        wait_daemon_ready(&direct_client).await;
        let session_id = direct_client
            .create_session_in_working_directory(None, directory.path().to_path_buf())
            .await
            .expect("session")
            .id;

        // 1: page 1 SSR -> empty, 2: watch initial read -> empty, 3: watch read during page 2
        // load -> plugin unavailable (empty jobs, stops periodic polling), 4: page 2 SSR after
        // plugin recovers -> running job, 5: coalesced watch refresh -> running job.
        let scripted = Arc::new(GatedJobAnswer::default());
        scripted.push_immediate(Vec::new());
        let (mut initial_read_seen, release_initial_read) = scripted.push_held(Vec::new());
        release_initial_read.send_replace(true);
        scripted.push_list(unavailable_plugin_list("bcode.shell"));
        scripted.push_immediate(vec![running_job("recovered-after-unavailable")]);
        let (mut recovery_read_started, release_recovery_read) =
            scripted.push_held(vec![running_job("recovered-after-unavailable")]);

        let attach_gate = Arc::new(OneShotGate::default());
        let answers: SessionJobAnswers =
            Arc::new(Mutex::new(BTreeMap::from([(session_id, scripted)])));
        let _relay = spawn_gated_relay_with_controls(
            &relay_endpoint,
            daemon_endpoint.clone(),
            answers,
            RelayControls {
                catalog_gate: None,
                attach_gate: Some(Arc::clone(&attach_gate)),
                injected: None,
            },
        );

        let (state, updates, router) = app_with_updates(relayed_client, directory.path());
        let (page_path, live, r_before) = open_initial_watched_page(
            &router,
            &state,
            &updates,
            session_id,
            &mut initial_read_seen,
            &[],
        )
        .await;

        // Pause page 2 after it captures loaded_revision = r_before and before its job list read.
        let (mut page2_paused, release_page2) = attach_gate.arm();
        let router_for_page2 = router.clone();
        let page2_path = page_path.clone();
        let page2_task =
            tokio::spawn(async move { navigate_text(&router_for_page2, &page2_path).await });
        wait_flag(&mut page2_paused, "page 2 paused after capturing revision").await;

        // Watch publishes the unavailable/empty result (advancing jobs_revision past r_before).
        live.refresh();
        wait_unavailable_plugin(
            &live,
            "bcode.shell",
            Duration::from_secs(5),
            "watch published unavailable plugin result during page 2 load",
        )
        .await;
        assert!(live.state().revision > r_before);
        drain_updates(&updates).await;

        // Plugin recovers before page 2 completes its list call; page 2 renders the running job.
        release_page2.send_replace(true);
        let page2 = page2_task.await.expect("page 2 task");
        assert!(page2.contains("make recovered-after-unavailable"));
        assert!(page2.contains("Stop…"));

        // Without any further session event or user action, the watch schedules a coalesced read
        // and recovers the running job on both live updates and liveness polls.
        wait_flag(
            &mut recovery_read_started,
            "watch must schedule a coalesced read after rejecting differing page 2 jobs",
        )
        .await;
        release_recovery_read.send_replace(true);
        let recovered = wait_job_update(
            &updates,
            &["recovered-after-unavailable"],
            Duration::from_secs(5),
            "watch must publish recovered running job without another event",
        )
        .await;
        let rendered = rendered_live_regions(&state, &recovered);
        assert!(rendered.contains("make recovered-after-unavailable"));
        assert!(rendered.contains("Stop…"));

        let liveness = navigate_text(
            &router,
            &format!("/live/session/{session_id}?token=jobs-token&seen_revision={r_before}"),
        )
        .await;
        assert!(liveness.contains("make recovered-after-unavailable"));
        assert!(liveness.contains("Stop…"));
    };
    tokio::join!(server, exercised);
}

fn assert_rendered_job_presence(rendered: &str, expected_job_id: Option<&str>, stale_id: &str) {
    if let Some(job_id) = expected_job_id {
        assert!(rendered.contains(&format!("make {job_id}")));
        assert!(rendered.contains("Stop…"));
    } else {
        assert!(!rendered.contains(&format!("make {stale_id}")));
        assert!(!rendered.contains("Stop…"));
    }
}

struct StalePageScript {
    scripted: Arc<GatedJobAnswer>,
    initial_read_seen: watch::Receiver<bool>,
    page2_jobs_started: watch::Receiver<bool>,
    release_page2_jobs: watch::Sender<bool>,
    confirm_read_started: watch::Receiver<bool>,
    release_confirm_read: watch::Sender<bool>,
}

fn script_stale_page_vs_newer_watch(
    initial_job: Option<&str>,
    newer_watch_job: Option<&str>,
) -> StalePageScript {
    let jobs_vec = |id: Option<&str>| id.map(running_job).into_iter().collect::<Vec<_>>();
    let scripted = Arc::new(GatedJobAnswer::default());
    scripted.push_immediate(jobs_vec(initial_job));
    let (initial_read_seen, release_initial_read) = scripted.push_held(jobs_vec(initial_job));
    release_initial_read.send_replace(true);
    let (page2_jobs_started, release_page2_jobs) = scripted.push_held(jobs_vec(initial_job));
    scripted.push_immediate(jobs_vec(newer_watch_job));
    let (confirm_read_started, release_confirm_read) =
        scripted.push_held(jobs_vec(newer_watch_job));
    StalePageScript {
        scripted,
        initial_read_seen,
        page2_jobs_started,
        release_page2_jobs,
        confirm_read_started,
        release_confirm_read,
    }
}

struct StalePageScenario<'a> {
    initial_job: Option<&'a str>,
    newer_watch_job: Option<&'a str>,
    stale_job_id: &'a str,
    text_marker: &'a str,
}

async fn assert_watch_preserved_across_text_and_liveness(
    state: &super::HyperChadAppState,
    updates: &LatestSnapshotUpdates,
    router: &hyperchad::router::Router,
    injected: &broadcast::Sender<Event>,
    session_id: SessionId,
    r_before: u64,
    scenario: &StalePageScenario<'_>,
) {
    let scope = state.render_scope(session_id);
    let newer_expected = scenario.newer_watch_job.into_iter().collect::<Vec<_>>();
    injected
        .send(assistant_stream_event(session_id, scenario.text_marker))
        .expect("inject text");
    let text_update = wait_text_update(
        updates,
        &scope,
        scenario.text_marker,
        Duration::from_secs(5),
        "intervening text update",
    )
    .await;
    assert_eq!(listed_job_ids(&text_update.state.snapshot), newer_expected);
    let rendered = rendered_live_regions(state, &text_update);
    assert!(rendered.contains(scenario.text_marker));
    assert_rendered_job_presence(&rendered, scenario.newer_watch_job, scenario.stale_job_id);

    let liveness = navigate_text(
        router,
        &format!("/live/session/{session_id}?token=jobs-token&seen_revision={r_before}"),
    )
    .await;
    assert_rendered_job_presence(&liveness, scenario.newer_watch_job, scenario.stale_job_id);
}

async fn run_stale_page_vs_newer_watch_scenario(scenario: &StalePageScenario<'_>) {
    let directory = test_socket_dir();
    let daemon_endpoint = IpcEndpoint::unix_socket(directory.path().join("daemon.sock"));
    let relay_endpoint = IpcEndpoint::unix_socket(directory.path().join("relay.sock"));
    let shutdown = bcode_agent_runtime::CancellationToken::new();
    let (locations, server) = super::browser_api::browser_consumers::embedded_test_daemon(
        directory.path(),
        daemon_endpoint.clone(),
        shutdown.clone(),
    );
    let direct_client =
        BcodeClient::for_state_location(daemon_endpoint.clone(), locations.primary());
    let relayed_client =
        BcodeClient::for_state_location(relay_endpoint.clone(), locations.primary());

    let exercised = async {
        let _shutdown_guard = ShutdownGuard::new(shutdown);
        wait_daemon_ready(&direct_client).await;
        let session_id = direct_client
            .create_session_in_working_directory(None, directory.path().to_path_buf())
            .await
            .expect("session")
            .id;

        let mut script =
            script_stale_page_vs_newer_watch(scenario.initial_job, scenario.newer_watch_job);
        let (injected, _) = broadcast::channel(8);
        let answers: SessionJobAnswers =
            Arc::new(Mutex::new(BTreeMap::from([(session_id, script.scripted)])));
        let _relay = spawn_gated_relay_full(
            &relay_endpoint,
            daemon_endpoint.clone(),
            answers,
            None,
            Some(injected.clone()),
        );

        let (state, updates, router) = app_with_updates(relayed_client, directory.path());
        let initial_expected = scenario.initial_job.into_iter().collect::<Vec<_>>();
        let newer_expected = scenario.newer_watch_job.into_iter().collect::<Vec<_>>();
        let (page_path, live, r_before) = open_initial_watched_page(
            &router,
            &state,
            &updates,
            session_id,
            &mut script.initial_read_seen,
            &initial_expected,
        )
        .await;

        let router_for_page2 = router.clone();
        let page2_task =
            tokio::spawn(async move { navigate_text(&router_for_page2, &page_path).await });
        wait_flag(&mut script.page2_jobs_started, "page 2 job read started").await;

        live.refresh();
        wait_job_ids(
            &live,
            &newer_expected,
            Duration::from_secs(5),
            "watch published newer job state",
        )
        .await;
        drain_updates(&updates).await;

        script.release_page2_jobs.send_replace(true);
        let _ = page2_task.await.expect("page 2 task");
        assert_eq!(listed_job_ids(&live.state().snapshot), newer_expected);
        tokio::time::timeout(
            Duration::from_secs(1),
            script.confirm_read_started.wait_for(|started| *started),
        )
        .await
        .expect("coalesced confirmation read started immediately")
        .expect("confirm channel");

        assert_watch_preserved_across_text_and_liveness(
            &state, &updates, &router, &injected, session_id, r_before, scenario,
        )
        .await;

        script.release_confirm_read.send_replace(true);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(listed_job_ids(&live.state().snapshot), newer_expected);
    };
    tokio::join!(server, exercised);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_newer_empty_watch_read_is_not_regressed_by_stale_page_jobs() {
    run_stale_page_vs_newer_watch_scenario(&StalePageScenario {
        initial_job: Some("already-exited"),
        newer_watch_job: None,
        stale_job_id: "already-exited",
        text_marker: "text-after-stale-populated-page",
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_newer_watch_jobs_survive_stale_empty_page_list() {
    run_stale_page_vs_newer_watch_scenario(&StalePageScenario {
        initial_job: None,
        newer_watch_job: Some("started-during-page-2"),
        stale_job_id: "started-during-page-2",
        text_marker: "text-after-stale-empty-page",
    })
    .await;
}
