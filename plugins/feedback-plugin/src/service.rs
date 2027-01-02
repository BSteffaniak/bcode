//! `feedback/v1`: what each operation does with the store, and its provider.

use bcode_feedback::remote::RemoteFeedbackClient;
use bcode_feedback::{FeedbackStore, FeedbackStoreError};
use bcode_feedback_models::contract::{self, client};
use bcode_feedback_models::wire::{Operation, Wire as _};
use bcode_feedback_models::{
    Actor, AdjudicationStartedRequest, AdjudicationTurnEndedRequest, AppRepository,
    AppRepositoryRequest, ClaimIntakeSessionRequest, DetachFeedbackRequest, ExportReportsPage,
    ExportReportsRequest, FeedbackItem, FeedbackStats, INCOMPATIBLE_INTAKE_CONFIG_KEY,
    IncompatibleIntake, IntakePolicy, IntakeSession, NoteFeedbackRequest, NoticeQuery,
    NoticesShownRequest, OutboxFlushResult, REPOS_CONFIG_KEY, ReportFeedbackRequest, ReportNotice,
    ReportReceipt, ResolveFeedbackRequest, SetFeedbackStatusRequest, StartedAdjudication,
    StartedTriage, StartedTriageQuery, TriageStartedRequest, TriageTurnEndedRequest,
};
use bcode_plugin_sdk::ProductInvocationContext;
use bmux_plugin_sdk::author::{self, Call};

use crate::{Feedback, FeedbackPlugin, now_ms, remote_error, tools};

/// How the plugin serves one operation, in the domain's types.
pub trait Serve: Operation {
    /// Answer `asked` under `context`'s configuration.
    ///
    /// # Errors
    /// The service error the client receives.
    fn serve(
        feedback: &Feedback,
        context: &ProductInvocationContext,
        asked: Self::Asked,
    ) -> author::Result<Self::Answer>;
}

/// Store operations: each runs on the configured remote feedback service when set, or on the
/// local store with the configured report policy and current time.
macro_rules! stored {
    ($($endpoint:ident => {
        local: |$store:ident, $asked:pat_param, $policy:pat_param, $now:pat_param| $local:expr,
        remote: |$remote:ident, $rasked:pat_param| $remote_expr:expr $(,)?
    };)+) => {
        $(
            impl Serve for client::$endpoint {
                fn serve(
                    feedback: &Feedback,
                    context: &ProductInvocationContext,
                    asked: Self::Asked,
                ) -> author::Result<Self::Answer> {
                    if let Some(remote) = feedback.remote(context)? {
                        let $remote: &RemoteFeedbackClient = &remote;
                        let $rasked = asked;
                        return ($remote_expr).map_err(|error| remote_error(&error));
                    }
                    let $policy = &feedback.policy(context).policy;
                    let $now = now_ms();
                    let $asked = asked;
                    let opened = feedback.store().map_err(|error| store_error(&error))?;
                    let $store: &FeedbackStore = &opened;
                    let answer = $local;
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
    RecordFeedbackEndpoint => {
        local: |store, request, _, now| store.record(&request, now),
        remote: |remote, request| remote.record(&request),
    };
    GetEndpoint => {
        local: |store, request, _, _| store.get(request.id),
        remote: |remote, request| remote.get(request.id),
    };
    ListFeedbackEndpoint => {
        local: |store, query, _, _| store.list(&query),
        remote: |remote, query| remote.list(&query),
    };
    TriageEndpoint => {
        local: |store, request, _, now| store.triage(&request, now),
        remote: |remote, request| remote.triage(&request),
    };
    SetStatusEndpoint => {
        local: |store, request, _, now| store.set_status(
            &SetFeedbackStatusRequest { actor: Actor::User, ..request },
            now,
        ),
        remote: |remote, request| remote.set_status(
            &SetFeedbackStatusRequest { actor: Actor::User, ..request },
        ),
    };
    LinkEndpoint => {
        local: |store, request, _, now| store.link(&request, now),
        remote: |remote, request| remote.link_as(&request, Actor::User),
    };
    AttachEndpoint => {
        local: |store, request, _, now| store.attach(&request, now),
        remote: |remote, request| remote.attach_as(&request, Actor::User),
    };
    EditEndpoint => {
        local: |store, request, _, now| store.edit(&request, now),
        remote: |remote, request| remote.edit(&request),
    };
    NoteEndpoint => {
        local: |store, request, _, now| store.note(
            &NoteFeedbackRequest { actor: Actor::User, ..request },
            now,
        ),
        remote: |remote, request| remote.note(
            &NoteFeedbackRequest { actor: Actor::User, ..request },
        ),
    };
    AgentNoteEndpoint => {
        local: |store, request, _, now| store.note(
            &NoteFeedbackRequest { actor: Actor::Agent, ..request },
            now,
        ),
        remote: |remote, request| remote.note(
            &NoteFeedbackRequest { actor: Actor::Agent, ..request },
        ),
    };
    AnswerEndpoint => {
        local: |store, request, _, now| store.answer(&request, now),
        remote: |remote, request| remote.answer(&request),
    };
    UpdateEndpoint => {
        local: |store, request, _, now| store.update(&request, now),
        remote: |remote, request| remote.update(&request),
    };
    DetachEndpoint => {
        local: |store, request, _, now| store.detach(
            &DetachFeedbackRequest { actor: Actor::User, ..request },
            now,
        ),
        remote: |remote, request| remote.detach(
            &DetachFeedbackRequest { actor: Actor::User, ..request },
        ),
    };
    RecordForTriageEndpoint => {
        local: |store, request, _, now| store.record_for_triage(&request, now),
        remote: |remote, request| remote.record_for_triage(&request),
    };
    RequestTriageEndpoint => {
        local: |store, request, _, now| store.request_triage(request.id, now),
        remote: |remote, request| remote.request_triage(request.id),
    };
    LeaseTriageEndpoint => {
        local: |store, request, _, now| store.lease_triage(&request, now),
        remote: |remote, request| remote.lease_triage(&request),
    };
    LeaseDueTriageEndpoint => {
        local: |store, request, _, now| store.lease_due_triage(&request, now),
        remote: |remote, request| remote.lease_due_triage(&request),
    };
    TriageFailedEndpoint => {
        local: |store, request, _, now| store.triage_failed(&request, now),
        remote: |remote, request| remote.triage_failed(&request),
    };
    ReportsEndpoint => {
        local: |store, query, _, _| store.reports(&query),
        remote: |remote, query| remote.reports(&query),
    };
    MergeEndpoint => {
        local: |store, request, _, now| store.merge(&request, Actor::User, now),
        remote: |remote, request| remote.merge(&request, Actor::User),
    };
    UnmergeEndpoint => {
        local: |store, request, _, now| store.unmerge(&request, Actor::User, now),
        remote: |remote, request| remote.unmerge(&request, Actor::User),
    };
    DetachOccurrenceEndpoint => {
        local: |store, request, policy, now| {
            store.detach_occurrence(&request, Actor::User, policy, now)
        },
        remote: |remote, request| remote.detach_occurrence(&request, Actor::User),
    };
    ClearRegressionEndpoint => {
        local: |store, request, _, now| store.clear_regression(&request, now),
        remote: |remote, request| remote.clear_regression(&request),
    };
    LeaseAdjudicationEndpoint => {
        local: |store, request, _, now| store.lease_adjudication(&request, now),
        remote: |remote, request| remote.lease_adjudication(&request),
    };
    AdjudicationFailedEndpoint => {
        local: |store, request, policy, now| {
            store.adjudication_failed(&request, policy, now)
        },
        remote: |remote, request| remote.adjudication_failed(&request),
    };
    AdjudicationDeliveryEndpoint => {
        local: |store, request, _, _| store.adjudication_delivery(&request),
        remote: |remote, request| remote.adjudication_delivery(&request),
    };
    SettleReportsEndpoint => {
        local: |store, (), policy, now| store.settle_received(policy, now),
        remote: |remote, ()| remote.settle_received(),
    };
    GetTranscriptEndpoint => {
        local: |store, request, _, _| store.get_transcript(&request),
        remote: |remote, request| remote.get_transcript(&request),
    };
}

/// The intake session belongs to this daemon's local session store, even when feedback items
/// live on a shared remote service, so two owners never overwrite each other's intake session.
impl Serve for client::IntakeSessionEndpoint {
    fn serve(
        feedback: &Feedback,
        _context: &ProductInvocationContext,
        (): (),
    ) -> author::Result<IntakeSession> {
        feedback
            .store()
            .and_then(|store| store.intake_session())
            .map_err(|error| store_error(&error))
    }
}

/// Claiming the intake session updates only this daemon's local feedback database.
impl Serve for client::ClaimIntakeSessionEndpoint {
    fn serve(
        feedback: &Feedback,
        _context: &ProductInvocationContext,
        request: ClaimIntakeSessionRequest,
    ) -> author::Result<IntakeSession> {
        feedback
            .store()
            .and_then(|store| store.claim_intake_session(&request))
            .map_err(|error| store_error(&error))
    }
}

/// Record that this daemon admitted a triage intake turn, bound to its local session authority.
impl Serve for client::TriageStartedEndpoint {
    fn serve(
        feedback: &Feedback,
        context: &ProductInvocationContext,
        mut request: TriageStartedRequest,
    ) -> author::Result<FeedbackItem> {
        let authority = feedback.local_session_authority()?;
        request.session_authority = Some(authority);
        if let Some(remote) = feedback.remote(context)? {
            return remote
                .triage_started(&request)
                .map_err(|error| remote_error(&error));
        }
        feedback
            .store()
            .and_then(|store| store.triage_started(&request, now_ms()))
            .map_err(|error| store_error(&error))
    }
}

/// List started triage turns belonging to this daemon's local session store.
///
/// Remote responses are additionally filtered client-side so an older remote server that ignores
/// `session_authority` cannot expose foreign or unattributed turns to this daemon.
impl Serve for client::StartedTriagesEndpoint {
    fn serve(
        feedback: &Feedback,
        context: &ProductInvocationContext,
        mut query: StartedTriageQuery,
    ) -> author::Result<Vec<StartedTriage>> {
        let authority = feedback.local_session_authority()?;
        query.session_authority = Some(authority.clone());
        if let Some(remote) = feedback.remote(context)? {
            let mut items = remote
                .started_triages(&query)
                .map_err(|error| remote_error(&error))?;
            items.retain(|item| item.session_authority.as_deref() == Some(authority.as_str()));
            return Ok(items);
        }
        feedback
            .store()
            .and_then(|store| store.started_triages_local(&query))
            .map_err(|error| store_error(&error))
    }
}

/// Record that a started triage turn belonging to this daemon ended without triaging its item.
impl Serve for client::TriageTurnEndedEndpoint {
    fn serve(
        feedback: &Feedback,
        context: &ProductInvocationContext,
        mut request: TriageTurnEndedRequest,
    ) -> author::Result<FeedbackItem> {
        let authority = feedback.local_session_authority()?;
        request.session_authority = Some(authority);
        if let Some(remote) = feedback.remote(context)? {
            return remote
                .triage_turn_ended(&request)
                .map_err(|error| remote_error(&error));
        }
        feedback
            .store()
            .and_then(|store| store.triage_turn_ended_local(&request, now_ms()))
            .map_err(|error| store_error(&error))
    }
}

/// Record that this daemon admitted a report adjudication turn, bound to its local session
/// authority.
impl Serve for client::AdjudicationStartedEndpoint {
    fn serve(
        feedback: &Feedback,
        context: &ProductInvocationContext,
        mut request: AdjudicationStartedRequest,
    ) -> author::Result<()> {
        let authority = feedback.local_session_authority()?;
        request.session_authority = Some(authority);
        if let Some(remote) = feedback.remote(context)? {
            return remote
                .adjudication_started(&request)
                .map_err(|error| remote_error(&error));
        }
        feedback
            .store()
            .and_then(|store| store.adjudication_started(&request))
            .map_err(|error| store_error(&error))
    }
}

/// List started adjudication turns belonging to this daemon's local session store.
///
/// Remote responses are additionally filtered client-side so an older remote server that ignores
/// `session_authority` cannot expose foreign or unattributed turns to this daemon.
impl Serve for client::StartedAdjudicationsEndpoint {
    fn serve(
        feedback: &Feedback,
        context: &ProductInvocationContext,
        mut query: StartedTriageQuery,
    ) -> author::Result<Vec<StartedAdjudication>> {
        let authority = feedback.local_session_authority()?;
        query.session_authority = Some(authority.clone());
        if let Some(remote) = feedback.remote(context)? {
            let mut batches = remote
                .started_adjudications(&query)
                .map_err(|error| remote_error(&error))?;
            batches.retain(|batch| batch.session_authority.as_deref() == Some(authority.as_str()));
            return Ok(batches);
        }
        feedback
            .store()
            .and_then(|store| store.started_adjudications_local(&query))
            .map_err(|error| store_error(&error))
    }
}

/// Record that a started adjudication turn belonging to this daemon ended.
impl Serve for client::AdjudicationTurnEndedEndpoint {
    fn serve(
        feedback: &Feedback,
        context: &ProductInvocationContext,
        mut request: AdjudicationTurnEndedRequest,
    ) -> author::Result<()> {
        let authority = feedback.local_session_authority()?;
        request.session_authority = Some(authority);
        if let Some(remote) = feedback.remote(context)? {
            return remote
                .adjudication_turn_ended(&request)
                .map_err(|error| remote_error(&error));
        }
        let policy = feedback.policy(context).policy;
        feedback
            .store()
            .and_then(|store| store.adjudication_turn_ended_local(&request, &policy, now_ms()))
            .map_err(|error| store_error(&error))
    }
}

/// List pending report notices belonging exclusively to this daemon's local session store.
///
/// Both local and remote queries require an exact `session_authority` match (never matching
/// unattributed or foreign-machine reports), and remote responses are filtered client-side as
/// defense in depth against older servers.
impl Serve for client::PendingNoticesEndpoint {
    fn serve(
        feedback: &Feedback,
        context: &ProductInvocationContext,
        mut query: NoticeQuery,
    ) -> author::Result<Vec<ReportNotice>> {
        let authority = feedback.local_session_authority()?;
        query.session_authority = Some(authority.clone());
        if let Some(remote) = feedback.remote(context)? {
            let mut notices = remote
                .pending_notices(&query)
                .map_err(|error| remote_error(&error))?;
            notices
                .retain(|notice| notice.session_authority.as_deref() == Some(authority.as_str()));
            return Ok(notices);
        }
        feedback
            .store()
            .and_then(|store| store.pending_notices(&query))
            .map_err(|error| store_error(&error))
    }
}

/// Acknowledge report notices belonging to this daemon's local session store.
impl Serve for client::NoticesShownEndpoint {
    fn serve(
        feedback: &Feedback,
        context: &ProductInvocationContext,
        mut request: NoticesShownRequest,
    ) -> author::Result<()> {
        let authority = feedback.local_session_authority()?;
        request.session_authority = Some(authority);
        if let Some(remote) = feedback.remote(context)? {
            return remote
                .notices_shown(&request)
                .map_err(|error| remote_error(&error));
        }
        feedback
            .store()
            .and_then(|store| store.notices_shown(&request))
            .map_err(|error| store_error(&error))
    }
}

/// Statistics, with what is wrong with the configured report policy.
impl Serve for client::StatsEndpoint {
    fn serve(
        feedback: &Feedback,
        context: &ProductInvocationContext,
        (): (),
    ) -> author::Result<FeedbackStats> {
        let stats = if let Some(remote) = feedback.remote(context)? {
            remote.stats().map_err(|error| remote_error(&error))?
        } else {
            feedback
                .store()
                .and_then(|store| store.stats())
                .map_err(|error| store_error(&error))?
        };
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
        context: &ProductInvocationContext,
        request: ReportFeedbackRequest,
    ) -> author::Result<ReportReceipt> {
        feedback.file_report(context, request)
    }
}

/// Export stored reports and locally queued offline reports from this machine's local store.
impl Serve for client::ExportReportsEndpoint {
    fn serve(
        feedback: &Feedback,
        _context: &ProductInvocationContext,
        request: ExportReportsRequest,
    ) -> author::Result<ExportReportsPage> {
        feedback.export_reports(request)
    }
}

/// Flush locally queued offline reports to the configured remote feedback service.
impl Serve for client::FlushOutboxEndpoint {
    fn serve(
        feedback: &Feedback,
        context: &ProductInvocationContext,
        (): (),
    ) -> author::Result<OutboxFlushResult> {
        feedback.flush_outbox(context)
    }
}

/// Resolve an item as an agent, unless configuration withholds agent resolution.
impl Serve for client::ResolveEndpoint {
    fn serve(
        feedback: &Feedback,
        context: &ProductInvocationContext,
        request: ResolveFeedbackRequest,
    ) -> author::Result<Self::Answer> {
        if tools::agent_resolution_disabled(context) {
            return Err(author::Error::service(
                "forbidden",
                "agent resolution is disabled by configuration; record a note instead",
            ));
        }
        if let Some(remote) = feedback.remote(context)? {
            return remote
                .resolve(&request)
                .map_err(|error| remote_error(&error));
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
        context: &ProductInvocationContext,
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
        context: &ProductInvocationContext,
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
pub fn store_error(error: &FeedbackStoreError) -> author::Error {
    let code = match error {
        FeedbackStoreError::Invalid(_) => "invalid_request",
        FeedbackStoreError::NotFound(_) | FeedbackStoreError::ReportNotFound(_) => "not_found",
        FeedbackStoreError::Forbidden(_) => "forbidden",
        FeedbackStoreError::Conflict(_) | FeedbackStoreError::DeliveryConflict(_) => "conflict",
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
        self.run(cx, move |feedback, context| {
            E::serve(feedback, context, asked).map(E::Answer::to_wire)
        })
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

    async fn get_transcript(
        &self,
        cx: &Call,
        request: contract::GetTranscriptRequest,
    ) -> author::Result<contract::OccurrenceTranscript> {
        self.serve::<client::GetTranscriptEndpoint>(cx, client::GetTranscriptRequest { request })
            .await
    }

    async fn export_reports(
        &self,
        cx: &Call,
        request: contract::ExportReportsRequest,
    ) -> author::Result<contract::ExportReportsPage> {
        self.serve::<client::ExportReportsEndpoint>(cx, client::ExportReportsRequest { request })
            .await
    }

    async fn flush_outbox(&self, cx: &Call) -> author::Result<contract::OutboxFlushResult> {
        self.serve::<client::FlushOutboxEndpoint>(cx, ()).await
    }
}
