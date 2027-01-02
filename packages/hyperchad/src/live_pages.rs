//! Answers to an open page, which replace regions of it and leave the composer alone.

use std::sync::Arc;
use std::time::Duration;

use bcode_client::ClientError;
use bcode_hyperchad_ui::context::{HistoryPosition, PresentationContext, SeenState, ShownRequests};
use bcode_hyperchad_ui::pages::home::{
    self, PageRegion, RequestKind, action_notice, emptied_custom_answer, history_window,
    live_regions, liveness_region, question_updates, request_content, request_region,
    status_regions,
};
use bcode_session_models::{ProjectionWindowAnchor, ProjectionWindowDirection, SessionId};
use bcode_session_view_models::{
    SessionCatalogViewStatus, SessionConnectionViewStatus, SessionViewNotice,
    SessionViewNoticeLevel,
};
use hyperchad::renderer::transformer::models::Selector;
use hyperchad::renderer::{Content, ReplaceContainer, View};
use hyperchad::router::{RoutePath, RouteRequest, Router};
use hyperchad::template::Containers;

use crate::live_sessions::{self, LiveSession, LiveState, OutdatedRequests, WatchContext};
use crate::{
    HistoryWindowDirection, HistoryWindowForm, HyperChadAppState, ScopedSnapshotUpdate,
    attach_hyperchad_projection_window_with_request, client_error_message, error_page,
    hyperchad_projection_window_request_for_anchor, parse_session_id,
    session_view_from_attached_history,
};

/// Seconds between the requests of a page that also receives updates as they happen.
const STREAMING_PAGE_INTERVAL: u32 = 5;

/// Seconds until a page asks when that is how it learns of changes, or when it may have missed one.
const ASKING_PAGE_INTERVAL: u32 = 1;

/// Seconds between the requests that refresh a history window.
const HISTORY_INTERVAL: u32 = 5;

/// How long the answer to an action waits for the state after it. The page also learns that state
/// in the usual ways.
const PATIENCE: Duration = Duration::from_secs(1);

/// Replace the regions of an open page that `regions` are named after.
fn replace_regions(regions: Containers) -> View {
    View::builder().with_fragments(regions).build()
}

/// The regions that show `state` in every page. None is one that people type in.
fn state_regions(state: &LiveState, context: &impl PresentationContext) -> Containers {
    if state.loaded {
        let mut regions = live_regions(&state.snapshot, &state.sessions, context);
        regions.extend(question_updates(&state.snapshot, context));
        regions
    } else {
        status_regions(&state.snapshot)
    }
}

/// The view that brings every open page of a session up to date.
#[cfg_attr(not(feature = "renderer-html-actix"), allow(dead_code))]
pub fn live_update_view(update: &ScopedSnapshotUpdate, context: &impl PresentationContext) -> View {
    let mut regions = state_regions(&update.state, context);
    if update.controls_changed
        && let Some(controls) = update.state.controls.as_deref()
    {
        regions.extend(home::session_controls_region(
            &update.state.snapshot,
            Some(controls),
            context,
        ));
    }
    // People also type answers to requests, so those are left alone unless they changed.
    for kind in &update.changed_requests {
        regions.extend(request_region(*kind, &update.state.snapshot, context));
    }
    replace_regions(regions)
}

/// The present requests, in place of every outdated content that a page can show.
///
/// The page can have received them already and its user can be typing an answer. It then has
/// nothing of what is replaced here, unless nobody knows what it shows.
fn outdated_requests(
    state: &LiveState,
    seen: SeenState,
    context: &impl PresentationContext,
) -> Vec<ReplaceContainer> {
    if !state.loaded {
        return Vec::new();
    }
    let snapshot = &state.snapshot;
    let mut replaced = Vec::new();
    for kind in RequestKind::ALL {
        match state.outdated_requests(kind, seen) {
            OutdatedRequests::Unknown => replaced.extend(
                request_region(kind, snapshot, context)
                    .into_iter()
                    .map(ReplaceContainer::from),
            ),
            OutdatedRequests::Contents(contents) => {
                for requests in contents {
                    let selector = Selector::Id(kind.content_id(snapshot.session_id, requests));
                    replaced.extend(request_content(kind, snapshot, context).into_iter().map(
                        |container| ReplaceContainer {
                            selector: selector.clone(),
                            container,
                        },
                    ));
                }
            }
        }
    }
    replaced
}

/// Replace the whole page, as opening another session does.
fn replace_page(page: Containers) -> View {
    replace_regions(page)
}

/// Add the routes that open pages ask on their own, or while their user does something else.
pub fn with_routes(router: Router, state: &HyperChadAppState) -> Router {
    let liveness_state = state.clone();
    let history_state = state.clone();
    let value_state = state.clone();
    router
        .with_route(
            RoutePath::LiteralPrefix("/actions/interaction-value/".to_owned()),
            move |request| {
                let state = value_state.clone();
                async move { Box::pin(state.handle_interaction_value(request)).await }
            },
        )
        .with_route(
            RoutePath::LiteralPrefix("/live/session/".to_owned()),
            move |request| {
                let state = liveness_state.clone();
                async move { state.handle_page_liveness(&request) }
            },
        )
        .with_route(
            RoutePath::LiteralPrefix("/live/history/".to_owned()),
            move |request| {
                let state = history_state.clone();
                async move { Box::pin(state.handle_history_refresh(request)).await }
            },
        )
}

impl HyperChadAppState {
    /// Note that a page shows `session_id`, which keeps it watched.
    pub(crate) fn keep_live(&self, session_id: SessionId) -> Arc<LiveSession> {
        self.keep_live_with_jobs(session_id, None, 0)
    }

    /// Note that a page shows `session_id`, seeding `initial_jobs` when the watch has not
    /// completed a newer job read since `loaded_revision` so live updates preserve what the page
    /// already shows until a fresh watch read completes.
    pub(crate) fn keep_live_with_jobs(
        &self,
        session_id: SessionId,
        initial_jobs: Option<bcode_session_models::BackgroundJobList>,
        loaded_revision: u64,
    ) -> Arc<LiveSession> {
        live_sessions::keep_live_with_jobs(
            || WatchContext {
                client: self.client.clone(),
                sessions: Arc::clone(&self.live_sessions),
                renderer_tx: Arc::clone(&self.renderer_tx),
                interaction_controllers: Arc::clone(&self.interaction_controllers),
                reasoning_presentation_policy: self.reasoning_presentation_policy,
                streaming_presentation_policy: self.streaming_presentation_policy,
            },
            &self.live_sessions,
            session_id,
            || self.render_scope(session_id),
            initial_jobs,
            loaded_revision,
        )
    }

    /// The number of sessions that are watched because a page shows them.
    #[must_use]
    pub fn watched_session_count(&self) -> usize {
        self.live_sessions.len()
    }

    /// Answer a page that is still open, with what changed since the revision it names.
    pub(crate) fn handle_page_liveness(&self, request: &RouteRequest) -> Content {
        if !self.authorizes(request) {
            return Self::unauthorized_action();
        }
        let Some(session_id) = request
            .path
            .strip_prefix("/live/session/")
            .and_then(parse_session_id)
        else {
            return Self::failed_action("invalid session path");
        };
        let seen = seen_state(request);
        let streaming = request
            .query
            .get("streaming")
            .is_none_or(|value| value != "false");
        let context = self.presentation_context(streaming);
        let state = self.keep_live(session_id).state();
        let interval = if streaming && state.loaded {
            STREAMING_PAGE_INTERVAL
        } else {
            ASKING_PAGE_INTERVAL
        };
        // A watch that has just begun knows nothing yet.
        if state.revision == 0 || state.revision == seen.revision {
            return replace_regions(liveness_region(session_id, seen, interval, &context)).into();
        }
        let mut regions = state_regions(&state, &context);
        if let Some(controls) = state.controls.as_deref() {
            regions.extend(home::session_controls_region(
                &state.snapshot,
                Some(controls),
                &context,
            ));
        }
        let now_seen = state.seen_after(seen);
        regions.extend(liveness_region(session_id, now_seen, interval, &context));
        View::builder()
            .with_fragments(regions)
            .with_fragments(outdated_requests(&state, seen, &context))
            .build()
            .into()
    }

    /// Show an older or newer part of the transcript in the page that asked for it.
    pub(crate) async fn handle_history_window(&self, request: RouteRequest) -> Content {
        if !self.authorizes(&request) {
            return Self::unauthorized_action();
        }
        let Ok(form) = request.parse_form::<HistoryWindowForm>() else {
            return Self::unreadable_form();
        };
        let Some(session_id) = parse_session_id(&form.session_id) else {
            return Self::failed_action("invalid session id");
        };
        let position = HistoryPosition {
            older: matches!(form.direction, HistoryWindowDirection::Older),
            anchor_sequence: form.anchor_sequence,
        };
        let seen = self.keep_live(session_id).state().revision;
        match self
            .history_window(session_id, position, seen, HISTORY_INTERVAL)
            .await
        {
            Ok(mut window) if window.len() == 1 => View::builder()
                .with_primary(window.remove(0))
                .with_fragments(action_notice(None))
                .build()
                .into(),
            Ok(_) => Self::failed_action("history is unavailable"),
            Err(error) => Self::failed_action(&client_error_message(&error)),
        }
    }

    /// Bring the history window of one page up to date, if the session changed.
    pub(crate) async fn handle_history_refresh(&self, request: RouteRequest) -> Content {
        if !self.authorizes(&request) {
            return Self::unauthorized_action();
        }
        let (Some(session_id), Some(anchor_sequence)) = (
            request
                .path
                .strip_prefix("/live/history/")
                .and_then(parse_session_id),
            request
                .query
                .get("anchor_sequence")
                .and_then(|value| value.parse().ok()),
        ) else {
            return Self::failed_action("invalid history request");
        };
        let position = HistoryPosition {
            older: request
                .query
                .get("direction")
                .is_none_or(|direction| direction != "newer"),
            anchor_sequence,
        };
        let seen = seen_state(&request).revision;
        let state = self.keep_live(session_id).state();
        let connected = state.loaded
            && state.snapshot.connection_status == SessionConnectionViewStatus::Attached;
        if connected && state.revision != seen {
            match self
                .history_window(session_id, position, state.revision, HISTORY_INTERVAL)
                .await
            {
                Ok(window) => {
                    // The window that the page shows becomes the newest part of the transcript
                    // when nothing follows it any more, and then has another identity.
                    let selector = Selector::Id(PageRegion::TranscriptWindow.id(Some(session_id)));
                    return View::builder()
                        .with_fragments(window.into_iter().map(|container| ReplaceContainer {
                            selector: selector.clone(),
                            container,
                        }))
                        .build()
                        .into();
                }
                Err(error) => {
                    tracing::debug!("could not refresh a history window of {session_id}: {error}");
                }
            }
        }
        home::history_refresh(
            session_id,
            position,
            seen,
            HISTORY_INTERVAL,
            &self.presentation_context(true),
        )
        .into()
    }

    async fn history_window(
        &self,
        session_id: SessionId,
        position: HistoryPosition,
        seen_revision: u64,
        delay_seconds: u32,
    ) -> Result<Containers, ClientError> {
        let (anchor, direction) = if position.older {
            (
                ProjectionWindowAnchor::BeforeSequence(position.anchor_sequence),
                ProjectionWindowDirection::Backward,
            )
        } else {
            (
                ProjectionWindowAnchor::AfterSequence(position.anchor_sequence),
                ProjectionWindowDirection::Forward,
            )
        };
        let mut connection = self.client.connect("bcode-hyperchad-history").await?;
        let attached = attach_hyperchad_projection_window_with_request(
            &mut connection,
            session_id,
            hyperchad_projection_window_request_for_anchor(anchor, direction),
        )
        .await?;
        let snapshot = session_view_from_attached_history(
            &self.client,
            attached,
            &self.interaction_controllers,
            self.reasoning_presentation_policy,
        )
        .await?;
        Ok(history_window(
            &snapshot,
            position,
            seen_revision,
            delay_seconds,
            &self.presentation_context(true),
        ))
    }

    /// Tell the page that asked why its action failed. Everything else in it stays.
    pub(crate) fn failed_action(message: &str) -> Content {
        replace_regions(action_notice(Some(message))).into()
    }

    pub(crate) fn unreadable_form() -> Content {
        Self::failed_action(
            "The submitted form could not be read. Review the fields and try again.",
        )
    }

    pub(crate) fn unauthorized_action() -> Content {
        Self::failed_action("missing or invalid HyperChad application access capability")
    }

    /// Tell the page why its action failed, and have the watch load the session again.
    pub(crate) fn failed_session_action(
        &self,
        session_id: Option<SessionId>,
        message: &str,
    ) -> Content {
        if let Some(session_id) = session_id {
            self.keep_live(session_id).refresh();
        }
        Self::failed_action(message)
    }

    /// Show the outcome of an action, and `changed` regions with it.
    ///
    /// This does not wait until the session shows the outcome too. The page learns that as it
    /// learns of everything else, so an answer never puts older content over newer.
    pub(crate) fn completed_action(
        &self,
        session_id: SessionId,
        status: &str,
        changed: Containers,
    ) -> Content {
        let live = self.keep_live(session_id);
        live.refresh();
        replace_regions(outcome_regions(&live.state(), status, changed)).into()
    }

    /// Show the outcome of an action that settled or changed a request of `kind`.
    ///
    /// Requests of that kind come with the answer if they changed, so that nobody has to act on an
    /// outdated one. Those of the other kind stay as they are, with what was typed in them.
    /// `chosen` names the interaction and its control when the action was to choose an option.
    pub(crate) async fn completed_request(
        &self,
        session_id: SessionId,
        status: &str,
        kind: RequestKind,
        chosen: Option<(&str, &str)>,
    ) -> Content {
        let live = self.keep_live(session_id);
        let before = live.state();
        live.refresh();
        let state = live.state_after(before.revision, PATIENCE).await;
        let shown = |state: &LiveState| kind.shown_in(ShownRequests::of(&state.snapshot));
        let context = self.presentation_context(true);
        let mut changed = Vec::new();
        if before.loaded && state.loaded && shown(&before) != shown(&state) {
            changed = request_region(kind, &state.snapshot, &context);
        } else if state.loaded {
            if state.revision > before.revision {
                changed = question_updates(&state.snapshot, &context);
            }
            if let Some((interaction_id, control_id)) = chosen {
                changed.extend(emptied_custom_answer(
                    &state.snapshot,
                    interaction_id,
                    control_id,
                    &context,
                ));
            }
        }
        replace_regions(outcome_regions(&state, status, changed)).into()
    }

    /// Say that a draft was saved. Nothing else in the page is new.
    pub(crate) fn saved_draft(&self, session_id: SessionId) -> Content {
        let state = self.keep_live(session_id).state();
        replace_regions(outcome_regions(&state, "draft saved", Vec::new())).into()
    }

    /// Open `session_id` in a page that showed no session.
    pub(crate) async fn open_in_page(&self, session_id: SessionId, status: &str) -> Content {
        // The URL of that page names no event scope, so it does not receive updates.
        let context = self.presentation_context(false);
        let loaded_revision = self.live_sessions.loaded_revision(session_id);
        match self.load_session_page(session_id).await {
            Ok((mut snapshot, sessions)) => {
                let live = self.keep_live_with_jobs(
                    session_id,
                    snapshot.runtime.background_jobs.clone(),
                    loaded_revision,
                );
                let seen_revision = loaded_revision.max(live.began_at());
                let controls = self.fresh_session_controls(session_id, &snapshot).await;
                snapshot.composer.draft.clear();
                snapshot.notice = Some(SessionViewNotice {
                    level: SessionViewNoticeLevel::Info,
                    message: status.to_owned(),
                });
                replace_page(home::session_page_with_controls(
                    &snapshot,
                    &sessions,
                    Some(&controls),
                    seen_revision,
                    &context,
                ))
                .into()
            }
            Err(error) => {
                let _ = self.keep_live(session_id);
                let mut page = error_page(&client_error_message(&error));
                if let Some(shell) = page.first_mut() {
                    shell.children.extend(liveness_region(
                        session_id,
                        SeenState::default(),
                        ASKING_PAGE_INTERVAL,
                        &context,
                    ));
                }
                replace_page(page).into()
            }
        }
    }
}

/// The regions that tell the outcome of an action which the daemon has accepted.
fn outcome_regions(state: &LiveState, status: &str, changed: Containers) -> Containers {
    let mut snapshot = state.snapshot.as_ref().clone();
    // The daemon has just answered, whatever the watch knew before.
    snapshot.connection_status = SessionConnectionViewStatus::Attached;
    if !state.loaded {
        snapshot.catalog_status = SessionCatalogViewStatus::Loaded;
    }
    snapshot.notice = (!status.is_empty()).then(|| SessionViewNotice {
        level: if status.contains("pending") {
            SessionViewNoticeLevel::Warning
        } else {
            SessionViewNoticeLevel::Info
        },
        message: status.to_owned(),
    });
    let mut regions = status_regions(&snapshot);
    regions.extend(action_notice(None));
    regions.extend(changed);
    regions
}

/// What a page says that it shows.
fn seen_state(request: &RouteRequest) -> SeenState {
    let number = |name: &str| {
        request
            .query
            .get(name)
            .and_then(|value| value.parse().ok())
            .unwrap_or_default()
    };
    SeenState {
        revision: number("seen"),
        requests: ShownRequests {
            interactions: number("interactions"),
            permissions: number("permissions"),
        },
    }
}
