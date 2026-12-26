//! `feedback/v1`: what each operation does with the store, and its provider.

use bcode_feedback::{FeedbackStore, FeedbackStoreError};
use bcode_feedback_models::contract::{self, client};
use bcode_feedback_models::wire::{Operation, Wire as _};
use bcode_feedback_models::{
    Actor, AppRepository, AppRepositoryRequest, DetachFeedbackRequest, FeedbackStats,
    INCOMPATIBLE_INTAKE_CONFIG_KEY, IncompatibleIntake, IntakePolicy, NoteFeedbackRequest,
    REPOS_CONFIG_KEY, ReportFeedbackRequest, ReportReceipt, ResolveFeedbackRequest,
    SetFeedbackStatusRequest,
};
use bcode_plugin_sdk::NativeServiceContext;
use bmux_plugin_sdk::author::{self, Call};

use crate::{Feedback, FeedbackPlugin, now_ms, policy, tools};

/// How the plugin serves one operation, in the domain's types.
pub trait Serve: Operation {
    /// Answer `asked` under `context`'s configuration.
    ///
    /// # Errors
    /// The service error the client receives.
    fn serve(
        feedback: &Feedback,
        context: &NativeServiceContext,
        asked: Self::Asked,
    ) -> author::Result<Self::Answer>;
}

/// Store operations: each runs on the open store with the configured report policy and the
/// current time, and refuses with the store's error code.
macro_rules! stored {
    ($($endpoint:ident => |$store:ident, $asked:pat_param, $policy:pat_param, $now:pat_param| $work:expr;)+) => {
        $(
            impl Serve for client::$endpoint {
                fn serve(
                    feedback: &Feedback,
                    context: &NativeServiceContext,
                    $asked: Self::Asked,
                ) -> author::Result<Self::Answer> {
                    let $policy = &feedback.policy(context).policy;
                    let $now = now_ms();
                    let opened = feedback.store().map_err(|error| store_error(&error))?;
                    let $store: &FeedbackStore = &opened;
                    let answer = $work;
                    drop(opened);
                    answer.map_err(|error| store_error(&error))
                }
            }
        )+
    };
}

// Clients of this interface act for the person; agents use the feedback tools. The operations
// that name an actor or a status change set it here, whatever the request says.
stored! {
    RecordFeedbackEndpoint => |store, request, _, now| store.record(&request, now);
    GetEndpoint => |store, request, _, _| store.get(request.id);
    ListFeedbackEndpoint => |store, query, _, _| store.list(&query);
    TriageEndpoint => |store, request, _, now| store.triage(&request, now);
    SetStatusEndpoint => |store, request, _, now| store.set_status(
        &SetFeedbackStatusRequest { actor: Actor::User, ..request },
        now,
    );
    LinkEndpoint => |store, request, _, now| store.link(&request, now);
    AttachEndpoint => |store, request, _, now| store.attach(&request, now);
    EditEndpoint => |store, request, _, now| store.edit(&request, now);
    NoteEndpoint => |store, request, _, now| store.note(
        &NoteFeedbackRequest { actor: Actor::User, ..request },
        now,
    );
    AgentNoteEndpoint => |store, request, _, now| store.note(
        &NoteFeedbackRequest { actor: Actor::Agent, ..request },
        now,
    );
    AnswerEndpoint => |store, request, _, now| store.answer(&request, now);
    UpdateEndpoint => |store, request, _, now| store.update(&request, now);
    DetachEndpoint => |store, request, _, now| store.detach(
        &DetachFeedbackRequest { actor: Actor::User, ..request },
        now,
    );
    IntakeSessionEndpoint => |store, (), _, _| store.intake_session();
    ClaimIntakeSessionEndpoint => |store, request, _, _| store.claim_intake_session(&request);
    RecordForTriageEndpoint => |store, request, _, now| store.record_for_triage(&request, now);
    RequestTriageEndpoint => |store, request, _, now| store.request_triage(request.id, now);
    LeaseTriageEndpoint => |store, request, _, now| store.lease_triage(&request, now);
    LeaseDueTriageEndpoint => |store, request, _, now| store.lease_due_triage(&request, now);
    TriageStartedEndpoint => |store, request, _, now| store.triage_started(&request, now);
    TriageFailedEndpoint => |store, request, _, now| store.triage_failed(&request, now);
    StartedTriagesEndpoint => |store, query, _, _| store.started_triages(query);
    TriageTurnEndedEndpoint => |store, request, _, now| store.triage_turn_ended(&request, now);
    ReportsEndpoint => |store, query, _, _| store.reports(&query);
    MergeEndpoint => |store, request, _, now| store.merge(&request, Actor::User, now);
    UnmergeEndpoint => |store, request, _, now| store.unmerge(&request, Actor::User, now);
    DetachOccurrenceEndpoint => |store, request, policy, now| {
        store.detach_occurrence(&request, Actor::User, policy, now)
    };
    ClearRegressionEndpoint => |store, request, _, now| store.clear_regression(&request, now);
    LeaseAdjudicationEndpoint => |store, request, _, now| store.lease_adjudication(&request, now);
    AdjudicationStartedEndpoint => |store, request, _, _| store.adjudication_started(&request);
    AdjudicationFailedEndpoint => |store, request, policy, now| {
        store.adjudication_failed(&request, policy, now)
    };
    StartedAdjudicationsEndpoint => |store, query, _, _| store.started_adjudications(query.limit);
    AdjudicationDeliveryEndpoint => |store, request, _, _| store.adjudication_delivery(&request);
    AdjudicationTurnEndedEndpoint => |store, request, policy, now| {
        store.adjudication_turn_ended(&request, policy, now)
    };
    PendingNoticesEndpoint => |store, query, _, _| store.pending_notices(query.limit);
    NoticesShownEndpoint => |store, request, _, _| store.notices_shown(&request.reports);
    SettleReportsEndpoint => |store, (), policy, now| store.settle_received(policy, now);
}

/// Statistics, with what is wrong with the configured report policy.
impl Serve for client::StatsEndpoint {
    fn serve(
        feedback: &Feedback,
        context: &NativeServiceContext,
        (): (),
    ) -> author::Result<FeedbackStats> {
        let stats = feedback
            .store()
            .and_then(|store| store.stats())
            .map_err(|error| store_error(&error))?;
        Ok(FeedbackStats {
            policy_problems: feedback.policy(context).problems,
            ..stats
        })
    }
}

/// File a report, unless configuration turns reports of its kind off.
impl Serve for client::ReportEndpoint {
    fn serve(
        feedback: &Feedback,
        context: &NativeServiceContext,
        request: ReportFeedbackRequest,
    ) -> author::Result<ReportReceipt> {
        let policy = feedback.policy(context).policy;
        policy::check_reports_enabled(context, request.reporter.kind)
            .map_err(|message| author::Error::service("forbidden", message))?;
        feedback
            .store()
            .and_then(|store| store.report(&request, &policy, now_ms()))
            .map_err(|error| store_error(&error))
    }
}

/// Resolve an item as an agent, unless configuration withholds agent resolution.
impl Serve for client::ResolveEndpoint {
    fn serve(
        feedback: &Feedback,
        context: &NativeServiceContext,
        request: ResolveFeedbackRequest,
    ) -> author::Result<Self::Answer> {
        if tools::agent_resolution_disabled(context) {
            return Err(author::Error::service(
                "forbidden",
                "agent resolution is disabled by configuration; record a note instead",
            ));
        }
        feedback
            .store()
            .and_then(|store| store.set_status(&request.status_request(), now_ms()))
            .map_err(|error| store_error(&error))
    }
}

/// What to do when a Bcode cannot write the intake session, from the plugin configuration.
/// An absent or unrecognized value keeps the default.
impl Serve for client::IntakePolicyEndpoint {
    fn serve(
        _feedback: &Feedback,
        context: &NativeServiceContext,
        (): (),
    ) -> author::Result<IntakePolicy> {
        Ok(IntakePolicy {
            incompatible_intake: context
                .config
                .config
                .get(INCOMPATIBLE_INTAKE_CONFIG_KEY)
                .and_then(serde_json::Value::as_str)
                .and_then(IncompatibleIntake::parse)
                .unwrap_or_default(),
        })
    }
}

/// The repository configured for an application in the plugin's `repos` table.
impl Serve for client::AppRepositoryEndpoint {
    fn serve(
        _feedback: &Feedback,
        context: &NativeServiceContext,
        request: AppRepositoryRequest,
    ) -> author::Result<AppRepository> {
        Ok(AppRepository {
            path: context
                .config
                .config
                .get(REPOS_CONFIG_KEY)
                .and_then(|repos| repos.get(&request.app))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_owned),
        })
    }
}

/// Map a store failure to a stable service error code.
fn store_error(error: &FeedbackStoreError) -> author::Error {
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
    author::Error::service(code, error.to_string())
}

impl FeedbackPlugin {
    /// Answer `request` with the operation's domain work, off the host's executor.
    async fn serve<E: Serve>(&self, cx: &Call, request: E::Request) -> author::Result<E::Response>
    where
        E::Asked: Send + 'static,
        E::Response: Send + 'static,
    {
        let asked = E::asked(request)
            .map_err(|error| author::Error::service("invalid_request", error.to_string()))?;
        self.run(
            cx,
            contract::INTERFACE_ID_STR,
            E::OPERATION,
            move |feedback, context| E::serve(feedback, context, asked).map(E::Answer::to_wire),
        )
        .await?
    }
}

impl contract::v1::Feedback for FeedbackPlugin {
    async fn record_feedback(
        &self,
        cx: &Call,
        request: contract::RecordFeedbackRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::RecordFeedbackEndpoint>(cx, client::RecordFeedbackRequest { request })
            .await
    }

    async fn get(
        &self,
        cx: &Call,
        request: contract::GetFeedbackRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::GetEndpoint>(cx, client::GetRequest { request })
            .await
    }

    async fn list_feedback(
        &self,
        cx: &Call,
        request: contract::FeedbackQuery,
    ) -> author::Result<contract::FeedbackPage> {
        self.serve::<client::ListFeedbackEndpoint>(cx, client::ListFeedbackRequest { request })
            .await
    }

    async fn triage(
        &self,
        cx: &Call,
        request: contract::TriageFeedbackRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::TriageEndpoint>(cx, client::TriageRequest { request })
            .await
    }

    async fn set_status(
        &self,
        cx: &Call,
        request: contract::SetFeedbackStatusRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::SetStatusEndpoint>(cx, client::SetStatusRequest { request })
            .await
    }

    async fn link(
        &self,
        cx: &Call,
        request: contract::LinkFeedbackRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::LinkEndpoint>(cx, client::LinkRequest { request })
            .await
    }

    async fn attach(
        &self,
        cx: &Call,
        request: contract::AttachFeedbackRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::AttachEndpoint>(cx, client::AttachRequest { request })
            .await
    }

    async fn edit(
        &self,
        cx: &Call,
        request: contract::EditFeedbackRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::EditEndpoint>(cx, client::EditRequest { request })
            .await
    }

    async fn note(
        &self,
        cx: &Call,
        request: contract::NoteFeedbackRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::NoteEndpoint>(cx, client::NoteRequest { request })
            .await
    }

    async fn agent_note(
        &self,
        cx: &Call,
        request: contract::NoteFeedbackRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::AgentNoteEndpoint>(cx, client::AgentNoteRequest { request })
            .await
    }

    async fn answer(
        &self,
        cx: &Call,
        request: contract::AnswerFeedbackRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::AnswerEndpoint>(cx, client::AnswerRequest { request })
            .await
    }

    async fn update(
        &self,
        cx: &Call,
        request: contract::UpdateFeedbackRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::UpdateEndpoint>(cx, client::UpdateRequest { request })
            .await
    }

    async fn detach(
        &self,
        cx: &Call,
        request: contract::DetachFeedbackRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::DetachEndpoint>(cx, client::DetachRequest { request })
            .await
    }

    async fn intake_session(&self, cx: &Call) -> author::Result<contract::IntakeSession> {
        self.serve::<client::IntakeSessionEndpoint>(cx, ()).await
    }

    async fn claim_intake_session(
        &self,
        cx: &Call,
        request: contract::ClaimIntakeSessionRequest,
    ) -> author::Result<contract::IntakeSession> {
        self.serve::<client::ClaimIntakeSessionEndpoint>(
            cx,
            client::ClaimIntakeSessionRequest { request },
        )
        .await
    }

    async fn record_for_triage(
        &self,
        cx: &Call,
        request: contract::RecordForTriageRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::RecordForTriageEndpoint>(
            cx,
            client::RecordForTriageRequest { request },
        )
        .await
    }

    async fn request_triage(
        &self,
        cx: &Call,
        request: contract::RequestTriageRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::RequestTriageEndpoint>(cx, client::RequestTriageRequest { request })
            .await
    }

    async fn lease_triage(
        &self,
        cx: &Call,
        request: contract::LeaseTriageRequest,
    ) -> author::Result<Option<contract::TriageLease>> {
        self.serve::<client::LeaseTriageEndpoint>(cx, client::LeaseTriageRequest { request })
            .await
    }

    async fn lease_due_triage(
        &self,
        cx: &Call,
        request: contract::LeaseDueTriageRequest,
    ) -> author::Result<Vec<contract::TriageLease>> {
        self.serve::<client::LeaseDueTriageEndpoint>(cx, client::LeaseDueTriageRequest { request })
            .await
    }

    async fn triage_started(
        &self,
        cx: &Call,
        request: contract::TriageStartedRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::TriageStartedEndpoint>(cx, client::TriageStartedRequest { request })
            .await
    }

    async fn triage_failed(
        &self,
        cx: &Call,
        request: contract::TriageFailedRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::TriageFailedEndpoint>(cx, client::TriageFailedRequest { request })
            .await
    }

    async fn started_triages(
        &self,
        cx: &Call,
        request: contract::StartedTriageQuery,
    ) -> author::Result<Vec<contract::StartedTriage>> {
        self.serve::<client::StartedTriagesEndpoint>(cx, client::StartedTriagesRequest { request })
            .await
    }

    async fn triage_turn_ended(
        &self,
        cx: &Call,
        request: contract::TriageTurnEndedRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::TriageTurnEndedEndpoint>(
            cx,
            client::TriageTurnEndedRequest { request },
        )
        .await
    }

    async fn resolve(
        &self,
        cx: &Call,
        request: contract::ResolveFeedbackRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::ResolveEndpoint>(cx, client::ResolveRequest { request })
            .await
    }

    async fn app_repository(
        &self,
        cx: &Call,
        request: contract::AppRepositoryRequest,
    ) -> author::Result<contract::AppRepository> {
        self.serve::<client::AppRepositoryEndpoint>(cx, client::AppRepositoryRequest { request })
            .await
    }

    async fn intake_policy(&self, cx: &Call) -> author::Result<contract::IntakePolicy> {
        self.serve::<client::IntakePolicyEndpoint>(cx, ()).await
    }

    async fn report(
        &self,
        cx: &Call,
        request: contract::ReportFeedbackRequest,
    ) -> author::Result<contract::ReportReceipt> {
        self.serve::<client::ReportEndpoint>(cx, client::ReportRequest { request })
            .await
    }

    async fn reports(
        &self,
        cx: &Call,
        request: contract::ReportQuery,
    ) -> author::Result<Vec<contract::StoredReport>> {
        self.serve::<client::ReportsEndpoint>(cx, client::ReportsRequest { request })
            .await
    }

    async fn merge(
        &self,
        cx: &Call,
        request: contract::MergeFeedbackRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::MergeEndpoint>(cx, client::MergeRequest { request })
            .await
    }

    async fn unmerge(
        &self,
        cx: &Call,
        request: contract::UnmergeFeedbackRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::UnmergeEndpoint>(cx, client::UnmergeRequest { request })
            .await
    }

    async fn detach_occurrence(
        &self,
        cx: &Call,
        request: contract::DetachOccurrenceRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::DetachOccurrenceEndpoint>(
            cx,
            client::DetachOccurrenceRequest { request },
        )
        .await
    }

    async fn clear_regression(
        &self,
        cx: &Call,
        request: contract::ClearRegressionRequest,
    ) -> author::Result<contract::FeedbackItem> {
        self.serve::<client::ClearRegressionEndpoint>(
            cx,
            client::ClearRegressionRequest { request },
        )
        .await
    }

    async fn lease_adjudication(
        &self,
        cx: &Call,
        request: contract::LeaseAdjudicationRequest,
    ) -> author::Result<Option<contract::AdjudicationBatch>> {
        self.serve::<client::LeaseAdjudicationEndpoint>(
            cx,
            client::LeaseAdjudicationRequest { request },
        )
        .await
    }

    async fn adjudication_started(
        &self,
        cx: &Call,
        request: contract::AdjudicationStartedRequest,
    ) -> author::Result<()> {
        self.serve::<client::AdjudicationStartedEndpoint>(
            cx,
            client::AdjudicationStartedRequest { request },
        )
        .await
    }

    async fn adjudication_failed(
        &self,
        cx: &Call,
        request: contract::AdjudicationFailedRequest,
    ) -> author::Result<()> {
        self.serve::<client::AdjudicationFailedEndpoint>(
            cx,
            client::AdjudicationFailedRequest { request },
        )
        .await
    }

    async fn started_adjudications(
        &self,
        cx: &Call,
        request: contract::StartedTriageQuery,
    ) -> author::Result<Vec<contract::StartedAdjudication>> {
        self.serve::<client::StartedAdjudicationsEndpoint>(
            cx,
            client::StartedAdjudicationsRequest { request },
        )
        .await
    }

    async fn adjudication_delivery(
        &self,
        cx: &Call,
        request: contract::AdjudicationDeliveryRequest,
    ) -> author::Result<Option<contract::AdjudicationDelivery>> {
        self.serve::<client::AdjudicationDeliveryEndpoint>(
            cx,
            client::AdjudicationDeliveryRequest { request },
        )
        .await
    }

    async fn adjudication_turn_ended(
        &self,
        cx: &Call,
        request: contract::AdjudicationTurnEndedRequest,
    ) -> author::Result<()> {
        self.serve::<client::AdjudicationTurnEndedEndpoint>(
            cx,
            client::AdjudicationTurnEndedRequest { request },
        )
        .await
    }

    async fn pending_notices(
        &self,
        cx: &Call,
        request: contract::NoticeQuery,
    ) -> author::Result<Vec<contract::ReportNotice>> {
        self.serve::<client::PendingNoticesEndpoint>(cx, client::PendingNoticesRequest { request })
            .await
    }

    async fn notices_shown(
        &self,
        cx: &Call,
        request: contract::NoticesShownRequest,
    ) -> author::Result<()> {
        self.serve::<client::NoticesShownEndpoint>(cx, client::NoticesShownRequest { request })
            .await
    }

    async fn stats(&self, cx: &Call) -> author::Result<contract::FeedbackStats> {
        self.serve::<client::StatsEndpoint>(cx, ()).await
    }

    async fn settle_reports(&self, cx: &Call) -> author::Result<Vec<contract::ReportReceipt>> {
        self.serve::<client::SettleReportsEndpoint>(cx, ()).await
    }
}
