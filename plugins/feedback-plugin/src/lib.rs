#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Feedback plugin: owns the feedback store inside the daemon.
//!
//! * `feedback/v1` serves typed store operations to clients such as `bcode feedback`
//!   and `bcode-feedback`, acting as [`bcode_feedback_models::Actor::User`], except that triage,
//!   agent notes, resolving and report settling act as [`bcode_feedback_models::Actor::Agent`].
//! * `tool/v2` gives every session `feedback.*` tools acting as [`bcode_feedback_models::Actor::Agent`],
//!   except that items from `feedback.record` count as the person's. Tool output redacts
//!   sensitive facet values.
//!
//! * While active in the daemon, a dispatcher delivers queued triage requests to the
//!   intake session ([`bcode_feedback_client::worker`]), so items whose submitting
//!   application closed, or that were queued during an outage, are triaged once the daemon
//!   (or a restarted one) can deliver them.
//! * `host-failure-observer/v1` files host-observed failures as detector reports.
//! * `prompt-contribution/v1` tells agents when to use `feedback.report`.
//!
//! The store opens lazily on first use, so a damaged or newer feedback database fails only
//! feedback operations and never the daemon.

mod detectors;
mod policy;
mod reporting;
mod search;
mod serve_cli;
mod service;
mod tools;
mod transcript;
mod worker;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bcode_feedback::remote::{RemoteFeedbackAuth, RemoteFeedbackClient, RemoteFeedbackError};
use bcode_feedback::{FeedbackStore, FeedbackStoreError};
use bcode_feedback_models::contract;
use bcode_feedback_models::{
    Actor, AdjudicateReportRequest, AttachFeedbackRequest, DetachOccurrenceRequest,
    ExportReportsPage, ExportReportsRequest, FeedbackId, FeedbackItem, FeedbackPage, FeedbackQuery,
    LinkFeedbackRequest, MergeFeedbackRequest, NoteFeedbackRequest, OutboxFlushResult,
    RecordFeedbackRequest, ReportFeedbackRequest, ReportId, ReportReceipt, ReportState,
    SetFeedbackStatusRequest, StoredReport, TriageFeedbackRequest, UnmergeFeedbackRequest,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::definition::product_invocation;
use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::prompt_contribution::contract::{self as guidance, v1::PromptContribution};
use bcode_plugin_sdk::prompt_contribution::{
    PromptContributionRequest, PromptContributionResponse,
};
use bcode_plugin_sdk::{host_failure, prompt_contribution};
use bcode_tool::{
    ToolEvent, ToolInvocationRequest, ToolInvocationResponse, ToolList, ToolPreparationRequest,
    ToolPreparationResponse,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use clap::{CommandFactory as _, FromArgMatches as _};
use host_failure::contract::{self as failures, v1::HostFailureObserver};

pub use bcode_feedback_models::FEEDBACK_PLUGIN_ID as PLUGIN_ID;

/// Daemon-side owner of the feedback store.
#[derive(Default)]
pub struct FeedbackPlugin {
    /// Store work runs here, off the host's executor, next to the triage dispatcher.
    runtime: RetainedRuntime,
    feedback: Arc<Feedback>,
}

/// Cache key identifying a configured remote feedback client.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteKey {
    url: String,
    auth: RemoteFeedbackAuth,
    machine: Option<String>,
}

/// The feedback store, opened on first use, plus cached remote client when configured.
#[derive(Default)]
struct Feedback {
    /// An explicit state location instead of the process default.
    state_dir: Option<PathBuf>,
    store: Mutex<Option<FeedbackStore>>,
    /// Cached remote client for the active remote configuration.
    remote_client: Mutex<Option<(RemoteKey, Arc<RemoteFeedbackClient>)>>,
    /// What was last logged as wrong with the configured report policy.
    logged_problems: Mutex<Vec<String>>,
}

/// The open store, held for one operation: operations take turns.
struct OpenStore<'a>(MutexGuard<'a, Option<FeedbackStore>>);

impl std::ops::Deref for OpenStore<'_> {
    type Target = FeedbackStore;

    fn deref(&self) -> &FeedbackStore {
        self.0
            .as_ref()
            .expect("the store is opened before it is held")
    }
}

impl Feedback {
    fn store(&self) -> Result<OpenStore<'_>, FeedbackStoreError> {
        let mut store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        if store.is_none() {
            let state_dir = self
                .state_dir
                .clone()
                .unwrap_or_else(bcode_config::default_state_dir);
            *store = Some(FeedbackStore::open_in_state_dir(&state_dir)?);
        }
        Ok(OpenStore(store))
    }

    /// Durable opaque identity of this daemon's local session store.
    pub(crate) fn local_session_authority(&self) -> author::Result<String> {
        let store = self.store().map_err(|error| service::store_error(&error))?;
        store
            .session_authority()
            .map_err(|error| service::store_error(&error))
    }

    /// Resolve and cache the remote feedback client when `[plugins.config."bcode.feedback".remote]`
    /// is configured; returns `Ok(None)` when operating against the local database.
    pub(crate) fn remote(
        &self,
        context: &ProductInvocationContext,
    ) -> author::Result<Option<Arc<RemoteFeedbackClient>>> {
        let Some(config) = policy::remote_config(context)
            .map_err(|message| author::Error::service("invalid_request", message))?
        else {
            return Ok(None);
        };
        let key = RemoteKey {
            url: config.url.clone(),
            auth: config.auth.clone(),
            machine: config.machine.clone(),
        };
        let mut cache = self
            .remote_client
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((cached_key, client)) = cache.as_ref()
            && *cached_key == key
        {
            return Ok(Some(Arc::clone(client)));
        }
        let client = Arc::new(
            RemoteFeedbackClient::new(config)
                .map_err(|error| author::Error::service(error.code(), error.to_string()))?,
        );
        *cache = Some((key, Arc::clone(&client)));
        drop(cache);
        Ok(Some(client))
    }

    /// The configured report policy. What is wrong with it is logged once, and again whenever
    /// that changes.
    fn policy(&self, context: &ProductInvocationContext) -> policy::ConfiguredPolicy {
        let configured = policy::report_policy(context);
        let mut logged = self
            .logged_problems
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *logged != configured.problems {
            for problem in &configured.problems {
                tracing::warn!(%problem, "feedback: invalid report policy value");
            }
            logged.clone_from(&configured.problems);
        }
        drop(logged);
        configured
    }

    /// Return whether a direct (non-imported) request explicitly names a machine other than this
    /// host, so local session transcript capture must be skipped to prevent cross-machine
    /// transcript disclosure.
    pub(crate) fn is_foreign_direct_machine(
        supplied_machine: Option<&str>,
        authenticated_machine: Option<&str>,
        configured_machine: Option<&str>,
        local_machine: Option<&str>,
    ) -> bool {
        let Some(supplied) = supplied_machine else {
            return false;
        };
        let any_known_local = authenticated_machine.is_some()
            || configured_machine.is_some()
            || local_machine.is_some();
        any_known_local
            && authenticated_machine != Some(supplied)
            && configured_machine != Some(supplied)
            && local_machine != Some(supplied)
    }

    /// Populate provenance (`machine`, `app_version`), durable originating `session_authority`,
    /// and optional bounded transcript on `request`.
    ///
    /// Imported reports (`request.imported == true`) are never enriched with collector-local
    /// metadata, local session authority, or local session transcripts, preventing cross-machine
    /// transcript disclosure and cross-store notice routing on colliding session IDs.
    fn enrich_report(
        &self,
        context: &ProductInvocationContext,
        remote: Option<&RemoteFeedbackClient>,
        request: &mut ReportFeedbackRequest,
    ) {
        if request.imported {
            return;
        }
        if request.reporter.app_version.is_none() {
            request.reporter.app_version = Some(env!("CARGO_PKG_VERSION").into());
        }
        let target_matches_remote = !request.destination_unknown
            && remote.is_some_and(|client| {
                request.target_origin.as_deref().is_none_or(|raw| {
                    bcode_feedback::remote::validate_origin(raw)
                        .is_ok_and(|origin| origin == client.origin())
                })
            });
        let authenticated_machine = target_matches_remote
            .then(|| remote.and_then(RemoteFeedbackClient::authenticated_machine_name))
            .flatten();
        let configured_machine = policy::configured_machine(context);
        let local_machine = authenticated_machine
            .clone()
            .or_else(|| configured_machine.clone())
            .or_else(|| remote.and_then(RemoteFeedbackClient::machine_name))
            .or_else(local_hostname);
        // Evaluate foreign-machine transcript protection against the caller-supplied machine name
        // BEFORE canonicalizing direct provenance to the authenticated DeviceFile identity so an
        // explicitly foreign machine name never triggers local session transcript capture.
        let foreign_machine = Self::is_foreign_direct_machine(
            request.reporter.machine.as_deref(),
            authenticated_machine.as_deref(),
            configured_machine.as_deref(),
            local_machine.as_deref(),
        );
        // Direct (non-imported) reports delivered to a remote service with an Ed25519 DeviceFile
        // are stamped with that authenticated identity by the server. Canonicalize any missing,
        // alias, or conflicting direct machine name before queueing so offline outbox exports,
        // collector pull imports, and direct source flushes share one (machine, delivery_id) key.
        if target_matches_remote
            && let Some(client) = remote
            && authenticated_machine.is_some()
        {
            client.canonicalize_direct_report(request);
        } else if request.reporter.machine.is_none() {
            request.reporter.machine.clone_from(&local_machine);
        }
        if foreign_machine {
            return;
        }
        if !request.destination_unknown
            && request.session_authority.is_none()
            && let Ok(authority) = self.local_session_authority()
        {
            request.session_authority = Some(authority);
        }
        let transcript_policy = policy::transcript_policy(context);
        if transcript_policy.include
            && request.transcript.is_none()
            && let Some(session_id) = request.reporter.session_id.as_deref()
        {
            request.transcript =
                transcript::capture_for_session(session_id, transcript_policy.max_bytes);
        }
    }

    /// File a report against the remote feedback service (falling back to the local offline outbox
    /// when unreachable) or against the local database.
    ///
    /// Reports that carry a bound [`ReportFeedbackRequest::target_origin`] are never forwarded to a
    /// different remote service; if the configured remote does not match that origin (or no remote
    /// is configured), the report is preserved locally in the outbox bound to its intended origin.
    pub(crate) fn file_report(
        &self,
        context: &ProductInvocationContext,
        mut request: ReportFeedbackRequest,
    ) -> author::Result<ReportReceipt> {
        policy::check_reports_enabled(context, request.reporter.kind)
            .map_err(|message| author::Error::service("forbidden", message))?;
        let remote = self.remote(context)?;
        self.enrich_report(context, remote.as_deref(), &mut request);
        let now = now_ms();
        if request.destination_unknown {
            return self.preserve_unknown_destination(
                &request,
                remote.as_deref().map(RemoteFeedbackClient::origin),
                now,
            );
        }
        let intended_origin =
            match request.target_origin.as_deref() {
                Some(raw) => Some(bcode_feedback::remote::validate_origin(raw).map_err(
                    |error| author::Error::service("invalid_request", error.to_string()),
                )?),
                None => None,
            };
        if let Some(ref origin) = intended_origin {
            request.target_origin = Some(origin.clone());
        }
        if let Some(intended) = intended_origin.as_deref() {
            let active_matches = remote
                .as_deref()
                .is_some_and(|configured| configured.origin() == intended);
            if !active_matches {
                return self.preserve_for_intended_origin(
                    &request,
                    intended,
                    remote.as_deref().map(RemoteFeedbackClient::origin),
                    now,
                );
            }
        }
        if let Some(remote) = remote {
            if request.delivery_id.is_none() {
                request.delivery_id =
                    Some(format!("outbox-{now:x}-{}", uuid::Uuid::new_v4().simple()));
            }
            if request.reported_at_ms.is_none() {
                request.reported_at_ms = Some(now);
            }
            match remote.report(&request) {
                Ok(receipt) => return Ok(receipt),
                Err(error) if error.is_offline() => {
                    let store = self.store().map_err(|err| service::store_error(&err))?;
                    let sender = remote.machine_name();
                    let entry = store
                        .enqueue_outbox_for_sender(
                            &request,
                            Some(remote.origin()),
                            sender.as_deref(),
                            now,
                        )
                        .map_err(|err| service::store_error(&err))?;
                    drop(store);
                    tracing::info!(
                        outbox_id = entry.id,
                        %error,
                        "feedback: remote service unreachable; queued report in local outbox"
                    );
                    return Ok(ReportReceipt {
                        report: ReportId(entry.id),
                        state: ReportState::Received,
                        item: None,
                        message: format!(
                            "queued locally (offline) as outbox-{}; will send when the feedback service is reachable",
                            entry.id
                        ),
                        replayed: false,
                    });
                }
                Err(error) => return Err(remote_error(&error)),
            }
        }
        let policy = self.policy(context).policy;
        self.store()
            .and_then(|store| store.report(&request, &policy, now))
            .map_err(|error| service::store_error(&error))
    }

    fn preserve_for_intended_origin(
        &self,
        request: &ReportFeedbackRequest,
        intended: &str,
        configured_origin: Option<&str>,
        now: u64,
    ) -> author::Result<ReportReceipt> {
        let store = self.store().map_err(|err| service::store_error(&err))?;
        let entry = store
            .enqueue_outbox_for_sender(request, Some(intended), None, now)
            .map_err(|err| service::store_error(&err))?;
        drop(store);
        let message = configured_origin.map_or_else(
            || {
                format!(
                    "preserved locally for {intended} (outbox-{}); not forwarded because no matching remote feedback service is configured",
                    entry.id
                )
            },
            |configured| {
                format!(
                    "preserved locally for {intended} (outbox-{}); not forwarded to configured remote {configured}",
                    entry.id
                )
            },
        );
        Ok(ReportReceipt {
            report: ReportId(entry.id),
            state: ReportState::Received,
            item: None,
            message,
            replayed: false,
        })
    }

    fn preserve_unknown_destination(
        &self,
        request: &ReportFeedbackRequest,
        configured_origin: Option<&str>,
        now: u64,
    ) -> author::Result<ReportReceipt> {
        let store = self.store().map_err(|err| service::store_error(&err))?;
        let entry = store
            .preserve_unbound_outbox(request, now)
            .map_err(|err| service::store_error(&err))?;
        drop(store);
        let message = configured_origin.map_or_else(
            || {
                format!(
                    "preserved locally (unknown destination, outbox-{}); quarantined for explicit recovery and not forwarded automatically",
                    entry.id
                )
            },
            |configured| {
                format!(
                    "preserved locally (unknown destination, outbox-{}); quarantined for explicit recovery and not forwarded to configured remote {configured}",
                    entry.id
                )
            },
        );
        Ok(ReportReceipt {
            report: ReportId(entry.id),
            state: ReportState::Received,
            item: None,
            message,
            replayed: false,
        })
    }

    /// Flush locally queued offline reports to the configured remote feedback service.
    pub(crate) fn flush_outbox(
        &self,
        context: &ProductInvocationContext,
    ) -> author::Result<OutboxFlushResult> {
        let Some(remote) = self.remote(context)? else {
            return Ok(OutboxFlushResult::default());
        };
        let store = self.store().map_err(|error| service::store_error(&error))?;
        remote
            .flush_outbox(&store)
            .map_err(|error| remote_error(&error))
    }

    /// Export stored reports and any queued offline outbox reports from the local database.
    pub(crate) fn export_reports(
        &self,
        request: ExportReportsRequest,
    ) -> author::Result<ExportReportsPage> {
        self.store()
            .and_then(|store| store.export_reports(&request))
            .map_err(|error| service::store_error(&error))
    }

    pub(crate) fn list_items(
        &self,
        context: &ProductInvocationContext,
        query: &FeedbackQuery,
    ) -> author::Result<FeedbackPage> {
        if let Some(remote) = self.remote(context)? {
            return remote.list(query).map_err(|error| remote_error(&error));
        }
        self.store()
            .and_then(|store| store.list(query))
            .map_err(|error| service::store_error(&error))
    }

    pub(crate) fn get_item(
        &self,
        context: &ProductInvocationContext,
        id: FeedbackId,
    ) -> author::Result<FeedbackItem> {
        if let Some(remote) = self.remote(context)? {
            return remote.get(id).map_err(|error| remote_error(&error));
        }
        self.store()
            .and_then(|store| store.get(id))
            .map_err(|error| service::store_error(&error))
    }

    pub(crate) fn stored_report(
        &self,
        context: &ProductInvocationContext,
        id: ReportId,
    ) -> author::Result<StoredReport> {
        if let Some(remote) = self.remote(context)? {
            return remote
                .stored_report(id)
                .map_err(|error| remote_error(&error));
        }
        self.store()
            .and_then(|store| store.stored_report(id))
            .map_err(|error| service::store_error(&error))
    }

    pub(crate) fn record_item(
        &self,
        context: &ProductInvocationContext,
        request: &RecordFeedbackRequest,
        now: u64,
    ) -> author::Result<FeedbackItem> {
        if let Some(remote) = self.remote(context)? {
            return remote.record(request).map_err(|error| remote_error(&error));
        }
        self.store()
            .and_then(|store| store.record(request, now))
            .map_err(|error| service::store_error(&error))
    }

    pub(crate) fn triage_item(
        &self,
        context: &ProductInvocationContext,
        request: &TriageFeedbackRequest,
        now: u64,
    ) -> author::Result<FeedbackItem> {
        if let Some(remote) = self.remote(context)? {
            return remote.triage(request).map_err(|error| remote_error(&error));
        }
        self.store()
            .and_then(|store| store.triage(request, now))
            .map_err(|error| service::store_error(&error))
    }

    pub(crate) fn set_status(
        &self,
        context: &ProductInvocationContext,
        request: &SetFeedbackStatusRequest,
        now: u64,
    ) -> author::Result<FeedbackItem> {
        if let Some(remote) = self.remote(context)? {
            return remote
                .set_status(request)
                .map_err(|error| remote_error(&error));
        }
        self.store()
            .and_then(|store| store.set_status(request, now))
            .map_err(|error| service::store_error(&error))
    }

    pub(crate) fn link_as(
        &self,
        context: &ProductInvocationContext,
        request: &LinkFeedbackRequest,
        actor: Actor,
        now: u64,
    ) -> author::Result<FeedbackItem> {
        if let Some(remote) = self.remote(context)? {
            return remote
                .link_as(request, actor)
                .map_err(|error| remote_error(&error));
        }
        self.store()
            .and_then(|store| store.link_as(request, actor, now))
            .map_err(|error| service::store_error(&error))
    }

    pub(crate) fn note_item(
        &self,
        context: &ProductInvocationContext,
        request: &NoteFeedbackRequest,
        now: u64,
    ) -> author::Result<FeedbackItem> {
        if let Some(remote) = self.remote(context)? {
            return remote.note(request).map_err(|error| remote_error(&error));
        }
        self.store()
            .and_then(|store| store.note(request, now))
            .map_err(|error| service::store_error(&error))
    }

    pub(crate) fn attach_as(
        &self,
        context: &ProductInvocationContext,
        request: &AttachFeedbackRequest,
        actor: Actor,
        now: u64,
    ) -> author::Result<FeedbackItem> {
        if let Some(remote) = self.remote(context)? {
            return remote
                .attach_as(request, actor)
                .map_err(|error| remote_error(&error));
        }
        self.store()
            .and_then(|store| store.attach_as(request, actor, now))
            .map_err(|error| service::store_error(&error))
    }

    pub(crate) fn adjudicate(
        &self,
        context: &ProductInvocationContext,
        request: &AdjudicateReportRequest,
        now: u64,
    ) -> author::Result<ReportReceipt> {
        if let Some(remote) = self.remote(context)? {
            return remote
                .adjudicate(request)
                .map_err(|error| remote_error(&error));
        }
        let policy = self.policy(context).policy;
        self.store()
            .and_then(|store| store.adjudicate(request, &policy, now))
            .map_err(|error| service::store_error(&error))
    }

    pub(crate) fn merge_as(
        &self,
        context: &ProductInvocationContext,
        request: &MergeFeedbackRequest,
        actor: Actor,
        now: u64,
    ) -> author::Result<FeedbackItem> {
        if let Some(remote) = self.remote(context)? {
            return remote
                .merge(request, actor)
                .map_err(|error| remote_error(&error));
        }
        self.store()
            .and_then(|store| store.merge(request, actor, now))
            .map_err(|error| service::store_error(&error))
    }

    pub(crate) fn unmerge_as(
        &self,
        context: &ProductInvocationContext,
        request: &UnmergeFeedbackRequest,
        actor: Actor,
        now: u64,
    ) -> author::Result<FeedbackItem> {
        if let Some(remote) = self.remote(context)? {
            return remote
                .unmerge(request, actor)
                .map_err(|error| remote_error(&error));
        }
        self.store()
            .and_then(|store| store.unmerge(request, actor, now))
            .map_err(|error| service::store_error(&error))
    }

    pub(crate) fn detach_occurrence_as(
        &self,
        context: &ProductInvocationContext,
        request: &DetachOccurrenceRequest,
        actor: Actor,
        now: u64,
    ) -> author::Result<FeedbackItem> {
        if let Some(remote) = self.remote(context)? {
            return remote
                .detach_occurrence(request, actor)
                .map_err(|error| remote_error(&error));
        }
        let policy = self.policy(context).policy;
        self.store()
            .and_then(|store| store.detach_occurrence(request, actor, &policy, now))
            .map_err(|error| service::store_error(&error))
    }

    /// File a host-observed failure as a detector report, unless detectors are off. Never an
    /// error for the host: failures are logged.
    fn observe_failure(
        &self,
        context: &ProductInvocationContext,
        failure: &host_failure::HostFailure,
    ) {
        if policy::switched_off(context, bcode_feedback_models::DETECTORS_CONFIG_KEY) {
            return;
        }
        let Some(request) = detectors::report_for(failure) else {
            return;
        };
        if let Err(error) = self.file_report(context, request) {
            tracing::warn!(%error, "feedback: detector report not filed");
        }
    }
}

pub(crate) fn remote_error(error: &RemoteFeedbackError) -> author::Error {
    author::Error::service(error.code(), error.to_string())
}

fn local_hostname() -> Option<String> {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && s.len() <= bcode_feedback_models::MAX_MACHINE_NAME_BYTES)
}

impl FeedbackPlugin {
    /// Run `work`, which reads and writes the store, with the call's product context.
    async fn run<T: Send + 'static>(
        &self,
        cx: &Call,
        work: impl FnOnce(&Feedback, &ProductInvocationContext) -> T + Send + 'static,
    ) -> author::Result<T> {
        let context = product_invocation(cx)?;
        let feedback = Arc::clone(&self.feedback);
        self.runtime
            .run_blocking(move || work(&feedback, &context))
            .await
            .map_err(|_| author::Error::service("unavailable", "feedback runtime unavailable"))
    }
}

impl Plugin for FeedbackPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::Feedback>()
            .provide::<dyn bcode_tool::contract::v2::Tool>()
            .provide::<dyn HostFailureObserver>()
            .provide::<dyn PromptContribution>();
    }

    /// Start the triage dispatcher. Activation runs only for the daemon-side component.
    ///
    /// Without a dispatcher feedback still records; queued items wait for one.
    fn activate(
        &self,
        _cx: &mut author::Activation,
    ) -> impl Future<Output = author::Result<()>> + Send {
        match worker::start(&self.runtime) {
            Ok(()) => tracing::debug!("feedback: triage and report dispatcher started"),
            Err(error) => tracing::warn!(%error, "feedback: triage dispatcher not started"),
        }
        std::future::ready(Ok(()))
    }

    /// End the dispatcher and wait for store work that is under way.
    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

/// The `feedback.*` model tools, offered and run under the plugin configuration.
impl bcode_tool::contract::v2::Tool for FeedbackPlugin {
    fn list_tools(&self, cx: &Call) -> impl Future<Output = author::Result<ToolList>> + Send {
        std::future::ready(product_invocation(cx).map(|context| tools::list(&context)))
    }

    fn prepare_tool(
        &self,
        cx: &Call,
        request: ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<ToolPreparationResponse>> + Send {
        std::future::ready(
            product_invocation(cx).and_then(|context| tools::prepare(&context, &request)),
        )
    }

    async fn invoke_tool(
        &self,
        cx: &Call,
        request: ToolInvocationRequest,
        _events: TypedServiceEventSink<ToolEvent>,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> author::Result<ToolInvocationResponse> {
        self.run(cx, move |feedback, context| {
            tools::invoke(feedback, context, &request)
        })
        .await
    }
}

/// Files host-observed failures as detector reports.
impl HostFailureObserver for FeedbackPlugin {
    async fn observe(&self, cx: &Call, failure: host_failure::HostFailure) -> author::Result<()> {
        self.run(cx, move |feedback, context| {
            feedback.observe_failure(context, &failure);
        })
        .await
    }
}

/// Guidance for `feedback.report` in the system prompt of turns that offer it, unless
/// configuration turns agent reports off.
impl PromptContribution for FeedbackPlugin {
    fn contribute(
        &self,
        cx: &Call,
        request: PromptContributionRequest,
    ) -> impl Future<Output = author::Result<PromptContributionResponse>> + Send {
        std::future::ready(
            product_invocation(cx).map(|context| PromptContributionResponse {
                sections: guidance_sections(&context, &request),
            }),
        )
    }
}

fn guidance_sections(
    context: &ProductInvocationContext,
    request: &PromptContributionRequest,
) -> Vec<prompt_contribution::PromptSection> {
    reporting::prompt_sections(
        request,
        !policy::switched_off(context, bcode_feedback_models::AGENT_REPORTS_CONFIG_KEY),
    )
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// `bcode feedback`: the shared feedback command line, run against the daemon.
///
/// `fix` and `investigate` admit agent turns under the launch's execution mode and open the
/// session they start in the TUI, unless they run headless (`--headless`, `--json` or without
/// a terminal).
fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    bcode_plugin_sdk::StaticCliRegistration {
        requires_daemon: |matches| matches.subcommand_name() != Some("serve"),
        command: || bcode_feedback_cli::FeedbackCli::command().subcommand(serve_cli::subcommand()),
        invoke: |matches| invoke_cli(matches, bcode_plugin_sdk::StaticCliExecution::default()),
        invoke_with_execution: Some(invoke_cli),
    }
}

fn invoke_cli(
    matches: clap::ArgMatches,
    execution: bcode_plugin_sdk::StaticCliExecution,
) -> bcode_plugin_sdk::StaticCliFuture {
    Box::pin(async move {
        if let Some(("serve", sub_matches)) = matches.subcommand() {
            let args =
                <serve_cli::ServeArgs as clap::FromArgMatches>::from_arg_matches(sub_matches)
                    .map_err(|error| error.to_string())?;
            serve_cli::run(args).await?;
            return Ok(bcode_plugin_sdk::StaticCliOutcome::default());
        }
        let cli = bcode_feedback_cli::FeedbackCli::from_arg_matches(&matches)
            .map_err(|error| error.to_string())?;
        if (execution.bypasses_permissions() || execution.disables_tools())
            && !cli.command.admits_turns()
        {
            return Err(
                "execution-mode flags apply only to `feedback fix` and `feedback investigate`"
                    .to_owned(),
            );
        }
        let client = command_client(
            &cli.command,
            bcode_client::BcodeClient::default_endpoint,
            bcode_client::BcodeClient::default_endpoint_without_runtime_context,
        );
        let outcome = bcode_feedback_cli::run_with_execution(
            cli,
            &client,
            bcode_feedback_cli::Execution {
                permission_mode: execution.permission_mode,
                tools: execution.tool_policy,
            },
        )
        .await?;
        Ok(bcode_plugin_sdk::StaticCliOutcome {
            host_action: outcome.open_session.map(|session_id| {
                bcode_plugin_sdk::StaticCliHostAction::OpenSessionTui { session_id }
            }),
            ..bcode_plugin_sdk::StaticCliOutcome::default()
        })
    })
}

/// The daemon client for one command: with the caller's resolved runtime context only when
/// the command may submit model work, so reading and curating feedback never depends on the
/// caller's provider authentication.
fn command_client(
    command: &bcode_feedback_cli::FeedbackCommand,
    with_runtime_context: impl FnOnce() -> bcode_client::BcodeClient,
    without_runtime_context: impl FnOnce() -> bcode_client::BcodeClient,
) -> bcode_client::BcodeClient {
    if command.submits_model_work() {
        with_runtime_context()
    } else {
        without_runtime_context()
    }
}

/// The plugin's command line.
fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations::default().with_cli(cli_registration())
}

// Identity and service declarations come from the embedded manifest only.
bcode_plugin_sdk::declared_plugin!(
    FeedbackPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            contract::SERVICE_DESCRIPTOR,
            bcode_feedback_models::bpdl::SERVICE_PACKAGES
        ),
        (
            bcode_tool::contract::SERVICE_DESCRIPTOR,
            bcode_tool::bpdl::SERVICE_PACKAGES
        ),
        (
            failures::SERVICE_DESCRIPTOR,
            host_failure::bpdl::SERVICE_PACKAGES
        ),
        (
            guidance::SERVICE_DESCRIPTOR,
            prompt_contribution::bpdl::SERVICE_PACKAGES
        ),
    ],
    frontend = product_registrations(),
);

#[cfg(test)]
mod tests;
