#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Feedback plugin: owns the feedback store inside the daemon.
//!
//! * `bcode.feedback/v1` serves typed store operations to clients such as `bcode feedback`
//!   and `bcode-feedback`, acting as [`Actor::User`].
//! * `tool/v1` gives every session `feedback.*` tools acting as [`Actor::Agent`]. Tool
//!   output redacts sensitive facet values.
//!
//! * While active in the daemon, a dispatcher thread delivers queued triage requests to the
//!   intake session ([`bcode_feedback_client::worker`]), so items whose submitting
//!   application closed, or that were queued during an outage, are triaged once the daemon
//!   (or a restarted one) can deliver them.
//!
//! The store opens lazily on first use, so a damaged or newer feedback database fails only
//! feedback operations and never the daemon.

mod detectors;
mod policy;
mod reporting;
mod search;
mod tools;
mod worker;

use std::path::PathBuf;

use bcode_feedback::{FeedbackStore, FeedbackStoreError};
use bcode_feedback_models::{
    Actor, AnswerFeedbackRequest, AppRepository, AppRepositoryRequest, AttachFeedbackRequest,
    ClaimIntakeSessionRequest, DetachFeedbackRequest, EditFeedbackRequest,
    FEEDBACK_SERVICE_INTERFACE_ID, FeedbackQuery, GetFeedbackRequest,
    INCOMPATIBLE_INTAKE_CONFIG_KEY, IncompatibleIntake, IntakePolicy, LeaseDueTriageRequest,
    LeaseTriageRequest, LinkFeedbackRequest, NoteFeedbackRequest, OP_AGENT_NOTE, OP_ANSWER,
    OP_APP_REPOSITORY, OP_ATTACH, OP_CLAIM_INTAKE_SESSION, OP_DETACH, OP_EDIT, OP_GET,
    OP_INTAKE_POLICY, OP_INTAKE_SESSION, OP_LEASE_DUE_TRIAGE, OP_LEASE_TRIAGE, OP_LINK, OP_LIST,
    OP_NOTE, OP_RECORD, OP_RECORD_FOR_TRIAGE, OP_REQUEST_TRIAGE, OP_RESOLVE, OP_SET_STATUS,
    OP_STARTED_TRIAGES, OP_TRIAGE, OP_TRIAGE_FAILED, OP_TRIAGE_STARTED, OP_TRIAGE_TURN_ENDED,
    OP_UPDATE, REPOS_CONFIG_KEY, RecordFeedbackRequest, RecordForTriageRequest,
    RequestTriageRequest, ResolveFeedbackRequest, SetFeedbackStatusRequest, StartedTriageQuery,
    TriageFailedRequest, TriageFeedbackRequest, TriageStartedRequest, TriageTurnEndedRequest,
    UpdateFeedbackRequest,
};
use bcode_feedback_models::{
    AdjudicationFailedRequest, AdjudicationStartedRequest, AdjudicationTurnEndedRequest,
    ClearRegressionRequest, DetachOccurrenceRequest, LeaseAdjudicationRequest,
    MergeFeedbackRequest, NoticeQuery, NoticesShownRequest, OP_ADJUDICATION_FAILED,
    OP_ADJUDICATION_STARTED, OP_ADJUDICATION_TURN_ENDED, OP_CLEAR_REGRESSION, OP_DETACH_OCCURRENCE,
    OP_LEASE_ADJUDICATION, OP_MERGE, OP_NOTICES_SHOWN, OP_PENDING_NOTICES, OP_REPORT, OP_REPORTS,
    OP_SETTLE_REPORTS, OP_STARTED_ADJUDICATIONS, OP_STATS, OP_UNMERGE, ReportFeedbackRequest,
    ReportQuery, UnmergeFeedbackRequest,
};
use bcode_plugin_sdk::prelude::*;
use clap::{CommandFactory as _, FromArgMatches as _};

pub use bcode_feedback_models::FEEDBACK_PLUGIN_ID as PLUGIN_ID;

/// Daemon-side owner of the feedback store.
#[derive(Default)]
pub struct FeedbackPlugin {
    state_dir: Option<PathBuf>,
    store: Option<FeedbackStore>,
    dispatcher: Option<worker::Dispatcher>,
}

impl FeedbackPlugin {
    /// Use an explicit state location instead of the process default.
    #[must_use]
    pub const fn with_state_dir(state_dir: PathBuf) -> Self {
        Self {
            state_dir: Some(state_dir),
            store: None,
            dispatcher: None,
        }
    }

    fn state_dir(&self) -> PathBuf {
        self.state_dir
            .clone()
            .unwrap_or_else(bcode_config::default_state_dir)
    }

    fn store(&mut self) -> Result<&FeedbackStore, FeedbackStoreError> {
        if self.store.is_none() {
            self.store = Some(FeedbackStore::open_in_state_dir(&self.state_dir())?);
        }
        Ok(self.store.as_ref().expect("store opened above"))
    }

    fn invoke_store(&mut self, request: &ServiceRequest) -> ServiceResponse {
        let now = now_ms();
        let store = match self.store() {
            Ok(store) => store,
            Err(error) => return store_error(&error),
        };
        let result = match request.operation.as_str() {
            OP_RECORD => decode::<RecordFeedbackRequest>(request)
                .and_then(|payload| encode(store.record(&payload, now))),
            OP_GET => decode::<GetFeedbackRequest>(request)
                .and_then(|payload| encode(store.get(payload.id))),
            OP_LIST => {
                decode::<FeedbackQuery>(request).and_then(|payload| encode(store.list(&payload)))
            }
            OP_TRIAGE => decode::<TriageFeedbackRequest>(request)
                .and_then(|payload| encode(store.triage(&payload, now))),
            OP_SET_STATUS => decode::<SetFeedbackStatusRequest>(request).and_then(|payload| {
                // Clients of this interface act for the person; agents use feedback tools.
                let payload = SetFeedbackStatusRequest {
                    actor: Actor::User,
                    ..payload
                };
                encode(store.set_status(&payload, now))
            }),
            OP_LINK => decode::<LinkFeedbackRequest>(request)
                .and_then(|payload| encode(store.link(&payload, now))),
            OP_ATTACH => decode::<AttachFeedbackRequest>(request)
                .and_then(|payload| encode(store.attach(&payload, now))),
            OP_EDIT => decode::<EditFeedbackRequest>(request)
                .and_then(|payload| encode(store.edit(&payload, now))),
            OP_NOTE => decode::<NoteFeedbackRequest>(request).and_then(|payload| {
                let payload = NoteFeedbackRequest {
                    actor: Actor::User,
                    ..payload
                };
                encode(store.note(&payload, now))
            }),
            OP_AGENT_NOTE => decode::<NoteFeedbackRequest>(request).and_then(|payload| {
                let payload = NoteFeedbackRequest {
                    actor: Actor::Agent,
                    ..payload
                };
                encode(store.note(&payload, now))
            }),
            OP_ANSWER => decode::<AnswerFeedbackRequest>(request)
                .and_then(|payload| encode(store.answer(&payload, now))),
            OP_UPDATE => decode::<UpdateFeedbackRequest>(request)
                .and_then(|payload| encode(store.update(&payload, now))),
            OP_DETACH => decode::<DetachFeedbackRequest>(request).and_then(|payload| {
                let payload = DetachFeedbackRequest {
                    actor: Actor::User,
                    ..payload
                };
                encode(store.detach(&payload, now))
            }),
            OP_INTAKE_SESSION => encode(store.intake_session()),
            OP_CLAIM_INTAKE_SESSION => decode::<ClaimIntakeSessionRequest>(request)
                .and_then(|payload| encode(store.claim_intake_session(&payload))),
            OP_RECORD_FOR_TRIAGE => decode::<RecordForTriageRequest>(request)
                .and_then(|payload| encode(store.record_for_triage(&payload, now))),
            OP_REQUEST_TRIAGE => decode::<RequestTriageRequest>(request)
                .and_then(|payload| encode(store.request_triage(payload.id, now))),
            OP_LEASE_TRIAGE => decode::<LeaseTriageRequest>(request)
                .and_then(|payload| encode(store.lease_triage(&payload, now))),
            OP_LEASE_DUE_TRIAGE => decode::<LeaseDueTriageRequest>(request)
                .and_then(|payload| encode(store.lease_due_triage(&payload, now))),
            OP_TRIAGE_STARTED => decode::<TriageStartedRequest>(request)
                .and_then(|payload| encode(store.triage_started(&payload, now))),
            OP_TRIAGE_FAILED => decode::<TriageFailedRequest>(request)
                .and_then(|payload| encode(store.triage_failed(&payload, now))),
            OP_STARTED_TRIAGES => decode::<StartedTriageQuery>(request)
                .and_then(|payload| encode(store.started_triages(payload))),
            OP_TRIAGE_TURN_ENDED => decode::<TriageTurnEndedRequest>(request)
                .and_then(|payload| encode(store.triage_turn_ended(&payload, now))),
            _ => Err(ServiceResponse::error(
                "unsupported_operation",
                "unsupported feedback operation",
            )),
        };
        result.unwrap_or_else(|response| response)
    }
}

impl FeedbackPlugin {
    /// Report, occurrence, merge and adjudication-queue operations, which read the report
    /// policy from configuration. `None` for other operations.
    fn invoke_reports(&mut self, context: &NativeServiceContext) -> Option<ServiceResponse> {
        let request = &context.request;
        let policy = match policy::report_policy(context) {
            Ok(policy) => policy,
            Err(message) => return Some(ServiceResponse::error("invalid_config", message)),
        };
        let now = now_ms();
        let operation = request.operation.as_str();
        if operation == OP_REPORT {
            return Some(
                decode::<ReportFeedbackRequest>(request)
                    .and_then(|payload| {
                        policy::check_reports_enabled(context, payload.reporter.kind)?;
                        let store = self.store().map_err(|error| store_error(&error))?;
                        encode(store.report(&payload, &policy, now))
                    })
                    .unwrap_or_else(|response| response),
            );
        }
        let known = [
            OP_REPORTS,
            OP_MERGE,
            OP_UNMERGE,
            OP_DETACH_OCCURRENCE,
            OP_CLEAR_REGRESSION,
            OP_LEASE_ADJUDICATION,
            OP_ADJUDICATION_STARTED,
            OP_ADJUDICATION_FAILED,
            OP_STARTED_ADJUDICATIONS,
            OP_ADJUDICATION_TURN_ENDED,
            OP_PENDING_NOTICES,
            OP_NOTICES_SHOWN,
            OP_STATS,
            OP_SETTLE_REPORTS,
        ];
        if !known.contains(&operation) {
            return None;
        }
        let store = match self.store() {
            Ok(store) => store,
            Err(error) => return Some(store_error(&error)),
        };
        let result = match operation {
            OP_REPORTS => {
                decode::<ReportQuery>(request).and_then(|query| encode(store.reports(&query)))
            }
            // Clients of this interface act for the person.
            OP_MERGE => decode::<MergeFeedbackRequest>(request)
                .and_then(|payload| encode(store.merge(&payload, Actor::User, now))),
            OP_UNMERGE => decode::<UnmergeFeedbackRequest>(request)
                .and_then(|payload| encode(store.unmerge(&payload, Actor::User, now))),
            OP_DETACH_OCCURRENCE => {
                decode::<DetachOccurrenceRequest>(request).and_then(|payload| {
                    encode(store.detach_occurrence(&payload, Actor::User, &policy, now))
                })
            }
            OP_CLEAR_REGRESSION => decode::<ClearRegressionRequest>(request)
                .and_then(|payload| encode(store.clear_regression(&payload, now))),
            OP_LEASE_ADJUDICATION => decode::<LeaseAdjudicationRequest>(request)
                .and_then(|payload| encode(store.lease_adjudication(&payload, now))),
            OP_ADJUDICATION_STARTED => decode::<AdjudicationStartedRequest>(request)
                .and_then(|payload| encode(store.adjudication_started(&payload))),
            OP_ADJUDICATION_FAILED => decode::<AdjudicationFailedRequest>(request)
                .and_then(|payload| encode(store.adjudication_failed(&payload, &policy, now))),
            OP_STARTED_ADJUDICATIONS => decode::<StartedTriageQuery>(request)
                .and_then(|payload| encode(store.started_adjudications(payload.limit))),
            OP_ADJUDICATION_TURN_ENDED => decode::<AdjudicationTurnEndedRequest>(request)
                .and_then(|payload| encode(store.adjudication_turn_ended(&payload, &policy, now))),
            OP_PENDING_NOTICES => decode::<NoticeQuery>(request)
                .and_then(|payload| encode(store.pending_notices(payload.limit))),
            OP_NOTICES_SHOWN => decode::<NoticesShownRequest>(request)
                .and_then(|payload| encode(store.notices_shown(&payload.reports))),
            OP_STATS => encode(store.stats()),
            _ => encode(store.settle_received(&policy, now)),
        };
        Some(result.unwrap_or_else(|response| response))
    }

    /// File a host-observed failure as a detector report, unless detectors are off. Never an
    /// error for the host: failures are logged.
    fn observe_failure(&mut self, context: &NativeServiceContext) -> ServiceResponse {
        type Endpoint = bcode_plugin_sdk::host_failure::contract::client::ObserveEndpoint;
        let ok = || bcode_plugin_sdk::endpoint_response::<Endpoint>(&());
        let failure = match bcode_plugin_sdk::decode_endpoint_request::<Endpoint>(&context.request)
        {
            Ok(request) => request.failure,
            Err(response) => return response,
        };
        if policy::switched_off(context, bcode_feedback_models::DETECTORS_CONFIG_KEY) {
            return ok();
        }
        let policy = match policy::report_policy(context) {
            Ok(policy) => policy,
            Err(error) => {
                tracing::warn!(%error, "feedback: detector report skipped");
                return ok();
            }
        };
        let now = now_ms();
        match self.store() {
            Ok(store) => {
                if let Err(error) = detectors::observe(store, &failure, &policy, now) {
                    tracing::warn!(%error, "feedback: detector report not filed");
                }
            }
            Err(error) => tracing::warn!(%error, "feedback: detector report not filed"),
        }
        ok()
    }

    /// Resolve an item as an agent, unless configuration withholds agent resolution.
    fn resolve(&mut self, context: &NativeServiceContext) -> ServiceResponse {
        if tools::agent_resolution_disabled(context) {
            return ServiceResponse::error(
                "forbidden",
                "agent resolution is disabled by configuration; record a note instead",
            );
        }
        let request = match decode::<ResolveFeedbackRequest>(&context.request) {
            Ok(request) => request,
            Err(response) => return response,
        };
        let now = now_ms();
        let store = match self.store() {
            Ok(store) => store,
            Err(error) => return store_error(&error),
        };
        encode(store.set_status(&request.status_request(), now)).unwrap_or_else(|response| response)
    }
}

impl RustPlugin for FeedbackPlugin {
    fn component_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
        product_registrations()
    }

    /// Start the triage dispatcher. Activation runs only for the daemon-side component.
    fn activate(&mut self) -> Result<(), PluginError> {
        if self.dispatcher.is_none() {
            match worker::Dispatcher::start(self.state_dir.as_deref()) {
                Ok(dispatcher) => {
                    tracing::debug!("feedback: triage and report dispatcher started");
                    self.dispatcher = Some(dispatcher);
                }
                // Feedback still records; queued items wait for a dispatcher.
                Err(error) => tracing::warn!(%error, "feedback: triage dispatcher not started"),
            }
        }
        Ok(())
    }

    fn deactivate(&mut self) -> Result<(), PluginError> {
        if let Some(dispatcher) = self.dispatcher.take() {
            dispatcher.stop();
        }
        Ok(())
    }

    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        match context.request.interface_id.as_str() {
            FEEDBACK_SERVICE_INTERFACE_ID if context.request.operation == OP_APP_REPOSITORY => {
                app_repository(&context)
            }
            FEEDBACK_SERVICE_INTERFACE_ID if context.request.operation == OP_INTAKE_POLICY => {
                intake_policy(&context)
            }
            FEEDBACK_SERVICE_INTERFACE_ID if context.request.operation == OP_RESOLVE => {
                self.resolve(&context)
            }
            FEEDBACK_SERVICE_INTERFACE_ID => match self.invoke_reports(&context) {
                Some(response) => response,
                None => self.invoke_store(&context.request),
            },
            _ if tool_service::is_tool_request(&context.request) => tools::invoke(self, &context),
            _ if context.request.interface_id
                == bcode_plugin_sdk::host_failure::contract::INTERFACE_ID.as_str() =>
            {
                self.observe_failure(&context)
            }
            bcode_plugin_sdk::prompt_contribution::INTERFACE_ID => prompt_contribution(&context),
            _ => ServiceResponse::error("unsupported_interface", "unsupported feedback interface"),
        }
    }
}

/// Guidance for `feedback.report` in the system prompt of turns that offer it, unless
/// configuration turns agent reports off.
fn prompt_contribution(context: &NativeServiceContext) -> ServiceResponse {
    use bcode_plugin_sdk::prompt_contribution::{
        OP_CONTRIBUTE, PromptContributionRequest, PromptContributionResponse,
    };
    let sections = match (
        context.request.operation.as_str(),
        context.request.payload_json::<PromptContributionRequest>(),
    ) {
        (OP_CONTRIBUTE, Ok(request)) => reporting::prompt_sections(
            &request,
            !policy::switched_off(context, bcode_feedback_models::AGENT_REPORTS_CONFIG_KEY),
        ),
        _ => Vec::new(),
    };
    ServiceResponse::json(&PromptContributionResponse { sections }).unwrap_or_else(|_| {
        ServiceResponse::error("encode_failed", "feedback response encoding failed")
    })
}

/// What to do when a Bcode cannot write the intake session, from the plugin configuration.
/// An absent or unrecognized value keeps the default.
fn intake_policy(context: &NativeServiceContext) -> ServiceResponse {
    let incompatible_intake = context
        .config
        .config
        .get(INCOMPATIBLE_INTAKE_CONFIG_KEY)
        .and_then(serde_json::Value::as_str)
        .and_then(IncompatibleIntake::parse)
        .unwrap_or_default();
    ServiceResponse::json(&IntakePolicy {
        incompatible_intake,
    })
    .unwrap_or_else(|_| {
        ServiceResponse::error("encode_failed", "feedback response encoding failed")
    })
}

/// The repository configured for an application in the plugin's `repos` table.
fn app_repository(context: &NativeServiceContext) -> ServiceResponse {
    let request = match decode::<AppRepositoryRequest>(&context.request) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let path = context
        .config
        .config
        .get(REPOS_CONFIG_KEY)
        .and_then(|repos| repos.get(&request.app))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(str::to_owned);
    ServiceResponse::json(&AppRepository { path }).unwrap_or_else(|_| {
        ServiceResponse::error("encode_failed", "feedback response encoding failed")
    })
}

fn decode<T: serde::de::DeserializeOwned>(request: &ServiceRequest) -> Result<T, ServiceResponse> {
    request
        .payload_json::<T>()
        .map_err(|error| ServiceResponse::error("invalid_request", error.to_string()))
}

fn encode<T: serde::Serialize>(
    result: Result<T, FeedbackStoreError>,
) -> Result<ServiceResponse, ServiceResponse> {
    let value = result.map_err(|error| store_error(&error))?;
    ServiceResponse::json(&value)
        .map_err(|_| ServiceResponse::error("encode_failed", "feedback response encoding failed"))
}

/// Map a store failure to a stable service error code.
fn store_error(error: &FeedbackStoreError) -> ServiceResponse {
    let code = match error {
        FeedbackStoreError::Invalid(_) => "invalid_request",
        FeedbackStoreError::NotFound(_) | FeedbackStoreError::ReportNotFound(_) => "not_found",
        FeedbackStoreError::Forbidden(_) => "forbidden",
        FeedbackStoreError::Conflict(_) => "conflict",
        FeedbackStoreError::AttachmentRejected(_) => "attachment_rejected",
        FeedbackStoreError::UnsupportedSchema(_) => "maintenance_required",
        FeedbackStoreError::Path(..)
        | FeedbackStoreError::Corrupt(_)
        | FeedbackStoreError::Database(_) => "store_unavailable",
    };
    ServiceResponse::error(code, error.to_string())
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
/// session they start in the TUI.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    bcode_plugin_sdk::StaticCliRegistration {
        requires_daemon: |_| true,
        command: bcode_feedback_cli::FeedbackCli::command,
        invoke: |matches| invoke_cli(matches, bcode_plugin_sdk::StaticCliExecution::default()),
        invoke_with_execution: Some(invoke_cli),
    }
}

fn invoke_cli(
    matches: clap::ArgMatches,
    execution: bcode_plugin_sdk::StaticCliExecution,
) -> bcode_plugin_sdk::StaticCliFuture {
    Box::pin(async move {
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

/// Capabilities registered with the shared plugin definition.
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli_registration()),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
}

bcode_plugin_sdk::define_plugin!(
    serial FeedbackPlugin, include_str!("../bcode-plugin.toml"),
    registrations = product_registrations(),
);

#[cfg(test)]
mod tests;
