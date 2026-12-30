//! Generic standalone startup for registered plugin TUI surfaces.
//!
//! Any bundled plugin that declares a TUI surface kind in its manifest and registers a factory
//! for it can be opened as a full-screen startup surface: the host finds the plugin that owns the
//! surface kind from the installed plugins' manifests, loads the plugins once, opens the surface
//! with the caller's options, and runs it until it closes. Nothing here knows what a surface does.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

use bmux_tui::terminal::Terminal;

use crate::TuiError;

/// The surface to open as the whole screen.
pub struct StartupSurface {
    /// The plugin that owns it, or `None` for the one installed plugin that declares its kind.
    pub plugin_id: Option<String>,
    /// Surface kind a plugin manifest declares.
    pub surface_kind: String,
    /// Caller-scoped identity of the opened surface.
    pub instance_id: String,
    /// Repository the surface opens for.
    pub repo_path: PathBuf,
    /// Options the surface interprets.
    pub options: serde_json::Value,
}

/// An opened plugin surface and the loaded plugins it runs on.
pub struct PreparedPluginSurface {
    plugin_id: String,
    surface: bcode_plugin_sdk::tui::BoxedPluginTuiSurface,
    presentation: crate::runtime::PreparedPresentation,
}

impl PreparedPluginSurface {
    /// Plugin that owns the opened surface.
    #[must_use]
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }
}

/// The plugin among `plugin_ids` that declares `surface_kind` (per `declares`), when exactly
/// one does.
///
/// # Errors
///
/// * `unsupported_startup_surface` when no plugin declares the kind.
/// * `ambiguous_startup_surface` when more than one plugin declares it.
pub fn owning_plugin(
    plugin_ids: &[String],
    surface_kind: &str,
    declares: impl Fn(&str) -> bool,
) -> Result<String, TuiError> {
    let mut owners = plugin_ids.iter().filter(|plugin_id| declares(plugin_id));
    let Some(owner) = owners.next() else {
        return Err(TuiError::PluginService {
            code: "unsupported_startup_surface".to_owned(),
            message: format!(
                "plugin surface `{surface_kind}` cannot be opened as a startup surface"
            ),
        });
    };
    if let Some(other) = owners.next() {
        return Err(TuiError::PluginService {
            code: "ambiguous_startup_surface".to_owned(),
            message: format!(
                "plugin surface `{surface_kind}` is declared by both `{owner}` and `{other}`"
            ),
        });
    }
    Ok(owner.clone())
}

/// Plugin-defined options as the JSON object handed to the surface factory. Values stay
/// strings; the surface interprets them.
#[must_use]
pub fn open_options(options: BTreeMap<String, String>) -> serde_json::Value {
    serde_json::Value::Object(
        options
            .into_iter()
            .map(|(key, value)| (key, serde_json::Value::String(value)))
            .collect(),
    )
}

/// The one plugin that declares `surface_kind`, among every installed plugin and
/// `static_plugins`, whatever the configuration selects. Loads no plugin.
fn installed_owner(
    surface_kind: &str,
    static_plugins: &[bcode_plugin::StaticBundledPlugin],
) -> Result<String, TuiError> {
    let declared = bcode_plugin_config::discover_plugins()
        .and_then(|discovered| {
            bcode_plugin::selected_plugin_manifests(
                &bcode_plugin::PluginSelection::all_enabled(),
                discovered,
                static_plugins,
            )
        })
        .map_err(|error| load_error(&error))?
        .manifests
        .into_iter()
        .filter(|manifest| {
            manifest
                .tui_surfaces
                .iter()
                .any(|surface| surface.kind == surface_kind)
        })
        .map(|manifest| manifest.id)
        .collect::<Vec<_>>();
    owning_plugin(&declared, surface_kind, |_| true)
}

fn load_error(error: &bcode_plugin::PluginLoadError) -> TuiError {
    TuiError::PluginService {
        code: "plugin_runtime_load_failed".to_owned(),
        message: error.to_string(),
    }
}

/// Load the plugins the configuration selects and the one owning `surface`, and open the
/// surface without taking terminal or input ownership.
///
/// # Errors
///
/// Returns plugin load, ownership lookup, worker, or surface-open errors.
pub async fn prepare(surface: StartupSurface) -> Result<PreparedPluginSurface, TuiError> {
    prepare_with_static_bundled(surface, crate::static_bundled_plugins()).await
}

async fn prepare_with_static_bundled(
    surface: StartupSurface,
    static_plugins: Vec<bcode_plugin::StaticBundledPlugin>,
) -> Result<PreparedPluginSurface, TuiError> {
    let handle = tokio::runtime::Handle::current();
    // Factories may perform synchronous native initialization before yielding; keep it, and
    // loading the plugins, off the terminal scheduler.
    tokio::task::spawn_blocking(move || {
        let StartupSurface {
            plugin_id,
            surface_kind,
            instance_id,
            repo_path,
            options,
        } = surface;
        let plugin_id = match plugin_id {
            Some(plugin_id) => plugin_id,
            None => installed_owner(&surface_kind, &static_plugins)?,
        };
        let presentation = crate::runtime::load_presentation(&static_plugins, Some(&plugin_id));
        let plugins = presentation.plugins().map_err(load_error)?;
        let surface = handle
            .block_on(plugins.open_surface(
                &plugin_id,
                &surface_kind,
                bcode_plugin_sdk::tui::PluginTuiSurfaceOpenRequest {
                    instance_id,
                    repo_path: Some(repo_path),
                    session_id: None,
                    target: None,
                    options,
                },
            ))
            .map_err(|error| TuiError::PluginService {
                code: "tui_surface_open_failed".to_owned(),
                message: error.to_string(),
            })?;
        Ok(PreparedPluginSurface {
            plugin_id,
            surface,
            presentation,
        })
    })
    .await?
}

/// Open `surface` and run it until it closes.
///
/// # Errors
///
/// As [`prepare`] and [`run_prepared`].
#[allow(clippy::future_not_send)]
pub async fn run<W: Write>(
    terminal: &mut Terminal<&mut W>,
    surface: StartupSurface,
) -> Result<(), TuiError> {
    let prepared = prepare(surface).await?;
    Box::pin(run_prepared(terminal, prepared)).await.map(|_| ())
}

/// Run an opened surface until it closes and return its close outcome.
///
/// # Errors
///
/// Returns interactive runtime errors.
#[allow(clippy::future_not_send)]
pub async fn run_prepared<W: Write>(
    terminal: &mut Terminal<&mut W>,
    prepared: PreparedPluginSurface,
) -> Result<Option<serde_json::Value>, TuiError> {
    let PreparedPluginSurface {
        plugin_id,
        surface,
        presentation,
    } = prepared;
    Box::pin(crate::runtime::run_prepared_plugin_surface(
        terminal,
        plugin_id,
        surface,
        presentation,
    ))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(result: Result<String, TuiError>) -> String {
        match result {
            Ok(owner) => owner,
            Err(TuiError::PluginService { code, .. }) => code,
            Err(other) => panic!("unexpected error {other}"),
        }
    }

    #[test]
    fn owner_lookup_requires_exactly_one_declaring_plugin() {
        let ids = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        assert_eq!(code(owning_plugin(&ids, "kind", |id| id == "b")), "b");
        assert_eq!(
            code(owning_plugin(&ids, "kind", |_| false)),
            "unsupported_startup_surface"
        );
        assert_eq!(
            code(owning_plugin(&ids, "kind", |id| id != "a")),
            "ambiguous_startup_surface"
        );
    }

    const STARTUP_SURFACE_MANIFEST: &str = r#"
id = "test.startup-surface"
name = "Startup surface fixture"
version = "0.0.1"
[[tui_surfaces]]
description = "Any plugin-defined full-screen surface"
kind = "test.anything"
title = "Anything"
[runtime]
type = "native"
abi_version = 5
library = "libstartup_surface_fixture.dylib"
"#;

    #[derive(Default)]
    struct FixturePlugin;
    impl bmux_plugin_sdk::author::Plugin for FixturePlugin {
        fn declare(_: &mut bmux_plugin_sdk::author::Declarations<Self>) {}
    }

    type OpenedRequests =
        std::sync::Arc<std::sync::Mutex<Vec<bcode_plugin_sdk::tui::PluginTuiSurfaceOpenRequest>>>;

    struct FixtureSurface;
    impl bcode_plugin_sdk::tui::PluginTuiSurface for FixtureSurface {
        fn id(&self) -> &'static str {
            "fixture-surface"
        }
        fn title(&self) -> &'static str {
            "Fixture"
        }
        fn render(
            &mut self,
            _area: bmux_tui::geometry::Rect,
            _frame: &mut bmux_tui::paint::PaintCx<'_, '_>,
        ) {
        }
        fn handle_event(
            &mut self,
            _event: &bmux_tui::event::Event,
            _host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
        ) -> bcode_plugin_sdk::tui::PluginTuiAction {
            bcode_plugin_sdk::tui::PluginTuiAction::None
        }
    }

    struct FixtureFactory(OpenedRequests);
    impl bcode_plugin_sdk::tui::PluginTuiSurfaceFactory for FixtureFactory {
        fn surface_kind(&self) -> &'static str {
            "test.anything"
        }
        fn open(
            &self,
            request: bcode_plugin_sdk::tui::PluginTuiSurfaceOpenRequest,
        ) -> bcode_plugin_sdk::tui::PluginTuiSurfaceFuture {
            self.0.lock().expect("requests").push(request);
            Box::pin(async {
                Ok(Box::new(FixtureSurface) as bcode_plugin_sdk::tui::BoxedPluginTuiSurface)
            })
        }
    }

    static OPENED: std::sync::LazyLock<OpenedRequests> =
        std::sync::LazyLock::new(OpenedRequests::default);

    fn fixture_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
        let mut registry = bcode_plugin_sdk::tui::PluginTuiRegistry::default();
        registry.register_factory(Box::new(FixtureFactory(OPENED.clone())));
        registry
    }

    fn fixture_plugin() -> bcode_plugin::StaticBundledPlugin {
        bcode_plugin::StaticBundledPlugin::from_definition(STARTUP_SURFACE_MANIFEST, || {
            bcode_plugin_sdk::definition::declared_plugin_definition_with_frontend::<FixturePlugin>(
                STARTUP_SURFACE_MANIFEST,
                &[],
                &[],
                bcode_plugin_sdk::definition::ProductRegistrations::default()
                    .with_frontend(fixture_registry),
            )
            .expect("fixture definition")
        })
    }

    fn startup(plugin_id: Option<&str>, surface_kind: &str) -> StartupSurface {
        StartupSurface {
            plugin_id: plugin_id.map(str::to_owned),
            surface_kind: surface_kind.to_owned(),
            instance_id: surface_kind.to_owned(),
            repo_path: PathBuf::from("/repo"),
            options: open_options(BTreeMap::from([("mode".to_owned(), "full".to_owned())])),
        }
    }

    /// The code of the error `surface` does not open with.
    async fn refused(surface: StartupSurface) -> String {
        match prepare_with_static_bundled(surface, vec![fixture_plugin()]).await {
            Err(TuiError::PluginService { code, .. }) => code,
            Err(other) => panic!("unexpected error {other}"),
            Ok(_) => panic!("the surface opens"),
        }
    }

    #[tokio::test]
    async fn any_declared_plugin_surface_kind_opens_at_startup() {
        for owner in [None, Some("test.startup-surface")] {
            let prepared = prepare_with_static_bundled(
                startup(owner, "test.anything"),
                vec![fixture_plugin()],
            )
            .await
            .expect("open startup surface");
            assert_eq!(prepared.plugin_id(), "test.startup-surface");
            assert_eq!(prepared.surface.id(), "fixture-surface");
            drop(prepared);
            let requests = std::mem::take(&mut *OPENED.lock().expect("requests"));
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].instance_id, "test.anything");
            assert_eq!(requests[0].repo_path, Some(PathBuf::from("/repo")));
            assert_eq!(requests[0].options, serde_json::json!({"mode": "full"}));
        }
        assert_eq!(
            refused(startup(None, "test.undeclared")).await,
            "unsupported_startup_surface"
        );
        assert_eq!(
            refused(startup(Some("test.startup-surface"), "test.undeclared")).await,
            "tui_surface_open_failed"
        );
    }

    /// Asking for a plugin's screen by name opens it even while the configuration disables the
    /// plugin, and enables nothing else.
    #[test]
    fn a_named_surface_loads_its_plugin_besides_the_configured_ones() {
        let mut config = bcode_config::BcodeConfig::default();
        config.plugins.disabled =
            ["test.startup-surface".to_owned(), "test.other".to_owned()].into();
        let selection = |required| {
            crate::runtime::presentation_selection(Some(&config), &[fixture_plugin()], required)
        };
        assert!(!selection(None).is_enabled("test.startup-surface"));
        let selection = selection(Some("test.startup-surface"));
        assert!(selection.is_enabled("test.startup-surface"));
        assert!(!selection.is_enabled("test.other"));
    }

    #[test]
    fn options_stay_plugin_interpreted_strings() {
        let options = open_options(BTreeMap::from([
            ("target".to_owned(), r#"{"kind":"x"}"#.to_owned()),
            ("count".to_owned(), "3".to_owned()),
        ]));
        assert_eq!(
            options,
            serde_json::json!({"target": r#"{"kind":"x"}"#, "count": "3"})
        );
    }
}
