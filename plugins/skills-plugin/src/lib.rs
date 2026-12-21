#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! skills command palette plugin for Bcode.

pub mod context_selection;
pub mod selection;

mod cli;

/// Return the plugin-owned CLI grammar and invocation adapter for either packaging mode.
#[must_use]
pub fn cli_registration() -> bcode_plugin_sdk::StaticCliRegistration {
    cli::registration()
}

use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandOwner, CommandSurface,
    InvokeCommandRequest, InvokeCommandResponse,
};
use bcode_model::judgement::OptionalResponse;
use bcode_plugin_sdk::advisory_selection::{context_contract, skills_contract};
use bcode_plugin_sdk::prelude::*;
use bcode_skill::{SkillRegistry, SkillRegistryOptions, SkillSourceRoot};
use bcode_skill_models::SkillSourceKind;
use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::composition::{Column, TextBlock};
use bmux_tui::event::Event;
use bmux_tui::geometry::{Insets, Rect};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::pane::{Pane, PaneComponent, PaneState, PaneStyles};
use bmux_tui_components::text_view::{TextViewComponent, TextViewPolicy, TextViewStyles};

/// skills command plugin.
#[derive(Default)]
pub struct SkillsPlugin;

impl RustPlugin for SkillsPlugin {
    fn component_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
        product_registrations()
    }

    fn register_commands(&mut self, registrar: CommandRegistrar) -> Result<(), PluginError> {
        for command in skills_palette_command_contributions() {
            registrar
                .register(&command)
                .map_err(|error| PluginError::failed(error.to_string()))?;
        }
        Ok(())
    }

    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        if context.request.interface_id == context_contract::INTERFACE_ID_STR {
            return context_selection_service(&context.request);
        }
        if context.request.interface_id == skills_contract::INTERFACE_ID_STR {
            return selection_service(&context.request);
        }
        if !command_service::is_command_request(&context.request) {
            return ServiceResponse::error(
                "unsupported_interface",
                "unsupported skills plugin service interface",
            );
        }
        invoke_command_service(&context.request)
    }
}

fn invoke_command_service(request: &ServiceRequest) -> ServiceResponse {
    if request.operation != bcode_command::contract::OP_INVOKE.as_str() {
        return ServiceResponse::error(
            "unsupported_operation",
            "unsupported skills command operation",
        );
    }
    let Ok(request) = command_service::decode_invoke(request) else {
        return ServiceResponse::error(
            "invalid_request",
            "invalid skills command invocation request",
        );
    };
    match request.command_id.as_str() {
        "skills.list" | "skills.active" => command_route_response(&request),
        _ => ServiceResponse::error("unknown_command", "unknown skills command"),
    }
}

fn command_route_response(request: &InvokeCommandRequest) -> ServiceResponse {
    command_service::respond(&InvokeCommandResponse {
        success: true,
        message: None,
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects: vec![CommandEffect::OpenPluginSurface {
            surface_kind: request.command_id.clone(),
            instance_id: request.command_id.clone(),
            options: serde_json::to_value(&request.args).unwrap_or(serde_json::Value::Null),
        }],
    })
}

fn skills_palette_command_contributions() -> Vec<CommandContribution> {
    vec![
        skills_command("skills.list", "Skills: Available", "List available skills"),
        skills_command(
            "skills.active",
            "Skills: Active",
            "Show active session skills",
        ),
    ]
}

fn skills_command(id: &str, title: &str, description: &str) -> CommandContribution {
    CommandContribution {
        id: id.to_string(),
        title: title.to_string(),
        description: Some(description.to_string()),
        category: Some("skills".to_string()),
        surfaces: std::collections::BTreeSet::from([CommandSurface::Palette]),
        slash: None,
        arguments: Vec::new(),
        session: bcode_command::CommandSessionRequirement::Optional,
        execution: bcode_command::CommandExecution::Normal,
        owner: CommandOwner::Plugin {
            plugin_id: "bcode.skills".to_string(),
        },
        action: CommandAction::Plugin {
            plugin_id: "bcode.skills".to_string(),
            command_id: id.to_string(),
        },
        caller_execution: false,
        workspace: bcode_command::CommandWorkspaceRequirement::Required,
    }
}

fn context_selection_service(request: &ServiceRequest) -> ServiceResponse {
    use context_contract::client;
    if request.payload.len() > 128 * 1024 {
        return ServiceResponse::error(
            "invalid_request",
            "context selection input exceeds size limit",
        );
    }
    if request.operation == context_contract::OP_PREPARE.as_str() {
        return answer::<client::PrepareEndpoint>(request, |call| {
            Ok(context_contract::PreparedSelection {
                judgement: context_selection::prepare(&call.request)
                    .judgement
                    .map(Into::into),
            })
        });
    }
    if request.operation == context_contract::OP_APPLY.as_str() {
        return answer::<client::ApplyEndpoint>(request, |call| {
            let selection = call.request.selection;
            let judgement = OptionalResponse::try_from(call.request.judgement).map_err(|_| {
                ServiceResponse::error("invalid_request", "invalid context selection advice")
            })?;
            Ok(context_selection::apply(&context_selection::ApplyRequest {
                selection,
                judgement,
            }))
        });
    }
    ServiceResponse::error(
        "unsupported_operation",
        "unknown context selection operation",
    )
}

fn selection_service(request: &ServiceRequest) -> ServiceResponse {
    use skills_contract::client;
    // Bound decoding before accepting caller-provided strings or candidate collections.
    if request.payload.len() > 96 * 1024 {
        return ServiceResponse::error("invalid_request", "selection input exceeds size limit");
    }
    if request.operation == skills_contract::OP_PREPARE.as_str() {
        return answer::<client::PrepareEndpoint>(request, |call| {
            Ok(skills_contract::PreparedSelection {
                judgement: selection::prepare(&call.request).judgement.map(Into::into),
            })
        });
    }
    if request.operation == skills_contract::OP_APPLY.as_str() {
        return answer::<client::ApplyEndpoint>(request, |call| {
            let selection = call.request.selection;
            let judgement = OptionalResponse::try_from(call.request.judgement).map_err(|_| {
                ServiceResponse::error("invalid_request", "invalid selection result request")
            })?;
            Ok(selection::apply(&selection::ApplyRequest {
                selection,
                judgement,
            }))
        });
    }
    ServiceResponse::error("unsupported_operation", "unknown selection operation")
}

/// Answer one selection call with its checked response frame.
fn answer<E>(
    request: &ServiceRequest,
    respond: impl FnOnce(E::Request) -> Result<E::Response, ServiceResponse>,
) -> ServiceResponse
where
    E: bcode_plugin_sdk::TypedServiceEndpoint,
    E::Request: serde::de::DeserializeOwned,
    E::Response: serde::Serialize,
{
    match bcode_plugin_sdk::decode_endpoint_request::<E>(request).and_then(respond) {
        Ok(response) => bcode_plugin_sdk::endpoint_response::<E>(&response),
        Err(error) => error,
    }
}

#[cfg(test)]
mod shared_definition_tests {
    #[test]
    fn skill_cli_keeps_validation_options_without_static_packaging() {
        let registration = super::cli_registration();
        let matches = (registration.command)()
            .try_get_matches_from(["skill", "check", "--strict", "--json"])
            .expect("skill check grammar");
        assert_eq!(matches.subcommand_name(), Some("check"));
        assert!((registration.requires_daemon)(&matches));
        assert_eq!(
            super::plugin_definition().metadata.plugin_id,
            "bcode.skills"
        );
    }
}

/// Component capabilities retained by the same shared plugin instance.
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations {
        cli: Some(cli_registration()),
        frontend: Some(skills_tui_registry),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
    .with_service_contract(bcode_plugin_sdk::advisory_selection::skills_service_contract())
    .with_service_contract(bcode_plugin_sdk::advisory_selection::context_service_contract())
}

bcode_plugin_sdk::define_plugin!(
    serial SkillsPlugin, include_str!("../bcode-plugin.toml"),
    registrations = product_registrations(),
);
/// Bind host-authorized invocation capabilities to the shared definition.
#[must_use]
pub fn plugin_definition_with_host(
    host: impl Fn(
        bcode_plugin_sdk::definition::PluginCreateContext,
    ) -> std::sync::Arc<dyn bcode_plugin_sdk::definition::ProductInvocationHost>
    + Send
    + Sync
    + 'static,
) -> bcode_plugin_sdk::definition::PluginDefinition {
    bcode_plugin_sdk::definition::rust_plugin_definition_with_registrations::<SkillsPlugin>(
        plugin_definition().metadata,
        product_registrations(),
        host,
    )
}

#[must_use]
pub fn skills_tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    let mut registry = bcode_plugin_sdk::tui::PluginTuiRegistry::default();
    registry.register_keymap_action(bcode_plugin_sdk::tui::keymap::KeymapAction {
        id: "skills.close".into(),
        scope: "skills".into(),
        description: "Close the skills surface".into(),
        defaults: ["enter", "esc", "q"].map(str::to_owned).into(),
    });
    for (surface_kind, title) in [
        ("skills.list", "Available Skills"),
        ("skills.active", "Active Skills"),
    ] {
        registry.register_factory(Box::new(SkillsCommandSurfaceFactory {
            surface_kind,
            title,
        }));
    }
    registry
}

struct SkillsCommandSurfaceFactory {
    surface_kind: &'static str,
    title: &'static str,
}

impl bcode_plugin_sdk::tui::PluginTuiSurfaceFactory for SkillsCommandSurfaceFactory {
    fn surface_kind(&self) -> &'static str {
        self.surface_kind
    }

    fn open(
        &self,
        request: bcode_plugin_sdk::tui::PluginTuiSurfaceOpenRequest,
    ) -> bcode_plugin_sdk::tui::PluginTuiSurfaceFuture {
        let surface_kind = self.surface_kind;
        let title = self.title;
        Box::pin(async move {
            Ok(Box::new(SkillsCommandSurface {
                id: surface_kind,
                title,
                close_hint: "Close".into(),
                lines: skills_surface_lines(surface_kind, &request.options),
                text_view: std::cell::Cell::new(
                    bmux_tui_components::scroll_view::ScrollViewState::default(),
                ),
            })
                as bcode_plugin_sdk::tui::BoxedPluginTuiSurface)
        })
    }
}

struct SkillsCommandSurface {
    close_hint: String,
    id: &'static str,
    title: &'static str,
    lines: Vec<String>,
    text_view: std::cell::Cell<bmux_tui_components::scroll_view::ScrollViewState>,
}

struct SkillsSurfaceTheme {
    canvas: Style,
    text: Style,
    muted: Style,
    focused: Style,
    component: bmux_tui_components::theme::ComponentTheme,
}

impl SkillsSurfaceTheme {
    fn resolve(theme: Option<&bcode_plugin_sdk::tui::PluginTuiTheme>) -> Self {
        theme.map_or_else(
            || {
                let component = bmux_tui_components::theme::ComponentTheme::default();
                Self {
                    canvas: component.canvas,
                    text: component.text,
                    muted: component.muted,
                    focused: component.focused,
                    component,
                }
            },
            |theme| {
                let component = theme.component_theme().unwrap_or_default();
                Self {
                    canvas: theme.canvas,
                    text: theme.text,
                    muted: theme.muted,
                    focused: theme.focused,
                    component,
                }
            },
        )
    }
}

impl SkillsCommandSurface {
    fn render_themed(
        &self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&bcode_plugin_sdk::tui::PluginTuiTheme>,
    ) {
        let theme = SkillsSurfaceTheme::resolve(theme);
        frame.fill(LocalRect::terminal(area), " ", theme.canvas);
        let pane = Pane::new()
            .title(Line::from_spans(vec![Span::styled(
                self.title,
                theme.focused.add_modifier(Modifier::BOLD),
            )]))
            .padding(Insets::new(1, 1, 1, 1))
            .styles(PaneStyles {
                background: Some(theme.canvas),
                border: theme.component.border,
                focused_border: theme.focused,
                ..PaneStyles::DEFAULT
            });
        let pane_state =
            std::cell::Cell::new(PaneState::new(Rect::new(0, 0, area.width, area.height)));
        let lines = self
            .lines
            .iter()
            .map(|line| Line::from_spans(vec![Span::styled(line.clone(), theme.text)]))
            .collect::<Vec<_>>();
        let text = TextViewComponent::new("skills.status.body", &lines, &self.text_view)
            .policy(TextViewPolicy::bare())
            .styles(TextViewStyles {
                text: theme.text,
                empty: theme.muted,
                background: theme.canvas,
                scrollbar: bmux_tui_components::scrollbar::ScrollbarStyles::default(),
            })
            .empty("No skills available");
        let body = Column::new()
            .child(text)
            .child(TextBlock::new(self.close_hint.as_str()));
        let component = PaneComponent::new("skills.status", pane, &pane_state, body);
        let layout = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        frame.with_child(
            i32::from(area.x),
            i64::from(area.y),
            LocalRect::new(0, 0, area.width, area.height),
            |cx| component.paint(&layout, cx),
        );
    }
}

impl bcode_plugin_sdk::tui::PluginTuiSurface for SkillsCommandSurface {
    fn id(&self) -> &'static str {
        self.id
    }

    fn title(&self) -> &'static str {
        self.title
    }

    fn render(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        self.render_themed(area, frame, None);
    }

    fn render_with_theme(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&bcode_plugin_sdk::tui::PluginTuiTheme>,
    ) {
        self.render_themed(area, frame, theme);
    }

    fn render_with_host(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&bcode_plugin_sdk::tui::PluginTuiTheme>,
        host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
    ) {
        let keys = host.keymap_keys("skills", "skills.close").join("/");
        self.close_hint = if keys.is_empty() {
            "Close (unbound)".into()
        } else {
            format!("{keys} closes")
        };
        self.render_themed(area, frame, theme);
    }

    fn handle_event(
        &mut self,
        event: &Event,
        host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
    ) -> bcode_plugin_sdk::tui::PluginTuiAction {
        let keys = host.keymap_keys("skills", "skills.close").join("/");
        self.close_hint = if keys.is_empty() {
            "Close (unbound)".into()
        } else {
            format!("{keys} closes")
        };
        match event {
            Event::Key(key)
                if host.keymap_action("skills", *key).as_deref() == Some("skills.close") =>
            {
                bcode_plugin_sdk::tui::PluginTuiAction::Close { outcome: None }
            }
            _ => bcode_plugin_sdk::tui::PluginTuiAction::None,
        }
    }
}

fn skills_surface_lines(surface_kind: &str, options: &serde_json::Value) -> Vec<String> {
    match surface_kind {
        "skills.list" => available_skills_lines(),
        "skills.active" => active_skills_lines(options),
        _ => vec!["Skills command surface".to_string()],
    }
}

fn active_skills_lines(options: &serde_json::Value) -> Vec<String> {
    let Some(skills) = options
        .get("active_skills")
        .and_then(serde_json::Value::as_array)
    else {
        return vec!["No active session skills are available.".to_string()];
    };
    let mut lines = vec![format!("Active skills: {}", skills.len())];
    lines.extend(skills.iter().filter_map(|skill| {
        let skill_id = skill.get("skill_id")?.as_str()?;
        let bytes_loaded = skill
            .get("bytes_loaded")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default();
        let source = skill
            .get("source")
            .and_then(|source| source.get("label"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown source");
        let truncated = skill
            .get("truncated")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or_default();
        let suffix = if truncated { " truncated" } else { "" };
        Some(format!(
            "* {skill_id} — {bytes_loaded} bytes{suffix} from {source}"
        ))
    }));
    lines
}

fn available_skills_lines() -> Vec<String> {
    let config = match bcode_config::load_config() {
        Ok(config) => config,
        Err(error) => return vec![format!("skills config unavailable: {error}")],
    };
    let Some(registry) = build_skill_registry(&config) else {
        return vec!["skills are disabled".to_string()];
    };
    let list = registry.list();
    if list.skills.is_empty() {
        return vec!["No skills are available.".to_string()];
    }
    std::iter::once(format!("Available skills: {}", list.skills.len()))
        .chain(list.skills.into_iter().map(|skill| {
            let description = skill
                .description
                .unwrap_or_else(|| "no description".to_string());
            format!("* {} — {description} ({})", skill.id, skill.source.label)
        }))
        .collect()
}

fn build_skill_registry(config: &bcode_config::BcodeConfig) -> Option<SkillRegistry> {
    if !config.skills.enabled {
        return None;
    }
    let mut roots = Vec::new();
    if config.skills.include_repo_skills {
        roots.push(SkillSourceRoot::new(
            std::path::PathBuf::from(".bcode/skills"),
            SkillSourceKind::Repository,
            "repo:.bcode/skills",
            10,
        ));
    }
    if config.skills.include_generic_repo_skills {
        roots.push(SkillSourceRoot::new(
            std::path::PathBuf::from("skills"),
            SkillSourceKind::Repository,
            "repo:skills",
            15,
        ));
    }
    if config.skills.include_compat_claude_skills {
        roots.push(SkillSourceRoot::new(
            std::path::PathBuf::from(".claude/skills"),
            SkillSourceKind::Compatibility,
            "repo:.claude/skills",
            20,
        ));
    }
    if config.skills.include_user_skills {
        roots.push(SkillSourceRoot::new(
            bcode_config::default_config_dir().join("skills"),
            SkillSourceKind::User,
            "user-config:skills",
            30,
        ));
        roots.push(SkillSourceRoot::new(
            bcode_config::default_state_dir().join("skills"),
            SkillSourceKind::User,
            "user-state:skills",
            35,
        ));
    }
    for (index, path) in config.skills.sources.paths.iter().enumerate() {
        roots.push(SkillSourceRoot::new(
            path.clone(),
            SkillSourceKind::Configured,
            format!("configured:{index}"),
            40 + u16::try_from(index).unwrap_or(u16::MAX - 40),
        ));
    }
    let options = SkillRegistryOptions {
        max_skill_file_bytes: config.skills.max_skill_file_bytes.get(),
        max_context_bytes: config
            .skills
            .max_context_bytes
            .map(std::num::NonZeroUsize::get),
        follow_symlinks: config.skills.follow_symlinks,
        disabled_ids: config.skills.disabled_skill_ids(),
    };
    SkillRegistry::discover(&roots, options).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct KeymapHost(bcode_plugin_sdk::tui::keymap::KeymapRegistry);
    impl bcode_plugin_sdk::tui::PluginTuiHost for KeymapHost {
        fn spawn(&self, _task: bcode_plugin_sdk::tui::PluginTask) {}
        fn spawn_blocking(&self, _task: Box<dyn FnOnce() + Send + 'static>) {}
        fn request_redraw(&self) {}
        fn keymap_action(&self, scope: &str, stroke: bmux_keyboard::KeyStroke) -> Option<String> {
            self.0.action_for_key(scope, stroke).map(str::to_owned)
        }
        fn keymap_keys(&self, scope: &str, action: &str) -> Vec<String> {
            self.0
                .keys_for_action(scope, action)
                .into_iter()
                .map(str::to_owned)
                .collect()
        }
    }

    #[test]
    fn close_remap_changes_dispatch_and_effective_hint() {
        use bcode_plugin_sdk::tui::PluginTuiSurface;
        let definitions = skills_tui_registry();
        let mut registry = bcode_plugin_sdk::tui::keymap::KeymapRegistry::default();
        registry
            .register_all(definitions.keymap_actions().iter().cloned())
            .unwrap();
        registry
            .configure(std::collections::BTreeMap::from([(
                "skills".into(),
                std::collections::BTreeMap::from([("ctrl+x".into(), "skills.close".into())]),
            )]))
            .unwrap();
        let host = KeymapHost(registry);
        let mut surface = SkillsCommandSurface {
            id: "skills.status",
            title: "Status",
            close_hint: String::new(),
            lines: Vec::new(),
            text_view: std::cell::Cell::new(
                bmux_tui_components::scroll_view::ScrollViewState::default(),
            ),
        };
        let event = |key| Event::Key(bmux_keyboard::parse_key_stroke(key).unwrap());
        assert!(matches!(
            surface.handle_event(&event("enter"), &host),
            bcode_plugin_sdk::tui::PluginTuiAction::None
        ));
        assert_eq!(surface.close_hint, "ctrl+x closes");
        assert!(matches!(
            surface.handle_event(&event("ctrl+x"), &host),
            bcode_plugin_sdk::tui::PluginTuiAction::Close { .. }
        ));
    }

    #[test]
    fn skills_plugin_registers_palette_commands_from_plugin_code() {
        extern "C" fn register_command(
            payload: *const u8,
            payload_len: usize,
            user_data: *mut std::ffi::c_void,
        ) {
            assert!(!payload.is_null());
            assert!(!user_data.is_null());
            let bytes = unsafe { std::slice::from_raw_parts(payload, payload_len) };
            let contribution = serde_json::from_slice::<CommandContribution>(bytes)
                .expect("command contribution should decode");
            let registry = unsafe { &mut *(user_data.cast::<bcode_command::CommandRegistry>()) };
            registry.register(contribution);
        }

        let mut plugin = SkillsPlugin;
        let mut registry = bcode_command::CommandRegistry::new();
        plugin
            .register_commands(CommandRegistrar::new(
                Some(register_command),
                std::ptr::from_mut(&mut registry).cast::<std::ffi::c_void>(),
            ))
            .expect("skills plugin should register commands");

        let commands = registry.commands_for_surface(&CommandSurface::Palette);

        assert!(commands.iter().any(|command| command.id == "skills.list"));
        assert!(commands.iter().any(|command| command.id == "skills.active"));
    }
}
