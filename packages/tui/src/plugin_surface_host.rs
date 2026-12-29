//! Host adapter for native plugin-owned TUI surfaces.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bcode_client::BcodeClient;
use bcode_plugin_sdk::tui::{
    PluginSessionViewSubscription, PluginSessionViewSubscriptionRequest, PluginSessionViewUpdate,
    PluginStructuredGenerationFuture, PluginStructuredGenerationRequest, PluginTask, PluginTuiHost,
    PluginTuiHostError,
};
use bcode_session_models::SessionId;
use bmux_tui_runtime::InvalidationSignal;
use tokio::sync::mpsc;

const DEFAULT_PLUGIN_SESSION_VIEW_BUFFER: usize = 32;
const MAX_PLUGIN_SESSION_VIEW_BUFFER: usize = 256;

/// Compose an ordinary focused editor and its owning surface. Only ignored input
/// propagates; an effect-free consumed event must never become submission.
pub fn compose_surface_input(
    surface: &mut dyn bcode_plugin_sdk::tui::PluginTuiSurface,
    event: &bmux_tui::event::Event,
    host: &dyn PluginTuiHost,
) -> bcode_plugin_sdk::tui::PluginTuiEventResult {
    let editor = surface.focused_text_field_event(event, host);
    if editor.outcome == bmux_tui::event::EventOutcome::Ignored {
        surface.handle_event_result(event, host)
    } else {
        editor
    }
}

/// Map the effective diff viewer configuration onto the plugin presentation contract.
pub const fn plugin_diff_layout(
    config: bcode_config::TuiDiffViewerConfig,
) -> bcode_plugin_sdk::tui::PluginTuiDiffLayout {
    use bcode_plugin_sdk::tui::PluginTuiDiffLayout;
    match config.layout {
        bcode_config::TuiDiffViewerLayout::Auto => PluginTuiDiffLayout::Auto {
            breakpoint: config.side_by_side_breakpoint,
        },
        bcode_config::TuiDiffViewerLayout::Unified => PluginTuiDiffLayout::Unified,
        bcode_config::TuiDiffViewerLayout::SideBySide => PluginTuiDiffLayout::SideBySide,
    }
}

/// Host services for plugin-owned TUI surfaces running inside Bcode's TUI.
#[derive(Debug, Clone)]
struct BcodePluginTuiHost {
    handle: tokio::runtime::Handle,
    redraw: InvalidationSignal,
    active_tasks: Arc<AtomicUsize>,
    launch: FreshSessionSettings,
    client: BcodeClient,
}

#[derive(Debug, Clone, Default)]
pub struct FreshSessionSettings {
    pub keymap: Arc<bcode_plugin_sdk::tui::keymap::KeymapRegistry>,
    pub working_directory: std::path::PathBuf,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub agent: Option<String>,
    pub effort: Option<String>,
    pub summary: Option<String>,
    /// Effective diff layout preference offered to plugin surfaces.
    pub diff_layout: Option<bcode_plugin_sdk::tui::PluginTuiDiffLayout>,
}

impl PluginTuiHost for BcodePluginTuiHost {
    fn retained_product_host(&self) -> Option<Arc<dyn PluginTuiHost>> {
        Some(Arc::new(self.clone()))
    }
    fn keymap_action(&self, scope: &str, stroke: bmux_keyboard::KeyStroke) -> Option<String> {
        self.launch
            .keymap
            .action_for_key(scope, stroke)
            .map(str::to_owned)
    }

    fn keymap_is_overridden(&self, scope: &str, stroke: bmux_keyboard::KeyStroke) -> bool {
        self.launch.keymap.is_overridden_key(scope, stroke)
    }

    fn keymap_keys(&self, scope: &str, action: &str) -> Vec<String> {
        self.launch
            .keymap
            .keys_for_action(scope, action)
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn diff_layout(&self) -> Option<bcode_plugin_sdk::tui::PluginTuiDiffLayout> {
        self.launch.diff_layout
    }

    fn validate_judgement_setup(
        &self,
        selection: bcode_model::judgement::SetupSelection,
    ) -> bcode_plugin_sdk::tui::PluginJudgementValidationFuture {
        let client = self.client.clone();
        Box::pin(async move {
            client
                .validate_judgement_setup(&selection)
                .await
                .map_err(|_| {
                    PluginTuiHostError::Internal("judgement setup validation unavailable".into())
                })
        })
    }

    fn judgement_setup(&self) -> bcode_plugin_sdk::tui::PluginJudgementSetupFuture {
        let client = self.client.clone();
        Box::pin(async move {
            client.judgement_setup().await.map_err(|_| {
                PluginTuiHostError::Internal("judgement setup unavailable; retry discovery".into())
            })
        })
    }

    fn prepare_fresh_session(
        &self,
        existing: Option<SessionId>,
    ) -> bcode_plugin_sdk::tui::PluginCreateSessionFuture {
        let client = self.client.clone();
        let launch = self.launch.clone();
        Box::pin(async move {
            // Creation and configuration are separate: the plugin retains the returned identity
            // before asking to apply selections, so configuration retries cannot create duplicates.
            let Some(session_id) = existing else {
                return client
                    .create_session_in_working_directory(None, launch.working_directory)
                    .await
                    .map(|session| session.id)
                    .map_err(|error| PluginTuiHostError::Internal(error.to_string()));
            };
            super::effects::apply_submit_runtime_selections(
                &client,
                session_id,
                super::effects::SubmitModelSelection {
                    provider_plugin_id: launch.provider,
                    model_id: launch.model,
                    account_reference: None,
                },
                launch.agent,
                launch.effort,
                launch.summary,
            )
            .await
            .map_err(|error| PluginTuiHostError::Internal(error.to_string()))?;
            Ok(session_id)
        })
    }

    fn usage_report(
        &self,
        query: bcode_usage_models::UsageQuery,
    ) -> bcode_plugin_sdk::tui::PluginUsageReportFuture {
        let client = self.client.clone();
        Box::pin(async move {
            client.usage_report(query).await.map_err(|_| {
                PluginTuiHostError::Internal("usage query failed; refresh or recollect".into())
            })
        })
    }
    fn collect_usage(
        &self,
        session_id: SessionId,
        query: bcode_session_models::SessionUsageQuery,
    ) -> bcode_plugin_sdk::tui::PluginUsageCollectFuture {
        let client = self.client.clone();
        Box::pin(async move {
            client.collect_usage(session_id, query).await.map_err(|_| {
                PluginTuiHostError::Internal("usage collection failed; restart collection".into())
            })
        })
    }
    fn spawn(&self, task: PluginTask) {
        let redraw = self.redraw.clone();
        let active_tasks = Arc::clone(&self.active_tasks);
        active_tasks.fetch_add(1, Ordering::AcqRel);
        drop(self.handle.spawn(async move {
            task.await;
            active_tasks.fetch_sub(1, Ordering::AcqRel);
            redraw.request();
        }));
    }

    fn spawn_blocking(&self, task: Box<dyn FnOnce() + Send + 'static>) {
        let redraw = self.redraw.clone();
        let active_tasks = Arc::clone(&self.active_tasks);
        active_tasks.fetch_add(1, Ordering::AcqRel);
        drop(self.handle.spawn_blocking(move || {
            task();
            active_tasks.fetch_sub(1, Ordering::AcqRel);
            redraw.request();
        }));
    }

    fn request_redraw(&self) {
        self.redraw.request();
    }

    fn copy_text(&self, text: String) -> Result<(), PluginTuiHostError> {
        let mut clipboard = arboard::Clipboard::new()
            .map_err(|error| PluginTuiHostError::Internal(error.to_string()))?;
        clipboard
            .set_text(text)
            .map_err(|error| PluginTuiHostError::Internal(error.to_string()))
    }

    fn session_working_document(
        &self,
        request: bcode_session_models::SessionWorkingDocumentRequest,
    ) -> bcode_plugin_sdk::tui::PluginWorkingDocumentFuture {
        let client = self.client.clone();
        Box::pin(async move {
            client
                .session_working_document(request)
                .await
                .map_err(|error| PluginTuiHostError::Internal(error.to_string()))
        })
    }

    fn generate_structured_output(
        &self,
        request: PluginStructuredGenerationRequest,
    ) -> PluginStructuredGenerationFuture {
        self.generate_observable_structured_output(
            request,
            bcode_plugin_sdk::tui::PluginStructuredGenerationControl::default(),
        )
    }

    fn generate_observable_structured_output(
        &self,
        request: PluginStructuredGenerationRequest,
        control: bcode_plugin_sdk::tui::PluginStructuredGenerationControl,
    ) -> PluginStructuredGenerationFuture {
        let client = self.client.clone();
        Box::pin(async move {
            client
                .generate_structured_output(request, control)
                .await
                .map_err(|error| match error {
                    bcode_client::ClientError::StructuredGeneration(failure) => {
                        PluginTuiHostError::Generation(failure)
                    }
                    error => PluginTuiHostError::Internal(error.to_string()),
                })
        })
    }

    fn subscribe_session_view(
        &self,
        request: PluginSessionViewSubscriptionRequest,
    ) -> Result<PluginSessionViewSubscription, PluginTuiHostError> {
        let buffer = request
            .buffer
            .clamp(1, MAX_PLUGIN_SESSION_VIEW_BUFFER)
            .max(DEFAULT_PLUGIN_SESSION_VIEW_BUFFER.min(MAX_PLUGIN_SESSION_VIEW_BUFFER));
        let (sender, receiver) = mpsc::channel(buffer);
        let client = self.client.clone();
        let redraw = self.redraw.clone();
        drop(self.handle.spawn(async move {
            Box::pin(stream_plugin_session_view(client, request, sender, redraw)).await;
        }));
        Ok(PluginSessionViewSubscription { receiver })
    }
}

pub fn root_host(
    redraw: InvalidationSignal,
    client: BcodeClient,
    launch: FreshSessionSettings,
    active_tasks: Arc<AtomicUsize>,
) -> impl PluginTuiHost {
    BcodePluginTuiHost {
        handle: tokio::runtime::Handle::current(),
        redraw,
        active_tasks,
        launch,
        client,
    }
}

/// Delivers a followed session's updates to a plugin surface and requests a redraw for each.
struct PluginSessionViewSink {
    sender: mpsc::Sender<PluginSessionViewUpdate>,
    redraw: InvalidationSignal,
}

impl bcode_session_view::follow::SessionViewSink for PluginSessionViewSink {
    async fn deliver(
        &mut self,
        update: bcode_session_view::follow::SessionViewFollowUpdate,
    ) -> bool {
        use bcode_session_view::follow::SessionViewFollowUpdate;
        let update = match update {
            SessionViewFollowUpdate::Snapshot(snapshot) => {
                PluginSessionViewUpdate::Snapshot(snapshot)
            }
            SessionViewFollowUpdate::Disconnected { message, .. } => {
                PluginSessionViewUpdate::Disconnected { message }
            }
        };
        if self.sender.send(update).await.is_err() {
            return false;
        }
        self.redraw.request();
        true
    }

    fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }
}

async fn stream_plugin_session_view(
    client: BcodeClient,
    request: PluginSessionViewSubscriptionRequest,
    sender: mpsc::Sender<PluginSessionViewUpdate>,
    redraw: InvalidationSignal,
) {
    let follow = bcode_session_view::follow::SessionViewFollow {
        session_id: request.session_id,
        projection: request.projection,
        reasoning_policy: request.reasoning_policy,
        client_name: "bcode-plugin-tui-session-view".to_owned(),
        interaction_kind: Some(super::effects::interaction_kind_resolver(&client)),
    };
    let mut sink = PluginSessionViewSink { sender, redraw };
    Box::pin(bcode_session_view::follow::follow_session_view(
        client, follow, &mut sink,
    ))
    .await;
}

#[cfg(test)]
mod tests {

    #[test]
    fn bmux_invalidation_signal_coalesces_plugin_redraw_requests() {
        let redraw = bmux_tui_runtime::InvalidationSignal::new();
        redraw.request();
        redraw.request();

        assert!(redraw.take());
        assert!(!redraw.take());
        assert_eq!(redraw.requests(), 2);
        assert_eq!(redraw.coalesced(), 1);
    }
}
