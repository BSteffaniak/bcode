//! Top-level Bcode `HyperChad` application shell.

use super::theme::{color, radius, space, surface, typeface};
use crate::context::{HistoryPosition, PresentationContext, SeenState, ShownRequests};
use bcode_plugin_sdk::path::display_from_current_dir;
use bcode_session_models::SessionSummary;
use bcode_session_view_models::SessionViewSnapshot;
use hyperchad::actions::logic::if_responsive;
use hyperchad::template::{Containers, container};
use hyperchad::transformer::models::{AlignItems, LayoutDirection};

use super::activity::{
    active_invocations_section, runtime_state_section, runtime_work_section,
    unrepresented_active_invocations, unrepresented_runtime_work,
};
use super::components::{
    Moved, StatusTone, application_content, composer_panel, section_panel, status_badge,
    status_notice,
};
use super::composer::composer;
pub use super::composer::composer_identity;
use super::controls::{session_controls_region, slash_confirmation_region};
use super::interactions::interaction_request;
use super::jobs::background_jobs_section;
use super::navigation::session_navigation;
use super::permissions::permission_request;
use super::regions::{
    ACTION_NOTICE_ID, PageRegion, RequestKind, history_refresh, liveness_region, name_disclosures,
    transcript_region,
};
use super::transcript::transcript_section;

const fn connection_notice(
    status: &bcode_session_view_models::SessionConnectionViewStatus,
) -> (&str, Option<&str>, StatusTone) {
    match status {
        bcode_session_view_models::SessionConnectionViewStatus::Disconnected => (
            "Disconnected",
            Some("Live session updates are unavailable."),
            StatusTone::Error,
        ),
        bcode_session_view_models::SessionConnectionViewStatus::Connected => (
            "Connected · no active session",
            Some("Select a session or send a message to begin."),
            StatusTone::Neutral,
        ),
        bcode_session_view_models::SessionConnectionViewStatus::Attached => {
            ("Connected · session attached", None, StatusTone::Success)
        }
        bcode_session_view_models::SessionConnectionViewStatus::Reconnecting => (
            "Reconnecting to session…",
            Some("Showing the last available session view while live updates reconnect."),
            StatusTone::Warning,
        ),
        bcode_session_view_models::SessionConnectionViewStatus::Resyncing => (
            "Refreshing session state…",
            Some("A complete authoritative session view is being requested."),
            StatusTone::Info,
        ),
        bcode_session_view_models::SessionConnectionViewStatus::Error(_) => (
            "Session unavailable",
            Some(
                "The session could not be refreshed. Try reconnecting or restart Bcode if the problem continues.",
            ),
            StatusTone::Error,
        ),
    }
}

const fn catalog_notice(
    status: &bcode_session_view_models::SessionCatalogViewStatus,
) -> Option<(&str, StatusTone)> {
    match status {
        bcode_session_view_models::SessionCatalogViewStatus::NotStarted => {
            Some(("Session discovery has not started.", StatusTone::Neutral))
        }
        bcode_session_view_models::SessionCatalogViewStatus::Loading => {
            Some(("Loading available sessions…", StatusTone::Info))
        }
        bcode_session_view_models::SessionCatalogViewStatus::Loaded => None,
        bcode_session_view_models::SessionCatalogViewStatus::Degraded(_) => Some((
            "Some sessions could not be loaded. Available sessions remain usable; repair damaged sessions to restore the full list.",
            StatusTone::Warning,
        )),
        bcode_session_view_models::SessionCatalogViewStatus::Failed(_) => Some((
            "Sessions could not be loaded. Restart Bcode or run session repair before trying again.",
            StatusTone::Error,
        )),
    }
}

/// Render the Bcode `HyperChad` application shell.
#[must_use]
pub fn home(
    snapshot: &SessionViewSnapshot,
    sessions: &[SessionSummary],
    context: &impl PresentationContext,
) -> Containers {
    session_page(snapshot, sessions, 0, context)
}

/// Render the application shell for a page that shows at least `seen_revision` of its session.
#[must_use]
pub fn session_page(
    snapshot: &SessionViewSnapshot,
    sessions: &[SessionSummary],
    seen_revision: u64,
    context: &impl PresentationContext,
) -> Containers {
    session_page_with_controls(snapshot, sessions, None, seen_revision, context)
}

/// Render the application shell with daemon-offered session controls.
#[must_use]
pub fn session_page_with_controls(
    snapshot: &SessionViewSnapshot,
    sessions: &[SessionSummary],
    controls: Option<&bcode_session_view_models::controls::SessionControlsCatalog>,
    seen_revision: u64,
    context: &impl PresentationContext,
) -> Containers {
    let application = home_content_with_controls(snapshot, sessions, controls, context);
    // Only a page that a host rendered for this session asks for more (`liveness_target`).
    let liveness = snapshot.session_id.map_or_else(Vec::new, |session_id| {
        let seen = SeenState {
            revision: seen_revision,
            requests: ShownRequests::of(snapshot),
        };
        liveness_region(session_id, seen, 1, context)
    });
    let shell = container! {
        div #bcode-web-shell padding=(if_responsive("narrow").then::<i32>(space::MD).or_else(space::XL)) background=(surface::APP) color=(color::TEXT) font-family=(typeface::UI) {
            (Moved::new(application))
            (Moved::new(liveness))
        }
    };
    debug_assert_eq!(shell.len(), 1);
    shell
}

/// Render the application content of a page: every live region, and the composer.
///
/// Live updates replace single regions of it (see [`live_regions`]).
#[must_use]
pub fn home_content(
    snapshot: &SessionViewSnapshot,
    sessions: &[SessionSummary],
    context: &impl PresentationContext,
) -> Containers {
    home_content_with_controls(snapshot, sessions, None, context)
}

/// Render the application content of a page with daemon-offered session controls.
#[must_use]
pub fn home_content_with_controls(
    snapshot: &SessionViewSnapshot,
    sessions: &[SessionSummary],
    controls: Option<&bcode_session_view_models::controls::SessionControlsCatalog>,
    context: &impl PresentationContext,
) -> Containers {
    let session_id = snapshot.session_id;
    application_content(
        container! {
            (Moved::new(lifecycle_region(snapshot)))
            (Moved::new(application_header(snapshot)))
        },
        container! {
            (Moved::new(notices_region(snapshot)))
            (Moved::new(action_notice(None)))
        },
        navigation(snapshot, sessions, context),
        container! {
            (Moved::new(overview_region(snapshot, context)))
            (Moved::new(session_controls_region(snapshot, controls, context)))
            (Moved::new(background_jobs_region(snapshot, context)))
            (Moved::new(PageRegion::StopJobQuestion.wrap(session_id, Vec::new())))
            (Moved::new(transcript_live_region(snapshot, context)))
            (Moved::new(request_region(RequestKind::Interactions, snapshot, context)))
            (Moved::new(request_region(RequestKind::Permissions, snapshot, context)))
            (Moved::new(PageRegion::ResumeConfirmation.wrap(session_id, Vec::new())))
            (Moved::new(slash_confirmation_region(session_id, None, context)))
            (Moved::new(composer_region(snapshot, context)))
        },
    )
}

/// Render the regions that every live update of a session replaces.
///
/// Every container has an identity. None is one that people type in: the composer belongs to its
/// user, and a [`request_region`] is replaced only when its requests changed.
#[must_use]
pub fn live_regions(
    snapshot: &SessionViewSnapshot,
    sessions: &[SessionSummary],
    context: &impl PresentationContext,
) -> Containers {
    let mut regions = lifecycle_region(snapshot);
    regions.extend(status_regions(snapshot));
    regions.extend(navigation(snapshot, sessions, context));
    regions.extend(overview_region(snapshot, context));
    regions.extend(background_jobs_region(snapshot, context));
    regions.extend(transcript_live_region(snapshot, context));
    regions
}

/// Render the regions that show the state of the connection.
#[must_use]
pub fn status_regions(snapshot: &SessionViewSnapshot) -> Containers {
    let mut regions = application_header(snapshot);
    regions.extend(notices_region(snapshot));
    regions
}

/// Render the outcome of an action that failed, or its empty region.
#[must_use]
pub fn action_notice(message: Option<&str>) -> Containers {
    container! {
        div id=(ACTION_NOTICE_ID) {
            @if let Some(message) = message {
                (status_notice("Action failed", Some(message), StatusTone::Error))
            }
        }
    }
}

/// Render the composer with the draft of `snapshot`.
#[must_use]
pub fn composer_region(
    snapshot: &SessionViewSnapshot,
    context: &impl PresentationContext,
) -> Containers {
    PageRegion::Composer.wrap(
        snapshot.session_id,
        composer_panel(&composer(snapshot, context)),
    )
}

/// Render the transcript of `snapshot`, as the window at `position` when it is not the newest.
///
/// Only the page that asked for a window shows it. The page itself asks to refresh it, naming the
/// revision of the session that it was rendered at.
#[must_use]
pub fn history_window(
    snapshot: &SessionViewSnapshot,
    position: HistoryPosition,
    seen_revision: u64,
    delay_seconds: u32,
    context: &impl PresentationContext,
) -> Containers {
    let mut transcript = transcript_section(snapshot, context);
    if let Some(session_id) = snapshot.session_id
        && snapshot.transcript.has_newer_history
    {
        transcript.extend(history_refresh(
            session_id,
            position,
            seen_revision,
            delay_seconds,
            context,
        ));
    }
    transcript_region(snapshot).wrap(snapshot.session_id, transcript)
}

fn transcript_live_region(
    snapshot: &SessionViewSnapshot,
    context: &impl PresentationContext,
) -> Containers {
    transcript_region(snapshot).wrap(snapshot.session_id, transcript_section(snapshot, context))
}

fn navigation(
    snapshot: &SessionViewSnapshot,
    sessions: &[SessionSummary],
    context: &impl PresentationContext,
) -> Containers {
    session_navigation(
        sessions,
        snapshot.session_id,
        &snapshot.catalog_status,
        context,
    )
}

fn lifecycle_region(snapshot: &SessionViewSnapshot) -> Containers {
    let lifecycle = &snapshot.execution_lifecycle;
    PageRegion::Lifecycle.wrap(
        snapshot.session_id,
        container! {
            @if lifecycle.session_id.is_some() {
                section {
                    h3 { (lifecycle.summary()) }
                    details {
                        summary { "Native tasks and automatic continuations" }
                        div white-space="preserve-wrap" { (lifecycle.details()) }
                    }
                }
            }
        },
    )
}

fn application_header(snapshot: &SessionViewSnapshot) -> Containers {
    let (status, _, status_tone) = connection_notice(&snapshot.connection_status);
    container! {
        header #application-header direction=(if_responsive("narrow").then::<LayoutDirection>(LayoutDirection::Column).or_else(LayoutDirection::Row)) justify-content=space-between align-items=(if_responsive("narrow").then::<AlignItems>(AlignItems::Start).or_else(AlignItems::Center)) gap=((space::MD)) margin-bottom=((space::XL)) {
            div {
                h1 color=(color::SUCCESS) font-size=(typeface::TITLE) margin-bottom=((space::XS)) { "bcode web" }
                div color=(color::MUTED) font-size=(typeface::BODY) { "renderer-neutral session view powered by HyperChad" }
            }
            (status_badge(status, status_tone))
        }
    }
}

fn notices_region(snapshot: &SessionViewSnapshot) -> Containers {
    let (status, status_detail, status_tone) = connection_notice(&snapshot.connection_status);
    let catalog_status = catalog_notice(&snapshot.catalog_status);
    let content = container! {
        @if status_detail.is_some() {
            (status_notice(status, status_detail, status_tone))
        }
        @if let Some((message, tone)) = catalog_status {
            (status_notice("Session catalog", Some(message), tone))
        }
        @if let Some(notice) = &snapshot.notice {
            (status_notice(
                match notice.level {
                    bcode_session_view_models::SessionViewNoticeLevel::Info => "Status",
                    bcode_session_view_models::SessionViewNoticeLevel::Warning => "Attention",
                    bcode_session_view_models::SessionViewNoticeLevel::Error => "Action failed",
                },
                Some(&notice.message),
                match notice.level {
                    bcode_session_view_models::SessionViewNoticeLevel::Info => StatusTone::Info,
                    bcode_session_view_models::SessionViewNoticeLevel::Warning => StatusTone::Warning,
                    bcode_session_view_models::SessionViewNoticeLevel::Error => StatusTone::Error,
                },
            ))
        }
    };
    PageRegion::Notices.wrap(snapshot.session_id, content)
}

fn overview_region(
    snapshot: &SessionViewSnapshot,
    context: &impl PresentationContext,
) -> Containers {
    let title = snapshot
        .title
        .as_deref()
        .or_else(|| {
            snapshot
                .session_summary
                .as_ref()
                .and_then(SessionSummary::title)
        })
        .unwrap_or("No session attached");
    let unrepresented_invocations = unrepresented_active_invocations(snapshot);
    let unrepresented_work = unrepresented_runtime_work(snapshot);
    let panels = container! {
        section background=(surface::PANEL) border=((1, surface::BORDER)) border-radius=((radius::PANEL)) padding=((space::LG)) margin-bottom=((space::S18)) {
            div justify-content=space-between gap=((space::MD)) align-items=start {
                div {
                    h2 color=(color::STRONG) font-size=((typeface::HEADING)) margin-bottom=((space::XS)) { (title) }
                    details {
                        summary color=(color::MUTED) font-size=((typeface::DETAIL)) { "session details" }
                        div color=(color::MUTED) font-size=((typeface::DETAIL)) margin-top=((space::XS)) {
                            "revision " (snapshot.revision.to_string())
                            @if let Some(sequence) = snapshot.latest_sequence {
                                " · latest event " (sequence.to_string())
                            }
                        }
                    }
                }
                div color=(color::MUTED) font-size=((typeface::LABEL)) {
                    (snapshot.working_directory.as_ref().map_or_else(|| "—".to_string(), |path| display_from_current_dir(path).to_string()))
                }
            }
        }
        @if !unrepresented_invocations.is_empty() { (active_invocations_section(&unrepresented_invocations)) }
        @if !unrepresented_work.is_empty() { (runtime_work_section(&unrepresented_work)) }
        (runtime_state_section(snapshot))
        (queue_recovery_panel(snapshot, context))
    };
    PageRegion::Overview.wrap(snapshot.session_id, panels)
}

fn background_jobs_region(
    snapshot: &SessionViewSnapshot,
    context: &impl PresentationContext,
) -> Containers {
    PageRegion::BackgroundJobs.wrap(
        snapshot.session_id,
        background_jobs_section(snapshot, context),
    )
}

/// Render the region of the pending requests of one kind.
#[must_use]
pub fn request_region(
    kind: RequestKind,
    snapshot: &SessionViewSnapshot,
    context: &impl PresentationContext,
) -> Containers {
    kind.region().wrap(
        snapshot.session_id,
        request_content(kind, snapshot, context),
    )
}

/// Render what is inside a [`request_region`], with an identity that names the requests.
#[must_use]
pub fn request_content(
    kind: RequestKind,
    snapshot: &SessionViewSnapshot,
    context: &impl PresentationContext,
) -> Containers {
    let session_id = snapshot.session_id;
    let mut panel = match kind {
        RequestKind::Interactions => container! {
            @if !snapshot.interactions.is_empty() {
                (section_panel("interactions", &container! {
                    @for interaction in &snapshot.interactions {
                        (interaction_request(interaction, session_id, context))
                    }
                }, true))
            }
        },
        RequestKind::Permissions => container! {
            @if !snapshot.permissions.is_empty() {
                (section_panel("permissions", &container! {
                    @for permission in &snapshot.permissions {
                        (permission_request(permission, session_id, context))
                    }
                }, true))
            }
        },
    };
    // The identity of the content changes with it, so nothing in it is named after that.
    name_disclosures(
        &mut panel,
        &kind.region().id(session_id),
        &mut std::collections::BTreeMap::new(),
    );
    container! {
        div id=(kind.content_id(session_id, ShownRequests::of(snapshot))) { (Moved::new(panel)) }
    }
}

fn queue_recovery_panel(
    snapshot: &SessionViewSnapshot,
    context: &impl PresentationContext,
) -> Containers {
    container! {
        @if snapshot.runtime.submission_queue_unavailable {
            div { "Queued message status unavailable. Reconnect to refresh status." }
        }
        @if let (Some(session_id), Some(recovery)) = (snapshot.session_id, snapshot.runtime.queue_recovery()) {
            div #submission-queue-blocker padding=((space::MD)) background=(surface::INSET) {
                h3 { "Queued message needs attention" }
                div { (recovery.reason) }
                @if recovery.can_resume {
                    form hx-post=(context.action_target(crate::context::PresentationAction::PrepareSubmissionResume)) hx-target="#bcode-web-shell" hx-swap=this {
                        input type=hidden name="session_id" value=(session_id.to_string());
                        input type=hidden name="submission_id" value=(recovery.submission_id.0.clone());
                        input type=hidden name="expected_accepted_sequence" value=(recovery.expected_accepted_sequence.to_string());
                        button type=submit { "Review settings and resume…" }
                    }
                }
                @if recovery.can_cancel {
                    form hx-post=(context.action_target(crate::context::PresentationAction::CancelPendingSubmission)) hx-target="#bcode-web-shell" hx-swap=this {
                        input type=hidden name="session_id" value=(session_id.to_string());
                        input type=hidden name="submission_id" value=(recovery.submission_id.0.clone());
                        input type=hidden name="expected_accepted_sequence" value=(recovery.expected_accepted_sequence.to_string());
                        input type=hidden name="operation_id" value=(format!("cancel:{}:{}", recovery.submission_id.0, recovery.expected_accepted_sequence));
                        button type=submit { "Cancel this queued message" }
                    }
                }
            }
        }
    }
}
