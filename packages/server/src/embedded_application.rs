//! In-process application handles for an embedded host's lifecycle-scoped callback.

use crate::ServerState;

/// Host-bound application context for an embedded host callback.
/// The borrow prevents this context from outliving its host; authorization is evaluated per call.
#[derive(Clone)]
pub struct EmbeddedApplication<'a> {
    state: &'a std::sync::Arc<ServerState>,
    client_id: crate::ClientId,
    embedded_consumer_registration: bool,
}

impl<'a> EmbeddedApplication<'a> {
    /// Access caller-bound import and search operations, including explicit maintenance.
    #[must_use]
    pub const fn import_search_application(&self) -> crate::ImportSearchApplicationHandle<'_> {
        crate::ImportSearchApplicationHandle::new(self.state, self.client_id)
    }

    /// Access caller-bound plugin, model, agent, skill and worktree application operations.
    #[must_use]
    pub const fn services_application(&self) -> crate::ServicesApplicationHandle<'_> {
        crate::ServicesApplicationHandle::new(self.state, self.client_id)
    }

    /// Access typed command discovery, invocation and cancellation through existing owners.
    #[must_use]
    pub const fn command_application(&self) -> crate::CommandApplicationHandle<'_> {
        crate::CommandApplicationHandle::new(self.state, self.client_id)
    }

    /// Access caller-bound renderer-neutral pending interaction operations.
    ///
    /// They fail as unauthorized until [`Self::register_interaction_consumer`] registers this
    /// caller.
    #[must_use]
    pub const fn interaction_application(&self) -> crate::InteractionApplicationHandle<'_> {
        crate::InteractionApplicationHandle::new(self.state, self.client_id)
    }

    /// Access the same caller-bound session operations used by transport adapters.
    ///
    /// This does not create another runtime or grant additional caller authority.
    #[must_use]
    pub const fn session_application(&self) -> crate::SessionApplicationHandle<'_> {
        crate::SessionApplicationHandle::new(self.state, self.client_id)
    }

    /// Open bounded renderer-neutral observation using the canonical session projector.
    ///
    /// # Errors
    /// Rejects unavailable selected storage, shutdown, invalid bounds or incompatible history.
    pub async fn observe_session(
        &self,
        request: bcode_session_models::SessionObservationRequest,
    ) -> Result<crate::SessionObservation, bcode_session_models::SessionApplicationFailure> {
        use bcode_session_models::SessionObservationApplication as _;
        self.session_application()
            .observe_session(request)
            .await
            .map_err(|_| bcode_session_models::SessionApplicationFailure {
                code: "session_observation_unavailable".into(),
                message: "Bounded session observation is unavailable".into(),
            })
    }

    #[must_use]
    pub(crate) const fn new(
        state: &'a std::sync::Arc<ServerState>,
        client_id: crate::ClientId,
    ) -> Self {
        Self {
            state,
            client_id,
            embedded_consumer_registration: false,
        }
    }

    /// Explicitly opt this embedded callback caller into semantic interaction consumption.
    /// Existing selection and authentication context is preserved. `versions` replaces any
    /// earlier opt-in, so an empty set withdraws it.
    ///
    /// # Errors
    /// Rejects non-embedded callers, shutdown, and unsupported versions before registration.
    /// Also fails when a new registration cannot resolve the startup provider context or encode
    /// the startup configuration.
    pub async fn register_interaction_consumer(
        &self,
        versions: std::collections::BTreeSet<u32>,
    ) -> Result<(), bcode_plugin_models::interaction_controller::InteractionControllerError> {
        use bcode_plugin_models::interaction_controller::{
            INTERACTION_CONTROLLER_VERSION, InteractionControllerError,
        };
        if !self.embedded_consumer_registration {
            return Err(InteractionControllerError::Unauthorized);
        }
        if versions
            .iter()
            .any(|version| *version != INTERACTION_CONTROLLER_VERSION)
        {
            return Err(InteractionControllerError::Unsupported);
        }
        if self
            .state
            .shutdown_requested
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(InteractionControllerError::Unavailable);
        }
        let mut contexts = self.state.client_runtime_contexts.lock().await;
        if versions.is_empty() && !contexts.contains_key(&self.client_id) {
            return Ok(());
        }
        if let std::collections::btree_map::Entry::Vacant(entry) = contexts.entry(self.client_id) {
            let config = &self.state.startup_config;
            let selection = config.resolved_model_selection();
            let provider_context = bcode_provider_auth::try_resolve_provider_request_context(
                bcode_provider_auth::ProviderRequestContextResolution {
                    config,
                    selection: selection.clone(),
                },
            )
            .map_err(|_| InteractionControllerError::Unavailable)?;
            let effective_config = bcode_config::encode_effective_config(config)
                .map_err(|_| InteractionControllerError::Unavailable)?;
            entry.insert(crate::ClientRuntimeContext {
                effective_config_toml: Some(Box::new(effective_config)),
                selected_provider_plugin_id: selection.provider_plugin_id,
                requested_model_id: selection.selected_model_id,
                selected_model_id: selection.model_id,
                provider_context,
                ..Default::default()
            });
        }
        if let Some(context) = contexts.get_mut(&self.client_id) {
            context.interaction_controller_versions = versions;
        }
        drop(contexts);
        Ok(())
    }

    pub(crate) const fn with_embedded_consumer_registration(mut self) -> Self {
        self.embedded_consumer_registration = true;
        self
    }
}
