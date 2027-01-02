//! Native plugin TUI presentation and surface helpers.

pub mod browser_cards;
pub mod composer;
pub mod dynamic;
mod failures;
#[cfg(test)]
pub(crate) mod fixture;
mod host;
pub mod retained;
pub mod status;
pub mod visuals;

pub use failures::FrontendFailure;

use bcode_plugin::{PluginHost, PluginLoadError, PluginRuntimeHost, StaticBundledPlugin};
use bcode_plugin_sdk::tui::{
    BoxedPluginTuiSurface, PluginTuiArtifactChunk, PluginTuiRegistry, PluginTuiSurfaceOpenRequest,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Borrowed selected registry or retained native compatibility registry.
/// Selected registries keep their owning component in the presentation, never a global lookup.
pub enum PresentationRegistry<'a> {
    /// A registry owned by the actual selected component.
    Selected(&'a PluginTuiRegistry),
    /// A native registry retained by this presentation.
    Native(Arc<PluginTuiRegistry>),
}

impl std::ops::Deref for PresentationRegistry<'_> {
    type Target = PluginTuiRegistry;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Selected(registry) => registry,
            Self::Native(registry) => registry,
        }
    }
}

fn load_failed(
    error: &impl std::fmt::Display,
) -> bcode_plugin_sdk::definition::FrontendLeftOutReason {
    bcode_plugin_sdk::definition::FrontendLeftOutReason::LoadFailed {
        message: error.to_string(),
    }
}

/// What renders the cards of a route.
enum VisualRoute {
    /// A loaded frontend, on its own thread.
    Loaded(Arc<visuals::RemoteVisuals>),
    /// An adapter that is part of this program, where it is called.
    Bundled,
}

/// Most frontends that a presentation keeps resident.
const MAX_RETAINED_FRONTENDS: usize = 512;

static NEXT_PRESENTATION_IDENTITY: AtomicU64 = AtomicU64::new(1);

/// The loaded plugins a presentation reads.
#[derive(Debug, Clone)]
struct PresentationPluginBackend(PluginRuntimeHost);

impl PresentationPluginBackend {
    fn manifests(&self) -> &BTreeMap<String, bcode_plugin::PluginManifest> {
        self.0.registry().manifests()
    }

    fn has_plugin(&self, plugin_id: &str) -> bool {
        self.manifests().contains_key(plugin_id)
    }

    fn declares_surface(&self, plugin_id: &str, surface_kind: &str) -> bool {
        self.0
            .registry()
            .tui_surface(plugin_id, surface_kind)
            .is_some()
    }

    /// Whether the plugin's backend contributes `command_id` to a surface of the TUI.
    fn provides_command(&self, plugin_id: &str, command_id: &str) -> bool {
        use bcode_command::CommandSurface;
        [CommandSurface::Palette, CommandSurface::Slash]
            .iter()
            .flat_map(|surface| self.0.registered_command_contributions(surface))
            .any(|contribution| {
                matches!(
                    &contribution.action,
                    bcode_command::CommandAction::Plugin { plugin_id: owner, command_id: id }
                        if owner == plugin_id && id == command_id
                )
            })
    }
}

/// Bounded route metadata and duration for one generic plugin visual operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginVisualTiming {
    /// Stable operation label.
    pub operation: &'static str,
    /// Routed plugin identifier.
    pub plugin_id: String,
    /// Routed schema identifier.
    pub schema: String,
    /// Duration in microseconds.
    pub duration_micros: u64,
}

/// One bounded adapter diagnostic after generic host routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginVisualDiagnostic {
    /// Routed plugin identifier.
    pub plugin_id: String,
    /// Adapter-owned bounded diagnostic name.
    pub name: String,
    /// Non-negative observation value.
    pub value: u64,
}

/// Process-local presentation state for one TUI instance.
///
/// Registries are retained because visual adapters may accumulate incremental artifact state that
/// later render passes consume.
pub struct PluginTuiPresentation {
    composer_identity: u64,
    frontend_closed: AtomicBool,
    backend: PresentationPluginBackend,
    visual_adapter_config: bcode_config::TuiVisualAdapterConfig,
    frontend_instances: Mutex<Vec<bcode_plugin::LoadedPlugin>>,
    /// The views of loaded frontends, with the plugins that own them.
    retained_frontends: Mutex<dynamic::PluginViews>,
    selected_frontends: BTreeMap<String, bcode_plugin_sdk::definition::SelectedProductFrontend>,
    /// What the dynamically loaded ones of them answer beside their registries.
    remote_frontends: dynamic::RemoteFrontends,
    left_out_frontends: Vec<bcode_plugin_sdk::definition::LeftOutFrontend>,
    /// What the user was told about frontends that failed since, or parts of them.
    frontend_failures: Mutex<Vec<FrontendFailure>>,
    configuration_failures: Mutex<BTreeSet<String>>,
    configuration: Mutex<bcode_plugin_sdk::tui::PluginTuiPresentationConfiguration>,
    registries: Mutex<BTreeMap<String, Arc<PluginTuiRegistry>>>,
    visual_revisions: Mutex<BTreeMap<String, u64>>,
    artifact_delivery_failures: Mutex<BTreeSet<String>>,
    dirty_visuals: Mutex<BTreeSet<String>>,
    visual_generation: AtomicU64,
    full_generation: AtomicU64,
    timings: Mutex<Vec<PluginVisualTiming>>,
}

impl std::fmt::Debug for PluginTuiPresentation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginTuiPresentation")
            .field(
                "selected_frontends",
                &self.selected_frontends.keys().collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl Drop for PluginTuiPresentation {
    fn drop(&mut self) {
        self.shutdown_frontend_commands();
        if let Ok(instances) = self.frontend_instances.get_mut() {
            for instance in instances.iter() {
                if instance.deactivate().is_err() {
                    tracing::warn!("selected frontend cleanup requires retry");
                }
            }
        }
    }
}

/// One renderer-local visual route ready for native row conversion.
///
/// `summary`, `target`, and `sections` carry the adapter's structural presentation (plugin
/// contract v3). Adapters that supply none leave them empty; the renderer then treats `rows`
/// as the unit's single `visual` section.
#[derive(Debug, Clone)]
pub struct RoutedTuiVisual {
    pub route: bcode_plugin::PluginVisualAdapterRoute,
    pub render_mode: bcode_plugin_sdk::tui::PluginTuiVisualRenderMode,
    pub rows: Vec<bmux_tui::prelude::Line>,
    pub header: bcode_plugin_sdk::tui::PluginTuiTranscriptHeader,
    pub anchors: Vec<bcode_plugin_sdk::tui_visual::TuiVisualAnchor>,
    /// Selectable source text, each with the index of its row in `rows`.
    pub selection: Vec<(usize, bcode_plugin_sdk::tui::PluginTuiSelectionRow)>,
    /// Bounded one-line producer summary.
    pub summary: Option<String>,
    /// Bounded producer-supplied operation target.
    pub target: Option<String>,
    /// Ordered, validated named sections.
    pub sections: Vec<RoutedTuiSection>,
    /// Page the adapter embeds after its rows.
    pub page: Option<bcode_session_view_models::pages::PageRef>,
}

/// One named adapter-rendered section converted to native rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutedTuiSection {
    /// Host or namespaced section name.
    pub name: String,
    /// Display label; `None` lets the renderer derive one from the name.
    pub label: Option<String>,
    /// Section body rows.
    pub rows: Vec<bmux_tui::prelude::Line>,
}

impl From<bcode_plugin_sdk::tui::PluginTuiToolSection> for RoutedTuiSection {
    fn from(section: bcode_plugin_sdk::tui::PluginTuiToolSection) -> Self {
        Self {
            name: section.name,
            label: section.label,
            rows: section.rows,
        }
    }
}

/// Bounded adapter view of a resolved unit presentation, for
/// [`bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::with_presentation`].
#[must_use]
pub fn visual_presentation(
    resolved: &bcode_presentation_policy::models::ResolvedPresentation,
) -> bcode_plugin_sdk::tui_visual::TuiVisualPresentation {
    bcode_plugin_sdk::tui_visual::TuiVisualPresentation::from_resolved(resolved)
}

/// Caller-selected executable frontend admission, independent of daemon delivery.
/// Supplying this value replaces bundled frontend registry discovery for that launch.
pub struct SelectedFrontendStartup {
    /// Already admitted application backend catalog used for compatibility checks.
    pub runtime: PluginRuntimeHost,
    /// Explicit compatible frontend artifacts with real lifecycle authority.
    pub deployments: Vec<SelectedFrontendDeployment>,
    /// Renderer-local adapter for selected dynamic components.
    pub portable: Option<Arc<dyn bcode_plugin_sdk::definition::PortableFrontendAdapter>>,
}

/// Explicit executable frontend selection supplied by the application host.
/// Configuration includes the same selected lifecycle authority used by its owning host.
pub struct SelectedFrontendDeployment {
    /// Product declaration used for application-contract negotiation.
    pub manifest: bcode_plugin::PluginManifest,
    /// Exact static definition or native artifact; never inferred from daemon code.
    pub deployment: bcode_plugin::FrontendDeployment,
    /// Caller-resolved configuration and scoped activation authority.
    pub config: bcode_plugin::ResolvedPluginConfig,
}

/// The frontends of the loaded plugins, and those that cannot be deployed.
struct FrontendDeployments {
    deployments: Vec<SelectedFrontendDeployment>,
    left_out: Vec<bcode_plugin_sdk::definition::LeftOutFrontend>,
}

impl PluginTuiPresentation {
    /// Activate explicit static/native frontend deployments on the blocking preparation worker.
    /// Never infers frontend executable selection from a backend logical identity.
    ///
    /// A frontend that does not load or activate is left out, as one whose contracts do not fit;
    /// [`Self::left_out_frontends`] names it. The others are admitted.
    ///
    /// # Errors
    /// Returns missing-runtime, unloaded-owner or duplicate-owner errors.
    ///
    /// # Panics
    /// Panics if called from within an asynchronous execution context instead of a blocking
    /// thread.
    pub fn with_selected_frontend_deployments(
        runtime: PluginRuntimeHost,
        visual_adapter_config: bcode_config::TuiVisualAdapterConfig,
        deployments: Vec<SelectedFrontendDeployment>,
        portable: Option<&dyn bcode_plugin_sdk::definition::PortableFrontendAdapter>,
    ) -> Result<Self, PluginLoadError> {
        Self::deploy(
            runtime,
            visual_adapter_config,
            FrontendDeployments {
                deployments,
                left_out: Vec::new(),
            },
            portable,
        )
    }

    /// [`Self::with_selected_frontend_deployments`], with the frontends already left out.
    fn deploy(
        runtime: PluginRuntimeHost,
        visual_adapter_config: bcode_config::TuiVisualAdapterConfig,
        frontends: FrontendDeployments,
        portable: Option<&dyn bcode_plugin_sdk::definition::PortableFrontendAdapter>,
    ) -> Result<Self, PluginLoadError> {
        let FrontendDeployments {
            deployments,
            mut left_out,
        } = frontends;
        let handle =
            tokio::runtime::Handle::try_current().map_err(|_| PluginLoadError::TuiSurfaceOpen {
                plugin_id: "<frontend>".to_owned(),
                message: "frontend resolution requires the blocking presentation worker".to_owned(),
            })?;
        let built_in = dynamic::DynamicFrontendAdapter::new(handle.clone());
        let mut instances = Vec::<bcode_plugin::LoadedPlugin>::new();
        let mut bundled = BTreeSet::new();
        for SelectedFrontendDeployment {
            manifest,
            deployment,
            mut config,
        } in deployments
        {
            let plugin_id = manifest.id.clone();
            let loaded =
                Self::bind_selected_host(&built_in, &plugin_id, &mut config).and_then(|()| {
                    if runtime.plugin_ids().contains(&plugin_id) {
                        Ok(())
                    } else {
                        Err(PluginLoadError::PluginNotLoaded(plugin_id.clone()))
                    }
                });
            if let Err(error) = loaded {
                for instance in &instances {
                    let _ = instance.deactivate();
                }
                return Err(error);
            }
            let is_bundled = matches!(deployment, bcode_plugin::FrontendDeployment::Static(_));
            if is_bundled {
                bundled.insert(plugin_id.clone());
            }
            match runtime.load_frontend_component(manifest, deployment, config) {
                Ok(instance) => instances.push(instance),
                Err(error) => left_out.push(bcode_plugin_sdk::definition::LeftOutFrontend {
                    plugin_id,
                    reason: load_failed(&error),
                    bundled: is_bundled,
                }),
            }
        }
        let adapter = portable.unwrap_or(&built_in);
        let mut presentation = handle.block_on(Self::admit_selected_frontends(
            runtime,
            visual_adapter_config,
            instances,
            left_out,
            &bundled,
            Some(adapter),
        ))?;
        let views = built_in
            .take_views()
            .map_err(|_| PluginLoadError::TuiSurfaceOpen {
                plugin_id: "<frontend>".to_owned(),
                message: "dynamic frontend views unavailable".to_owned(),
            })?;
        for (plugin_id, view) in views {
            // One left out after its views were built does not display.
            if !presentation.selected_frontends.contains_key(&plugin_id) {
                view.close();
                continue;
            }
            presentation
                .retain_frontend(&plugin_id, view)
                .map_err(|_| PluginLoadError::TuiSurfaceOpen {
                    plugin_id: "<frontend>".to_owned(),
                    message: "dynamic frontend retention failed".to_owned(),
                })?;
        }
        presentation.remote_frontends = built_in.remote_frontends();
        Ok(presentation)
    }

    fn bind_selected_host(
        adapter: &dynamic::DynamicFrontendAdapter,
        plugin_id: &str,
        config: &mut bcode_plugin::ResolvedPluginConfig,
    ) -> Result<(), PluginLoadError> {
        let binding = Arc::new(Mutex::new(
            None::<bmux_plugin_sdk::definition::PluginHostServices>,
        ));
        adapter
            .bind_host(plugin_id, binding.clone())
            .map_err(|message| PluginLoadError::TuiSurfaceOpen {
                plugin_id: plugin_id.to_owned(),
                message,
            })?;
        let activation =
            config
                .shared_activation
                .as_mut()
                .ok_or_else(|| PluginLoadError::TuiSurfaceOpen {
                    plugin_id: plugin_id.to_owned(),
                    message: "selected frontend requires actual activation host".to_owned(),
                })?;
        let original_sync = activation.services.clone();
        let async_fallback = original_sync.clone();
        let synchronous = binding.clone();
        let services = bmux_plugin_sdk::definition::PluginHostServices::new(move |request| {
            if request.interface != bcode_plugin_sdk::tui::host::contract::INTERFACE_ID_STR {
                return original_sync.invoke(request);
            }
            let services = synchronous
                .lock()
                .ok()
                .and_then(|slot| slot.clone())
                .ok_or_else(|| bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: "frontend product host not bound".to_owned(),
                })?;
            services.invoke(request)
        })
        .with_async(move |request| {
            let services =
                if request.interface == bcode_plugin_sdk::tui::host::contract::INTERFACE_ID_STR {
                    binding.lock().ok().and_then(|slot| slot.clone())
                } else {
                    Some(async_fallback.clone())
                };
            Box::pin(async move {
                let services =
                    services.ok_or_else(|| bmux_plugin_sdk::PluginError::ServiceProtocol {
                        details: "frontend product host not bound".to_owned(),
                    })?;
                services.call_service_async(request).await
            })
        });
        activation.services = services;
        Ok(())
    }

    /// Resolve explicitly deployed frontend instances against their actual selected artifacts.
    /// Both static and native deployments use the same selected extension port. Dynamic sources
    /// require an installed rich adapter.
    ///
    /// A frontend whose contracts do not fit this host, such as one built for another version of
    /// the terminal surface contract, is deactivated and left out, never run. So is one that
    /// has no registry for this host or rejects its configuration. None is replaced by a bundled
    /// one; [`Self::left_out_frontends`] names them. The others are admitted.
    ///
    /// # Errors
    /// Rejects duplicate/unloaded owners and backend-role instances. Instances remain retained
    /// through presentation teardown.
    pub async fn with_selected_frontends(
        runtime: PluginRuntimeHost,
        visual_adapter_config: bcode_config::TuiVisualAdapterConfig,
        instances: Vec<bcode_plugin::LoadedPlugin>,
        portable: Option<&dyn bcode_plugin_sdk::definition::PortableFrontendAdapter>,
    ) -> Result<Self, PluginLoadError> {
        Self::admit_selected_frontends(
            runtime,
            visual_adapter_config,
            instances,
            Vec::new(),
            &BTreeSet::new(),
            portable,
        )
        .await
    }

    /// [`Self::with_selected_frontends`], with the frontends already left out in `left_out` and
    /// the plugins whose frontend is built into this program in `bundled`.
    async fn admit_selected_frontends(
        runtime: PluginRuntimeHost,
        visual_adapter_config: bcode_config::TuiVisualAdapterConfig,
        instances: Vec<bcode_plugin::LoadedPlugin>,
        left_out: Vec<bcode_plugin_sdk::definition::LeftOutFrontend>,
        bundled: &BTreeSet<String>,
        portable: Option<&dyn bcode_plugin_sdk::definition::PortableFrontendAdapter>,
    ) -> Result<Self, PluginLoadError> {
        let mut presentation =
            Self::from_backend(PresentationPluginBackend(runtime), visual_adapter_config);
        presentation.left_out_frontends = left_out;
        presentation.frontend_instances = Mutex::new(instances);
        {
            let instances = presentation.frontend_instances.get_mut().map_err(|_| {
                PluginLoadError::TuiSurfaceOpen {
                    plugin_id: "<frontend>".to_owned(),
                    message: "frontend instances unavailable".to_owned(),
                }
            })?;
            let mut retired = BTreeSet::new();
            for instance in instances.iter() {
                let id = instance.manifest().id.clone();
                if !presentation.backend.has_plugin(&id)
                    || presentation.selected_frontends.contains_key(&id)
                    || presentation
                        .left_out_frontends
                        .iter()
                        .any(|left_out| left_out.plugin_id == id)
                {
                    return Err(PluginLoadError::TuiSurfaceOpen {
                        plugin_id: id,
                        message: "frontend owner unavailable or duplicated".to_owned(),
                    });
                }
                let owner = instance.frontend_extensions()?;
                match Self::admit_frontend(&owner, portable).await {
                    Ok(Some(frontend)) => {
                        presentation.selected_frontends.insert(id, frontend);
                    }
                    Ok(None) => {
                        if instance.deactivate().is_ok() {
                            retired.insert(id);
                        }
                    }
                    Err(reason) => {
                        presentation.left_out_frontends.push(
                            bcode_plugin_sdk::definition::LeftOutFrontend {
                                bundled: bundled.contains(&id),
                                plugin_id: id.clone(),
                                reason,
                            },
                        );
                        // Failed cleanup keeps the instance, so that teardown retries it.
                        if instance.deactivate().is_ok() {
                            retired.insert(id);
                        }
                    }
                }
            }
            instances.retain(|instance| !retired.contains(&instance.manifest().id));
        }
        for left_out in &presentation.left_out_frontends {
            tracing::warn!("{left_out}");
        }
        Ok(presentation)
    }

    /// The frontend `owner` serves, ready for use, or why this host has none of it. `None` for a
    /// component that is there only for its command lines.
    async fn admit_frontend(
        owner: &bcode_plugin_sdk::definition::ProductExtensions,
        portable: Option<&dyn bcode_plugin_sdk::definition::PortableFrontendAdapter>,
    ) -> Result<
        Option<bcode_plugin_sdk::definition::SelectedProductFrontend>,
        bcode_plugin_sdk::definition::FrontendLeftOutReason,
    > {
        let descriptor = owner
            .descriptor()
            .await
            .map_err(|error| load_failed(&error.message))?;
        if descriptor.only_command_lines() {
            return Ok(None);
        }
        if let Some(left_out) = descriptor.left_out_frontend() {
            return Err(left_out.reason);
        }
        let frontend = owner
            .resolve_frontend(portable)
            .await
            .map_err(|error| load_failed(&error.message))?;
        frontend
            .registry()
            .map_err(|error| load_failed(&error.message))?
            .configure(&bcode_plugin_sdk::tui::PluginTuiPresentationConfiguration::default())
            // The adapter's own words are private to it.
            .map_err(|_| load_failed(&"it rejects this host's configuration"))?;
        Ok(Some(frontend))
    }

    /// Selected frontends left out because they do not load or their contracts do not fit.
    #[must_use]
    pub fn left_out_frontends(&self) -> &[bcode_plugin_sdk::definition::LeftOutFrontend] {
        &self.left_out_frontends
    }

    fn left_out_frontend(
        &self,
        plugin_id: &str,
    ) -> Option<&bcode_plugin_sdk::definition::LeftOutFrontend> {
        self.left_out_frontends
            .iter()
            .find(|left_out| left_out.plugin_id == plugin_id)
    }

    /// The error of using a frontend this presentation does not have.
    fn frontend_unavailable(&self, plugin_id: &str) -> PluginLoadError {
        self.stopped_frontend(plugin_id)
            .map(|stopped| stopped.to_string())
            .or_else(|| Some(self.left_out_frontend(plugin_id)?.to_string()))
            .map_or_else(
                || PluginLoadError::PluginNotLoaded(plugin_id.to_owned()),
                |message| PluginLoadError::TuiSurfaceOpen {
                    plugin_id: plugin_id.to_owned(),
                    message,
                },
            )
    }

    /// The failure of opening a surface of `plugin_id`: why its frontend stopped, if it did.
    fn surface_unavailable(
        &self,
        plugin_id: &str,
        error: &dyn std::fmt::Display,
    ) -> PluginLoadError {
        PluginLoadError::TuiSurfaceOpen {
            plugin_id: plugin_id.to_owned(),
            message: self
                .stopped_frontend(plugin_id)
                .map_or_else(|| error.to_string(), |stopped| stopped.to_string()),
        }
    }

    /// Why the frontend of `plugin_id` ended while the terminal runs, if it did.
    #[must_use]
    pub fn stopped_frontend(&self, plugin_id: &str) -> Option<FrontendFailure> {
        let owner = self.selected_frontends.get(plugin_id)?.owner();
        if owner.ensure_active().is_ok() || self.frontend_closed.load(Ordering::Acquire) {
            return None;
        }
        Some(FrontendFailure {
            plugin_id: plugin_id.to_owned(),
            reason: owner.failure().map_or_else(
                || "it is not active any more".to_owned(),
                |reason| failures::one_line(&reason),
            ),
            stopped: true,
        })
    }

    /// The first failure of the frontend of `plugin_id` that [`Self::take_frontend_failures`]
    /// returned.
    #[must_use]
    pub fn frontend_failure(&self, plugin_id: &str) -> Option<FrontendFailure> {
        let told = self.frontend_failures.lock().ok()?;
        told.iter()
            .find(|failure| failure.plugin_id == plugin_id)
            .cloned()
    }

    /// The frontends that stopped, and parts of frontends that failed, since the last call. What
    /// a stopped one showed is closed.
    pub fn take_frontend_failures(&self) -> Vec<FrontendFailure> {
        let reported = self.remote_frontends.take_failures();
        if self.frontend_closed.load(Ordering::Acquire) {
            return Vec::new();
        }
        let Ok(mut told) = self.frontend_failures.lock() else {
            return Vec::new();
        };
        let stopped = self
            .selected_frontends
            .keys()
            .filter_map(|plugin_id| self.stopped_frontend(plugin_id))
            .collect::<Vec<_>>();
        let parts = reported
            .into_iter()
            .map(|(plugin_id, reason)| FrontendFailure {
                plugin_id,
                reason,
                stopped: false,
            });
        let mut failures = Vec::new();
        for failure in stopped.into_iter().chain(parts) {
            let known = told.iter().any(|known| {
                known.plugin_id == failure.plugin_id
                    && (known.stopped || !failure.stopped && known.reason == failure.reason)
            });
            if known {
                continue;
            }
            tracing::warn!("{failure}");
            if failure.stopped {
                self.remote_frontends
                    .stop(&failure.plugin_id, &failure.reason);
                // Another adapter shows what its cards showed.
                self.full_generation.fetch_add(1, Ordering::Relaxed);
            }
            told.push(failure.clone());
            failures.push(failure);
        }
        drop(told);
        failures
    }

    /// Retain an admitted rich frontend alongside the presentation and its display lifecycle.
    /// Callers must bind this to an actual selected frontend, never a daemon-supplied executable.
    ///
    /// # Errors
    /// Rejects a closed presentation, resource limit or unavailable registry state.
    pub fn retain_frontend(
        &self,
        plugin_id: &str,
        frontend: Arc<retained::RetainedFrontend>,
    ) -> Result<(), String> {
        let mut frontends = self
            .retained_frontends
            .lock()
            .map_err(|_| "retained frontends unavailable".to_owned())?;
        if self.frontend_closed.load(Ordering::Acquire) || frontends.len() >= MAX_RETAINED_FRONTENDS
        {
            return Err("retained frontend admission closed or full".to_owned());
        }
        if !frontends
            .iter()
            .any(|(_, existing)| Arc::ptr_eq(existing, &frontend))
        {
            frontends.push((plugin_id.to_owned(), frontend));
        }
        drop(frontends);
        Ok(())
    }

    /// Resolve logical selection source text from the successfully displayed rich frontend.
    #[must_use]
    pub fn retained_selection_text(
        &self,
        content: &bmux_tui::selection::SelectionContentId,
    ) -> Option<String> {
        if self.frontend_closed.load(Ordering::Acquire) {
            return None;
        }
        let frontends = self.retained_frontends.lock().ok()?;
        frontends
            .iter()
            .find_map(|(_, frontend)| frontend.selection_text(content))
    }

    /// Rich resources require replay of complete frame metadata, not a cells-only temporal pass.
    pub(crate) fn has_retained_frontends(&self) -> bool {
        self.retained_frontends
            .lock()
            .is_ok_and(|frontends| !frontends.is_empty())
    }

    /// Begin a root terminal output attempt, discarding receipts from an abandoned attempt.
    pub(crate) fn begin_retained_display(&self) {
        if let Ok(frontends) = self.retained_frontends.lock() {
            for (_, frontend) in frontends.iter() {
                frontend.begin_display();
            }
        }
    }

    /// Configure the authoritative BMUX prepared frame before output or focus reconciliation.
    ///
    /// A frontend that stopped, or whose declarations do not fit the frame, adds nothing and gets
    /// no input for it. It is reported instead ([`Self::take_frontend_failures`]).
    ///
    /// # Errors
    /// Fails if a frame without the declarations of any frontend is invalid.
    pub(crate) fn configure_retained_prepared(
        &self,
        prepared: &mut bmux_tui::presentation::PreparedPresentation,
    ) -> std::io::Result<()> {
        let frontends = self
            .retained_frontends
            .lock()
            .map_err(|_| std::io::Error::other("retained frontends unavailable"))?;
        if frontends.is_empty() {
            return Ok(());
        }
        let mut text = prepared.selection_text().clone();
        let mut scopes = prepared.modal_scopes().cloned().collect::<Vec<_>>();
        for (plugin_id, frontend) in frontends.iter() {
            let (mut merged_text, mut merged_scopes) = (text.clone(), scopes.clone());
            let merged = frontend.merge_prepared(&mut merged_text, &mut merged_scopes);
            match merged {
                Ok(()) => (text, scopes) = (merged_text, merged_scopes),
                Err(error) => {
                    frontend.display_failed();
                    self.remote_frontends.report(plugin_id, &error);
                }
            }
        }
        drop(frontends);
        // A frame has the text of all its selection sources or of none. The transcript keeps the
        // text of its own, so a frame that shows one has none. Copying does not need it: the
        // transcript copies its text and `retained_selection_text` that of a frontend.
        let mut sources = prepared.selection().fragments().iter();
        if sources.all(|fragment| text.contains_key(&fragment.content_id)) {
            prepared
                .set_selection_text(text)
                .map_err(|_| std::io::Error::other("invalid composed selection sources"))?;
        }
        if !prepared.set_modal_scopes(&scopes) {
            return Err(std::io::Error::other("invalid composed modal scopes"));
        }
        Ok(())
    }

    /// Successful output alone authorizes the exact replayed input/selection revisions.
    pub(crate) fn commit_retained_display(
        &self,
        hits: &bmux_tui::hit::HitMap,
        selection: &bmux_tui::selection::SelectionScene,
    ) {
        if let Ok(frontends) = self.retained_frontends.lock() {
            for (_, frontend) in frontends.iter() {
                if frontend.display_succeeded(hits, selection).is_err() {
                    frontend.display_failed();
                }
            }
        }
    }

    /// Failed output suspends every rich frontend until a fresh successful display.
    pub(crate) fn fail_retained_display(&self) {
        if let Ok(frontends) = self.retained_frontends.lock() {
            for (_, frontend) in frontends.iter() {
                frontend.display_failed();
            }
        }
    }

    /// Create production presentation state around an isolated plugin runtime.
    /// It has no frontend registries; [`Self::with_selected_frontends`] admits selected ones.
    #[must_use]
    pub fn with_runtime_config(
        runtime: PluginRuntimeHost,
        visual_adapter_config: bcode_config::TuiVisualAdapterConfig,
    ) -> Self {
        Self::from_backend(PresentationPluginBackend(runtime), visual_adapter_config)
    }

    /// Admit frontend-local adapters selected and negotiated by the application plugin host.
    ///
    /// Both native static adapters and dynamic retained adapters enter through this path. The
    /// caller must supply fresh, instance-scoped registries, not registries shared with another
    /// frontend. No executable code or Rust rendering object is obtained from the daemon here.
    ///
    /// # Errors
    /// Returns an error if an adapter has no loaded backend or rejects presentation configuration.
    /// Application-contract compatibility must be negotiated by the host before admission.
    pub fn with_runtime_config_and_registries(
        runtime: PluginRuntimeHost,
        visual_adapter_config: bcode_config::TuiVisualAdapterConfig,
        registries: BTreeMap<String, Arc<PluginTuiRegistry>>,
    ) -> Result<Self, PluginLoadError> {
        let mut presentation =
            Self::from_backend(PresentationPluginBackend(runtime), visual_adapter_config);
        let configuration = bcode_plugin_sdk::tui::PluginTuiPresentationConfiguration::default();
        let admission = registries.iter().try_for_each(|(plugin_id, registry)| {
            if !presentation.backend.has_plugin(plugin_id) {
                return Err(PluginLoadError::PluginNotLoaded(plugin_id.clone()));
            }
            registry
                .configure(&configuration)
                .map_err(|_| PluginLoadError::TuiSurfaceOpen {
                    plugin_id: plugin_id.clone(),
                    message: "selected frontend rejected presentation configuration".to_owned(),
                })
        });
        if let Err(error) = admission {
            for registry in registries.values() {
                registry.shutdown_frontend_commands();
            }
            return Err(error);
        }
        presentation.registries = Mutex::new(registries);
        Ok(presentation)
    }

    /// Open an independent surface using this frontend's selected, retained adapter.
    ///
    /// # Errors
    /// Rejects unavailable adapters, undeclared surfaces and surface factory failures.
    pub async fn open_surface(
        &self,
        plugin_id: &str,
        surface_kind: &str,
        request: PluginTuiSurfaceOpenRequest,
    ) -> Result<BoxedPluginTuiSurface, PluginLoadError> {
        if !self.backend.has_plugin(plugin_id) {
            return Err(PluginLoadError::PluginNotLoaded(plugin_id.to_owned()));
        }
        if !self.backend.declares_surface(plugin_id, surface_kind) {
            return Err(PluginLoadError::TuiSurfaceOpen {
                plugin_id: plugin_id.to_owned(),
                message: format!("plugin does not declare TUI surface kind '{surface_kind}'"),
            });
        }
        let registry = self
            .registry(plugin_id)
            .ok_or_else(|| self.frontend_unavailable(plugin_id))?;
        registry
            .open(surface_kind, request)
            .await
            .map(super::plugin_page_surface::PageSurfaceView::boxed)
            .map_err(|error| self.surface_unavailable(plugin_id, &error))
    }

    /// Open a surface by its declared kind without consulting bundled plugin discovery.
    ///
    /// # Errors
    /// Rejects missing or ambiguous owners before invoking any factory.
    pub async fn open_surface_kind(
        &self,
        surface_kind: &str,
        request: PluginTuiSurfaceOpenRequest,
    ) -> Result<BoxedPluginTuiSurface, PluginLoadError> {
        let owner = self.sole_surface_owner(surface_kind)?;
        self.open_surface(&owner, surface_kind, request).await
    }

    /// Open a renderer-only surface of the exact producer and interaction kind the durable
    /// `view` names, from its snapshot.
    ///
    /// # Errors
    /// Rejects missing producer adapters or incompatible snapshots; never decodes original
    /// requests.
    pub async fn open_canonical_interaction(
        &self,
        view: &bcode_plugin_sdk::interaction_application::DurableInteractionView,
    ) -> Result<BoxedPluginTuiSurface, PluginLoadError> {
        let route = &view.binding.capability.route;
        let failed = |message| PluginLoadError::TuiSurfaceOpen {
            plugin_id: route.producer_id.clone(),
            message,
        };
        view.validate()
            .map_err(|error| failed(format!("{error:?}")))?;
        let registry = self
            .registry(&route.producer_id)
            .ok_or_else(|| self.frontend_unavailable(&route.producer_id))?;
        registry
            .open_canonical(&route.interaction_kind, view.snapshot.snapshot.clone())
            .await
            .map_err(|error| self.surface_unavailable(&route.producer_id, &error))
    }

    /// The plugin that serves `surface_kind` when `plugin_id` asks for it: `plugin_id` itself
    /// when it declares the kind, otherwise the one selected frontend that does. A command may
    /// so open a surface another plugin owns, such as a run in the workflow UI.
    ///
    /// # Errors
    /// Rejects a kind no selected frontend declares, or that several declare.
    pub fn surface_owner(
        &self,
        plugin_id: &str,
        surface_kind: &str,
    ) -> Result<String, PluginLoadError> {
        if self.backend.declares_surface(plugin_id, surface_kind) {
            return Ok(plugin_id.to_owned());
        }
        self.sole_surface_owner(surface_kind)
    }

    fn sole_surface_owner(&self, surface_kind: &str) -> Result<String, PluginLoadError> {
        let mut owners = self
            .frontend_plugin_ids()
            .into_iter()
            .filter(|plugin_id| self.backend.declares_surface(plugin_id, surface_kind));
        let owner = owners.next().ok_or_else(|| {
            self.left_out_frontends
                .iter()
                .find(|left_out| {
                    self.backend
                        .declares_surface(&left_out.plugin_id, surface_kind)
                })
                .map_or_else(
                    || PluginLoadError::TuiSurfaceOpen {
                        plugin_id: "<unavailable>".to_owned(),
                        message: format!(
                            "no selected frontend declares TUI surface kind '{surface_kind}'"
                        ),
                    },
                    |left_out| self.frontend_unavailable(&left_out.plugin_id),
                )
        })?;
        if owners.next().is_some() {
            return Err(PluginLoadError::TuiSurfaceOpen {
                plugin_id: "<ambiguous>".to_owned(),
                message: format!(
                    "multiple selected frontends declare TUI surface kind '{surface_kind}'"
                ),
            });
        }
        Ok(owner)
    }

    fn frontend_plugin_ids(&self) -> BTreeSet<String> {
        let mut plugins = self
            .selected_frontends
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();
        if let Ok(registries) = self.registries.lock() {
            plugins.extend(registries.keys().cloned());
        }
        plugins
    }

    fn from_backend(
        backend: PresentationPluginBackend,
        visual_adapter_config: bcode_config::TuiVisualAdapterConfig,
    ) -> Self {
        Self {
            composer_identity: NEXT_PRESENTATION_IDENTITY.fetch_add(1, Ordering::Relaxed),
            frontend_closed: AtomicBool::new(false),
            backend,
            visual_adapter_config,
            frontend_instances: Mutex::new(Vec::new()),
            retained_frontends: Mutex::new(Vec::new()),
            selected_frontends: BTreeMap::new(),
            remote_frontends: dynamic::RemoteFrontends::default(),
            left_out_frontends: Vec::new(),
            frontend_failures: Mutex::new(Vec::new()),
            configuration_failures: Mutex::new(BTreeSet::new()),
            configuration: Mutex::new(
                bcode_plugin_sdk::tui::PluginTuiPresentationConfiguration::default(),
            ),
            registries: Mutex::new(BTreeMap::new()),
            visual_revisions: Mutex::new(BTreeMap::new()),
            artifact_delivery_failures: Mutex::new(BTreeSet::new()),
            dirty_visuals: Mutex::new(BTreeSet::new()),
            visual_generation: AtomicU64::new(0),
            full_generation: AtomicU64::new(0),
            timings: Mutex::new(Vec::new()),
        }
    }

    /// Restore an opaque, producer-scoped position in this view's native adapters.
    pub fn retain_content_position(&self, identity: &str, offset: usize) {
        let Some((plugin, identity)) = identity.split_once(':') else {
            return;
        };
        if let Some(cards) = self.remote_frontends.visuals(plugin) {
            cards.retain_position(identity, offset);
        } else if let Some(registry) = self.registry(plugin) {
            registry.retain_visual_content_position(identity, offset);
        }
    }

    /// Clear native restoration requests when resuming bottom-follow.
    pub fn clear_content_positions(&self) {
        self.remote_frontends.clear_visual_positions();
        for selected in self.selected_frontends.values() {
            if let Ok(registry) = selected.registry() {
                registry.clear_visual_content_positions();
            }
        }
        if let Ok(registries) = self.registries.lock() {
            for registry in registries.values() {
                registry.clear_visual_content_positions();
            }
        }
    }

    /// Collect contributor actions from this loaded snapshot. Discovery pages are bounded;
    /// callers perform collection only when replacing the frontend's configuration/runtime.
    ///
    /// # Errors
    /// Rejects conflicting declarations rather than choosing a contributor by discovery order.
    pub fn keymap_actions(
        &self,
    ) -> Result<
        Vec<bcode_plugin_sdk::tui::keymap::KeymapAction>,
        bcode_plugin_sdk::tui::keymap::KeymapError,
    > {
        let mut registry = bcode_plugin_sdk::tui::keymap::KeymapRegistry::default();
        let mut after = None;
        loop {
            let page = self.backend.0.registry().keymap_actions_page(
                after
                    .as_ref()
                    .map(|(owner, scope, id): &(String, String, String)| {
                        (owner.as_str(), scope.as_str(), id.as_str())
                    }),
                100,
            );
            for owned in page.actions {
                registry.register(owned.action)?;
            }
            if page.next.is_none() {
                break;
            }
            after = page.next;
        }
        for plugin in self.frontend_plugin_ids() {
            if self.backend.has_plugin(&plugin)
                && let Some(contributor) = self.registry(&plugin)
            {
                registry.register_all(contributor.keymap_actions().iter().cloned())?;
            }
        }
        Ok(registry.actions().cloned().collect())
    }

    /// What enabled plugins registered to report the shown session's status to the terminal.
    #[must_use]
    pub fn status_reporters(&self) -> Vec<status::StatusReporter> {
        self.frontend_plugin_ids()
            .into_iter()
            .filter(|plugin| self.backend.has_plugin(plugin))
            .filter_map(|plugin| {
                self.remote_frontends.status(&plugin).or_else(|| {
                    self.registry(&plugin)?
                        .status_reporter()
                        .map(status::StatusReporter::Local)
                })
            })
            .collect()
    }

    /// Tells the frame loop that a dynamically loaded frontend answered, if there is one. The
    /// frame loop then asks each part that waits for an answer.
    #[must_use]
    pub fn frontend_ready(&self) -> Option<bmux_tui_runtime::InvalidationSignal> {
        self.has_retained_frontends()
            .then(|| self.remote_frontends.ready().clone())
    }

    /// Counts the cards that dynamically loaded frontends answered for, if there are any
    /// ([`Self::take_visual_answers`]), for transcripts beside the frame loop's.
    #[must_use]
    pub fn visual_answers(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.has_retained_frontends()
            .then(|| self.remote_frontends.visual_answers())
    }

    /// The enabled plugin that declares keymap action `id` in `scope`.
    #[must_use]
    pub fn keymap_action_owner(&self, scope: &str, id: &str) -> Option<String> {
        let declares = |action: &bcode_plugin_sdk::tui::keymap::KeymapAction| {
            action.scope == scope && action.id == id
        };
        self.frontend_plugin_ids()
            .into_iter()
            .find(|plugin| {
                self.backend.has_plugin(plugin)
                    && self.registry(plugin).is_some_and(|contributor| {
                        contributor.keymap_actions().iter().any(declares)
                    })
            })
            .or_else(|| {
                let mut after: Option<(String, String, String)> = None;
                loop {
                    let page = self.backend.0.registry().keymap_actions_page(
                        after.as_ref().map(|(owner, scope, id)| {
                            (owner.as_str(), scope.as_str(), id.as_str())
                        }),
                        100,
                    );
                    if let Some(owned) = page.actions.iter().find(|owned| declares(&owned.action)) {
                        return Some(owned.plugin_id.clone());
                    }
                    after = Some(page.next?);
                }
            })
    }

    /// Whether installed frontends answered for every card, and the host took the answers.
    #[cfg(test)]
    pub fn cards_are_settled(&self) -> bool {
        self.remote_frontends.visuals_are_settled()
    }

    /// What keeps [`Self::cards_are_settled`] from being true.
    #[cfg(test)]
    pub fn unsettled_cards(&self) -> Vec<String> {
        self.remote_frontends.unsettled_visuals()
    }

    /// Whether a loaded frontend shows the content `identity`, and so answers for its input
    /// later ([`Self::offer_content_event`]).
    pub fn answers_content_later(&self, identity: &str) -> bool {
        identity
            .split_once(':')
            .is_some_and(|(plugin, _)| self.remote_frontends.visuals(plugin).is_some())
    }

    /// Ask the loaded frontend that shows `identity` about `event`. [`Self::take_content_answers`]
    /// says under `id` what it made of it. Returns whether there will be an answer. With
    /// `input_only`, the host has a use of its own for the event, unless it is input for the
    /// running invocation.
    #[must_use]
    pub fn offer_content_event(
        &self,
        id: u64,
        identity: &str,
        event: &bmux_tui::event::Event,
        host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
        input_only: bool,
    ) -> bool {
        let Some((plugin, identity)) = identity.split_once(':') else {
            return false;
        };
        self.remote_frontends
            .visuals(plugin)
            .is_some_and(|cards| cards.offer(id, identity, event, host, input_only))
    }

    /// What the loaded frontends made of offered events, each under its id. An error says that
    /// the frontend is gone and took nothing.
    pub fn take_content_answers(&self) -> Vec<visuals::EventAnswer> {
        self.remote_frontends.take_event_answers()
    }

    /// Let only `events` more offered events reach the loaded frontend of `plugin`, or any number.
    #[cfg(test)]
    pub fn gate_content_events(&self, plugin: &str, events: Option<usize>) {
        if let Some(cards) = self.remote_frontends.visuals(plugin) {
            cards.gate_events(events);
        }
    }

    /// Send local input to a targeted visual; never to its running invocation.
    pub fn content_event(&self, identity: &str, event: &bmux_tui::event::Event) -> bool {
        let Some((plugin, identity)) = identity.split_once(':') else {
            return false;
        };
        let changed = self
            .registry(plugin)
            .is_some_and(|registry| registry.visual_content_event(identity, event));
        if changed {
            self.full_generation.fetch_add(1, Ordering::Relaxed);
        }
        changed
    }

    /// Execution input for the invocation a focused visual shows, made of `event`, such as keys
    /// typed into a running command.
    pub fn content_invocation_input(
        &self,
        identity: &str,
        event: &bmux_tui::event::Event,
        host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
    ) -> Option<bcode_tool::ToolInvocationInput> {
        let (plugin, identity) = identity.split_once(':')?;
        let input = self
            .registry(plugin)?
            .visual_content_invocation_input(identity, event, host)?;
        self.full_generation.fetch_add(1, Ordering::Relaxed);
        Some(input)
    }

    /// Route a focused visual through the current effective frontend keymap.
    pub fn content_event_with_host(
        &self,
        identity: &str,
        event: &bmux_tui::event::Event,
        host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
    ) -> bool {
        let Some((plugin, identity)) = identity.split_once(':') else {
            return false;
        };
        let changed = self
            .registry(plugin)
            .is_some_and(|registry| registry.visual_content_event_with_host(identity, event, host));
        if changed {
            self.full_generation.fetch_add(1, Ordering::Relaxed);
        }
        changed
    }

    /// Return presentation metadata for an exact model-callable tool.
    #[must_use]
    pub fn tool_presentation(
        &self,
        tool_name: &str,
    ) -> Option<(&str, &bcode_plugin::PluginToolPresentationDeclaration)> {
        self.backend.0.tool_presentation(tool_name)
    }

    /// Lifetime identity independent of allocation-address reuse.
    #[must_use]
    pub(crate) const fn composer_identity(&self) -> u64 {
        self.composer_identity
    }

    /// Return the full presentation generation for registry/adapter replacement.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.full_generation.load(Ordering::Relaxed)
    }

    /// Return the aggregate generation for isolated visual-state updates.
    #[must_use]
    pub fn visual_generation(&self) -> u64 {
        self.visual_generation.load(Ordering::Relaxed)
    }

    /// Return the generic adapter-state revision for one invocation.
    #[must_use]
    pub fn visual_revision(&self, invocation_id: &str) -> u64 {
        self.visual_revisions
            .lock()
            .ok()
            .and_then(|revisions| revisions.get(invocation_id).copied())
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub fn bump_visual_revision_for_test(&self, invocation_id: &str) {
        if let Ok(mut revisions) = self.visual_revisions.lock() {
            let revision = revisions.entry(invocation_id.to_owned()).or_default();
            *revision = revision.wrapping_add(1);
        }
        self.mark_visual_dirty(invocation_id);
    }

    fn mark_visual_dirty(&self, invocation_id: &str) {
        self.visual_generation.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut dirty) = self.dirty_visuals.lock() {
            dirty.insert(invocation_id.to_owned());
        }
    }

    /// Drain at most `limit` invocation identifiers whose retained adapter state changed.
    ///
    /// Identifiers beyond the limit remain dirty for a later render tick.
    pub fn drain_dirty_visuals_bounded(&self, limit: usize) -> BTreeSet<String> {
        self.dirty_visuals.lock().map_or_else(
            |_| BTreeSet::new(),
            |mut dirty| {
                let mut drained = BTreeSet::new();
                for _ in 0..limit {
                    let Some(invocation_id) = dirty.pop_first() else {
                        break;
                    };
                    drained.insert(invocation_id);
                }
                drained
            },
        )
    }

    /// Drain all invocation identifiers whose retained adapter state changed.
    pub fn drain_dirty_visuals(&self) -> BTreeSet<String> {
        self.dirty_visuals
            .lock()
            .map_or_else(|_| BTreeSet::new(), |mut dirty| std::mem::take(&mut *dirty))
    }

    #[cfg(test)]
    pub fn install_registry_for_test(&self, plugin_id: &str, registry: PluginTuiRegistry) {
        if let Ok(mut registries) = self.registries.lock() {
            registries.insert(plugin_id.to_owned(), Arc::new(registry));
            self.full_generation.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Deliver secret-free host configuration without replacing retained registries or replay state.
    /// Returns `Ok(false)` when the configuration was already in effect.
    ///
    /// # Errors
    /// Rejects invalid envelopes, unavailable local state, or adapter rejection. An adapter error
    /// invalidates layout and disables only rejected plugin registries until a valid retry.
    pub fn configure(
        &self,
        configuration: bcode_plugin_sdk::tui::PluginTuiPresentationConfiguration,
    ) -> Result<bool, String> {
        configuration.validate()?;
        let mut current = self
            .configuration
            .lock()
            .map_err(|_| "presentation configuration unavailable".to_owned())?;
        let mut failures = self
            .configuration_failures
            .lock()
            .map_err(|_| "presentation configuration status unavailable".to_owned())?;
        if *current == configuration && failures.is_empty() {
            return Ok(false);
        }
        let registries = self
            .registries
            .lock()
            .map_err(|_| "presentation registries unavailable".to_owned())?;
        self.full_generation.fetch_add(1, Ordering::Relaxed);
        self.visual_generation.fetch_add(1, Ordering::Relaxed);
        failures.clear();
        for (plugin_id, registry) in &*registries {
            if registry.configure(&configuration).is_err() {
                failures.insert(plugin_id.clone());
            }
        }
        for (plugin_id, selected) in &self.selected_frontends {
            // One that stopped has nothing to configure.
            if let Ok(registry) = selected.registry()
                && registry.configure(&configuration).is_err()
                && selected.owner().ensure_active().is_ok()
            {
                failures.insert(plugin_id.clone());
            }
        }
        drop(registries);
        self.remote_frontends.invalidate_visuals();
        *current = configuration;
        drop(current);
        if failures.is_empty() {
            Ok(true)
        } else {
            Err("visual adapter rejected presentation configuration".to_owned())
        }
    }

    /// Activate the first compatible enabled composer contributor in manifest priority order.
    /// Local adapters perform no IO; missing native adapters leave ordinary input available.
    pub(crate) fn activate_composer(
        &self,
        document: &bcode_plugin_sdk::composer::ComposerDocument,
    ) -> composer::ComposerActivationState {
        use composer::ComposerActivationState;
        for route in self.backend.0.registry().composer_contributions() {
            match self.contributor_activation(&route, document) {
                Some(None) => {}
                Some(Some(activation)) => {
                    return ComposerActivationState::Active(route, activation);
                }
                // A later contributor must not take what this one may.
                None => return ComposerActivationState::Pending,
            }
        }
        ComposerActivationState::None
    }

    /// Re-run only the contributor that requested continuation, if it is still enabled.
    pub(crate) fn reactivate_composer(
        &self,
        route: &bcode_plugin_sdk::composer::PluginOwnedComposerContribution,
        document: &bcode_plugin_sdk::composer::ComposerDocument,
    ) -> composer::ComposerActivationState {
        use composer::ComposerActivationState;
        if !self
            .backend
            .0
            .registry()
            .composer_contributions()
            .contains(route)
        {
            return ComposerActivationState::None;
        }
        match self.contributor_activation(route, document) {
            None => ComposerActivationState::Pending,
            Some(None) => ComposerActivationState::None,
            Some(Some(activation)) => ComposerActivationState::Active(route.clone(), activation),
        }
    }

    /// What the contributor of `route` says about `document`.
    fn contributor_activation(
        &self,
        route: &bcode_plugin_sdk::composer::PluginOwnedComposerContribution,
        document: &bcode_plugin_sdk::composer::ComposerDocument,
    ) -> composer::ContributorAnswer {
        let kind = &route.contribution.activation_kind;
        if let Some(remote) = self.remote_frontends.composer(&route.plugin_id) {
            return remote.activate(kind, document);
        }
        Some(self.registry(&route.plugin_id).and_then(|registry| {
            registry
                .composer_registry()
                .activate(kind, document)
                .ok()
                .flatten()
        }))
    }

    /// Invoke a registered frontend-local command only while its plugin is enabled.
    /// A missing adapter is not permission to fall back to daemon execution.
    /// A command that only a left out frontend can have fails with why it was left out.
    pub fn invoke_frontend_command(
        &self,
        plugin_id: &str,
        command_id: &str,
    ) -> Option<Result<(), String>> {
        if !self.backend.has_plugin(plugin_id) {
            return None;
        }
        if let Some(left_out) = self.left_out_frontend(plugin_id) {
            return (!self.backend.provides_command(plugin_id, command_id))
                .then(|| Err(left_out.to_string()));
        }
        Some(
            self.registry(plugin_id)?
                .frontend_command(command_id)?
                .invoke(),
        )
    }

    /// Consume bounded frontend text from enabled local plugin registries.
    ///
    /// # Errors
    /// Returns registry lock failures or safe adapter completion errors.
    #[cfg(test)]
    pub fn drain_frontend_text(&self) -> Result<Vec<String>, String> {
        let registries = self
            .registries
            .lock()
            .map_err(|_| "frontend registry unavailable".to_owned())?;
        let mut output = Vec::new();
        for (id, registry) in registries.iter() {
            if self.backend.has_plugin(id) {
                output.extend(registry.drain_frontend_text()?);
            }
        }
        drop(registries);
        for selected in self.selected_frontends.values() {
            // What is left of one that stopped, the user is told as its failure.
            let Ok(registry) = selected.registry() else {
                continue;
            };
            output.extend(registry.drain_frontend_text()?);
        }
        Ok(output)
    }

    /// Move bounded literal frontend text with its original completion responsibility.
    ///
    /// # Errors
    /// Returns selected-registry access or completion errors without replaying invocation.
    pub fn drain_frontend_text_completions(
        &self,
    ) -> Result<Vec<bcode_plugin_sdk::tui::PluginFrontendTextCompletion>, String> {
        let registries = self
            .registries
            .lock()
            .map_err(|_| "frontend registry unavailable".to_owned())?;
        let mut output = Vec::new();
        for (id, registry) in registries.iter() {
            if self.backend.has_plugin(id) {
                output.extend(registry.drain_frontend_text_completions()?);
            }
        }
        drop(registries);
        for selected in self.selected_frontends.values() {
            // What is left of one that stopped, the user is told as its failure.
            let Ok(registry) = selected.registry() else {
                continue;
            };
            output.extend(registry.drain_frontend_text_completions()?);
        }
        Ok(output)
    }

    /// Consume the messages of enabled frontends for the user.
    #[must_use]
    pub fn drain_frontend_messages(&self) -> Vec<String> {
        let mut messages = Vec::new();
        if let Ok(registries) = self.registries.lock() {
            for (id, registry) in registries.iter() {
                if self.backend.has_plugin(id) {
                    messages.extend(registry.drain_frontend_messages());
                }
            }
        }
        for selected in self.selected_frontends.values() {
            if let Ok(registry) = selected.registry() {
                messages.extend(registry.drain_frontend_messages());
            }
        }
        messages
    }

    /// Release frontend-local plugin resources before terminal shutdown.
    pub fn shutdown_frontend_commands(&self) {
        if self.frontend_closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.fail_retained_display();
        if let Ok(frontends) = self.retained_frontends.lock() {
            for (_, frontend) in frontends.iter() {
                frontend.close();
            }
        }
        // Never hold the host registry mutex across plugin cleanup callbacks.
        {
            let registries = self
                .registries
                .lock()
                .map(|registries| registries.values().cloned().collect::<Vec<_>>());
            if let Ok(registries) = registries {
                for registry in registries {
                    registry.shutdown_frontend_commands();
                }
            }
        }
        for selected in self.selected_frontends.values() {
            if let Ok(registry) = selected.registry() {
                registry.shutdown_frontend_commands();
            }
        }
    }

    /// Return one retained native TUI registry.
    #[must_use]
    pub fn registry(&self, plugin_id: &str) -> Option<PresentationRegistry<'_>> {
        if self.frontend_closed.load(Ordering::Acquire) {
            return None;
        }
        if self.configuration_failures.lock().ok()?.contains(plugin_id) {
            return None;
        }
        if let Some(selected) = self.selected_frontends.get(plugin_id) {
            return selected.registry().ok().map(PresentationRegistry::Selected);
        }
        self.registries
            .lock()
            .ok()?
            .get(plugin_id)
            .cloned()
            .map(PresentationRegistry::Native)
    }

    /// Export user adapter preferences and the backend's actually selected,
    /// loaded plugin IDs. Extension factories do not establish enablement.
    /// This does not export or invoke native dylib/service implementations.
    #[must_use]
    pub fn portable_visual_policy(
        &self,
    ) -> bcode_tui_components::plugin_visual::portable::PortableVisualPolicy {
        bcode_tui_components::plugin_visual::portable::PortableVisualPolicy {
            enabled_plugins: self.backend.manifests().keys().cloned().collect(),
            preferred: self.visual_adapter_config.preferred.clone(),
            disabled: self.visual_adapter_config.disabled.clone(),
        }
    }

    /// Usable manifest `[presentation]` declarations of the loaded plugins, by
    /// plugin id.
    ///
    /// Each is [`bcode_plugin::PluginManifest::presentation_declaration`]:
    /// bounded, with rules scoped to the plugin and invalid entries dropped
    /// (they never block loading). Empty declarations are skipped.
    #[must_use]
    pub fn presentation_declarations(
        &self,
    ) -> BTreeMap<String, bcode_plugin::PluginPresentationDeclaration> {
        let declared = |manifest: &bcode_plugin::PluginManifest| {
            (!manifest.presentation.is_empty())
                .then(|| (manifest.id.clone(), manifest.presentation_declaration()))
                .filter(|(_, declaration)| !declaration.is_empty())
        };
        self.backend
            .manifests()
            .values()
            .filter_map(declared)
            .collect()
    }

    /// The exchanges that the user can answer here: those the loaded plugins declare for a
    /// terminal, where the plugin's frontend runs.
    #[must_use]
    pub fn interaction_adapters(
        &self,
    ) -> Vec<bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability> {
        self.backend
            .manifests()
            .values()
            .filter(|manifest| !manifest.interaction_adapters.is_empty())
            .filter(|manifest| self.registry(&manifest.id).is_some())
            .flat_map(|manifest| manifest.interaction_adapters("tui"))
            .collect()
    }

    /// The exchanges that the user can answer in a browser, as the loaded plugins declare them.
    /// The plugin's controller in the daemon interprets the input.
    #[must_use]
    pub fn web_interaction_adapters(
        &self,
    ) -> Vec<bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability> {
        self.backend
            .manifests()
            .values()
            .flat_map(|manifest| manifest.interaction_adapters("web"))
            .collect()
    }

    /// The one of [`Self::interaction_adapters`] for an exchange.
    #[must_use]
    pub fn interaction_adapter(
        &self,
        producer_id: &str,
        schema: &str,
        schema_version: u32,
    ) -> Option<bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability> {
        bcode_plugin_sdk::interaction::select_interaction_adapter(
            &self.interaction_adapters(),
            producer_id,
            schema,
            schema_version,
            "tui",
        )
        .cloned()
    }

    /// Return compatible routes in configured order whose plugin's frontend has the adapter.
    #[must_use]
    pub fn visual_routes(
        &self,
        schema: &str,
        schema_version: u32,
        producer_plugin_id: Option<&str>,
    ) -> Vec<bcode_plugin::PluginVisualAdapterRoute> {
        self.visual_adapter_config
            .order_routes(self.backend.0.registry().visual_adapters(
                schema,
                schema_version,
                "tui",
                producer_plugin_id,
            ))
            .into_iter()
            .filter(|route| {
                self.registry(&route.plugin_id).is_some_and(|registry| {
                    registry.supports_visual_adapter(&route.adapter_id, &route.schema)
                }) || self.remote_cards(route).is_some()
            })
            .collect()
    }

    /// Return the first of [`Self::visual_routes`].
    #[must_use]
    pub fn visual_route(
        &self,
        schema: &str,
        schema_version: u32,
        producer_plugin_id: Option<&str>,
    ) -> Option<bcode_plugin::PluginVisualAdapterRoute> {
        self.visual_routes(schema, schema_version, producer_plugin_id)
            .into_iter()
            .next()
    }

    /// What renders `route`, while it does.
    fn renderer(&self, route: &bcode_plugin::PluginVisualAdapterRoute) -> Option<VisualRoute> {
        if let Some(cards) = self.remote_cards(route) {
            return Some(VisualRoute::Loaded(cards));
        }
        self.registry(&route.plugin_id)
            .map(|_| VisualRoute::Bundled)
    }

    /// Forget which invocations the loaded frontends answered for: nobody here retains what they
    /// show. Failures of frontends are logged.
    fn discard_visual_answers(&self) {
        drop(self.remote_frontends.take_answered_visuals());
        drop(self.take_frontend_failures());
    }

    /// The loaded frontend that renders `route`, while it does.
    fn remote_cards(
        &self,
        route: &bcode_plugin::PluginVisualAdapterRoute,
    ) -> Option<Arc<visuals::RemoteVisuals>> {
        self.registry(&route.plugin_id)?;
        self.remote_frontends
            .visuals(&route.plugin_id)
            .filter(|cards| cards.has(&route.adapter_id))
    }

    /// Take up the cards that loaded frontends answered for: mark their invocations changed.
    pub fn take_visual_answers(&self) {
        for invocation_id in self.remote_frontends.take_answered_visuals() {
            if let Ok(mut revisions) = self.visual_revisions.lock() {
                let revision = revisions.entry(invocation_id.clone()).or_default();
                *revision = revision.wrapping_add(1);
            }
            self.mark_visual_dirty(&invocation_id);
        }
    }

    /// What the first adapter that takes the payload shows of it, with the effective shortcuts
    /// that `host` names.
    ///
    /// `card` identifies the transcript item: a loaded frontend renders on a thread of its own,
    /// and what the item showed last stays until then ([`visuals`]). `invocation_id` changes
    /// its [`Self::visual_revision`] once the frontend answered.
    #[must_use]
    #[allow(clippy::too_many_arguments)] // Exact routing identity remains explicit.
    pub fn routed_visual(
        &self,
        card: &str,
        invocation_id: &str,
        schema: &str,
        schema_version: u32,
        producer_plugin_id: Option<&str>,
        payload: &serde_json::Value,
        context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
        host: Option<&dyn bcode_plugin_sdk::tui::PluginTuiHost>,
    ) -> Option<RoutedTuiVisual> {
        for route in self.visual_routes(schema, schema_version, producer_plugin_id) {
            let shown = if let Some(cards) = self.remote_cards(&route) {
                let adapter = (route.adapter_id.as_str(), route.schema.as_str());
                match cards.show(card, invocation_id, adapter, payload, context, host) {
                    visuals::RemoteCard::Shown(visual) => Some(*visual),
                    visuals::RemoteCard::Placeholder => Some(placeholder(&route, context)),
                    visuals::RemoteCard::Declined => None,
                }
            } else {
                self.registry(&route.plugin_id).and_then(|registry| {
                    registry.render_visual(&route.adapter_id, &route.schema, payload, context, host)
                })
            };
            if let Some(visual) = shown {
                return Some(self.with_route(invocation_id, route, visual));
            }
        }
        None
    }

    fn with_route(
        &self,
        invocation_id: &str,
        route: bcode_plugin::PluginVisualAdapterRoute,
        visual: bcode_plugin_sdk::tui::PluginTuiVisual,
    ) -> RoutedTuiVisual {
        let bcode_plugin_sdk::tui::PluginTuiVisualProjection {
            mut rows,
            anchors,
            selection,
        } = visual.projection;
        if self
            .artifact_delivery_failures
            .lock()
            .is_ok_and(|failures| failures.contains(invocation_id))
        {
            rows.push(bmux_tui::prelude::Line::from(
                "Artifact replay failed; showing last valid output. Recording requires inspection.",
            ));
        }
        RoutedTuiVisual {
            route,
            render_mode: visual.mode,
            rows,
            header: visual.header,
            anchors,
            selection,
            summary: visual.tool.summary,
            target: visual.tool.target,
            sections: visual
                .tool
                .sections
                .into_iter()
                .map(RoutedTuiSection::from)
                .collect(),
            page: visual.page,
        }
    }

    /// Return whether the host can route one visual to a TUI adapter.
    #[must_use]
    pub fn accepts_visual(
        &self,
        producer_plugin_id: &str,
        schema: &str,
        schema_version: u32,
    ) -> bool {
        let producer = Some(producer_plugin_id);
        self.visual_route(schema, schema_version, producer)
            .is_some()
    }

    /// Return whether the routed adapter consumes bytes from one artifact reference.
    #[must_use]
    pub fn accepts_artifact_reference(
        &self,
        producer_plugin_id: &str,
        schema: &str,
        schema_version: u32,
        reference_key: &str,
        content_type: Option<&str>,
    ) -> bool {
        let producer = Some(producer_plugin_id);
        let Some(route) = self.visual_route(schema, schema_version, producer) else {
            return false;
        };
        if let Some(cards) = self.remote_cards(&route) {
            return cards.accepts(
                &route.adapter_id,
                &route.schema,
                reference_key,
                content_type,
            );
        }
        self.registry(&route.plugin_id).is_some_and(|registry| {
            registry
                .visual_adapters()
                .get(&route.adapter_id)
                .is_some_and(|artifacts| {
                    artifacts.iter().any(|artifacts| {
                        artifacts.include(&route.schema, reference_key, content_type)
                    })
                })
        })
    }

    /// Drain bounded diagnostics from retained plugin visual registries.
    pub fn drain_diagnostics(&self) -> Vec<PluginVisualDiagnostic> {
        const MAX_DIAGNOSTICS: usize = 64;
        let Ok(registries) = self.registries.lock() else {
            return Vec::new();
        };
        registries
            .iter()
            .flat_map(|(plugin_id, registry)| {
                registry
                    .drain_visual_diagnostics()
                    .into_iter()
                    .filter(|diagnostic| valid_diagnostic_name(&diagnostic.name))
                    .map(|diagnostic| PluginVisualDiagnostic {
                        plugin_id: plugin_id.clone(),
                        name: diagnostic.name,
                        value: diagnostic.value,
                    })
            })
            .take(MAX_DIAGNOSTICS)
            .collect()
    }

    /// Drain bounded generic visual-operation timings.
    pub fn drain_timings(&self) -> Vec<PluginVisualTiming> {
        self.timings
            .lock()
            .map_or_else(|_| Vec::new(), |mut timings| std::mem::take(&mut *timings))
    }

    /// Record one bounded routed visual-operation timing.
    pub fn record_visual_timing(
        &self,
        operation: &'static str,
        plugin_id: &str,
        schema: &str,
        started: Instant,
    ) {
        self.record_timing(PluginVisualTiming {
            operation,
            plugin_id: plugin_id.to_owned(),
            schema: schema.to_owned(),
            duration_micros: u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
        });
    }

    fn record_timing(&self, timing: PluginVisualTiming) {
        if let Ok(mut timings) = self.timings.lock() {
            const MAX_PENDING_TIMINGS: usize = 256;
            if timings.len() < MAX_PENDING_TIMINGS {
                timings.push(timing);
            }
        }
    }

    /// Prepare execution input outside rendering for a routed native visual.
    pub fn viewport_input(
        &self,
        invocation_id: &str,
        producer: &str,
        schema: &str,
        schema_version: u32,
        viewport: bmux_tui::geometry::Size,
    ) -> Option<bcode_tool::ToolInvocationInput> {
        let route = self.visual_route(schema, schema_version, Some(producer))?;
        if let Some(cards) = self.remote_cards(&route) {
            return cards.viewport_input(bcode_plugin_sdk::tui::portable::VisualViewport {
                adapter: route.adapter_id,
                invocation_id: invocation_id.to_owned(),
                schema: schema.to_owned(),
                columns: viewport.width,
                rows: viewport.height,
            });
        }
        self.registry(&route.plugin_id)?.visual_viewport_input(
            &route.adapter_id,
            invocation_id,
            schema,
            viewport.width,
            viewport.height,
        )
    }

    /// Whether a loaded frontend answered for a viewport since the last call. Then
    /// [`Self::viewport_input`] may have more to say.
    pub fn take_viewport_answers(&self) -> bool {
        self.remote_frontends.take_viewport_answers()
    }

    /// Surface an artifact lookup failure even when no bytes reached an adapter.
    pub fn mark_artifact_unavailable(&self, invocation_id: &str) {
        let changed = self
            .artifact_delivery_failures
            .lock()
            .is_ok_and(|mut failures| {
                failures.len() < 256 && failures.insert(invocation_id.to_owned())
            });
        if changed {
            if let Ok(mut revisions) = self.visual_revisions.lock() {
                let revision = revisions.entry(invocation_id.to_owned()).or_default();
                *revision = revision.wrapping_add(1);
            }
            self.mark_visual_dirty(invocation_id);
        }
    }

    /// Clear an invocation warning only after its artifact streams have recovered.
    pub(crate) fn clear_artifact_failure(&self, invocation_id: &str) {
        let changed = self
            .artifact_delivery_failures
            .lock()
            .is_ok_and(|mut failures| failures.remove(invocation_id));
        if changed {
            if let Ok(mut revisions) = self.visual_revisions.lock() {
                let revision = revisions.entry(invocation_id.to_owned()).or_default();
                *revision = revision.wrapping_add(1);
            }
            self.mark_visual_dirty(invocation_id);
        }
    }

    /// Deliver opaque artifact bytes to the retained adapter selected by generic routing metadata.
    ///
    /// The adapter declines it also when no route accepts it. That of a loaded frontend answers
    /// later ([`Self::take_artifact_answers`]).
    ///
    /// # Errors
    ///
    /// Returns an error when the owning adapter rejects the chunk.
    pub fn deliver_artifact_chunk(
        &self,
        chunk: &PluginTuiArtifactChunk,
    ) -> Result<ArtifactDelivery, String> {
        let producer = Some(chunk.producer_plugin_id.as_str());
        let Some(route) = self.visual_route(&chunk.schema, chunk.schema_version, producer) else {
            return Ok(ArtifactDelivery::Declined);
        };
        if let Some(cards) = self.remote_cards(&route) {
            return Ok(if cards.deliver(&route.adapter_id, chunk) {
                ArtifactDelivery::Pending
            } else {
                ArtifactDelivery::Declined
            });
        }
        if let Some(registry) = self.registry(&route.plugin_id)
            && registry.supports_visual_adapter(&route.adapter_id, &route.schema)
        {
            let started = Instant::now();
            let delivered = match registry.visual_artifact_chunk(&route.adapter_id, chunk) {
                Ok(delivered) => delivered,
                Err(error) => {
                    if let Ok(mut failures) = self.artifact_delivery_failures.lock()
                        && failures.len() < 256
                    {
                        failures.insert(chunk.tool_call_id.clone());
                    }
                    if let Ok(mut revisions) = self.visual_revisions.lock() {
                        let revision = revisions.entry(chunk.tool_call_id.clone()).or_default();
                        *revision = revision.wrapping_add(1);
                    }
                    self.mark_visual_dirty(&chunk.tool_call_id);
                    return Err(error);
                }
            };
            self.record_timing(PluginVisualTiming {
                operation: "artifact_delivery",
                plugin_id: route.plugin_id.clone(),
                schema: route.schema,
                duration_micros: u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
            });
            if delivered && let Ok(mut revisions) = self.visual_revisions.lock() {
                let revision = revisions.entry(chunk.tool_call_id.clone()).or_default();
                *revision = revision.wrapping_add(1);
            }
            if delivered {
                self.mark_visual_dirty(&chunk.tool_call_id);
            }
            return Ok(if delivered {
                ArtifactDelivery::Taken
            } else {
                ArtifactDelivery::Declined
            });
        }
        Ok(ArtifactDelivery::Declined)
    }

    /// What adapters of loaded frontends did with the bytes that waited for them.
    pub fn take_artifact_answers(&self) -> Vec<visuals::ArtifactAnswer> {
        self.remote_frontends.take_artifact_answers()
    }
}

/// What an adapter did with artifact bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactDelivery {
    /// It took them.
    Taken,
    /// It takes none of this artifact.
    Declined,
    /// It answers later.
    Pending,
}

const fn manifest_render_mode(
    mode: bcode_plugin::PluginVisualAdapterRenderMode,
) -> bcode_plugin_sdk::tui::PluginTuiVisualRenderMode {
    match mode {
        bcode_plugin::PluginVisualAdapterRenderMode::Inline => {
            bcode_plugin_sdk::tui::PluginTuiVisualRenderMode::Inline
        }
        bcode_plugin::PluginVisualAdapterRenderMode::TranscriptBlock => {
            bcode_plugin_sdk::tui::PluginTuiVisualRenderMode::TranscriptBlock
        }
        bcode_plugin::PluginVisualAdapterRenderMode::FullBlock => {
            bcode_plugin_sdk::tui::PluginTuiVisualRenderMode::FullBlock
        }
    }
}

/// What a card shows until a loaded frontend answered for the first time: one row in the place
/// where its content will be, always the same.
fn placeholder(
    route: &bcode_plugin::PluginVisualAdapterRoute,
    context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
) -> bcode_plugin_sdk::tui::PluginTuiVisual {
    let muted = context
        .theme()
        .map_or_else(bmux_tui::style::Style::default, |theme| theme.muted);
    bcode_plugin_sdk::tui::PluginTuiVisual {
        mode: manifest_render_mode(route.render_mode),
        projection: bcode_plugin_sdk::tui::PluginTuiVisualProjection {
            rows: vec![bmux_tui::text::Line::from_spans(vec![
                bmux_tui::text::Span::styled("\u{2026}", muted),
            ])],
            ..Default::default()
        },
        ..Default::default()
    }
}

fn valid_diagnostic_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_')
        })
}

/// Load persistent presentation state for TUI client-side visual adapters.
///
/// Each selected plugin's frontend comes from where its backend comes from, and is deployed as a
/// component of its own beside that backend:
///
/// * A bundled plugin that contributes TUI surfaces, visual adapters or composer contributions, or
///   declares `tui_frontend`, has the frontend of its shared definition.
/// * A dynamic plugin has the frontend component installed with it, if any. Without one, the
///   transcript shows its tools with the host's own presentation.
///
/// Neither is ever replaced by the other: an installed frontend that cannot be used is one of
/// [`PluginTuiPresentation::left_out_frontends`].
///
/// # Errors
///
/// Returns plugin loading errors from discovery, loading, activation, or frontend admission,
/// including when no Tokio runtime is available.
///
/// # Panics
///
/// Panics if called from within an asynchronous execution context instead of a blocking thread.
pub fn load_default_presentation_with_static_bundled(
    selection: &bcode_plugin::PluginSelection,
    visual_adapter_config: bcode_config::TuiVisualAdapterConfig,
    static_plugins: &[StaticBundledPlugin],
) -> Result<PluginTuiPresentation, PluginLoadError> {
    load_presentation_in_roots(
        selection,
        visual_adapter_config,
        static_plugins,
        &bcode_plugin_config::plugin_roots(),
    )
}

/// [`load_default_presentation_with_static_bundled`], with the plugins installed in `roots`.
fn load_presentation_in_roots(
    selection: &bcode_plugin::PluginSelection,
    visual_adapter_config: bcode_config::TuiVisualAdapterConfig,
    static_plugins: &[StaticBundledPlugin],
    roots: &bcode_plugin::PluginRoots,
) -> Result<PluginTuiPresentation, PluginLoadError> {
    let discovered = roots.discover()?;
    let installed = bcode_plugin::frontends_installed_with(&discovered)?;
    let host = bcode_plugin_config::load_plugin_host(
        selection,
        discovered,
        static_plugins,
        BTreeMap::new(),
    )?;
    let frontends = frontend_deployments(&host, static_plugins, installed)?;
    PluginTuiPresentation::deploy(host.into(), visual_adapter_config, frontends, None)
}

/// The frontend of each plugin `host` loaded, by the packaging of the backend that was loaded:
/// from `static_plugins` for a bundled one, from `installed` for a dynamic library.
fn frontend_deployments(
    host: &PluginHost,
    static_plugins: &[StaticBundledPlugin],
    mut installed: BTreeMap<String, Result<bcode_plugin::RegisteredPlugin, PluginLoadError>>,
) -> Result<FrontendDeployments, PluginLoadError> {
    let definitions: BTreeMap<String, StaticBundledPlugin> =
        bcode_plugin::static_bundled_plugin_ids(static_plugins)?
            .into_iter()
            .zip(static_plugins.iter().copied())
            .collect();
    let mut deployments = Vec::new();
    let mut left_out = Vec::new();
    for plugin in host.loaded_plugins() {
        let manifest = plugin.manifest();
        let (manifest, deployment) = if plugin.is_dynamic_library() {
            let Some(frontend) = installed.remove(&manifest.id) else {
                continue;
            };
            let checked = frontend.and_then(|frontend| {
                let library = bcode_plugin::check_registered_plugin_before_load(&frontend)?;
                Ok((frontend.manifest, library))
            });
            match checked {
                Ok((manifest, library)) => {
                    (manifest, bcode_plugin::FrontendDeployment::Native(library))
                }
                Err(error) => {
                    left_out.push(bcode_plugin_sdk::definition::LeftOutFrontend {
                        plugin_id: manifest.id.clone(),
                        reason: load_failed(&error),
                        bundled: false,
                    });
                    continue;
                }
            }
        } else {
            if manifest.tui_surfaces.is_empty()
                && manifest.visual_adapters.is_empty()
                && manifest.composer_contributions.is_empty()
                && !manifest.tui_frontend
            {
                continue;
            }
            let Some(bundled) = definitions.get(&manifest.id) else {
                continue;
            };
            (
                manifest.clone(),
                bcode_plugin::FrontendDeployment::Static(bundled.definition()()),
            )
        };
        deployments.push(SelectedFrontendDeployment {
            manifest,
            deployment,
            config: plugin.config().clone(),
        });
    }
    Ok(FrontendDeployments {
        deployments,
        left_out,
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use bcode_plugin_sdk::definition::PluginDefinition;
    use bcode_plugin_sdk::tui::{PluginTuiAction, PluginTuiHost};
    use bmux_plugin_sdk::author::{Declarations, Plugin};

    fn registry_ptr_eq(
        first: &impl std::ops::Deref<Target = PluginTuiRegistry>,
        second: &impl std::ops::Deref<Target = PluginTuiRegistry>,
    ) -> bool {
        std::ptr::eq(&raw const **first, &raw const **second)
    }
    use bmux_tui::prelude::Line;

    const FIXTURE_MANIFEST: &str = r#"
id = "test.fixture"
name = "Fixture"
version = "0.0.1"

[concurrency]
type = "concurrent"

[runtime]
type = "native"
abi_version = 5
library = "libfixture_test.dylib"
"#;

    const FIXTURE_ID: &str = "test.fixture";

    fn fixture_plugin() -> StaticBundledPlugin {
        StaticBundledPlugin::from_definition(FIXTURE_MANIFEST, fixture_definition)
    }

    /// The fixture, its frontend serving `frontend`'s registries.
    fn fixture_with_frontend(
        frontend: bcode_plugin_sdk::definition::ProductRegistrations,
    ) -> bcode_plugin_sdk::definition::PluginDefinition {
        bcode_plugin_sdk::definition::declared_plugin_definition_with_frontend::<ManifestOnly>(
            FIXTURE_MANIFEST,
            &[],
            &[],
            frontend,
        )
        .expect("fixture definition")
    }

    fn fixture_definition() -> bcode_plugin_sdk::definition::PluginDefinition {
        fixture_with_frontend(bcode_plugin_sdk::definition::ProductRegistrations::default())
    }

    /// A plugin of which only the manifest matters.
    #[derive(Default)]
    struct ManifestOnly;
    impl Plugin for ManifestOnly {
        fn declare(_: &mut Declarations<Self>) {}
    }

    fn composer_fallback_definition() -> bcode_plugin_sdk::definition::PluginDefinition {
        bcode_plugin_sdk::definition::declared_plugin_definition::<ManifestOnly>(
            COMPOSER_FALLBACK_MANIFEST,
            &[],
            &[],
        )
        .expect("fixture definition")
    }

    /// A presentation of one enabled plugin whose frontend is `registry`, and the plugin's ID.
    ///
    /// # Panics
    /// Panics if the fixture plugin cannot be loaded.
    #[must_use]
    pub fn presentation_with_registry(
        registry: PluginTuiRegistry,
    ) -> (PluginTuiPresentation, String) {
        let host = shared_fixture_host();
        let plugin_id = host.loaded_plugins()[0].manifest().id.clone();
        let presentation = PluginTuiPresentation::with_runtime_config_and_registries(
            host.into(),
            bcode_config::TuiVisualAdapterConfig::default(),
            BTreeMap::from([(plugin_id.clone(), Arc::new(registry))]),
        )
        .unwrap();
        (presentation, plugin_id)
    }

    fn shared_fixture_host() -> PluginHost {
        PluginHost::load_discovered_with_static_bundled_and_config(
            &bcode_plugin::PluginSelection::all_enabled(),
            Vec::new(),
            &[fixture_plugin()],
            BTreeMap::from([(
                "test.fixture".to_owned(),
                super::fixture::config("test.fixture"),
            )]),
        )
        .expect("load selected shared fixture")
    }

    const COMPOSER_FALLBACK_MANIFEST: &str = r#"
id = "test.composer-fallback"
name = "Composer fallback fixture"
version = "0.0.1"
[[services]]
class = "service"
name = "Suggestions"
interface_id = "composer/v1"
[[composer_contributions]]
id = "generic"
activation_kind = "test.generic"
service_interface_id = "composer/v1"
priority = 1
[runtime]
type = "native"
abi_version = 5
library = "libcomposer_fixture.dylib"
"#;

    /// A plugin whose frontend only contributes to the composer.
    fn composer_plugin() -> StaticBundledPlugin {
        StaticBundledPlugin::from_definition(COMPOSER_FALLBACK_MANIFEST, || {
            bcode_plugin_sdk::definition::declared_plugin_definition_with_frontend::<ManifestOnly>(
                COMPOSER_FALLBACK_MANIFEST,
                &[],
                &[],
                bcode_plugin_sdk::definition::ProductRegistrations::default()
                    .with_frontend(composer_fallback_registry),
            )
            .expect("composer fixture definition")
        })
    }

    fn composer_fallback_registry() -> PluginTuiRegistry {
        struct Contributor;
        impl bcode_plugin_sdk::composer::PluginComposerContributor for Contributor {
            fn kind(&self) -> &'static str {
                "test.generic"
            }
            fn activate(
                &self,
                document: &bcode_plugin_sdk::composer::ComposerDocument,
            ) -> Option<bcode_plugin_sdk::composer::ComposerActivation> {
                document.allows_activation().then(|| {
                    bcode_plugin_sdk::composer::ComposerActivation {
                        range: bcode_plugin_sdk::composer::ComposerTextRange {
                            start: 0,
                            end: document.text.len(),
                        },
                        query: document.text.clone(),
                    }
                })
            }
        }
        let mut registry = PluginTuiRegistry::default();
        registry
            .register_composer_contributor(Box::new(Contributor))
            .unwrap();
        registry
    }

    #[test]
    fn composer_only_frontends_activate() {
        let document = bcode_plugin_sdk::composer::ComposerDocument {
            document_id: "fixture".into(),
            revision: 0,
            text: "generic".into(),
            cursor: 7,
            selection: None,
        };
        let presentation = super::fixture::presentation(&[composer_plugin()]);
        let composer::ComposerActivationState::Active(route, activation) =
            presentation.activate_composer(&document)
        else {
            panic!("retained contributor activation");
        };
        drop(presentation);
        assert_eq!(route.plugin_id, "test.composer-fallback");
        assert_eq!(activation.query, "generic");
        // The declaration alone activates nothing.
        let without_frontend =
            super::fixture::presentation(&[StaticBundledPlugin::from_definition(
                COMPOSER_FALLBACK_MANIFEST,
                composer_fallback_definition,
            )]);
        assert_eq!(
            without_frontend.activate_composer(&document),
            composer::ComposerActivationState::None
        );
        drop(without_frontend);
    }

    #[test]
    fn portable_policy_names_the_loaded_plugins() {
        let preferences = bcode_config::TuiVisualAdapterConfig {
            preferred: vec!["test.composer-fallback/card".into()],
            disabled: BTreeSet::from(["test.composer-fallback/other".into()]),
        };
        let presentation =
            super::fixture::presentation_with_config(&[composer_plugin()], preferences.clone());
        let policy = presentation.portable_visual_policy();
        assert_eq!(
            policy.enabled_plugins,
            BTreeSet::from(["test.composer-fallback".into()])
        );
        assert_eq!(policy.preferred, preferences.preferred);
        assert_eq!(policy.disabled, preferences.disabled);
        drop(presentation);
        let presentation = super::fixture::presentation(&[]);
        assert!(
            presentation
                .portable_visual_policy()
                .enabled_plugins
                .is_empty()
        );
        drop(presentation);
    }

    #[test]
    fn startup_loading_failure_is_not_replaced_with_a_bundled_presentation_host() {
        let invalid_plugin =
            StaticBundledPlugin::from_definition("not a valid plugin manifest", fixture_definition);
        let refused = load_presentation_in_roots(
            &bcode_plugin::PluginSelection::all_enabled(),
            bcode_config::TuiVisualAdapterConfig::default(),
            &[invalid_plugin],
            &bcode_plugin::PluginRoots::default(),
        )
        .is_err();
        assert!(refused);
    }

    fn selected_fixture_instance() -> bcode_plugin::LoadedPlugin {
        #[derive(Default)]
        struct LocalProbe(AtomicU64);
        impl bcode_plugin_sdk::tui::PluginFrontendCommand for LocalProbe {
            fn invoke(&self) -> Result<(), String> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            fn drain_text(&self) -> Result<Option<String>, String> {
                Ok(Some(self.0.swap(0, Ordering::Relaxed).to_string()))
            }
        }
        struct ProbeFactory;
        impl bcode_plugin_sdk::tui::PluginTuiSurfaceFactory for ProbeFactory {
            fn surface_kind(&self) -> &'static str {
                "probe.surface"
            }
            fn open(
                &self,
                _: PluginTuiSurfaceOpenRequest,
            ) -> bcode_plugin_sdk::tui::PluginTuiSurfaceFuture {
                Box::pin(async { Ok(Box::new(ProbeSurface(None)) as BoxedPluginTuiSurface) })
            }
        }
        struct ProbeSurface(Option<String>);
        impl bcode_plugin_sdk::tui::PluginTuiSurface for ProbeSurface {
            fn id(&self) -> &'static str {
                "probe.surface"
            }
            fn title(&self) -> &'static str {
                "Probe"
            }
            fn render(
                &mut self,
                _: bmux_tui::geometry::Rect,
                cx: &mut bmux_tui::paint::PaintCx<'_, '_>,
            ) {
                cx.set_cell(0, 0, "界", bmux_tui::style::Style::new());
                cx.push_hit(bmux_tui::hit::HitRegion::new(
                    "probe.hit",
                    bmux_tui::geometry::Rect::new(0, 0, 2, 1),
                ));
            }
            fn handle_event(
                &mut self,
                event: &bmux_tui::event::Event,
                _: &dyn PluginTuiHost,
            ) -> PluginTuiAction {
                if let bmux_tui::event::Event::User(command) = event {
                    self.0 = Some(command.clone());
                }
                PluginTuiAction::Redraw
            }
            fn drain_effects<'a>(
                &'a mut self,
                _: &'a dyn PluginTuiHost,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PluginTuiAction> + Send + 'a>>
            {
                let command = self.0.take();
                Box::pin(async move {
                    command.map_or(PluginTuiAction::None, |command| {
                        PluginTuiAction::RunCommand { command }
                    })
                })
            }
        }
        fn registry() -> PluginTuiRegistry {
            let mut registry = PluginTuiRegistry::default();
            registry.register_frontend_command("probe", Arc::new(LocalProbe::default()));
            registry.register_factory(Box::new(ProbeFactory));
            registry
        }
        selected_instance(registry)
    }

    /// An activated selected frontend that serves `registry`.
    fn selected_instance(registry: fn() -> PluginTuiRegistry) -> bcode_plugin::LoadedPlugin {
        let definition = fixture_with_frontend(
            bcode_plugin_sdk::definition::ProductRegistrations::default().with_frontend(registry),
        );
        let instance = bcode_plugin::load_plugin_component_with_config(
            toml::from_str(FIXTURE_MANIFEST).unwrap(),
            definition,
            super::fixture::config("test.fixture"),
            bcode_plugin_sdk::definition::ComponentRole::Frontend,
        )
        .unwrap();
        instance.activate().unwrap();
        instance
    }

    #[tokio::test(flavor = "current_thread")]
    async fn messages_and_refusals_of_a_dynamic_frontend_do_not_end_its_commands() {
        use bcode_plugin_sdk::definition::PortableFrontendAdapter;
        #[derive(Default)]
        struct Talk {
            recording: bool,
            runs: u32,
            text: Option<String>,
            message: Option<String>,
        }
        /// Dictates as Vox does: starts with a notice, and refuses a start while recording.
        struct TalkCommand(Arc<Mutex<Talk>>, bool);
        impl bcode_plugin_sdk::tui::PluginFrontendCommand for TalkCommand {
            fn invoke(&self) -> Result<(), String> {
                let mut talk = self.0.lock().unwrap();
                if self.1 {
                    if talk.recording {
                        return Err("busy".to_owned());
                    }
                    talk.recording = true;
                    talk.runs += 1;
                    talk.message = Some(format!("notice {}", talk.runs));
                } else {
                    talk.recording = false;
                    talk.text = Some(format!("spoken {}", talk.runs));
                }
                drop(talk);
                Ok(())
            }
            fn drain_text(&self) -> Result<Option<String>, String> {
                Ok(self.0.lock().unwrap().text.take())
            }
            fn drain_message(&self) -> Option<String> {
                self.0.lock().unwrap().message.take()
            }
        }
        fn registry() -> PluginTuiRegistry {
            let talk = Arc::<Mutex<Talk>>::default();
            let mut registry = PluginTuiRegistry::default();
            registry
                .register_frontend_command("start", Arc::new(TalkCommand(Arc::clone(&talk), true)));
            registry.register_frontend_command("stop", Arc::new(TalkCommand(talk, false)));
            registry
        }
        async fn until<T>(mut ready: impl FnMut() -> Vec<T>) -> Vec<T> {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let found = ready();
                    if !found.is_empty() {
                        break found;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the frontend goes on")
        }
        let instance = tokio::task::spawn_blocking(|| selected_instance(registry))
            .await
            .unwrap();
        let owner = instance.frontend_extensions().unwrap();
        let descriptor = owner.descriptor().await.unwrap();
        let runtime = tokio::runtime::Handle::current();
        let frontend = tokio::task::spawn_blocking(move || {
            super::dynamic::DynamicFrontendAdapter::new(runtime)
                .registry(owner, &descriptor)
                .unwrap()
        })
        .await
        .unwrap();
        let run = |id: &str| frontend.frontend_command(id).unwrap().invoke().unwrap();
        for round in 1..=2 {
            run("start");
            assert_eq!(
                until(|| frontend.drain_frontend_messages()).await,
                [format!("notice {round}")]
            );
            run("start");
            assert_eq!(until(|| frontend.drain_frontend_messages()).await, ["busy"]);
            run("stop");
            assert_eq!(
                until(|| frontend.drain_frontend_text().unwrap()).await,
                [format!("spoken {round}")]
            );
        }
        frontend.shutdown_frontend_commands();
        drop(frontend);
        tokio::task::spawn_blocking(move || instance.deactivate().unwrap())
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn actual_product_host_bridge_preserves_redraw_and_application_failures() {
        use bcode_plugin_sdk::tui::{PluginTuiHost, PluginTuiHostError, host};
        let directory = tempfile::tempdir().unwrap();
        let endpoint = bcode_ipc::IpcEndpoint::unix_socket(directory.path().join("absent.sock"));
        let redraw = bmux_tui_runtime::InvalidationSignal::new();
        let actual = crate::plugin_surface_host::root_host(
            redraw.clone(),
            bcode_client::BcodeClient::new(endpoint),
            crate::plugin_surface_host::FreshSessionSettings::default(),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        let retained = actual
            .retained_product_host()
            .expect("actual host retains application context");
        let instance = tokio::task::spawn_blocking(selected_fixture_instance)
            .await
            .unwrap();
        let scope = instance
            .frontend_extensions()
            .unwrap()
            .activation_scope()
            .unwrap();
        let services = super::host::services(retained, scope).unwrap();
        let requests = [host::Request::Redraw {}, host::Request::JudgementSetup {}];
        for request in requests {
            let (expected, payload) = request.call().unwrap();
            let bytes = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                services.call_service_async(bmux_plugin_sdk::HostServiceOwnedRequest::new(
                    host::CAPABILITY,
                    bmux_plugin_sdk::ServiceKind::Command,
                    host::contract::INTERFACE_ID_STR,
                    expected.clone(),
                    payload,
                )),
            )
            .await
            .expect("bounded application callback")
            .unwrap();
            let response = host::Response::decode(&expected, &bytes).unwrap();
            match response {
                host::Response::Redrawn => assert!(redraw.take()),
                host::Response::JudgementSetup(Err(PluginTuiHostError::Internal(_))) => {}
                other => panic!("actual application callback {expected} returned {other:?}"),
            }
        }
        drop(services);
        tokio::task::spawn_blocking(move || instance.deactivate().unwrap())
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn selected_host_callbacks_are_typed_bounded_and_closed_with_actual_owner() {
        use bcode_plugin_sdk::tui::{
            PluginCreateSessionFuture, PluginTask, PluginTuiHost, PluginTuiHostError, host,
        };
        #[derive(Default)]
        struct Host {
            copies: Mutex<Vec<String>>,
            sessions: AtomicU64,
        }
        impl PluginTuiHost for Host {
            fn spawn(&self, _: PluginTask) {
                panic!("dispatcher must use selected task scope");
            }
            fn spawn_blocking(&self, _: Box<dyn FnOnce() + Send + 'static>) {
                panic!("unexpected blocking task");
            }
            fn request_redraw(&self) {}
            fn copy_text(&self, text: String) -> Result<(), PluginTuiHostError> {
                self.copies.lock().unwrap().push(text);
                Ok(())
            }
            fn prepare_fresh_session(
                &self,
                existing: Option<bcode_session_models::SessionId>,
            ) -> PluginCreateSessionFuture {
                self.sessions.fetch_add(1, Ordering::Relaxed);
                Box::pin(async move {
                    existing.ok_or_else(|| {
                        PluginTuiHostError::InvalidRequest(
                            "expected existing fixture session".to_owned(),
                        )
                    })
                })
            }
        }
        let instance = tokio::task::spawn_blocking(selected_fixture_instance)
            .await
            .unwrap();
        let scope = instance
            .frontend_extensions()
            .unwrap()
            .activation_scope()
            .unwrap();
        let host = Arc::new(Host::default());
        let services = super::host::services(host.clone(), scope.clone()).unwrap();
        let request = |call: &host::Request| {
            let (operation, payload) = call.call().unwrap();
            bmux_plugin_sdk::HostServiceOwnedRequest::new(
                host::CAPABILITY,
                bmux_plugin_sdk::ServiceKind::Command,
                host::contract::INTERFACE_ID_STR,
                operation,
                payload,
            )
        };
        let id = bcode_session_models::SessionId::new();
        let prepare = host::Request::PrepareFreshSession { existing: Some(id) };
        let bytes = services
            .call_service_async(request(&prepare))
            .await
            .unwrap();
        let (operation, _) = prepare.call().unwrap();
        assert!(
            matches!(host::Response::decode(&operation, &bytes).unwrap(), host::Response::PrepareFreshSession(Ok(result)) if result == id)
        );
        assert_eq!(host.sessions.load(Ordering::Relaxed), 1);
        // A frame of another operation never reaches the host.
        let mut forged = request(&prepare);
        forged.payload = host::Request::Redraw {}.call().unwrap().1;
        assert!(services.call_service_async(forged).await.is_err());
        assert_eq!(host.sessions.load(Ordering::Relaxed), 1);
        let (operation, text) = host::Request::CopyText {
            text: "界e\u{301}".to_owned(),
        }
        .call()
        .unwrap();
        services
            .invoke(bmux_plugin_sdk::HostServiceRequest::new(
                host::CAPABILITY,
                bmux_plugin_sdk::ServiceKind::Command,
                host::contract::INTERFACE_ID_STR,
                &operation,
                &text,
            ))
            .unwrap();
        assert_eq!(*host.copies.lock().unwrap(), vec!["界e\u{301}".to_owned()]);
        let mut oversized = request(&host::Request::Redraw {});
        oversized.payload = vec![0; host::MAX_BYTES + 1];
        assert!(services.call_service_async(oversized).await.is_err());
        scope.close().unwrap();
        assert!(
            services
                .call_service_async(request(&host::Request::Redraw {}))
                .await
                .is_err()
        );
        drop(services);
        tokio::task::spawn_blocking(move || instance.deactivate().unwrap())
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn retained_registration_obeys_selected_activation_resource_capacity() {
        use super::retained::RetainedFrontend;
        use bmux_plugin::surface::embedded::EmbeddedSurfaceLimits;
        use bmux_plugin_runtime::ScopeError;

        let instance = tokio::task::spawn_blocking(selected_fixture_instance)
            .await
            .unwrap();
        let owner = instance.frontend_extensions().unwrap();
        let descriptor = owner.descriptor().await.unwrap();
        let scope = owner.activation_scope().unwrap();
        let mut occupied = Vec::new();
        loop {
            match scope.register_resource(Arc::new(())) {
                Ok(resource) => occupied.push(resource),
                Err(ScopeError::Capacity) => break,
                Err(error) => panic!("unexpected selected scope error: {error}"),
            }
        }
        assert_ne!(occupied, [] as [bmux_plugin_runtime::PluginResourceId; 0]);
        assert!(
            RetainedFrontend::from_active_descriptor(
                owner.clone(),
                &descriptor,
                EmbeddedSurfaceLimits::default(),
            )
            .is_err()
        );
        scope.release_resource(occupied.pop().unwrap()).unwrap();
        let view = RetainedFrontend::from_active_descriptor(
            owner,
            &descriptor,
            EmbeddedSurfaceLimits::default(),
        )
        .unwrap();
        assert!(matches!(
            scope.register_resource(Arc::new(())),
            Err(ScopeError::Capacity)
        ));
        drop(view);
        // Dropping the view on an idle activation releases its registration.
        let released = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match scope.register_resource(Arc::new(())) {
                    Ok(resource) => break resource,
                    Err(ScopeError::Capacity) => tokio::task::yield_now().await,
                    Err(error) => panic!("unexpected selected scope error: {error}"),
                }
            }
        })
        .await
        .expect("retained registration must be released");
        scope.release_resource(released).unwrap();
        for resource in occupied {
            scope.release_resource(resource).unwrap();
        }
        tokio::task::spawn_blocking(move || instance.deactivate().unwrap())
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn selected_activation_executes_same_author_registry_through_portable_contract() {
        use bcode_plugin_sdk::tui::portable::{Request, Response, TUI_FRONTEND_CONTRACT};
        let instance = tokio::task::spawn_blocking(selected_fixture_instance)
            .await
            .unwrap();
        let owner = instance.frontend_extensions().unwrap();
        let invoke = |request: Request| {
            let owner = owner.clone();
            async move {
                let operation = request.operation();
                let bytes = owner
                    .invoke(TUI_FRONTEND_CONTRACT, request.call().unwrap())
                    .await
                    .unwrap();
                Response::decode(operation.as_str(), &bytes).unwrap()
            }
        };
        let Response::Descriptor(descriptor) = invoke(Request::Describe).await else {
            panic!("selected author descriptor")
        };
        assert_eq!(descriptor.commands, vec!["probe"]);
        assert!(matches!(
            invoke(Request::Command {
                id: "probe".to_owned()
            })
            .await,
            Response::Applied
        ));
        assert!(
            matches!(invoke(Request::DrainText).await, Response::Text { text, .. } if text == vec!["1"])
        );
        assert!(
            matches!(invoke(Request::DrainText).await, Response::Text { text, .. } if text == vec!["0"])
        );
        tokio::task::spawn_blocking(move || instance.deactivate().unwrap())
            .await
            .unwrap();
        assert!(
            owner
                .invoke(TUI_FRONTEND_CONTRACT, Request::Describe.call().unwrap())
                .await
                .is_err()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn portable_factory_executes_selected_activation_without_native_registry_shortcut() {
        use bcode_plugin_sdk::definition::PortableFrontendAdapter;
        let instance = tokio::task::spawn_blocking(selected_fixture_instance)
            .await
            .unwrap();
        let owner = instance.frontend_extensions().unwrap();
        let descriptor = owner.descriptor().await.unwrap();
        let runtime = tokio::runtime::Handle::current();
        let (registry, views) = tokio::task::spawn_blocking(move || {
            let adapter = super::dynamic::DynamicFrontendAdapter::new(runtime);
            let registry = adapter.registry(owner, &descriptor).unwrap();
            (registry, adapter.take_views().unwrap())
        })
        .await
        .unwrap();
        let [(_, view)] = views.as_slice() else {
            panic!("one frontend has one view");
        };
        let command = registry.frontend_command("probe").unwrap();
        command.invoke().unwrap();
        let text = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Some(text) = command.drain_text().unwrap()
                    && text == "1"
                {
                    break text;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(text, "1");
        let mut surface = registry
            .open(
                "probe.surface",
                PluginTuiSurfaceOpenRequest {
                    instance_id: "portable-probe".to_owned(),
                    repo_path: None,
                    session_id: None,
                    target: None,
                    options: serde_json::Value::Null,
                },
            )
            .await
            .unwrap();
        let (redraw, _receiver) = tokio::sync::mpsc::channel(1);
        let host = bcode_plugin_sdk::tui::TokioPluginTuiHost::current(redraw);
        let area = bmux_tui::geometry::Rect::new(0, 0, 4, 1);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                view.begin_display();
                let mut buffer = bmux_tui::buffer::Buffer::empty(area);
                let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
                surface.render_with_host(
                    area,
                    &mut bmux_tui::paint::PaintCx::new(&mut frame),
                    None,
                    &host,
                );
                if !frame.hits().regions().is_empty() {
                    view.display_succeeded(frame.hits(), frame.selection())
                        .unwrap();
                    break;
                }
                surface.poll(&host);
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        surface.handle_event_result(
            &bmux_tui::event::Event::User("effect-through-selected-owner".to_owned()),
            &host,
        );
        assert_eq!(
            surface.drain_effects(&host).await,
            PluginTuiAction::RunCommand {
                command: "effect-through-selected-owner".to_owned()
            }
        );
        // ProbeSurface::handle_event intentionally returns Redraw while its
        // drain_effects returns the command separately. Both must be delivered once.
        assert_eq!(surface.drain_effects(&host).await, PluginTuiAction::Redraw);
        assert_eq!(surface.drain_effects(&host).await, PluginTuiAction::None);
        view.display_failed();
        surface.handle_event_result(
            &bmux_tui::event::Event::User("must-not-run".to_owned()),
            &host,
        );
        assert_eq!(surface.drain_effects(&host).await, PluginTuiAction::None);
        drop(surface);
        view.close();
        registry.shutdown_frontend_commands();
        tokio::task::spawn_blocking(move || instance.deactivate().unwrap())
            .await
            .unwrap();
        assert!(command.invoke().is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn surface_kind_resolves_to_the_invoking_plugin_or_its_sole_declaring_owner() {
        let plugins = vec![
            StaticBundledPlugin::from_definition(
                include_str!("../../../plugins/shell-plugin/bcode-plugin.toml"),
                bcode_shell_plugin::plugin_definition,
            ),
            StaticBundledPlugin::from_definition(
                include_str!("../../../plugins/question-plugin/bcode-plugin.toml"),
                bcode_question_plugin::plugin_definition,
            ),
        ];
        let presentation = tokio::task::spawn_blocking(move || {
            load_default_presentation_with_static_bundled(
                &bcode_plugin::PluginSelection::all_enabled(),
                bcode_config::TuiVisualAdapterConfig::default(),
                &plugins,
            )
        })
        .await
        .unwrap()
        .expect("bundled plugins deploy as frontends");
        let kind = "bcode.question.inline";
        assert_eq!(
            presentation.surface_owner("bcode.question", kind).unwrap(),
            "bcode.question"
        );
        assert_eq!(
            presentation.surface_owner("bcode.shell", kind).unwrap(),
            "bcode.question"
        );
        assert!(
            presentation
                .surface_owner("bcode.shell", "bcode.missing.surface")
                .is_err()
        );
        drop(presentation);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bundled_presentation_routes_static_plugin_visuals_and_live_recordings() {
        let plugins = vec![
            StaticBundledPlugin::from_definition(
                include_str!("../../../plugins/shell-plugin/bcode-plugin.toml"),
                bcode_shell_plugin::plugin_definition,
            ),
            StaticBundledPlugin::from_definition(
                include_str!("../../../plugins/filesystem-plugin/bcode-plugin.toml"),
                bcode_filesystem_plugin::plugin_definition,
            ),
        ];
        let presentation = tokio::task::spawn_blocking(move || {
            load_default_presentation_with_static_bundled(
                &bcode_plugin::PluginSelection::all_enabled(),
                bcode_config::TuiVisualAdapterConfig::default(),
                &plugins,
            )
        })
        .await
        .unwrap()
        .expect("bundled plugins deploy as frontends");
        for plugin_id in ["bcode.shell", "bcode.filesystem"] {
            assert!(presentation.registry(plugin_id).is_some(), "{plugin_id}");
        }
        assert!(
            presentation
                .visual_route("bcode.shell.run", 1, Some("bcode.shell"))
                .is_some()
        );
        assert!(presentation.accepts_artifact_reference(
            "bcode.shell",
            "bcode.shell.run",
            1,
            "shell_recording",
            Some("application/x-bcode-shell-recording; version=3"),
        ));
        drop(presentation);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn explicit_startup_deployment_executes_frontend_factory_on_preparation_worker() {
        let presentation = tokio::task::spawn_blocking(|| {
            fn registry() -> PluginTuiRegistry {
                PluginTuiRegistry::default()
            }
            let definition = fixture_with_frontend(
                bcode_plugin_sdk::definition::ProductRegistrations::default()
                    .with_frontend(registry),
            );
            PluginTuiPresentation::with_selected_frontend_deployments(
                shared_fixture_host().into(),
                bcode_config::TuiVisualAdapterConfig::default(),
                vec![SelectedFrontendDeployment {
                    manifest: toml::from_str(FIXTURE_MANIFEST).unwrap(),
                    deployment: bcode_plugin::FrontendDeployment::Static(definition),
                    config: super::fixture::config("test.fixture"),
                }],
                None,
            )
            .unwrap()
        })
        .await
        .unwrap();
        assert!(presentation.registry("test.fixture").is_some());
        assert_eq!(presentation.frontend_instances.lock().unwrap().len(), 1);
        drop(presentation);
    }

    /// A frontend as a dynamic library serves it, without a native registry. With `built_for`, it
    /// names that version of the `tui-frontend` contract, and must not be asked for more.
    struct DynamicFrontend {
        inner: Arc<dyn bmux_plugin_sdk::definition::PluginInstance>,
        built_for: Option<u32>,
    }
    impl bmux_plugin_sdk::definition::PluginInstance for DynamicFrontend {
        fn extension(
            &self,
            call: bmux_plugin_sdk::definition::PluginCallContext,
            contract: String,
            payload: Vec<u8>,
        ) -> bcode_plugin_sdk::definition::PluginFuture<
            '_,
            bcode_plugin_sdk::definition::PluginResult<Vec<u8>>,
        > {
            use bcode_plugin_sdk::definition::extensions::PRODUCT_EXTENSIONS_CONTRACT;
            use bcode_plugin_sdk::tui::portable::TUI_FRONTEND_CONTRACT;
            Box::pin(async move {
                let Some(version) = self.built_for else {
                    return self.inner.extension(call, contract, payload).await;
                };
                assert_eq!(contract, PRODUCT_EXTENSIONS_CONTRACT, "never run");
                let reply = self.inner.extension(call, contract, payload).await?;
                let mut descriptor: bcode_plugin_sdk::definition::ProductExtensionDescriptor =
                    serde_json::from_slice(&reply).unwrap();
                for entry in &mut descriptor.contracts {
                    if entry.interface == TUI_FRONTEND_CONTRACT {
                        entry.interface = format!("tui-frontend/v{version}");
                        entry.name.clone_from(&entry.interface);
                        entry.version = version;
                    }
                }
                Ok(serde_json::to_vec(&descriptor).unwrap())
            })
        }
    }

    /// A presentation of one older and one current frontend. Call it on a blocking thread.
    ///
    /// The frontend of `test.composer-fallback` was built for the version of the `tui-frontend`
    /// contract before this one, that of `test.fixture` for this one.
    ///
    /// # Panics
    /// Panics if the fixtures do not load.
    #[must_use]
    pub fn presentation_with_an_older_frontend() -> PluginTuiPresentation {
        presentation_with_an_unfit_frontend(true)
    }

    /// As [`presentation_with_an_older_frontend`], or with a library that does not load instead
    /// of the older frontend.
    fn presentation_with_an_unfit_frontend(loads: bool) -> PluginTuiPresentation {
        fn registry() -> PluginTuiRegistry {
            struct Answer;
            impl bcode_plugin_sdk::tui::PluginFrontendCommand for Answer {
                fn invoke(&self) -> Result<(), String> {
                    Ok(())
                }
                fn drain_text(&self) -> Result<Option<String>, String> {
                    Ok(None)
                }
            }
            let mut registry = PluginTuiRegistry::default();
            registry.register_frontend_command("answer", Arc::new(Answer));
            registry
        }
        let deployment = |manifest: &str, definition: PluginDefinition, built_for| {
            let manifest: bcode_plugin::PluginManifest = toml::from_str(manifest).unwrap();
            SelectedFrontendDeployment {
                config: super::fixture::config(&manifest.id),
                manifest,
                deployment: bcode_plugin::FrontendDeployment::Static(PluginDefinition::new(
                    definition.metadata.clone(),
                    move |context| {
                        Ok(Arc::new(DynamicFrontend {
                            inner: definition.create(context)?,
                            built_for,
                        })
                            as Arc<dyn bmux_plugin_sdk::definition::PluginInstance>)
                    },
                )),
            }
        };
        let frontend =
            bcode_plugin_sdk::definition::ProductRegistrations::default().with_frontend(registry);
        let older = bcode_plugin_sdk::definition::declared_plugin_definition_with_frontend::<
            ManifestOnly,
        >(COMPOSER_FALLBACK_MANIFEST, &[], &[], frontend.clone())
        .unwrap();
        let runtime = super::fixture::runtime(
            &bcode_plugin::PluginSelection::all_enabled(),
            &[
                StaticBundledPlugin::from_definition(
                    COMPOSER_FALLBACK_MANIFEST,
                    composer_fallback_definition,
                ),
                fixture_plugin(),
            ],
        )
        .unwrap();
        let mut unfit = deployment(
            COMPOSER_FALLBACK_MANIFEST,
            older,
            Some(bcode_plugin_sdk::tui::portable::TUI_FRONTEND_VERSION - 1),
        );
        if !loads {
            unfit.deployment =
                bcode_plugin::FrontendDeployment::Native("/nonexistent/library.so".into());
        }
        PluginTuiPresentation::with_selected_frontend_deployments(
            runtime,
            bcode_config::TuiVisualAdapterConfig::default(),
            vec![
                unfit,
                deployment(FIXTURE_MANIFEST, fixture_with_frontend(frontend), None),
            ],
            None,
        )
        .expect("one unfit frontend does not block the presentation")
    }

    #[tokio::test]
    async fn a_frontend_that_does_not_load_is_left_out_alone() {
        let (left_out, answer) = tokio::task::spawn_blocking(|| {
            let presentation = presentation_with_an_unfit_frontend(false);
            let left_out = presentation.left_out_frontends().to_vec();
            let answer = presentation.invoke_frontend_command("test.fixture", "answer");
            drop(presentation);
            (left_out, answer)
        })
        .await
        .unwrap();
        assert_eq!(answer, Some(Ok(())));
        assert_eq!(left_out.len(), 1);
        assert_eq!(left_out[0].plugin_id, "test.composer-fallback");
        let message = left_out[0].to_string();
        assert!(message.contains("could not be loaded"), "{message}");
        assert!(message.contains("/nonexistent/library.so"), "{message}");
        assert!(
            message.ends_with("; rebuild or update the plugin"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn a_bundled_frontend_that_does_not_activate_says_to_update_bcode() {
        let left_out = tokio::task::spawn_blocking(|| {
            let definition = fixture_with_frontend(
                bcode_plugin_sdk::definition::ProductRegistrations::default(),
            );
            let presentation = PluginTuiPresentation::with_selected_frontend_deployments(
                shared_fixture_host().into(),
                bcode_config::TuiVisualAdapterConfig::default(),
                vec![SelectedFrontendDeployment {
                    manifest: toml::from_str(FIXTURE_MANIFEST).unwrap(),
                    deployment: bcode_plugin::FrontendDeployment::Static(PluginDefinition::new(
                        definition.metadata,
                        |_| {
                            Err(bmux_plugin_sdk::PluginCommandError::unavailable(
                                "does not start",
                            ))
                        },
                    )),
                    config: super::fixture::config("test.fixture"),
                }],
                None,
            )
            .expect("the presentation goes on without it");
            let left_out = presentation.left_out_frontends().to_vec();
            drop(presentation);
            left_out
        })
        .await
        .unwrap();
        let [left_out] = left_out.as_slice() else {
            panic!("the frontend is left out: {left_out:?}")
        };
        let message = left_out.to_string();
        assert!(message.contains("could not be loaded"), "{message}");
        assert!(message.ends_with("; update Bcode"), "{message}");
    }

    #[tokio::test]
    async fn a_frontend_of_an_older_contract_version_is_left_out_alone() {
        let presentation = tokio::task::spawn_blocking(presentation_with_an_older_frontend)
            .await
            .unwrap();
        let required = bcode_plugin_sdk::tui::portable::TUI_FRONTEND_VERSION;
        assert_eq!(
            presentation.left_out_frontends(),
            [bcode_plugin_sdk::definition::LeftOutFrontend {
                plugin_id: "test.composer-fallback".to_owned(),
                reason: bcode_plugin_sdk::definition::FrontendLeftOutReason::ContractVersion {
                    contract: "tui-frontend".to_owned(),
                    built_for: required - 1,
                    required,
                },
                bundled: true,
            }]
        );
        assert!(presentation.registry("test.composer-fallback").is_none());
        assert_eq!(presentation.frontend_instances.lock().unwrap().len(), 1);
        assert_eq!(
            presentation.invoke_frontend_command("test.fixture", "answer"),
            Some(Ok(()))
        );
        // Its own command says why it is gone.
        assert_eq!(
            presentation.invoke_frontend_command("test.composer-fallback", "answer"),
            Some(Err(presentation.left_out_frontends()[0].to_string()))
        );
        tokio::task::spawn_blocking(move || drop(presentation))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn selected_factory_instances_have_independent_registry_and_shutdown() {
        let first = PluginTuiPresentation::with_selected_frontends(
            shared_fixture_host().into(),
            bcode_config::TuiVisualAdapterConfig::default(),
            vec![selected_fixture_instance()],
            None,
        )
        .await
        .unwrap();
        let second = PluginTuiPresentation::with_selected_frontends(
            shared_fixture_host().into(),
            bcode_config::TuiVisualAdapterConfig::default(),
            vec![selected_fixture_instance()],
            None,
        )
        .await
        .unwrap();
        assert!(!registry_ptr_eq(
            &first.registry("test.fixture").unwrap(),
            &second.registry("test.fixture").unwrap()
        ));
        assert!(
            first
                .invoke_frontend_command("test.fixture", "probe")
                .unwrap()
                .is_ok()
        );
        assert_eq!(first.drain_frontend_text().unwrap(), vec!["1"]);
        assert_eq!(second.drain_frontend_text().unwrap(), vec!["0"]);
        first.shutdown_frontend_commands();
        assert!(first.registry("test.fixture").is_none());
        assert!(second.registry("test.fixture").is_some());
        drop(first);
        assert!(
            second.selected_frontends["test.fixture"]
                .owner()
                .ensure_active()
                .is_ok()
        );
        drop(second);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dynamic_selected_component_without_rich_adapter_is_not_substituted() {
        use bcode_plugin_sdk::definition::{
            PluginFuture, PluginResult, ProductExtensionPort, ProductExtensions,
        };
        struct DynamicOwner;
        impl ProductExtensionPort for DynamicOwner {
            fn ensure_active(&self) -> PluginResult<()> {
                Ok(())
            }
            fn invoke(
                &self,
                contract: String,
                _: Vec<u8>,
            ) -> PluginFuture<'_, PluginResult<Vec<u8>>> {
                Box::pin(async move {
                    assert_eq!(
                        contract,
                        bcode_plugin_sdk::definition::extensions::PRODUCT_EXTENSIONS_CONTRACT
                    );
                    Ok(serde_json::to_vec(
                        &bcode_plugin_sdk::definition::ProductExtensionDescriptor {
                            plugin_id: "test.fixture".to_owned(),
                            role: bcode_plugin_sdk::definition::ComponentRole::Frontend,
                            contracts: vec![bmux_plugin_sdk::RegistrationContract {
                                kind: bmux_plugin_sdk::RegistrationKind::Extension,
                                interface:
                                    bmux_plugin::surface::embedded::EMBEDDED_SURFACE_CONTRACT_ID
                                        .to_owned(),
                                version: 2,
                                name: "retained".to_owned(),
                            }],
                            native_frontend: false,
                        },
                    )
                    .unwrap())
                })
            }
        }
        let selected = ProductExtensions::new(Arc::new(DynamicOwner), None);
        assert!(selected.resolve_frontend(None).await.is_err());
    }

    pub(super) fn completion_test_owner() -> bcode_plugin_sdk::definition::ProductExtensions {
        fn registry() -> PluginTuiRegistry {
            PluginTuiRegistry::default()
        }
        let definition = fixture_with_frontend(
            bcode_plugin_sdk::definition::ProductRegistrations::default().with_frontend(registry),
        );
        let instance = bcode_plugin::load_plugin_component_with_config(
            toml::from_str(FIXTURE_MANIFEST).unwrap(),
            definition,
            super::fixture::config("test.fixture"),
            bcode_plugin_sdk::definition::ComponentRole::Frontend,
        )
        .unwrap();
        instance.activate().unwrap();
        instance.product_extensions().unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn explicit_frontend_consumer_retains_registry_and_rejects_backend_role() {
        fn registry() -> PluginTuiRegistry {
            PluginTuiRegistry::default()
        }
        let definition = fixture_with_frontend(
            bcode_plugin_sdk::definition::ProductRegistrations::default().with_frontend(registry),
        );
        let manifest = toml::from_str(FIXTURE_MANIFEST).unwrap();
        let instance = bcode_plugin::load_plugin_component_with_config(
            manifest,
            definition,
            super::fixture::config("test.fixture"),
            bcode_plugin_sdk::definition::ComponentRole::Frontend,
        )
        .unwrap();
        instance.activate().unwrap();
        let backend = shared_fixture_host();
        let presentation = PluginTuiPresentation::with_selected_frontends(
            backend.into(),
            bcode_config::TuiVisualAdapterConfig::default(),
            vec![instance],
            None,
        )
        .await
        .unwrap();
        let first = presentation.registry("test.fixture").unwrap();
        let second = presentation.registry("test.fixture").unwrap();
        assert!(registry_ptr_eq(&first, &second));
        drop(second);
        drop(first);
        drop(presentation);
        let host = shared_fixture_host();
        assert!(host.loaded_plugins()[0].frontend_extensions().is_err());
        drop(host);
    }

    #[test]
    fn selected_frontend_registry_is_retained_without_a_bundled_factory() {
        let host = shared_fixture_host();
        let plugin_id = host.loaded_plugins()[0].manifest().id.clone();
        let registry = Arc::new(PluginTuiRegistry::default());
        let presentation = PluginTuiPresentation::with_runtime_config_and_registries(
            host.into(),
            bcode_config::TuiVisualAdapterConfig::default(),
            BTreeMap::from([(plugin_id.clone(), Arc::clone(&registry))]),
        )
        .unwrap();
        assert!(registry_ptr_eq(
            &registry,
            &presentation.registry(&plugin_id).unwrap()
        ));
        assert!(registry_ptr_eq(
            &registry,
            &presentation.registry(&plugin_id).unwrap()
        ));
        drop(presentation);
    }

    #[test]
    fn selected_frontend_shutdown_is_local_idempotent_and_closes_admission() {
        struct LocalCommand(Arc<AtomicU64>);
        impl bcode_plugin_sdk::tui::PluginFrontendCommand for LocalCommand {
            fn invoke(&self) -> Result<(), String> {
                Ok(())
            }
            fn shutdown(&self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let shutdowns = Arc::new(AtomicU64::new(0));
        let host = shared_fixture_host();
        let plugin_id = host.loaded_plugins()[0].manifest().id.clone();
        let mut registry = PluginTuiRegistry::default();
        registry.register_frontend_command("local", Arc::new(LocalCommand(Arc::clone(&shutdowns))));
        let presentation = PluginTuiPresentation::with_runtime_config_and_registries(
            host.into(),
            bcode_config::TuiVisualAdapterConfig::default(),
            BTreeMap::from([(plugin_id.clone(), Arc::new(registry))]),
        )
        .unwrap();
        assert!(
            presentation
                .invoke_frontend_command(&plugin_id, "local")
                .unwrap()
                .is_ok()
        );
        presentation.shutdown_frontend_commands();
        assert!(presentation.registry(&plugin_id).is_none());
        assert!(
            presentation
                .invoke_frontend_command(&plugin_id, "local")
                .is_none()
        );
        presentation.shutdown_frontend_commands();
        drop(presentation);
        assert_eq!(shutdowns.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn selected_frontends_do_not_share_registry_state_or_shutdown() {
        fn frontend() -> (PluginTuiPresentation, String) {
            let host = shared_fixture_host();
            let plugin_id = host.loaded_plugins()[0].manifest().id.clone();
            let presentation = PluginTuiPresentation::with_runtime_config_and_registries(
                host.into(),
                bcode_config::TuiVisualAdapterConfig::default(),
                BTreeMap::from([(plugin_id.clone(), Arc::new(PluginTuiRegistry::default()))]),
            )
            .unwrap();
            (presentation, plugin_id)
        }
        let (first, plugin_id) = frontend();
        let (second, _) = frontend();
        assert!(!registry_ptr_eq(
            &first.registry(&plugin_id).unwrap(),
            &second.registry(&plugin_id).unwrap(),
        ));
        first.shutdown_frontend_commands();
        assert!(first.registry(&plugin_id).is_none());
        assert!(second.registry(&plugin_id).is_some());
    }

    #[test]
    fn selected_frontend_rejects_an_adapter_without_its_backend() {
        let host = PluginHost::default();
        let result = PluginTuiPresentation::with_runtime_config_and_registries(
            host.into(),
            bcode_config::TuiVisualAdapterConfig::default(),
            BTreeMap::from([(
                "missing.frontend".to_owned(),
                Arc::new(PluginTuiRegistry::default()),
            )]),
        );
        let rejected = matches!(
            result,
            Err(PluginLoadError::PluginNotLoaded(ref id)) if id == "missing.frontend"
        );
        drop(result);
        assert!(rejected);
    }

    fn routed_text(visual: &RoutedTuiVisual) -> String {
        visual
            .rows
            .iter()
            .flat_map(|line| &line.spans)
            .map(|span| span.content.as_str())
            .collect()
    }

    fn hello_dynamic_library_path() -> std::path::PathBuf {
        let artifact = std::env::var_os("BCODE_HELLO_FRONTEND_ARTIFACT").expect(
            "BCODE_HELLO_FRONTEND_ARTIFACT selects the packaged hello frontend; package it with `python3 scripts/package-plugin-fixtures.py` (cargo nextest runs it)",
        );
        let artifact = std::path::PathBuf::from(artifact);
        assert!(
            artifact.is_absolute() && artifact.is_file(),
            "BCODE_HELLO_FRONTEND_ARTIFACT must identify an existing absolute packaged artifact"
        );
        artifact
    }

    /// Within the bound of a request, but not as BMUX encodes it for a library.
    fn large_call() -> Vec<u8> {
        let request = bcode_plugin_sdk::tui::portable::Request::Command {
            id: "x".repeat(bcode_plugin_sdk::MAX_SERVICE_REQUEST_BYTES / 3),
        };
        request.call().unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn selected_native_frontend_uses_author_codec_and_embedded_surfaces_without_static_fallback()
     {
        use bcode_plugin_sdk::tui::portable::{
            Bindings, Request, Response, TUI_FRONTEND_CONTRACT, Viewport,
        };
        let artifact = hello_dynamic_library_path();
        let instance = tokio::task::spawn_blocking(move || {
            let manifest = toml::from_str(include_str!(
                "../../../examples/hello-plugin/bcode-plugin.toml"
            ))
            .unwrap();
            let instance = bcode_plugin::load_native_component_with_config(
                manifest,
                &artifact,
                super::fixture::config("example.hello"),
                bcode_plugin_sdk::definition::ComponentRole::Frontend,
            )
            .unwrap();
            instance.activate().unwrap();
            instance
        })
        .await
        .unwrap();
        let owner = instance.frontend_extensions().unwrap();
        let descriptor = owner.descriptor().await.unwrap();
        assert_eq!(
            descriptor.role,
            bcode_plugin_sdk::definition::ComponentRole::Frontend
        );
        let invoke = |request: Request| {
            let owner = owner.clone();
            async move {
                let operation = request.operation();
                let bytes = owner
                    .invoke(TUI_FRONTEND_CONTRACT, request.call().unwrap())
                    .await
                    .unwrap();
                Response::decode(operation.as_str(), &bytes).unwrap()
            }
        };
        let Response::Descriptor(declaration) = invoke(Request::Describe).await else {
            panic!("native descriptor")
        };
        assert!(
            declaration
                .surfaces
                .iter()
                .any(|kind| kind == "hello-probe")
        );
        // What does not fit one operation costs that operation only.
        let refused = owner.invoke(TUI_FRONTEND_CONTRACT, large_call()).await;
        assert!(refused.unwrap_err().message.contains("is larger"));
        let Response::Opened { resource, .. } = invoke(Request::Open {
            kind: "hello-probe".to_owned(),
            request: PluginTuiSurfaceOpenRequest {
                instance_id: "native-selected".to_owned(),
                repo_path: None,
                session_id: None,
                target: None,
                options: serde_json::Value::Null,
            },
        })
        .await
        else {
            panic!("native surface")
        };
        let Response::Projection(projection) = invoke(Request::Prepare {
            resource,
            viewport: Box::new(Viewport {
                width: 4,
                height: 1,
                logical_row_offset: 0,
                theme: None,
            }),
            bindings: Bindings::default(),
        })
        .await
        else {
            panic!("native retained projection")
        };
        assert!(matches!(
            projection.scene.surface.target,
            bmux_plugin::surface::PluginSurfaceTarget::Embedded
        ));
        assert!(
            matches!(invoke(Request::Input { resource, expected_revision: projection.revision,
            event: bmux_tui::event::Event::Tick, bindings: Bindings::default(), focused: false }).await,
            Response::Event(result) if result.action == PluginTuiAction::Redraw)
        );
        assert!(matches!(
            invoke(Request::Close { resource }).await,
            Response::Applied
        ));
        tokio::task::spawn_blocking(move || instance.deactivate().unwrap())
            .await
            .unwrap();
        assert!(
            owner
                .invoke(TUI_FRONTEND_CONTRACT, Request::Describe.call().unwrap())
                .await
                .is_err()
        );
    }

    fn selected_native_hello_presentation(
        artifact: std::path::PathBuf,
    ) -> Result<PluginTuiPresentation, PluginLoadError> {
        let backend = hello_backend_presentation();
        let super::PresentationPluginBackend(runtime) = &backend.backend;
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/hello-plugin");
        let manifest = bcode_plugin::read_registered_plugin(&root.join("bcode-plugin.toml"))
            .expect("read unchanged hello declaration")
            .manifest;
        PluginTuiPresentation::with_selected_frontend_deployments(
            runtime.clone(),
            bcode_config::TuiVisualAdapterConfig::default(),
            vec![SelectedFrontendDeployment {
                manifest,
                deployment: bcode_plugin::FrontendDeployment::Native(artifact),
                config: super::fixture::config("example.hello"),
            }],
            // No caller adapter or static registry: startup must install its dynamic adapter.
            None,
        )
    }

    async fn wait_for_native_hello_projection(
        presentation: &PluginTuiPresentation,
        surface: &mut dyn bcode_plugin_sdk::tui::PluginTuiSurface,
        host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
        area: bmux_tui::geometry::Rect,
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                presentation.begin_retained_display();
                let mut buffer = bmux_tui::buffer::Buffer::empty(area);
                {
                    let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
                    surface.render_slice_with_host(
                        3,
                        0,
                        area,
                        &mut bmux_tui::paint::PaintCx::new(&mut frame),
                        host,
                    );
                }
                if buffer.cells().iter().any(|cell| cell.symbol == "H") {
                    break;
                }
                surface.poll(host);
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("native producer must prepare its actual retained scene");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn startup_selected_native_hello_uses_dynamic_adapter_and_display_admission() {
        let artifact = hello_dynamic_library_path();
        let presentation = tokio::task::spawn_blocking(move || {
            selected_native_hello_presentation(artifact).unwrap()
        })
        .await
        .unwrap();
        assert!(presentation.registries.lock().unwrap().is_empty());
        assert_eq!(presentation.frontend_instances.lock().unwrap().len(), 1);
        assert_eq!(presentation.retained_frontends.lock().unwrap().len(), 1);
        let scope = presentation.frontend_instances.lock().unwrap()[0]
            .frontend_activation_scope()
            .expect("retained view must use the actual selected activation");
        assert!(!scope.is_cancelled().unwrap());
        let selected = presentation
            .selected_frontends
            .get("example.hello")
            .unwrap();
        assert_eq!(selected.descriptor().plugin_id, "example.hello");
        assert_eq!(
            selected.descriptor().role,
            bcode_plugin_sdk::definition::ComponentRole::Frontend
        );
        let mut surface = presentation
            .open_surface_kind(
                "hello-probe",
                PluginTuiSurfaceOpenRequest {
                    instance_id: "startup-native-hello".to_owned(),
                    repo_path: None,
                    session_id: None,
                    target: None,
                    options: serde_json::Value::Null,
                },
            )
            .await
            .unwrap();
        let (redraw, _receiver) = tokio::sync::mpsc::channel(1);
        let host = bcode_plugin_sdk::tui::TokioPluginTuiHost::current(redraw);
        let area = bmux_tui::geometry::Rect::new(0, 0, 4, 1);
        wait_for_native_hello_projection(&presentation, surface.as_mut(), &host, area).await;
        // Painting is not an output acknowledgement, including for a scene without hits.
        surface.handle_event_result(&bmux_tui::event::Event::Tick, &host);
        assert_eq!(surface.drain_effects(&host).await, PluginTuiAction::None);
        presentation.begin_retained_display();
        let mut buffer = bmux_tui::buffer::Buffer::empty(area);
        let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
        surface.render_with_host(
            area,
            &mut bmux_tui::paint::PaintCx::new(&mut frame),
            None,
            &host,
        );
        presentation.commit_retained_display(frame.hits(), frame.selection());
        surface.handle_event_result(&bmux_tui::event::Event::Tick, &host);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                match surface.drain_effects(&host).await {
                    PluginTuiAction::Redraw => break,
                    PluginTuiAction::None => {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                    action => panic!("unexpected hello effect: {action:?}"),
                }
            }
        })
        .await
        .expect("committed native input must reach the actual hello producer");
        assert_eq!(surface.drain_effects(&host).await, PluginTuiAction::None);
        presentation.fail_retained_display();
        surface.handle_event_result(&bmux_tui::event::Event::Tick, &host);
        assert_eq!(surface.drain_effects(&host).await, PluginTuiAction::None);
        // Cancellation of the selected activation must revoke its actual retained resource.
        // This checks admission/replay only, not completion of asynchronous cleanup settlement.
        scope.close().unwrap();
        presentation.begin_retained_display();
        drop(presentation);
        let mut buffer = bmux_tui::buffer::Buffer::empty(area);
        {
            let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
            surface.render_with_host(
                area,
                &mut bmux_tui::paint::PaintCx::new(&mut frame),
                None,
                &host,
            );
        }
        assert!(buffer.cells().iter().all(|cell| cell.symbol != "H"));
    }

    /// What a frontend registers besides surfaces does the same bundled and installed.
    pub(crate) mod cards;
    mod slots;

    const HELLO: &str = "example.hello";

    fn static_hello() -> StaticBundledPlugin {
        StaticBundledPlugin::from_definition(
            include_str!("../../../examples/hello-plugin/bcode-plugin.toml"),
            bcode_hello_plugin::plugin_definition,
        )
    }

    /// The hello plugin's directory in the packaged root of one of its components.
    fn packaged_hello(component: &str) -> std::path::PathBuf {
        let variable = format!("BCODE_HELLO_{}_PLUGIN_ROOT", component.to_uppercase());
        let root = std::env::var_os(&variable).unwrap_or_else(|| {
            panic!(
                "{variable} selects the installed hello {component}; package it with `python3 scripts/package-plugin-fixtures.py` (cargo nextest runs it)"
            )
        });
        std::path::PathBuf::from(root).join(HELLO).join(component)
    }

    /// Install the packaged hello `components` in `root`, as one plugin.
    fn install_hello(root: &std::path::Path, components: &[&str]) {
        for component in components {
            copy_directory(
                &packaged_hello(component),
                &root.join(HELLO).join(component),
            );
        }
    }

    fn copy_directory(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let to = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_directory(&entry.path(), &to);
            } else if cfg!(target_os = "macos") {
                // macOS takes links to one file for one library and keeps it loaded, so a second
                // installation in the same process would get what the first one left. A copy
                // shares the file's blocks there.
                std::fs::copy(entry.path(), &to).unwrap();
            } else {
                std::fs::hard_link(entry.path(), &to)
                    .or_else(|_| std::fs::copy(entry.path(), &to).map(|_| ()))
                    .unwrap();
            }
        }
    }

    /// What production loads with `roots` as its plugin roots, on its blocking worker.
    async fn load_in_roots(
        roots: &[&std::path::Path],
        static_plugins: Vec<StaticBundledPlugin>,
    ) -> PluginTuiPresentation {
        let roots = bcode_plugin::PluginRoots {
            user: roots.iter().map(|root| root.to_path_buf()).collect(),
            repository: None,
        };
        tokio::task::spawn_blocking(move || {
            load_presentation_in_roots(
                &bcode_plugin::PluginSelection::all_enabled(),
                bcode_config::TuiVisualAdapterConfig::default(),
                &static_plugins,
                &roots,
            )
            .expect("the installed plugins load")
        })
        .await
        .unwrap()
    }

    /// Whether each deployed frontend runs from a dynamic library, by plugin.
    fn deployed(presentation: &PluginTuiPresentation) -> BTreeMap<String, bool> {
        presentation
            .frontend_instances
            .lock()
            .unwrap()
            .iter()
            .map(|frontend| {
                (
                    frontend.manifest().id.clone(),
                    frontend.is_dynamic_library(),
                )
            })
            .collect()
    }

    fn probe_request() -> PluginTuiSurfaceOpenRequest {
        PluginTuiSurfaceOpenRequest {
            instance_id: "probe".to_owned(),
            repo_path: None,
            session_id: None,
            target: None,
            options: serde_json::Value::Null,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn installed_frontend_draws_its_surface_in_the_production_presentation() {
        let root = tempfile::tempdir().unwrap();
        install_hello(root.path(), &["backend", "frontend"]);
        let presentation = load_in_roots(&[root.path()], Vec::new()).await;
        assert_eq!(presentation.left_out_frontends(), []);
        assert_eq!(
            deployed(&presentation),
            BTreeMap::from([(HELLO.to_owned(), true)])
        );
        let mut surface = open_native_hello(&presentation).await;
        let (redraw, _receiver) = tokio::sync::mpsc::channel(1);
        let host = bcode_plugin_sdk::tui::TokioPluginTuiHost::current(redraw);
        let area = bmux_tui::geometry::Rect::new(0, 0, 4, 1);
        wait_for_native_hello_projection(&presentation, surface.as_mut(), &host, area).await;
        drop(surface);
        drop(presentation);
    }

    /// A frontend that cannot be used is named, and neither the bundled one nor any other
    /// takes its place.
    #[tokio::test(flavor = "current_thread")]
    async fn installed_frontend_that_does_not_load_is_left_out() {
        let root = tempfile::tempdir().unwrap();
        install_hello(root.path(), &["backend", "frontend"]);
        let artifacts = root.path().join(HELLO).join("frontend");
        let artifact = std::fs::read_dir(&artifacts)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.is_dir())
            .unwrap();
        let library = std::fs::read_dir(&artifact)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension()
                    .is_some_and(|kind| kind == std::env::consts::DLL_EXTENSION)
            })
            .unwrap();
        // A link to the shared fixture: replace it, never write through it.
        std::fs::remove_file(&library).unwrap();
        std::fs::write(&library, b"not a library").unwrap();
        let presentation = load_in_roots(&[root.path()], Vec::new()).await;
        let [left_out] = presentation.left_out_frontends() else {
            panic!("one frontend is left out: {presentation:?}");
        };
        assert_eq!(
            (left_out.plugin_id.as_str(), left_out.bundled),
            (HELLO, false)
        );
        let message = left_out.to_string();
        assert!(message.contains("could not be loaded"), "{message}");
        assert_eq!(deployed(&presentation), BTreeMap::new());
        let opened = presentation
            .open_surface(HELLO, "hello-probe", probe_request())
            .await;
        assert!(opened.err().unwrap().to_string().contains(&message));
        drop(presentation);
    }

    /// Anything can put plugins in a working directory's root. A frontend there does not run as
    /// part of a plugin installed elsewhere.
    #[tokio::test(flavor = "current_thread")]
    async fn installed_frontend_belongs_to_the_backend_beside_it() {
        let (backend, frontend) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        install_hello(backend.path(), &["backend"]);
        install_hello(frontend.path(), &["frontend"]);
        let presentation = load_in_roots(&[frontend.path(), backend.path()], Vec::new()).await;
        assert_eq!(deployed(&presentation), BTreeMap::new());
        drop(presentation);
    }

    /// The frontend comes from where the backend that was loaded comes from.
    #[test]
    fn frontends_pair_with_the_loaded_backend_not_with_its_id() {
        let kinds = |host: &PluginHost, installed| {
            let frontends = frontend_deployments(host, &[static_hello()], installed).unwrap();
            assert_eq!(frontends.left_out, []);
            frontends
                .deployments
                .iter()
                .map(|frontend| match &frontend.deployment {
                    bcode_plugin::FrontendDeployment::Static(_) => "bundled",
                    bcode_plugin::FrontendDeployment::Native(_) => "installed",
                })
                .collect::<Vec<_>>()
        };
        let root = tempfile::tempdir().unwrap();
        install_hello(root.path(), &["backend", "frontend"]);
        let installed = || {
            let backends =
                bcode_plugin::discover_plugins_in_roots(&[root.path().to_path_buf()]).unwrap();
            bcode_plugin::frontends_installed_with(&backends).unwrap()
        };
        let manifest = installed()[HELLO].as_ref().unwrap().manifest.clone();

        let artifact = std::env::var_os("BCODE_HELLO_BACKEND_ARTIFACT").unwrap();
        let dynamic = PluginHost::load_native_backend_components(vec![(
            manifest.clone(),
            artifact.into(),
            super::fixture::config(HELLO),
        )])
        .unwrap();
        assert_eq!(kinds(&dynamic, installed()), ["installed"]);
        assert_eq!(kinds(&dynamic, BTreeMap::new()), [""; 0]);
        drop(dynamic);

        let bundled = super::fixture::load_static(&[(manifest, static_hello())]).unwrap();
        assert_eq!(kinds(&bundled, installed()), ["bundled"]);
        drop(bundled);
    }

    fn native_hello_key(key: char) -> bmux_tui::event::Event {
        bmux_tui::event::Event::Key(bmux_keyboard::KeyStroke::simple(
            bmux_keyboard::KeyCode::Char(key),
        ))
    }

    async fn open_native_hello(presentation: &PluginTuiPresentation) -> BoxedPluginTuiSurface {
        presentation
            .open_surface_kind("hello-probe", probe_request())
            .await
            .unwrap()
    }

    fn commit_rich_native_hello(
        presentation: &PluginTuiPresentation,
        surface: &mut dyn bcode_plugin_sdk::tui::PluginTuiSurface,
        host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
    ) {
        use bmux_tui::{damage::Damage, geometry::Rect, presentation::PresentationState};
        let area = Rect::new(0, 0, 12, 3);
        presentation.begin_retained_display();
        let state = PresentationState::new(area);
        let mut prepared = state
            .prepare(Damage::Full, |cx| {
                surface.render_with_host(area, cx, None, host);
            })
            .unwrap();
        drop(state);
        assert_eq!(surface.preferred_height(area.width), 3);
        assert_eq!(surface.focused_row_range(area.width), Some(1..2));
        assert!(prepared.cursor().is_some());
        assert!(prepared.focus_scope().is_some());
        assert_eq!(prepared.hits().regions().len(), 1);
        let fragments = prepared.selection().fragments();
        assert_eq!(fragments.len(), 1);
        assert_eq!(fragments[0].source_range, 0.."H界e\u{301}".len());
        let content = fragments[0].content_id.clone();
        presentation
            .configure_retained_prepared(&mut prepared)
            .unwrap();
        assert_eq!(prepared.modal_scopes().len(), 1);
        assert_eq!(
            prepared.selection_text().get(&content).map(String::as_str),
            Some("H界e\u{301}")
        );
        presentation.commit_retained_display(prepared.hits(), prepared.selection());
        assert_eq!(
            presentation.retained_selection_text(&content).as_deref(),
            Some("H界e\u{301}")
        );
    }

    async fn next_native_hello_effect(
        surface: &mut dyn bcode_plugin_sdk::tui::PluginTuiSurface,
        host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
    ) -> serde_json::Value {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                match surface.drain_effects(host).await {
                    PluginTuiAction::Close {
                        outcome: Some(outcome),
                    } => break outcome,
                    PluginTuiAction::None | PluginTuiAction::Redraw => {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                    action => panic!("unexpected hello effect: {action:?}"),
                }
            }
        })
        .await
        .expect("native hello effect must settle without replay or fallback")
    }

    async fn wait_for_native_hello_edit(
        surface: &mut dyn bcode_plugin_sdk::tui::PluginTuiSurface,
    ) -> bcode_plugin_sdk::tui::FocusedTextFieldEditResult {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Some(result) = surface.take_focused_text_field_edit_result() {
                    return result.edit_result;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("admitted edit must produce one terminal result")
    }

    async fn refresh_native_hello_editor(
        presentation: &PluginTuiPresentation,
        surface: &mut dyn bcode_plugin_sdk::tui::PluginTuiSurface,
        host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
    ) {
        // A real resize requests a fresh author projection; never inspect an old local snapshot.
        for width in [13, 12] {
            wait_for_native_hello_projection(
                presentation,
                surface,
                host,
                bmux_tui::geometry::Rect::new(0, 0, width, 3),
            )
            .await;
            // Synchronize the worker's queued Prepare without re-dispatching any edit.
            assert!(matches!(
                surface.drain_effects(host).await,
                PluginTuiAction::None | PluginTuiAction::Redraw
            ));
            // The direct Effects receipt is ordered after Prepare; collect that retained
            // completion before replaying or reading the editor's new source revision.
            let _ = surface.preferred_height(width);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn startup_selected_native_hello_preserves_rich_metadata_effect_and_field_fences() {
        use bcode_plugin_sdk::composer::{ComposerEdit, ComposerTextRange};
        use bcode_plugin_sdk::tui::{FocusedTextFieldEdit, FocusedTextFieldEditResult};
        let artifact = hello_dynamic_library_path();
        let presentation = tokio::task::spawn_blocking(move || {
            selected_native_hello_presentation(artifact).unwrap()
        })
        .await
        .unwrap();
        let mut surface = open_native_hello(&presentation).await;
        assert_eq!(surface.id(), "hello-probe");
        assert_eq!(surface.title(), "Hello portable probe");
        let (redraw, _receiver) = tokio::sync::mpsc::channel(1);
        let host = bcode_plugin_sdk::tui::TokioPluginTuiHost::current(redraw);
        let (updates, incoming) = tokio::sync::mpsc::channel(1);
        surface.attach_updates(incoming);
        updates
            .send(bcode_plugin_sdk::tui::PluginTuiSurfaceUpdate::Resyncing)
            .await
            .unwrap();
        let _ = surface.poll(&host);
        drop(updates);
        let area = bmux_tui::geometry::Rect::new(0, 0, 12, 3);
        wait_for_native_hello_projection(&presentation, surface.as_mut(), &host, area).await;
        assert!(surface.focused_text_field().is_none());
        commit_rich_native_hello(&presentation, surface.as_mut(), &host);
        let expected = surface
            .focused_text_field()
            .expect("displayed actual editor");
        assert_eq!(expected.identity.field_id, "hello.input");
        assert_eq!(expected.document.text, "@src");
        assert!(expected.eligible);
        let edit = FocusedTextFieldEdit {
            edit: ComposerEdit {
                document_id: expected.document.document_id.clone(),
                revision: expected.document.revision,
                range: ComposerTextRange { start: 0, end: 4 },
                expected_text: "@src".to_owned(),
                replacement: "界".to_owned(),
                cursor: "界".len(),
            },
            expected,
        };
        let admitted = surface.apply_focused_text_field_edit_result(&edit, &host);
        assert_eq!(admitted.edit_result, FocusedTextFieldEditResult::Pending);
        assert_eq!(
            wait_for_native_hello_edit(surface.as_mut()).await,
            FocusedTextFieldEditResult::Applied,
        );
        refresh_native_hello_editor(&presentation, surface.as_mut(), &host).await;
        commit_rich_native_hello(&presentation, surface.as_mut(), &host);
        assert_eq!(surface.focused_text_field().unwrap().document.text, "界");
        assert_eq!(
            surface
                .apply_focused_text_field_edit_result(&edit, &host)
                .edit_result,
            FocusedTextFieldEditResult::Pending,
        );
        assert!(matches!(
            wait_for_native_hello_edit(surface.as_mut()).await,
            FocusedTextFieldEditResult::Rejected(_),
        ));
        // Input is fenced to the revision actually displayed: the author rejects
        // input naming a revision it has already superseded. Present the current
        // projection before the next key, as the host's frame loop does, rather
        // than racing the worker's periodic Prepare.
        refresh_native_hello_editor(&presentation, surface.as_mut(), &host).await;
        commit_rich_native_hello(&presentation, surface.as_mut(), &host);
        surface.handle_event_result(&native_hello_key('e'), &host);
        assert_eq!(
            next_native_hello_effect(surface.as_mut(), &host).await,
            serde_json::json!({"kind":"hello.effect", "sequence":1})
        );
        assert_eq!(surface.drain_effects(&host).await, PluginTuiAction::None);
        presentation.fail_retained_display();
        assert!(surface.focused_text_field().is_none());
        assert!(matches!(
            surface
                .apply_focused_text_field_edit_result(&edit, &host)
                .edit_result,
            FocusedTextFieldEditResult::Rejected(_)
        ));
        surface.focused_text_field_event(&native_hello_key('e'), &host);
        assert_eq!(surface.drain_effects(&host).await, PluginTuiAction::None);
        drop(presentation);
    }

    /// Make the native producer prepare a newer revision without displaying it.
    fn supersede_native_hello(
        surface: &mut dyn bcode_plugin_sdk::tui::PluginTuiSurface,
        host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
        width: u16,
    ) {
        let area = bmux_tui::geometry::Rect::new(0, 0, width, 3);
        let mut buffer = bmux_tui::buffer::Buffer::empty(area);
        let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
        surface.render_slice_with_host(
            3,
            0,
            area,
            &mut bmux_tui::paint::PaintCx::new(&mut frame),
            host,
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn startup_selected_native_hello_replays_keys_across_revision_bumps() {
        use bcode_plugin_sdk::composer::{ComposerEdit, ComposerTextRange};
        use bcode_plugin_sdk::tui::{FocusedTextFieldEdit, FocusedTextFieldEditResult};
        let artifact = hello_dynamic_library_path();
        let presentation = tokio::task::spawn_blocking(move || {
            selected_native_hello_presentation(artifact).unwrap()
        })
        .await
        .unwrap();
        let mut surface = open_native_hello(&presentation).await;
        let (redraw, _receiver) = tokio::sync::mpsc::channel(1);
        let host = bcode_plugin_sdk::tui::TokioPluginTuiHost::current(redraw);
        let area = bmux_tui::geometry::Rect::new(0, 0, 12, 3);
        wait_for_native_hello_projection(&presentation, surface.as_mut(), &host, area).await;
        commit_rich_native_hello(&presentation, surface.as_mut(), &host);
        let expected = surface
            .focused_text_field()
            .expect("displayed actual editor");
        // The producer advances to a revision the host has collected but not displayed.
        wait_for_native_hello_projection(
            &presentation,
            surface.as_mut(),
            &host,
            bmux_tui::geometry::Rect::new(0, 0, 13, 3),
        )
        .await;
        assert!(matches!(
            surface.drain_effects(&host).await,
            PluginTuiAction::None | PluginTuiAction::Redraw
        ));
        // A field edit fenced to the superseded snapshot still rejects; it is never replayed.
        let edit = FocusedTextFieldEdit {
            edit: ComposerEdit {
                document_id: expected.document.document_id.clone(),
                revision: expected.document.revision,
                range: ComposerTextRange { start: 0, end: 4 },
                expected_text: "@src".to_owned(),
                replacement: "界".to_owned(),
                cursor: "界".len(),
            },
            expected,
        };
        assert!(matches!(
            surface
                .apply_focused_text_field_edit_result(&edit, &host)
                .edit_result,
            FocusedTextFieldEditResult::Rejected(_)
        ));
        // Plain keys pressed against the displayed, superseded revision are re-delivered
        // against the current one, each exactly once and in order.
        surface.handle_event_result(&native_hello_key('e'), &host);
        assert_eq!(
            next_native_hello_effect(surface.as_mut(), &host).await,
            serde_json::json!({"kind":"hello.effect", "sequence":1})
        );
        // Display the current projection, then supersede it again with keys in flight on
        // both sides of the bump. Undisplayed revisions stay within the retained host's
        // pending-publication bound.
        refresh_native_hello_editor(&presentation, surface.as_mut(), &host).await;
        commit_rich_native_hello(&presentation, surface.as_mut(), &host);
        surface.handle_event_result(&native_hello_key('e'), &host);
        supersede_native_hello(surface.as_mut(), &host, 14);
        surface.handle_event_result(&native_hello_key('e'), &host);
        for sequence in 2..=3 {
            assert_eq!(
                next_native_hello_effect(surface.as_mut(), &host).await,
                serde_json::json!({"kind":"hello.effect", "sequence":sequence})
            );
        }
        assert_eq!(surface.drain_effects(&host).await, PluginTuiAction::None);
        presentation.fail_retained_display();
        drop(presentation);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn startup_selected_native_hello_focus_toggle_revokes_field_snapshot() {
        let artifact = hello_dynamic_library_path();
        let presentation = tokio::task::spawn_blocking(move || {
            selected_native_hello_presentation(artifact).unwrap()
        })
        .await
        .unwrap();
        let mut surface = open_native_hello(&presentation).await;
        let (redraw, _receiver) = tokio::sync::mpsc::channel(1);
        let host = bcode_plugin_sdk::tui::TokioPluginTuiHost::current(redraw);
        let area = bmux_tui::geometry::Rect::new(0, 0, 12, 3);
        wait_for_native_hello_projection(&presentation, surface.as_mut(), &host, area).await;
        commit_rich_native_hello(&presentation, surface.as_mut(), &host);
        let original = surface.focused_text_field().unwrap();
        // Use the actual focused-input path; ignored editor events fall through exactly once.
        surface.focused_text_field_event(&native_hello_key('f'), &host);
        let _ = surface.drain_effects(&host).await;
        refresh_native_hello_editor(&presentation, surface.as_mut(), &host).await;
        presentation.begin_retained_display();
        let mut buffer = bmux_tui::buffer::Buffer::empty(area);
        {
            let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
            surface.render_with_host(
                area,
                &mut bmux_tui::paint::PaintCx::new(&mut frame),
                None,
                &host,
            );
            assert!(frame.cursor().is_none());
            presentation.commit_retained_display(frame.hits(), frame.selection());
        }
        assert!(surface.focused_text_field().is_none());
        assert_eq!(surface.focused_row_range(area.width), None);
        surface.handle_event_result(&native_hello_key('f'), &host);
        let _ = surface.drain_effects(&host).await;
        refresh_native_hello_editor(&presentation, surface.as_mut(), &host).await;
        commit_rich_native_hello(&presentation, surface.as_mut(), &host);
        let restored = surface.focused_text_field().unwrap();
        assert_eq!(restored.identity, original.identity);
        assert!(restored.generation > original.generation);
        presentation.fail_retained_display();
        drop(presentation);
        assert!(surface.focused_text_field().is_none());
    }

    #[derive(Clone)]
    struct NativeHelloCallbackHost {
        denied: bool,
        lookups: Arc<AtomicU64>,
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    impl bcode_plugin_sdk::tui::PluginTuiHost for NativeHelloCallbackHost {
        fn retained_product_host(&self) -> Option<Arc<dyn bcode_plugin_sdk::tui::PluginTuiHost>> {
            Some(Arc::new(self.clone()))
        }
        fn spawn(&self, _: bcode_plugin_sdk::tui::PluginTask) {
            panic!("hello lookup does not spawn host work");
        }
        fn spawn_blocking(&self, _: Box<dyn FnOnce() + Send + 'static>) {
            panic!("hello lookup does not spawn blocking work");
        }
        fn request_redraw(&self) {}
        fn session_working_document(
            &self,
            request: bcode_session_models::SessionWorkingDocumentRequest,
        ) -> bcode_plugin_sdk::tui::PluginWorkingDocumentFuture {
            assert_eq!(request.scope_id, "parity");
            self.lookups.fetch_add(1, Ordering::AcqRel);
            let denied = self.denied;
            let started = self.started.clone();
            let release = self.release.clone();
            Box::pin(async move {
                started.notify_one();
                release.notified().await;
                if denied {
                    Err(bcode_plugin_sdk::tui::PluginTuiHostError::PermissionDenied(
                        "fixture lookup denied".to_owned(),
                    ))
                } else {
                    Ok(None)
                }
            })
        }
    }

    async fn exercise_native_hello_callback(denied: bool, status: &str) {
        let artifact = hello_dynamic_library_path();
        let presentation = tokio::task::spawn_blocking(move || {
            selected_native_hello_presentation(artifact).unwrap()
        })
        .await
        .unwrap();
        let mut surface = open_native_hello(&presentation).await;
        let host = NativeHelloCallbackHost {
            denied,
            lookups: Arc::new(AtomicU64::new(0)),
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        };
        let area = bmux_tui::geometry::Rect::new(0, 0, 12, 3);
        wait_for_native_hello_projection(&presentation, surface.as_mut(), &host, area).await;
        commit_rich_native_hello(&presentation, surface.as_mut(), &host);
        surface.handle_event_result(&native_hello_key('w'), &host);
        surface.handle_event_result(&native_hello_key('w'), &host);
        let (outcome, ()) =
            tokio::join!(next_native_hello_effect(surface.as_mut(), &host), async {
                tokio::time::timeout(std::time::Duration::from_secs(3), host.started.notified())
                    .await
                    .expect("actual retained callback must be admitted");
                assert_eq!(host.lookups.load(Ordering::Acquire), 1);
                tokio::task::yield_now().await;
                host.release.notify_one();
            },);
        // These expectations deliberately require authority to survive Input -> Effects.
        // Unsupported native retained callbacks must fail acceptance, not skip or use a mock port.
        assert_eq!(
            outcome,
            serde_json::json!({
                "kind":"hello.callback", "sequence":1, "status":status,
            })
        );
        assert_eq!(host.lookups.load(Ordering::Acquire), 1);
        assert_eq!(surface.drain_effects(&host).await, PluginTuiAction::None);
        presentation.fail_retained_display();
        surface.handle_event_result(&native_hello_key('w'), &host);
        assert_eq!(surface.drain_effects(&host).await, PluginTuiAction::None);
        assert_eq!(host.lookups.load(Ordering::Acquire), 1);
        // Until the compositor-to-author receipt handshake is integrated, cleanup must
        // retain the selected owner rather than silently acknowledge callback outcomes.
        let instance = presentation
            .frontend_instances
            .lock()
            .unwrap()
            .pop()
            .unwrap();
        drop(presentation);
        assert!(
            tokio::task::spawn_blocking(move || instance.deactivate().is_err())
                .await
                .unwrap(),
            "unacknowledged callback outcomes must block retirement"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn startup_selected_native_hello_retained_callback_allow_acceptance() {
        exercise_native_hello_callback(false, "not_found").await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn startup_selected_native_hello_retained_callback_denial_acceptance() {
        exercise_native_hello_callback(true, "permission_denied").await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn startup_selected_invalid_native_hello_is_left_out_without_static_fallback() {
        let selected = hello_dynamic_library_path().join("not-a-native-library");
        let presentation =
            tokio::task::spawn_blocking(move || selected_native_hello_presentation(selected))
                .await
                .unwrap()
                .unwrap();
        let registry = presentation.registry("example.hello").is_some();
        let left_out = presentation.left_out_frontends().to_vec();
        let request = || PluginTuiSurfaceOpenRequest {
            instance_id: "left-out".to_owned(),
            repo_path: None,
            session_id: None,
            target: None,
            options: serde_json::Value::Null,
        };
        let opened = [
            presentation
                .open_surface("example.hello", "hello-probe", request())
                .await,
            presentation
                .open_surface_kind("hello-probe", request())
                .await,
        ];
        drop(presentation);
        assert!(!registry);
        let [left_out] = left_out.as_slice() else {
            panic!("the invalid frontend is left out: {left_out:?}")
        };
        assert_eq!(left_out.plugin_id, "example.hello");
        assert!(matches!(
            left_out.reason,
            bcode_plugin_sdk::definition::FrontendLeftOutReason::LoadFailed { .. }
        ));
        let message = left_out.to_string();
        for opened in opened {
            let error = opened.err().expect("a left out frontend opens nothing");
            assert!(error.to_string().contains(&message), "{error}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_left_out_frontend_keeps_the_commands_of_its_backend() {
        let presentation = tokio::task::spawn_blocking(|| {
            let artifact = std::env::var_os("BCODE_METRICS_BACKEND_ARTIFACT").expect(
                "BCODE_METRICS_BACKEND_ARTIFACT selects the packaged metrics backend; package it with `python3 scripts/package-plugin-fixtures.py` (cargo nextest runs it)",
            );
            let manifest = bcode_plugin::read_registered_plugin(
                &std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../../plugins/metrics-plugin/bcode-plugin.toml"),
            )
            .unwrap()
            .manifest;
            let runtime = PluginHost::load_native_backend_components(vec![(
                manifest,
                artifact.into(),
                super::fixture::config("bcode.metrics"),
            )])
            .unwrap();
            let mut presentation = PluginTuiPresentation::with_runtime_config(
                runtime.into(),
                bcode_config::TuiVisualAdapterConfig::default(),
            );
            presentation.left_out_frontends =
                vec![bcode_plugin_sdk::definition::LeftOutFrontend {
                    plugin_id: "bcode.metrics".to_owned(),
                    reason: load_failed(&"too old"),
                    bundled: false,
                }];
            presentation
        })
        .await
        .unwrap();
        let of_backend = presentation_commands(&presentation, "bcode.metrics")
            .into_iter()
            .map(|command| presentation.invoke_frontend_command("bcode.metrics", &command))
            .collect::<Vec<_>>();
        let of_frontend = presentation.invoke_frontend_command("bcode.metrics", "frontend.only");
        drop(presentation);
        // The backend's commands still run in the daemon.
        assert!(of_backend.iter().all(Option::is_none), "{of_backend:?}");
        let error = of_frontend.unwrap().unwrap_err();
        assert!(error.contains("too old"), "{error}");
    }

    /// Palette commands the plugin's backend contributes.
    fn presentation_commands(presentation: &PluginTuiPresentation, plugin_id: &str) -> Vec<String> {
        let PresentationPluginBackend(runtime) = &presentation.backend;
        let commands = runtime
            .registered_command_contributions(&bcode_command::CommandSurface::Palette)
            .into_iter()
            .filter_map(|contribution| match contribution.action {
                bcode_command::CommandAction::Plugin {
                    plugin_id: owner,
                    command_id,
                } if owner == plugin_id => Some(command_id),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            commands.iter().len() > 0,
            "the fixture contributes commands"
        );
        commands
    }

    fn hello_backend_presentation() -> PluginTuiPresentation {
        let artifact = std::env::var_os("BCODE_HELLO_BACKEND_ARTIFACT")
            .map(std::path::PathBuf::from)
            .expect("BCODE_HELLO_BACKEND_ARTIFACT selects the packaged hello backend; package it with `python3 scripts/package-plugin-fixtures.py` (cargo nextest runs it)");
        assert!(
            artifact.is_absolute() && artifact.is_file(),
            "BCODE_HELLO_BACKEND_ARTIFACT must select an existing absolute packaged backend"
        );
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/hello-plugin");
        let plugin = bcode_plugin::read_registered_plugin(&root.join("bcode-plugin.toml"))
            .expect("read canonical hello product declaration");
        // Artifact selection is deployment data; the discovered declaration remains exact,
        // matching the declaration embedded by the shared author packaging path.
        let runtime: PluginRuntimeHost = PluginHost::load_native_backend_components(vec![(
            plugin.manifest,
            artifact,
            super::fixture::config("example.hello"),
        )])
        .expect("admit the selected packaged backend without rewriting its declaration")
        .into();
        PluginTuiPresentation::with_runtime_config(
            runtime,
            bcode_config::TuiVisualAdapterConfig::default(),
        )
    }

    #[test]
    fn presentation_configuration_updates_retained_registry_and_invalidates_once() {
        use bcode_plugin_sdk::tui::{
            PluginTuiPresentationConfiguration, PluginTuiVisualAdapter,
            PluginTuiVisualRenderContext,
        };
        struct ConfigAdapter(Arc<Mutex<Vec<serde_json::Value>>>);
        impl PluginTuiVisualAdapter for ConfigAdapter {
            fn supports(&self, _kind: &str) -> bool {
                true
            }
            fn rows(
                &self,
                _kind: &str,
                _payload: &serde_json::Value,
                _context: &PluginTuiVisualRenderContext,
            ) -> Vec<bmux_tui::prelude::Line> {
                Vec::new()
            }
            fn configure(
                &self,
                configuration: &PluginTuiPresentationConfiguration,
            ) -> Result<(), String> {
                if configuration.config.get("reject").is_some() {
                    return Err("private diagnostic".to_owned());
                }
                self.0.lock().unwrap().push(configuration.config.clone());
                Ok(())
            }
        }
        let presentation = test_presentation();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut registry = PluginTuiRegistry::default();
        registry.register_visual_adapter(["test"], Box::new(ConfigAdapter(Arc::clone(&calls))));
        presentation.install_registry_for_test("test", registry);
        presentation.install_registry_for_test("unrelated", PluginTuiRegistry::default());
        let retained = presentation.registry("test").unwrap();
        let revision = presentation.revision();
        let configuration = PluginTuiPresentationConfiguration {
            version: 1,
            config: serde_json::json!({"enabled": false}),
        };
        assert!(presentation.configure(configuration.clone()).unwrap());
        assert_eq!(presentation.revision(), revision + 1);
        assert!(!presentation.configure(configuration).unwrap());
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert!(registry_ptr_eq(
            &retained,
            &presentation.registry("test").unwrap()
        ));
        assert!(
            presentation
                .configure(PluginTuiPresentationConfiguration {
                    version: 2,
                    config: serde_json::json!({})
                })
                .is_err()
        );
        assert_eq!(presentation.revision(), revision + 1);
        let error = presentation
            .configure(PluginTuiPresentationConfiguration {
                version: 1,
                config: serde_json::json!({"reject": true}),
            })
            .unwrap_err();
        assert!(!error.contains("private diagnostic"));
        assert!(presentation.registry("test").is_none());
        assert!(presentation.registry("unrelated").is_some());
        assert!(
            presentation
                .configure(PluginTuiPresentationConfiguration::default())
                .unwrap()
        );
        assert!(registry_ptr_eq(
            &retained,
            &presentation.registry("test").unwrap()
        ));
        drop(presentation);
    }

    #[derive(Default)]
    struct StatefulTestAdapter {
        bytes: Mutex<Vec<u8>>,
        chunks: Mutex<Vec<(String, String, u64, u64)>>,
    }

    impl bcode_plugin_sdk::tui::PluginTuiVisualAdapter for StatefulTestAdapter {
        fn supports(&self, kind: &str) -> bool {
            kind == "bcode.shell.run"
        }

        fn artifact_references(&self) -> Vec<bcode_plugin_sdk::tui::PluginTuiArtifactReferences> {
            vec![bcode_plugin_sdk::tui::PluginTuiArtifactReferences {
                kinds: vec!["bcode.shell.run".to_owned()],
                keys: vec!["shell_recording".to_owned()],
                media_type: "application/x-bcode-shell-recording".to_owned(),
            }]
        }

        fn artifact_chunk(&self, chunk: &PluginTuiArtifactChunk) -> Result<(), String> {
            self.bytes
                .lock()
                .map_err(|_| "test adapter state poisoned".to_owned())?
                .extend_from_slice(&chunk.bytes);
            self.chunks
                .lock()
                .map_err(|_| "test adapter chunk state poisoned".to_owned())?
                .push((
                    chunk.artifact_id.clone(),
                    chunk.reference_key.clone(),
                    chunk.offset,
                    chunk.revision,
                ));
            Ok(())
        }

        fn rows(
            &self,
            _kind: &str,
            _payload: &serde_json::Value,
            _context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
        ) -> Vec<Line> {
            let text = self
                .bytes
                .lock()
                .map_or_default(|bytes| String::from_utf8_lossy(&bytes).into_owned());
            vec![Line::from(text)]
        }
    }

    #[test]
    fn rejected_native_recording_is_visible_and_invalidates_layout() {
        let presentation = test_presentation();
        let result = presentation.deliver_artifact_chunk(&PluginTuiArtifactChunk {
            tool_call_id: "broken".to_owned(),
            artifact_id: "artifact".to_owned(),
            reference_key: "shell_recording".to_owned(),
            producer_plugin_id: "bcode.shell".to_owned(),
            schema: "bcode.shell.run".to_owned(),
            schema_version: 1,
            content_type: Some("application/x-bcode-shell-recording; version=3".to_owned()),
            offset: 0,
            total_bytes: 32,
            revision: 1,
            finalized: true,
            bytes: vec![0; 32],
        });
        assert!(result.is_err());
        assert!(presentation.drain_dirty_visuals().contains("broken"));
        let context = bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
            100,
            bcode_plugin_sdk::tui::PluginTuiDiffLayout::Unified,
            None,
        );
        let visual = presentation
            .routed_visual(
                "broken",
                "broken",
                "bcode.shell.run",
                1,
                Some("bcode.shell"),
                &serde_json::json!({"mode":"terminal"}),
                &context,
                None,
            )
            .expect("visual");
        assert!(routed_text(&visual).contains("Artifact replay failed"));
        let revision = presentation.visual_revision("broken");
        presentation.clear_artifact_failure("broken");
        assert!(presentation.visual_revision("broken") > revision);
        assert!(presentation.drain_dirty_visuals().contains("broken"));
        let recovered = presentation
            .routed_visual(
                "broken",
                "broken",
                "bcode.shell.run",
                1,
                Some("bcode.shell"),
                &serde_json::json!({"mode":"terminal"}),
                &context,
                None,
            )
            .expect("recovered visual");
        drop(presentation);
        assert!(!routed_text(&recovered).contains("Artifact replay failed"));
    }

    #[test]
    fn unadvertised_composer_adapter_cannot_activate_and_registry_lifetimes_are_distinct() {
        struct Topics;
        impl bcode_plugin_sdk::composer::PluginComposerContributor for Topics {
            fn kind(&self) -> &'static str {
                "example.topic"
            }
            fn activate(
                &self,
                document: &bcode_plugin_sdk::composer::ComposerDocument,
            ) -> Option<bcode_plugin_sdk::composer::ComposerActivation> {
                Some(bcode_plugin_sdk::composer::ComposerActivation {
                    range: bcode_plugin_sdk::composer::ComposerTextRange {
                        start: 0,
                        end: document.text.len(),
                    },
                    query: document.text.clone(),
                })
            }
        }
        let mut registry = PluginTuiRegistry::default();
        registry
            .register_composer_contributor(Box::new(Topics))
            .unwrap();
        let presentation = shell_presentation_with(registry);
        let document = bcode_plugin_sdk::composer::ComposerDocument {
            document_id: "fake-document".into(),
            revision: 0,
            text: "#topic".into(),
            cursor: 6,
            selection: None,
        };
        // A native adapter alone is not an enabled manifest contribution.
        assert_eq!(
            presentation.activate_composer(&document),
            composer::ComposerActivationState::None
        );
        let replacement = test_presentation();
        assert_ne!(
            presentation.composer_identity(),
            replacement.composer_identity()
        );
        drop(presentation);
        assert_eq!(
            replacement.activate_composer(&document),
            composer::ComposerActivationState::None
        );
        drop(replacement);
    }

    fn shell_plugin() -> StaticBundledPlugin {
        StaticBundledPlugin::from_definition(
            include_str!("../../../plugins/shell-plugin/bcode-plugin.toml"),
            bcode_shell_plugin::plugin_definition,
        )
    }

    fn test_presentation() -> PluginTuiPresentation {
        super::fixture::presentation(&[shell_plugin()])
    }

    /// The shell plugin's backend with `registry` instead of its own frontend.
    fn shell_presentation_with(registry: PluginTuiRegistry) -> PluginTuiPresentation {
        PluginTuiPresentation::with_runtime_config_and_registries(
            super::fixture::runtime(
                &bcode_plugin::PluginSelection::all_enabled(),
                &[shell_plugin()],
            )
            .expect("load shell plugin"),
            bcode_config::TuiVisualAdapterConfig::default(),
            BTreeMap::from([("bcode.shell".to_owned(), Arc::new(registry))]),
        )
        .expect("shell presentation")
    }

    fn deliver_shell_recording_commit(
        presentation: &PluginTuiPresentation,
        commit: &bcode_shell_plugin::recording::ShellRecordingCommit,
        previous_bytes: u64,
        revision: u64,
    ) -> u64 {
        let mut bytes = std::fs::read(&commit.path).expect("recording prefix");
        bytes.truncate(usize::try_from(commit.committed_bytes).expect("committed length"));
        bytes.drain(..usize::try_from(previous_bytes).expect("offset"));
        assert_eq!(
            presentation
                .deliver_artifact_chunk(&PluginTuiArtifactChunk {
                    tool_call_id: "shell-call".to_owned(),
                    artifact_id: "shell-artifact".to_owned(),
                    reference_key: "shell_recording".to_owned(),
                    producer_plugin_id: "bcode.shell".to_owned(),
                    schema: "bcode.shell.run".to_owned(),
                    schema_version: 1,
                    content_type: Some(
                        "application/x-bcode-shell-recording; version=3".to_owned(),
                    ),
                    offset: previous_bytes,
                    total_bytes: commit.committed_bytes,
                    revision,
                    finalized: commit.finalized,
                    bytes,
                })
                .expect("deliver growing artifact chunk"),
 ArtifactDelivery::Taken);
        assert_eq!(presentation.visual_revision("shell-call"), revision);
        assert_eq!(
            presentation.drain_dirty_visuals(),
            BTreeSet::from(["shell-call".to_owned()])
        );
        commit.committed_bytes
    }

    #[test]
    fn dirty_visual_drain_is_bounded_and_retains_overflow_for_next_tick() {
        let presentation = test_presentation();
        for index in 0..100 {
            presentation.bump_visual_revision_for_test(&format!("call-{index:03}"));
        }
        let first = presentation.drain_dirty_visuals_bounded(64);
        assert_eq!(first.len(), 64);
        assert_eq!(first.first().map(String::as_str), Some("call-000"));
        assert_eq!(first.last().map(String::as_str), Some("call-063"));
        let second = presentation.drain_dirty_visuals_bounded(64);
        assert_eq!(second.len(), 36);
        assert_eq!(second.first().map(String::as_str), Some("call-064"));
        assert_eq!(second.last().map(String::as_str), Some("call-099"));
        assert!(presentation.drain_dirty_visuals_bounded(64).is_empty());
        drop(presentation);
    }

    #[test]
    fn git_contribution_schema_routes_through_platform_registry() {
        let bundled = [StaticBundledPlugin::from_definition(
            include_str!("../../../plugins/git-plugin/bcode-plugin.toml"),
            bcode_git_plugin::plugin_definition,
        )];
        let presentation = super::fixture::presentation(&bundled);
        let route = presentation
            .visual_route("bcode.git.clone_request", 1, Some("bcode.git"))
            .expect("Git contribution route");
        assert_eq!(route.plugin_id, "bcode.git");
        let registry = presentation.registry("bcode.git").expect("Git registry");
        // The borrowed registry must not outlive its selected presentation owner.
        let rows = registry
            .render_visual(
                &route.adapter_id,
                "bcode.git.clone_request",
                &serde_json::json!({
                    "url": "https://github.com/bmorphism/bcode",
                    "ref": "main"
                }),
                &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                    80,
                    bcode_plugin_sdk::tui::PluginTuiDiffLayout::Unified,
                    None,
                ),
                None,
            )
            .map(|visual| visual.projection.rows)
            .expect("Git contribution rows");
        drop(registry);
        drop(presentation);
        let rendered = rows
            .iter()
            .flat_map(|line| &line.spans)
            .map(|span| span.content.as_str())
            .collect::<String>();
        assert!(rendered.contains("github.com/bmorphism/bcode"));
        assert!(rendered.contains("main"));
    }

    #[test]
    fn growing_shell_artifact_advances_only_owner_revision() {
        let presentation = test_presentation();
        let producer = "bcode.shell";
        let schema = "bcode.shell.run";
        let reference_key = "shell_recording";
        let content_type = "application/x-bcode-shell-recording; version=3";
        assert!(presentation.accepts_artifact_reference(
            producer,
            schema,
            1,
            reference_key,
            Some(content_type),
        ));
        let directory = tempfile::tempdir().expect("recording temp dir");
        let path = directory.path().join("growing.bcsr");
        let (commit_sender, commit_receiver) = std::sync::mpsc::channel();
        let observer: bcode_shell_plugin::recording::ShellRecordingCommitObserver =
            Arc::new(move |commit| {
                let _ = commit_sender.send(commit);
            });
        let mut writer =
            bcode_shell_plugin::recording::AsyncShellRecordingWriter::create_with_observer(
                &path,
                80,
                24,
                Some(observer),
            )
            .expect("recording writer");
        let mut previous_bytes = deliver_shell_recording_commit(
            &presentation,
            &commit_receiver
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("initial recording commit"),
            0,
            1,
        );
        let mut delivered_revisions = 1_u64;
        for revision in 1..=32 {
            writer
                .write_output_with(
                    revision,
                    format!("raw-{revision}\n").as_bytes(),
                    Some(format!("rendered-{revision}\r\n").as_bytes()),
                    || {},
                )
                .expect("recording output");
            delivered_revisions = delivered_revisions.saturating_add(1);
            previous_bytes = deliver_shell_recording_commit(
                &presentation,
                &commit_receiver
                    .recv_timeout(std::time::Duration::from_secs(1))
                    .expect("growing recording commit"),
                previous_bytes,
                delivered_revisions,
            );
        }
        writer
            .finish(33, Some(0), None, false, false)
            .expect("finish recording");
        delivered_revisions = delivered_revisions.saturating_add(1);
        let final_commit = commit_receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("final recording commit");
        assert!(final_commit.finalized);
        let _final_bytes = deliver_shell_recording_commit(
            &presentation,
            &final_commit,
            previous_bytes,
            delivered_revisions,
        );
        assert_eq!(presentation.visual_revision("other-call"), 0);
        assert_eq!(
            presentation.drain_timings().len(),
            usize::try_from(delivered_revisions).expect("revisions")
        );
        drop(presentation);
    }

    #[test]
    fn artifact_delivery_routes_only_supported_references_and_invalidates_the_owner() {
        let mut registry = PluginTuiRegistry::default();
        registry.register_visual_adapter(
            ["shell-run-terminal-card"],
            Box::new(StatefulTestAdapter::default()),
        );
        let presentation = shell_presentation_with(registry);

        assert!(presentation.accepts_artifact_reference(
            "bcode.shell",
            "bcode.shell.run",
            1,
            "shell_recording",
            Some("application/x-bcode-shell-recording; version=3"),
        ));
        assert!(!presentation.accepts_artifact_reference(
            "bcode.shell",
            "bcode.shell.run",
            1,
            "clean_output",
            Some("text/plain"),
        ));
        assert!(!presentation.accepts_artifact_reference(
            "bcode.shell",
            "bcode.shell.run",
            1,
            "shell_recording",
            Some("text/plain"),
        ));

        assert_eq!(
            presentation
                .deliver_artifact_chunk(&PluginTuiArtifactChunk {
                    tool_call_id: "call-owner".to_owned(),
                    artifact_id: "artifact-owner".to_owned(),
                    reference_key: "shell_recording".to_owned(),
                    producer_plugin_id: "bcode.shell".to_owned(),
                    schema: "bcode.shell.run".to_owned(),
                    schema_version: 1,
                    content_type: Some(
                        "application/x-bcode-shell-recording; version=3".to_owned(),
                    ),
                    offset: 0,
                    total_bytes: 3,
                    revision: 7,
                    finalized: false,
                    bytes: b"abc".to_vec(),
                })
                .expect("deliver owned artifact chunk"),
 ArtifactDelivery::Taken);
        assert_eq!(presentation.visual_revision("call-owner"), 1);
        assert_eq!(presentation.visual_revision("call-other"), 0);
        assert_eq!(
            presentation.drain_dirty_visuals(),
            BTreeSet::from(["call-owner".to_owned()])
        );
        drop(presentation);
    }

    #[test]
    fn presentation_retains_one_registry_for_delivery_and_rendering() {
        let presentation = test_presentation();
        assert!(presentation.accepts_artifact_reference(
            "bcode.shell",
            "bcode.shell.run",
            1,
            "shell_recording",
            Some("application/x-bcode-shell-recording; version=3"),
        ));
        assert!(!presentation.accepts_artifact_reference(
            "bcode.shell",
            "bcode.shell.run",
            1,
            "clean_output",
            Some("text/plain; charset=utf-8"),
        ));
        drop(presentation);
        let mut registry = PluginTuiRegistry::default();
        registry.register_visual_adapter(
            ["shell-run-terminal-card"],
            Box::new(StatefulTestAdapter::default()),
        );
        let presentation = shell_presentation_with(registry);

        let first = presentation.registry("bcode.shell").expect("registry");
        assert_eq!(presentation.revision(), 0);
        assert_eq!(
            presentation
                .deliver_artifact_chunk(&PluginTuiArtifactChunk {
                    tool_call_id: "call".to_owned(),
                    artifact_id: "artifact".to_owned(),
                    reference_key: "reference".to_owned(),
                    producer_plugin_id: "bcode.shell".to_owned(),
                    schema: "bcode.shell.run".to_owned(),
                    schema_version: 1,
                    content_type: None,
                    offset: 0,
                    total_bytes: 3,
                    revision: 1,
                    finalized: false,
                    bytes: b"abc".to_vec(),
                })
                .expect("deliver artifact chunk"),
            ArtifactDelivery::Taken
        );
        assert_eq!(presentation.revision(), 0);
        assert_eq!(presentation.visual_revision("call"), 1);
        assert_eq!(presentation.visual_revision("other-call"), 0);
        assert_eq!(
            presentation.drain_dirty_visuals(),
            BTreeSet::from(["call".to_owned()])
        );

        let second = presentation.registry("bcode.shell").expect("registry");
        // Retained adapter state is accessed only while its presentation owner is alive.
        assert!(registry_ptr_eq(&first, &second));
        let rows = second
            .render_visual(
                "shell-run-terminal-card",
                "bcode.shell.run",
                &serde_json::Value::Null,
                &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                    80,
                    bcode_plugin_sdk::tui::PluginTuiDiffLayout::Unified,
                    None,
                ),
                None,
            )
            .map(|visual| visual.projection.rows)
            .expect("stateful adapter rows");
        drop(second);
        drop(first);
        drop(presentation);
        assert_eq!(rows[0].spans[0].content, "abc");
    }
}
