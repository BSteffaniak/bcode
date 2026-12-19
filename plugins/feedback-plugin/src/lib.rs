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
use bcode_feedback_models::contract::{self, client};
use bcode_feedback_models::wire::{Operation, Wire as _};
use bcode_feedback_models::{
    Actor, AppRepository, DetachFeedbackRequest, INCOMPATIBLE_INTAKE_CONFIG_KEY,
    IncompatibleIntake, IntakePolicy, NoteFeedbackRequest, REPOS_CONFIG_KEY,
    SetFeedbackStatusRequest,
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

    // One arm per store operation of the contract; splitting the dispatch would only scatter it.
    #[allow(clippy::too_many_lines)]
    fn invoke_store(&mut self, request: &ServiceRequest) -> ServiceResponse {
        let now = now_ms();
        let store = match self.store() {
            Ok(store) => store,
            Err(error) => return store_error(&error),
        };
        let operation = request.operation.as_str();
        let result = match operation {
            _ if operation == contract::OP_RECORD_FEEDBACK.as_str() => {
                decode::<client::RecordFeedbackEndpoint>(request).and_then(|payload| {
                    encode::<client::RecordFeedbackEndpoint>(store.record(&payload, now))
                })
            }
            _ if operation == contract::OP_GET.as_str() => decode::<client::GetEndpoint>(request)
                .and_then(|payload| encode::<client::GetEndpoint>(store.get(payload.id))),
            _ if operation == contract::OP_LIST_FEEDBACK.as_str() => decode::<
                client::ListFeedbackEndpoint,
            >(request)
            .and_then(|payload| encode::<client::ListFeedbackEndpoint>(store.list(&payload))),
            _ if operation == contract::OP_TRIAGE.as_str() => {
                decode::<client::TriageEndpoint>(request).and_then(|payload| {
                    encode::<client::TriageEndpoint>(store.triage(&payload, now))
                })
            }
            _ if operation == contract::OP_SET_STATUS.as_str() => {
                decode::<client::SetStatusEndpoint>(request).and_then(|payload| {
                    // Clients of this interface act for the person; agents use feedback tools.
                    let payload = SetFeedbackStatusRequest {
                        actor: Actor::User,
                        ..payload
                    };
                    encode::<client::SetStatusEndpoint>(store.set_status(&payload, now))
                })
            }
            _ if operation == contract::OP_LINK.as_str() => decode::<client::LinkEndpoint>(request)
                .and_then(|payload| encode::<client::LinkEndpoint>(store.link(&payload, now))),
            _ if operation == contract::OP_ATTACH.as_str() => {
                decode::<client::AttachEndpoint>(request).and_then(|payload| {
                    encode::<client::AttachEndpoint>(store.attach(&payload, now))
                })
            }
            _ if operation == contract::OP_EDIT.as_str() => decode::<client::EditEndpoint>(request)
                .and_then(|payload| encode::<client::EditEndpoint>(store.edit(&payload, now))),
            _ if operation == contract::OP_NOTE.as_str() => decode::<client::NoteEndpoint>(request)
                .and_then(|payload| {
                    let payload = NoteFeedbackRequest {
                        actor: Actor::User,
                        ..payload
                    };
                    encode::<client::NoteEndpoint>(store.note(&payload, now))
                }),
            _ if operation == contract::OP_AGENT_NOTE.as_str() => {
                decode::<client::AgentNoteEndpoint>(request).and_then(|payload| {
                    let payload = NoteFeedbackRequest {
                        actor: Actor::Agent,
                        ..payload
                    };
                    encode::<client::AgentNoteEndpoint>(store.note(&payload, now))
                })
            }
            _ if operation == contract::OP_ANSWER.as_str() => {
                decode::<client::AnswerEndpoint>(request).and_then(|payload| {
                    encode::<client::AnswerEndpoint>(store.answer(&payload, now))
                })
            }
            _ if operation == contract::OP_UPDATE.as_str() => {
                decode::<client::UpdateEndpoint>(request).and_then(|payload| {
                    encode::<client::UpdateEndpoint>(store.update(&payload, now))
                })
            }
            _ if operation == contract::OP_DETACH.as_str() => {
                decode::<client::DetachEndpoint>(request).and_then(|payload| {
                    let payload = DetachFeedbackRequest {
                        actor: Actor::User,
                        ..payload
                    };
                    encode::<client::DetachEndpoint>(store.detach(&payload, now))
                })
            }
            _ if operation == contract::OP_INTAKE_SESSION.as_str() => {
                decode::<client::IntakeSessionEndpoint>(request)
                    .and_then(|()| encode::<client::IntakeSessionEndpoint>(store.intake_session()))
            }
            _ if operation == contract::OP_CLAIM_INTAKE_SESSION.as_str() => decode::<
                client::ClaimIntakeSessionEndpoint,
            >(request)
            .and_then(|payload| {
                encode::<client::ClaimIntakeSessionEndpoint>(store.claim_intake_session(&payload))
            }),
            _ if operation == contract::OP_RECORD_FOR_TRIAGE.as_str() => decode::<
                client::RecordForTriageEndpoint,
            >(request)
            .and_then(|payload| {
                encode::<client::RecordForTriageEndpoint>(store.record_for_triage(&payload, now))
            }),
            _ if operation == contract::OP_REQUEST_TRIAGE.as_str() => {
                decode::<client::RequestTriageEndpoint>(request).and_then(|payload| {
                    encode::<client::RequestTriageEndpoint>(store.request_triage(payload.id, now))
                })
            }
            _ if operation == contract::OP_LEASE_TRIAGE.as_str() => {
                decode::<client::LeaseTriageEndpoint>(request).and_then(|payload| {
                    encode::<client::LeaseTriageEndpoint>(store.lease_triage(&payload, now))
                })
            }
            _ if operation == contract::OP_LEASE_DUE_TRIAGE.as_str() => {
                decode::<client::LeaseDueTriageEndpoint>(request).and_then(|payload| {
                    encode::<client::LeaseDueTriageEndpoint>(store.lease_due_triage(&payload, now))
                })
            }
            _ if operation == contract::OP_TRIAGE_STARTED.as_str() => {
                decode::<client::TriageStartedEndpoint>(request).and_then(|payload| {
                    encode::<client::TriageStartedEndpoint>(store.triage_started(&payload, now))
                })
            }
            _ if operation == contract::OP_TRIAGE_FAILED.as_str() => {
                decode::<client::TriageFailedEndpoint>(request).and_then(|payload| {
                    encode::<client::TriageFailedEndpoint>(store.triage_failed(&payload, now))
                })
            }
            _ if operation == contract::OP_STARTED_TRIAGES.as_str() => {
                decode::<client::StartedTriagesEndpoint>(request).and_then(|payload| {
                    encode::<client::StartedTriagesEndpoint>(store.started_triages(payload))
                })
            }
            _ if operation == contract::OP_TRIAGE_TURN_ENDED.as_str() => decode::<
                client::TriageTurnEndedEndpoint,
            >(request)
            .and_then(|payload| {
                encode::<client::TriageTurnEndedEndpoint>(store.triage_turn_ended(&payload, now))
            }),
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
    // One arm per report operation of the contract; splitting the dispatch would only scatter it.
    #[allow(clippy::too_many_lines)]
    fn invoke_reports(&mut self, context: &NativeServiceContext) -> Option<ServiceResponse> {
        let request = &context.request;
        let policy = match policy::report_policy(context) {
            Ok(policy) => policy,
            Err(message) => return Some(ServiceResponse::error("invalid_config", message)),
        };
        let now = now_ms();
        let operation = request.operation.as_str();
        if operation == contract::OP_REPORT.as_str() {
            return Some(
                decode::<client::ReportEndpoint>(request)
                    .and_then(|payload| {
                        policy::check_reports_enabled(context, payload.reporter.kind)?;
                        let store = self.store().map_err(|error| store_error(&error))?;
                        encode::<client::ReportEndpoint>(store.report(&payload, &policy, now))
                    })
                    .unwrap_or_else(|response| response),
            );
        }
        let known = [
            contract::OP_REPORTS,
            contract::OP_MERGE,
            contract::OP_UNMERGE,
            contract::OP_DETACH_OCCURRENCE,
            contract::OP_CLEAR_REGRESSION,
            contract::OP_LEASE_ADJUDICATION,
            contract::OP_ADJUDICATION_STARTED,
            contract::OP_ADJUDICATION_FAILED,
            contract::OP_STARTED_ADJUDICATIONS,
            contract::OP_ADJUDICATION_TURN_ENDED,
            contract::OP_PENDING_NOTICES,
            contract::OP_NOTICES_SHOWN,
            contract::OP_STATS,
            contract::OP_SETTLE_REPORTS,
        ];
        if !known.iter().any(|known| known.as_str() == operation) {
            return None;
        }
        let store = match self.store() {
            Ok(store) => store,
            Err(error) => return Some(store_error(&error)),
        };
        let result = match operation {
            _ if operation == contract::OP_REPORTS.as_str() => {
                decode::<client::ReportsEndpoint>(request)
                    .and_then(|query| encode::<client::ReportsEndpoint>(store.reports(&query)))
            }
            // Clients of this interface act for the person.
            _ if operation == contract::OP_MERGE.as_str() => {
                decode::<client::MergeEndpoint>(request).and_then(|payload| {
                    encode::<client::MergeEndpoint>(store.merge(&payload, Actor::User, now))
                })
            }
            _ if operation == contract::OP_UNMERGE.as_str() => {
                decode::<client::UnmergeEndpoint>(request).and_then(|payload| {
                    encode::<client::UnmergeEndpoint>(store.unmerge(&payload, Actor::User, now))
                })
            }
            _ if operation == contract::OP_DETACH_OCCURRENCE.as_str() => {
                decode::<client::DetachOccurrenceEndpoint>(request).and_then(|payload| {
                    encode::<client::DetachOccurrenceEndpoint>(store.detach_occurrence(
                        &payload,
                        Actor::User,
                        &policy,
                        now,
                    ))
                })
            }
            _ if operation == contract::OP_CLEAR_REGRESSION.as_str() => {
                decode::<client::ClearRegressionEndpoint>(request).and_then(|payload| {
                    encode::<client::ClearRegressionEndpoint>(store.clear_regression(&payload, now))
                })
            }
            _ if operation == contract::OP_LEASE_ADJUDICATION.as_str() => decode::<
                client::LeaseAdjudicationEndpoint,
            >(request)
            .and_then(|payload| {
                encode::<client::LeaseAdjudicationEndpoint>(store.lease_adjudication(&payload, now))
            }),
            _ if operation == contract::OP_ADJUDICATION_STARTED.as_str() => decode::<
                client::AdjudicationStartedEndpoint,
            >(request)
            .and_then(|payload| {
                encode::<client::AdjudicationStartedEndpoint>(store.adjudication_started(&payload))
            }),
            _ if operation == contract::OP_ADJUDICATION_FAILED.as_str() => {
                decode::<client::AdjudicationFailedEndpoint>(request).and_then(|payload| {
                    encode::<client::AdjudicationFailedEndpoint>(
                        store.adjudication_failed(&payload, &policy, now),
                    )
                })
            }
            _ if operation == contract::OP_STARTED_ADJUDICATIONS.as_str() => {
                decode::<client::StartedAdjudicationsEndpoint>(request).and_then(|payload| {
                    encode::<client::StartedAdjudicationsEndpoint>(
                        store.started_adjudications(payload.limit),
                    )
                })
            }
            _ if operation == contract::OP_ADJUDICATION_TURN_ENDED.as_str() => {
                decode::<client::AdjudicationTurnEndedEndpoint>(request).and_then(|payload| {
                    encode::<client::AdjudicationTurnEndedEndpoint>(
                        store.adjudication_turn_ended(&payload, &policy, now),
                    )
                })
            }
            _ if operation == contract::OP_PENDING_NOTICES.as_str() => {
                decode::<client::PendingNoticesEndpoint>(request).and_then(|payload| {
                    encode::<client::PendingNoticesEndpoint>(store.pending_notices(payload.limit))
                })
            }
            _ if operation == contract::OP_NOTICES_SHOWN.as_str() => {
                decode::<client::NoticesShownEndpoint>(request).and_then(|payload| {
                    encode::<client::NoticesShownEndpoint>(store.notices_shown(&payload.reports))
                })
            }
            _ if operation == contract::OP_STATS.as_str() => {
                decode::<client::StatsEndpoint>(request)
                    .and_then(|()| encode::<client::StatsEndpoint>(store.stats()))
            }
            _ => decode::<client::SettleReportsEndpoint>(request).and_then(|()| {
                encode::<client::SettleReportsEndpoint>(store.settle_received(&policy, now))
            }),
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
        let request = match decode::<client::ResolveEndpoint>(&context.request) {
            Ok(request) => request,
            Err(response) => return response,
        };
        let now = now_ms();
        let store = match self.store() {
            Ok(store) => store,
            Err(error) => return store_error(&error),
        };
        encode::<client::ResolveEndpoint>(store.set_status(&request.status_request(), now))
            .unwrap_or_else(|response| response)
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
            contract::INTERFACE_ID_STR
                if context.request.operation == contract::OP_APP_REPOSITORY.as_str() =>
            {
                app_repository(&context)
            }
            contract::INTERFACE_ID_STR
                if context.request.operation == contract::OP_INTAKE_POLICY.as_str() =>
            {
                intake_policy(&context)
            }
            contract::INTERFACE_ID_STR
                if context.request.operation == contract::OP_RESOLVE.as_str() =>
            {
                self.resolve(&context)
            }
            contract::INTERFACE_ID_STR => match self.invoke_reports(&context) {
                Some(response) => response,
                None => self.invoke_store(&context.request),
            },
            _ if tool_service::is_tool_request(&context.request) => tools::invoke(self, &context),
            _ if context.request.interface_id
                == bcode_plugin_sdk::host_failure::contract::INTERFACE_ID_STR =>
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
    match decode::<client::IntakePolicyEndpoint>(&context.request) {
        Ok(()) => respond::<client::IntakePolicyEndpoint>(IntakePolicy {
            incompatible_intake,
        }),
        Err(response) => response,
    }
}

/// The repository configured for an application in the plugin's `repos` table.
fn app_repository(context: &NativeServiceContext) -> ServiceResponse {
    let request = match decode::<client::AppRepositoryEndpoint>(&context.request) {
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
    respond::<client::AppRepositoryEndpoint>(AppRepository { path })
}

/// The domain request `E`'s checked request frame carries.
fn decode<E: Operation>(request: &ServiceRequest) -> Result<E::Asked, ServiceResponse>
where
    E::Request: serde::de::DeserializeOwned,
{
    let request = bcode_plugin_sdk::decode_endpoint_request::<E>(request)?;
    E::asked(request).map_err(|error| ServiceResponse::error("invalid_request", error.to_string()))
}

/// Answer `E` with the wire form of `answer`.
fn respond<E: Operation>(answer: E::Answer) -> ServiceResponse
where
    E::Response: serde::Serialize,
{
    bcode_plugin_sdk::endpoint_response::<E>(&answer.to_wire())
}

/// Answer `E` with a store result.
fn encode<E: Operation>(
    result: Result<E::Answer, FeedbackStoreError>,
) -> Result<ServiceResponse, ServiceResponse>
where
    E::Response: serde::Serialize,
{
    let answer = result.map_err(|error| store_error(&error))?;
    Ok(respond::<E>(answer))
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
    .with_service_contract(bcode_plugin_sdk::definition::ProductServiceContract::new(
        contract::INTERFACE_ID,
        contract::SERVICE_CONTRACT,
        bcode_feedback_models::bpdl::SERVICE_PACKAGES,
    ))
}

bcode_plugin_sdk::define_plugin!(
    serial FeedbackPlugin, include_str!("../bcode-plugin.toml"),
    registrations = product_registrations(),
);

#[cfg(test)]
mod tests;
