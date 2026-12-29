//! Ephemeral host-admitted plugin configuration, never durable recovery authority.
use std::{collections::BTreeMap, sync::Arc};

use bcode_config::recovery::ConfigRecoveryError;
use bcode_plugin::PluginServiceConfigView;
use bcode_session_models::{ClientId, SessionId};
use sha2::Digest as _;

use super::{HarnessOwner, ManagedHarnessError};
use crate::harness_dispatch::ManagedCaller;

const MAX_VIEWS: usize = 128;
const MAX_BINDINGS: usize = 1024;

/// Daemon-local immutable configuration bindings; never serialized as recovery authority.
#[derive(Default)]
pub struct ConfigurationViews {
    inner: tokio::sync::Mutex<Views>,
    baseline: std::sync::OnceLock<PluginServiceConfigView>,
    parents: std::sync::Mutex<BTreeMap<SessionId, ParentBinding>>,
    parent_capacity: std::sync::OnceLock<Arc<tokio::sync::Semaphore>>,
}

impl std::fmt::Debug for ConfigurationViews {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Retained views may contain non-public configuration. Do not traverse them.
        formatter
            .debug_struct("ConfigurationViews")
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Views {
    views: BTreeMap<String, PluginServiceConfigView>,
    bindings: BTreeMap<SessionId, Binding>,
}

struct ParentBinding {
    view: PluginServiceConfigView,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

/// Capacity owned before canonical parent creation and transferred after successful publication.
pub struct ParentReservation<'a> {
    registry: &'a ConfigurationViews,
    view: PluginServiceConfigView,
    permit: tokio::sync::OwnedSemaphorePermit,
}

impl ParentReservation<'_> {
    /// Transfer the reserved slot after creation of a fresh UUID, without an await/capacity race.
    pub(crate) fn commit(self, session: SessionId) {
        let mut parents = self
            .registry
            .parents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Existing bindings are never replaced, even if a caller repeats this handoff.
        parents.entry(session).or_insert(ParentBinding {
            view: self.view,
            _permit: self.permit,
        });
    }
}

struct Binding {
    owner: HarnessOwner,
    open_id: String,
    view: PluginServiceConfigView,
}

impl ConfigurationViews {
    async fn retain(
        &self,
        digest: String,
        view: PluginServiceConfigView,
    ) -> Result<PluginServiceConfigView, ManagedHarnessError> {
        let mut inner = self.inner.lock().await;
        if let Some(existing) = inner.views.get(&digest) {
            if existing.runtime_generation() != view.runtime_generation() {
                tracing::warn!(target: ADMISSION_TARGET, reason = "plugin_runtime_generation_changed",
                    "retained configuration view belongs to another plugin runtime generation");
                return Err(ManagedHarnessError::Conflict);
            }
            return Ok(existing.clone());
        }
        if inner.views.len() >= MAX_VIEWS {
            // A view only this cache still holds cannot be compared against any binding,
            // reservation, or in-flight caller, so releasing it changes no identity.
            inner.views.retain(|_, view| !view.is_sole_handle());
        }
        if inner.views.len() >= MAX_VIEWS {
            tracing::warn!(target: ADMISSION_TARGET, reason = "view_capacity_exhausted", limit = MAX_VIEWS,
                "configuration view capacity exhausted by views still in use");
            return Err(ManagedHarnessError::Unavailable);
        }
        inner.views.insert(digest, view.clone());
        Ok(view)
    }

    /// Reserve before inspection or canonical creation. No replacement or eviction is permitted.
    pub(super) async fn pin(
        &self,
        owner: &HarnessOwner,
        open_id: &str,
        view: PluginServiceConfigView,
    ) -> Result<(), ManagedHarnessError> {
        let mut inner = self.inner.lock().await;
        if let Some(binding) = inner.bindings.get(&owner.session_id) {
            return if binding.owner == *owner
                && binding.open_id == open_id
                && binding.view.same_config_view(&view)
            {
                Ok(())
            } else {
                Err(ManagedHarnessError::Conflict)
            };
        }
        if inner.bindings.len() >= MAX_BINDINGS {
            return Err(ManagedHarnessError::Unavailable);
        }
        inner.bindings.insert(
            owner.session_id,
            Binding {
                owner: owner.clone(),
                open_id: open_id.into(),
                view,
            },
        );
        Ok(())
    }

    pub(super) async fn existing_open(
        &self,
        owner: &HarnessOwner,
        open_id: &str,
    ) -> Result<Option<PluginServiceConfigView>, ManagedHarnessError> {
        let inner = self.inner.lock().await;
        let Some(binding) = inner.bindings.get(&owner.session_id) else {
            return Ok(None);
        };
        if binding.owner != *owner || binding.open_id != open_id {
            return Err(ManagedHarnessError::Conflict);
        }
        Ok(Some(binding.view.clone()))
    }

    /// Reserve capacity before publishing a new ordinary session. Dropping an unused
    /// reservation returns its permit without publishing or cancelling any session work.
    pub(crate) fn reserve_parent(
        &self,
        view: PluginServiceConfigView,
    ) -> Result<ParentReservation<'_>, ManagedHarnessError> {
        let capacity = self
            .parent_capacity
            .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_BINDINGS)));
        let permit = Arc::clone(capacity)
            .try_acquire_owned()
            .map_err(|_| ManagedHarnessError::Unavailable)?;
        Ok(ParentReservation {
            registry: self,
            view,
            permit,
        })
    }

    /// Caller must already have proved no remaining work can use this ordinary parent.
    /// Never call on detach, timeout, or a native Close acknowledgment.
    pub(crate) fn retire_parent(&self, session: SessionId) {
        self.parents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&session);
    }

    pub(super) async fn get(
        &self,
        owner: &HarnessOwner,
    ) -> Result<PluginServiceConfigView, ManagedHarnessError> {
        let inner = self.inner.lock().await;
        let binding = inner
            .bindings
            .get(&owner.session_id)
            .ok_or(ManagedHarnessError::Unavailable)?;
        // A view pinned by an earlier generation of the session in this daemon belongs to a
        // released transport: the resumed generation is resolved as after a restart.
        if binding.owner.session_id == owner.session_id
            && binding.owner.daemon_id == owner.daemon_id
            && binding.owner.generation < owner.generation
        {
            return Err(ManagedHarnessError::Unavailable);
        }
        if binding.owner != *owner {
            tracing::debug!(target: "bcode_server::harness",
                generation = binding.owner.generation == owner.generation,
                artifact = binding.owner.artifact_id == owner.artifact_id,
                daemon = binding.owner.daemon_id == owner.daemon_id,
                "managed configuration binding belongs to another owner");
            return Err(ManagedHarnessError::StaleOwner);
        }
        Ok(binding.view.clone())
    }
}

/// Exact already-loaded runtime configuration, including host overlays and lazy resolvers.
/// # Errors
/// Returns stale-owner failure if the retained runtime generation has changed.
pub fn baseline(
    state: &crate::ServerState,
) -> Result<PluginServiceConfigView, ManagedHarnessError> {
    let view = state.harness_configuration_views.baseline.get_or_init(|| {
        let mut configs = state.plugins.configs().clone();
        // PluginHost leaves LoadedPlugin's default configuration intact when an enabled
        // manifest has no explicit map entry. Materialize that exact startup baseline;
        // service views intentionally do not infer missing entries at invocation time.
        for id in state.plugins.registry().manifests().keys() {
            configs.entry(id.clone()).or_default();
        }
        for (id, config) in &mut configs {
            config.durable_state_root = Some(bcode_plugin_config::plugin_state_root(
                &state.state_root.join("plugins"),
                id,
            ));
        }
        state.plugins.service_config_view(configs)
    });
    if view.runtime_generation() != state.plugins.runtime_generation() {
        return Err(ManagedHarnessError::StaleOwner);
    }
    Ok(view.clone())
}

/// Build only from authenticated client data whose confined load-time sources still reproduce it.
/// Omitted legacy configuration means startup configuration; malformed/partial data never does.
/// # Errors
/// Rejects absent callers, invalid or unverified configuration, changed plugin selection,
/// exhausted capacity, and stale runtime identity.
pub async fn for_client(
    state: &Arc<crate::ServerState>,
    client_id: ClientId,
) -> Result<PluginServiceConfigView, ManagedHarnessError> {
    let view = super::registrations::effective(declarative_for_client(state, client_id).await?)
        .await
        .map_err(|error| rejected("native_registration_resolution_failed", error))?;
    let encoded = serde_json::to_vec(&view.configuration_values())
        .map_err(|_| rejected("service_view_unserializable", ManagedHarnessError::Invalid))?;
    let digest = sha2::Sha256::digest(encoded)
        .iter()
        .fold(String::new(), |mut text, byte| {
            use std::fmt::Write as _;
            let _ = write!(text, "{byte:02x}");
            text
        });
    state.harness_configuration_views.retain(digest, view).await
}

fn verify_startup_sources(
    state: &crate::ServerState,
    context: &bcode_ipc::ClientRuntimeContext,
    supplied: &bcode_config::BcodeConfig,
) -> Result<(), ManagedHarnessError> {
    if let Some(authority) = &state.startup_config_authority {
        let sources = context
            .config_launch
            .as_ref()
            .and_then(|launch| launch.recovery_sources.as_ref())
            .ok_or_else(|| {
                rejected(
                    "client_launch_sources_missing",
                    ManagedHarnessError::Invalid,
                )
            })?;
        authority
            .verify_workspace(supplied, sources)
            .map_err(source_mismatch)?;
    }
    Ok(())
}

/// Stable code of a refusal because of a client's settings.
pub const REFUSED_CODE: &str = "managed_configuration_unavailable";

/// Why this daemon cannot serve the settings of a client, for people: what differs, and which
/// command helps. Names no paths and no values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConfigurationRefusal {
    /// What the files give now is not what the client sent.
    #[error(
        "the settings of this program are not those that its configuration files give now. If the \
         files changed while it ran, start it again; the sessions stay, and `bcode session list` \
         shows them"
    )]
    Changed,
    /// A layer or a shared pool file is where, or named or sized as, this daemon does not read
    /// for others.
    #[error(
        "the running Bcode server does not read a configuration file of this command, or a file \
         with shared account pools that it names: it lies outside your Bcode configuration \
         directory, links out of its project, has `..` in its path or is too large. The server \
         reads some such files only if it was started with them. Put the file into that directory \
         and name it directly, or end the server once it has no work with `bcode server \
         stop-if-idle` and repeat the command. A server of its own beside it, with sessions of \
         its own, runs with `--state-root DIRECTORY`"
    )]
    OutsideFile,
    /// A layer or a selected name is missing or invalid.
    #[error(
        "a configuration file of this program is gone or invalid now, or no longer declares what \
         the program was started with. Correct the file, and start the program again"
    )]
    InvalidFile,
    /// The client has settings that are in no file.
    #[error(
        "this command has settings that are in no file, such as those in BCODE_CONFIG_TOML, and \
         the running Bcode server cannot check them. Put them into a file in your Bcode \
         configuration directory and name it in BCODE_CONFIG"
    )]
    Inline,
    /// This daemon has no sources of its own to compare with, for whatever reason.
    #[error(
        "the running Bcode server serves only the settings that it was started with: it could not \
         trace them to files then, for example because some came from BCODE_CONFIG_TOML or a file \
         could not be read. End it once it has no work with `bcode server stop-if-idle`, and \
         repeat the command"
    )]
    NoServerSources,
    /// The settings select other plugins than this daemon loaded.
    #[error(
        "the settings of this command select other plugins than the running Bcode server has \
         loaded. End it once it has no work with `bcode server stop-if-idle`, and repeat the \
         command"
    )]
    Plugins,
}

impl From<ConfigurationRefusal> for ManagedHarnessError {
    fn from(refusal: ConfigurationRefusal) -> Self {
        Self::ConfigurationRefused(refusal)
    }
}

/// Secret-free diagnostics target for client configuration admission; enabled at warn by
/// default for background daemons.
pub const ADMISSION_TARGET: &str = "bcode_server::config_admission";

/// Record which admission check rejected a client configuration. Reasons are fixed
/// identifiers; configuration contents, paths and values are never logged.
pub(super) fn rejected(reason: &'static str, error: ManagedHarnessError) -> ManagedHarnessError {
    tracing::warn!(target: ADMISSION_TARGET, reason, category = %error,
        "client configuration admission rejected");
    error
}

/// Record why supplied configuration was not reproduced from its verified sources.
/// Recovery errors are secret-free by contract; configuration contents are never logged.
pub(super) fn source_mismatch(error: ConfigRecoveryError) -> ManagedHarnessError {
    tracing::warn!(target: ADMISSION_TARGET, reason = "source_verification_failed", %error,
        "client configuration was not reproduced from daemon-verified sources");
    match error {
        ConfigRecoveryError::Changed | ConfigRecoveryError::UnsupportedVersion => {
            ConfigurationRefusal::Changed
        }
        ConfigRecoveryError::SourceBounds => ConfigurationRefusal::OutsideFile,
        ConfigRecoveryError::InvalidSource => ConfigurationRefusal::InvalidFile,
        ConfigRecoveryError::Unavailable => ConfigurationRefusal::Inline,
    }
    .into()
}

fn same_declarative_config(
    supplied: &bcode_config::BcodeConfig,
    startup: &bcode_config::BcodeConfig,
) -> Result<bool, ManagedHarnessError> {
    let encode = |config| {
        serde_json::to_value(config)
            .map_err(|_| rejected("client_config_unserializable", ManagedHarnessError::Invalid))
    };
    Ok(encode(supplied)? == encode(startup)?)
}

/// Launch provenance records the raw process directory while runtime contexts carry the
/// canonical one; both name the same directory when they canonicalize equally.
fn same_directory(launch: &std::path::Path, working: &std::path::Path) -> bool {
    launch == working
        || launch.canonicalize().is_ok_and(|launch| {
            working
                .canonicalize()
                .is_ok_and(|working| launch == working)
        })
}

/// Verify a configuration that differs from daemon startup against retained sources.
fn verify_changed_config(
    context: &bcode_ipc::ClientRuntimeContext,
    authority: Option<&bcode_config::recovery::ConfigSourceAuthority>,
    config: &bcode_config::BcodeConfig,
) -> Result<(), ManagedHarnessError> {
    let launch = context
        .config_launch
        .as_deref()
        .ok_or_else(|| rejected("client_launch_missing", ManagedHarnessError::Invalid))?;
    let sources = launch.recovery_sources.as_ref().ok_or_else(|| {
        rejected(
            "client_launch_sources_missing",
            ManagedHarnessError::Invalid,
        )
    })?;
    // Typed context/profile selections are verifiable sources; only untyped inline or
    // dynamic layers lack a durable source.
    if sources.inline_overrides {
        return Err(rejected(
            "client_inline_overrides_unverifiable",
            ConfigurationRefusal::Inline.into(),
        ));
    }
    let cwd = context.working_directory.as_deref().ok_or_else(|| {
        rejected(
            "client_working_directory_missing",
            ManagedHarnessError::Invalid,
        )
    })?;
    if !same_directory(&sources.cwd, cwd) {
        return Err(rejected(
            "client_launch_directory_mismatch",
            ManagedHarnessError::Invalid,
        ));
    }
    // Source authority was captured from the daemon's actual startup loader, before setup
    // edits. Client cwd is correlation, not read authority.
    authority
        .ok_or_else(|| {
            rejected(
                "daemon_source_authority_unavailable",
                ConfigurationRefusal::NoServerSources.into(),
            )
        })?
        .verify_workspace(config, sources)
        .map_err(source_mismatch)
}

/// Verify declarative launch inputs without incorporating mutable registration state.
pub async fn declarative_for_client(
    state: &Arc<crate::ServerState>,
    client_id: ClientId,
) -> Result<PluginServiceConfigView, ManagedHarnessError> {
    let context = state
        .client_configuration_context(client_id)
        .await
        .ok_or_else(|| rejected("client_not_connected", ManagedHarnessError::StaleOwner))?;
    // A client that omits its runtime context supplies no configuration: like a context
    // without supplied configuration, that means the daemon's startup configuration.
    let Some(context) = context else {
        return baseline(state);
    };
    let startup = state.startup_config.clone();
    let durable_root = state.state_root.join("plugins");
    tracing::trace!(target: "bcode_server::harness",
        supplied_config = context.effective_config_toml.is_some(),
        launch = context.config_launch.is_some(), "managed client configuration view");
    match context.effective_config_toml.as_deref() {
        None if context.config_launch.is_none() => return baseline(state),
        Some(encoded) => {
            let supplied = bcode_config::decode_effective_config(encoded)
                .map_err(|_| rejected("client_config_undecodable", ManagedHarnessError::Invalid))?;
            if same_declarative_config(&supplied, &startup)? {
                verify_startup_sources(state, &context, &supplied)?;
                return baseline(state);
            }
        }
        None => {
            return Err(rejected(
                "client_config_missing_with_launch",
                ManagedHarnessError::Invalid,
            ));
        }
    }
    let selection = state.startup_plugin_selection.clone();
    let defaults = state.default_plugin_ids.clone();
    let manifests = state.plugins.registry().manifests().clone();
    let authority = state.startup_config_authority.clone();
    let config = tokio::task::spawn_blocking(move || {
        let config = match context.effective_config_toml.as_deref() {
            None if context.config_launch.is_none() => startup,
            Some(encoded) => {
                let config = bcode_config::decode_effective_config(encoded).map_err(|_| {
                    rejected("client_config_undecodable", ManagedHarnessError::Invalid)
                })?;
                // Exact daemon-start configuration needs no client-directed file reads.
                // Compare the complete declarative value, not an execution-only digest.
                if !same_declarative_config(&config, &startup)? {
                    verify_changed_config(&context, authority.as_ref(), &config)?;
                }
                config
            }
            None => {
                return Err(rejected(
                    "client_config_missing_with_launch",
                    ManagedHarnessError::Invalid,
                ));
            }
        };
        let requested = bcode_config::plugin_selection_with_default_plugin_ids(&config, &defaults);
        if requested.mode != selection.mode
            || requested.enabled != selection.enabled
            || requested.disabled != selection.disabled
        {
            return Err(rejected(
                "client_plugin_selection_differs",
                ConfigurationRefusal::Plugins.into(),
            ));
        }
        let digest = bcode_config::recovery::execution_fingerprint(&config).map_err(|_| {
            rejected(
                "client_config_unfingerprintable",
                ManagedHarnessError::Invalid,
            )
        })?;
        let mut configs = bcode_plugin_config::resolve_plugin_configs_for_manifests(
            &config,
            manifests.values(),
            &crate::managed_plugin_state_base(),
            &BTreeMap::new(),
        );
        for (id, configuration) in &mut configs {
            configuration.durable_state_root =
                Some(bcode_plugin_config::plugin_state_root(&durable_root, id));
        }
        Ok((digest, configs))
    })
    .await
    .map_err(|_| ManagedHarnessError::Unavailable)??;
    state
        .harness_configuration_views
        .retain(config.0, state.plugins.service_config_view(config.1))
        .await
}

/// Reserve the exact owner/open view before creation inspection or canonical publication.
pub(super) async fn pin_creation(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
    owner: &HarnessOwner,
    open_id: &str,
) -> Result<PluginServiceConfigView, ManagedHarnessError> {
    let existing = state
        .harness_configuration_views
        .existing_open(owner, open_id)
        .await?;
    if let Some(view) = existing {
        return Ok(view);
    }
    tracing::debug!(target: "bcode_server::harness", "managed configuration view pinned for creation");
    // A canonical session predating this reservation cannot be adopted by supplying new config.
    match state
        .sessions
        .session_external_harness_state(owner.session_id)
        .await
    {
        Ok(None) | Err(bcode_session::SessionError::NotFound(_)) => {}
        Ok(Some(_)) => return Err(ManagedHarnessError::Unavailable),
        Err(_) => return Err(ManagedHarnessError::Storage),
    }
    let view = for_caller(state, caller).await?;
    state
        .harness_configuration_views
        .pin(owner, open_id, view.clone())
        .await?;
    Ok(view)
}

pub(super) async fn for_owner(
    state: &Arc<crate::ServerState>,
    owner: &HarnessOwner,
) -> Result<PluginServiceConfigView, ManagedHarnessError> {
    let view = match state.harness_configuration_views.get(owner).await {
        Ok(view) => view,
        Err(ManagedHarnessError::Unavailable) => {
            tracing::debug!(target: "bcode_server::harness", "managed configuration binding absent; using daemon baseline");
            // Compatibility is only for an exact canonical owner in this daemon. This
            // does not adopt client configuration, change generation, or authorize resume.
            let store = super::CanonicalHarnessStore::new(state);
            // Canonical admission validates the durable build fingerprint and normalizes
            // the live artifact ID. They are distinct identities, not interchangeable strings.
            let current = store.current_owner(owner.session_id).await?;
            if current != *owner {
                return Err(ManagedHarnessError::StaleOwner);
            }
            drop(current);
            drop(store);
            // Registered native installations are daemon-local state, not client
            // configuration: without them a registered instance would look absent.
            super::registrations::effective(baseline(state)?).await?
        }
        Err(error) => return Err(error),
    };
    if view.runtime_generation() != state.plugins.runtime_generation() {
        return Err(ManagedHarnessError::StaleOwner);
    }
    Ok(view)
}

pub async fn for_session(
    state: &Arc<crate::ServerState>,
    session: SessionId,
) -> Result<PluginServiceConfigView, ManagedHarnessError> {
    let parent_view = state
        .harness_configuration_views
        .parents
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&session)
        .map(|binding| binding.view.clone());
    if let Some(view) = parent_view {
        if view.runtime_generation() != state.plugins.runtime_generation() {
            return Err(ManagedHarnessError::StaleOwner);
        }
        return Ok(view);
    }
    let Some(selected) = state
        .sessions
        .session_external_harness_state(session)
        .await
        .map_err(|_| ManagedHarnessError::Storage)?
    else {
        // An ordinary Bcode session (for example an execution parent) without a retained
        // parent view runs under the daemon's loaded configuration.
        return baseline(state);
    };
    let owner = super::CanonicalHarnessStore::live_owner_from_snapshot(state, session, &selected)?;
    // Session-scoped discovery/status is descriptive, not a live-owner transfer. A
    // retained binding still wins; historical snapshots without one use only the
    // actual daemon baseline. Live delivery independently uses for_owner.
    match state.harness_configuration_views.get(&owner).await {
        Ok(view) if view.runtime_generation() == state.plugins.runtime_generation() => Ok(view),
        Ok(_) => Err(ManagedHarnessError::StaleOwner),
        Err(ManagedHarnessError::Unavailable) => {
            super::registrations::effective(baseline(state)?).await
        }
        Err(error) => Err(error),
    }
}

pub(super) async fn for_caller(
    state: &Arc<crate::ServerState>,
    caller: &ManagedCaller,
) -> Result<PluginServiceConfigView, ManagedHarnessError> {
    match caller {
        ManagedCaller::Client(client) => for_client(state, *client).await,
        ManagedCaller::Invocation { session_id, .. }
        | ManagedCaller::Decision { session_id, .. }
        | ManagedCaller::HostDecision { session_id } => for_session(state, *session_id).await,
        ManagedCaller::ParentDelegation { parent } => for_session(state, *parent).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn clients_without_runtime_context_use_startup_configuration_until_their_connection_ends()
    {
        let state = Arc::new(crate::tests::test_server_state(
            crate::SessionManager::default(),
        ));
        let connected = ClientId::new();
        state.register_client(connected).await;

        let view = for_client(&state, connected)
            .await
            .expect("startup configuration");
        assert!(view.same_config_view(&baseline(&state).unwrap()));
        drop(view);

        assert_eq!(
            for_client(&state, ClientId::new()).await.err(),
            Some(ManagedHarnessError::StaleOwner)
        );
        // A disconnected client's queued requests still run under its configuration.
        state.unregister_client(connected).await;
        let view = for_client(&state, connected)
            .await
            .expect("departed client configuration");
        assert!(view.same_config_view(&baseline(&state).unwrap()));
        drop(view);
        state.close_client(connected).await.unwrap();
        assert_eq!(
            for_client(&state, connected).await.err(),
            Some(ManagedHarnessError::StaleOwner)
        );
        drop(state);
    }

    #[tokio::test]
    async fn legacy_and_exact_clients_use_loaded_baseline_without_reconstruction() {
        let state = Arc::new(crate::tests::test_server_state(
            crate::SessionManager::default(),
        ));
        let client = ClientId::new();
        state
            .client_runtime_contexts
            .lock()
            .await
            .insert(client, crate::ClientRuntimeContext::default());
        let first = for_client(&state, client).await.unwrap();
        assert!(first.same_config_view(&baseline(&state).unwrap()));
        let encoded = bcode_config::encode_effective_config(&state.startup_config).unwrap();
        state.client_runtime_contexts.lock().await.insert(
            client,
            crate::ClientRuntimeContext {
                effective_config_toml: Some(Box::new(encoded)),
                ..Default::default()
            },
        );
        let same = for_client(&state, client)
            .await
            .unwrap()
            .same_config_view(&first);
        drop(first);
        assert!(same);
        state.client_runtime_contexts.lock().await.insert(
            client,
            crate::ClientRuntimeContext {
                effective_config_toml: Some(Box::new("not valid TOML =".into())),
                ..Default::default()
            },
        );
        assert!(for_client(&state, client).await.is_err());
        drop(state);
    }

    #[tokio::test]
    async fn a_program_older_than_its_files_is_told_to_start_again() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        let environment = bcode_config::ConfigEnvironmentSnapshot::isolated(dir.path());
        let load = |prefix: &str| {
            std::fs::write(
                &file,
                format!("[worktree]\nbranch_prefix = \"{prefix}/\"\n"),
            )
            .unwrap();
            let overrides = bcode_config::ConfigLoadOverrides {
                exclusive_config_path: Some(file.clone()),
                ..Default::default()
            };
            bcode_config::recovery::load_config_with_recovery_context(&environment, &overrides)
                .unwrap()
        };
        let (startup, launch) = load("daemon");
        let state = Arc::new({
            let mut state = crate::tests::test_server_state(crate::SessionManager::default());
            state.startup_plugin_selection = bcode_config::plugin_selection_with_default_plugin_ids(
                &startup,
                &state.default_plugin_ids,
            );
            state.startup_config_authority =
                bcode_config::recovery::ConfigSourceAuthority::capture_read_only(
                    launch.recovery_sources.as_ref().unwrap(),
                )
                .ok();
            state
        });
        let client = ClientId::new();
        let (config, launch) = load("program");
        let context = crate::ClientRuntimeContext {
            effective_config_toml: Some(Box::new(
                bcode_config::encode_effective_config(&config).unwrap(),
            )),
            config_launch: Some(Box::new(launch)),
            working_directory: Some(dir.path().to_owned()),
            ..Default::default()
        };
        (state.client_runtime_contexts.lock().await).insert(client, context);
        assert!(for_client(&state, client).await.is_ok());

        load("newer");
        assert_eq!(
            for_client(&state, client).await.err(),
            Some(ConfigurationRefusal::Changed.into())
        );
        drop(state);
    }

    #[cfg(unix)]
    #[test]
    fn launch_and_canonical_working_directories_correlate_through_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let other = dir.path().join("other");
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(&other).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let canonical = real.canonicalize().unwrap();
        assert!(same_directory(&link, &canonical));
        assert!(same_directory(&canonical, &canonical));
        assert!(!same_directory(&other, &canonical));
        assert!(!same_directory(&dir.path().join("missing"), &canonical));
    }

    #[tokio::test]
    async fn retained_views_release_capacity_only_when_unused() {
        let state = Arc::new(crate::tests::test_server_state(
            crate::SessionManager::default(),
        ));
        let views = &state.harness_configuration_views;
        let view = || state.plugins.service_config_view(BTreeMap::new());
        let mut held = Vec::new();
        for index in 0..MAX_VIEWS {
            held.push(views.retain(format!("held-{index}"), view()).await.unwrap());
        }
        assert_eq!(
            views.retain("extra".into(), view()).await.err(),
            Some(ManagedHarnessError::Unavailable)
        );
        let kept = held.pop().unwrap();
        drop(held);
        let extra = views.retain("extra".into(), view()).await.unwrap();
        // A view still in use keeps its identity rather than being replaced.
        let again = views
            .retain(format!("held-{}", MAX_VIEWS - 1), view())
            .await
            .unwrap();
        assert!(again.same_config_view(&kept));
        drop((extra, again, kept, state));
    }

    #[tokio::test]
    async fn sparse_loaded_baseline_reaches_the_enabled_service() {
        let state =
            crate::tests::test_server_state_with_fake_provider(crate::SessionManager::default());
        let view = baseline(&state).unwrap();
        // Unsupported operation is answered by the plugin. A sparse startup map must
        // not fail before invocation as a missing service-view configuration.
        let response = view
            .invoke_service_with_authority_scoped(
                "bcode.fake-provider",
                bcode_model::contract::INTERFACE_ID_STR,
                "unsupported-baseline-probe",
                Vec::new(),
                bcode_plugin::PluginInvocationScope::Global,
                None,
            )
            .await
            .unwrap();
        drop(view);
        assert!(response.error.is_some());
    }

    #[test]
    fn parent_capacity_is_reserved_reclaimed_and_never_replaces_a_binding() {
        let state = crate::tests::test_server_state(crate::SessionManager::default());
        let registry = ConfigurationViews::default();
        let first = baseline(&state).unwrap();
        let other = state
            .plugins
            .service_config_view(state.plugins.configs().clone());
        let reservations: Vec<_> = (0..MAX_BINDINGS)
            .map(|_| registry.reserve_parent(first.clone()).unwrap())
            .collect();
        assert!(registry.reserve_parent(first.clone()).is_err());
        drop(reservations);
        let session = SessionId::new();
        registry
            .reserve_parent(first.clone())
            .unwrap()
            .commit(session);
        registry
            .reserve_parent(other.clone())
            .unwrap()
            .commit(session);
        drop(other);
        assert!(
            registry.parents.lock().unwrap()[&session]
                .view
                .same_config_view(&first)
        );
        registry.retire_parent(session);
        assert!(registry.parents.lock().unwrap().is_empty());
        assert!(registry.reserve_parent(first.clone()).is_ok());
        drop(first);
        drop(registry);
        drop(state);
    }
}
