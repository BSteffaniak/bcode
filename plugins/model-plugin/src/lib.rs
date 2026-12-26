#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! model and runtime command palette plugin for Bcode.

use bcode_command::contract::v1::Commands;
use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandList, CommandOwner, CommandSurface,
    InvokeCommandRequest, InvokeCommandResponse,
};
use bcode_plugin_sdk::activation::{self, ActivationContributions};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::composition::{Column, TextBlock};
use bmux_tui::event::Event;
#[cfg(test)]
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Insets, Rect};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::pane::{Pane, PaneComponent, PaneState, PaneStyles};
use bmux_tui_components::text_view::{TextViewComponent, TextViewPolicy, TextViewStyles};

/// model command plugin.
#[derive(Default)]
pub struct ModelPlugin;

impl Plugin for ModelPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn Commands>()
            .extend::<activation::point::Point>();
    }
}

impl activation::point::Behavior for ModelPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<ActivationContributions>> + Send {
        std::future::ready(activation::contributions(
            &model_palette_command_contributions(),
            &[],
        ))
    }
}

impl Commands for ModelPlugin {
    fn list(&self, _cx: &Call) -> impl Future<Output = author::Result<CommandList>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "model commands are contributed, not listed",
        )))
    }

    fn invoke(
        &self,
        _cx: &Call,
        request: InvokeCommandRequest,
    ) -> impl Future<Output = author::Result<InvokeCommandResponse>> + Send {
        std::future::ready(invoke_command(&request))
    }
}

fn invoke_command(request: &InvokeCommandRequest) -> author::Result<InvokeCommandResponse> {
    match request.command_id.as_str() {
        "model.status" | "model.serverStatus" | "runtime.status" => {
            Ok(command_route_response(request))
        }
        _ => Err(author::Error::service(
            "unknown_command",
            "unknown model command",
        )),
    }
}

fn command_route_response(request: &InvokeCommandRequest) -> InvokeCommandResponse {
    InvokeCommandResponse {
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
    }
}

fn model_palette_command_contributions() -> Vec<CommandContribution> {
    vec![
        model_command(
            "model.status",
            "Model: Current Status",
            "Show configured provider/model status",
            "model",
        ),
        model_command(
            "model.serverStatus",
            "Model: Server Status",
            "Show server default provider/model status",
            "model",
        ),
        model_command(
            "runtime.status",
            "Runtime: Status",
            "Show active runtime work",
            "runtime",
        ),
        CommandContribution {
            // The host's model switcher selects; the plugin has no surface of its own for it.
            action: CommandAction::Host {
                route: "model.select".to_string(),
            },
            ..model_command(
                "model.select",
                "Model: Select",
                "Pick a model for this session",
                "model",
            )
        },
    ]
}

fn model_command(id: &str, title: &str, description: &str, category: &str) -> CommandContribution {
    CommandContribution {
        id: id.to_string(),
        title: title.to_string(),
        description: Some(description.to_string()),
        category: Some(category.to_string()),
        surfaces: std::collections::BTreeSet::from([CommandSurface::Palette]),
        slash: None,
        arguments: Vec::new(),
        session: bcode_command::CommandSessionRequirement::Optional,
        execution: bcode_command::CommandExecution::Normal,
        owner: CommandOwner::Plugin {
            plugin_id: "bcode.model".to_string(),
        },
        action: CommandAction::Plugin {
            plugin_id: "bcode.model".to_string(),
            command_id: id.to_string(),
        },
        caller_execution: false,
        // Only opens a surface; never reads or writes the workspace.
        workspace: bcode_command::CommandWorkspaceRequirement::None,
    }
}

/// Frontend registrations; the command service comes from [`Plugin::declare`].
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations {
        frontend: Some(model_tui_registry),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
}

bcode_plugin_sdk::declared_plugin!(
    ModelPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(
        bcode_command::contract::SERVICE_DESCRIPTOR,
        bcode_command::bpdl::SERVICE_PACKAGES
    )],
    frontend = product_registrations(),
);

#[must_use]
pub fn model_tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    let mut registry = bcode_plugin_sdk::tui::PluginTuiRegistry::default();
    registry.register_keymap_action(bcode_plugin_sdk::tui::keymap::KeymapAction {
        id: "model.close".into(),
        scope: "model".into(),
        description: "Close the model surface".into(),
        defaults: ["enter", "esc", "q"].map(str::to_owned).into(),
    });
    for (surface_kind, title) in [
        ("model.status", "Model Status"),
        ("model.serverStatus", "Server Model Status"),
        ("runtime.status", "Runtime Status"),
    ] {
        registry.register_factory(Box::new(ModelCommandSurfaceFactory {
            surface_kind,
            title,
        }));
    }
    registry
}

struct ModelCommandSurfaceFactory {
    surface_kind: &'static str,
    title: &'static str,
}

impl bcode_plugin_sdk::tui::PluginTuiSurfaceFactory for ModelCommandSurfaceFactory {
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
            Ok(Box::new(ModelCommandSurface {
                id: surface_kind,
                title,
                close_hint: "Close".into(),
                lines: model_surface_lines(surface_kind, &request.options),
                text_view: std::cell::Cell::new(
                    bmux_tui_components::scroll_view::ScrollViewState::default(),
                ),
            })
                as bcode_plugin_sdk::tui::BoxedPluginTuiSurface)
        })
    }
}

struct ModelCommandSurface {
    close_hint: String,
    id: &'static str,
    title: &'static str,
    lines: Vec<String>,
    text_view: std::cell::Cell<bmux_tui_components::scroll_view::ScrollViewState>,
}

struct SurfaceTheme {
    canvas: Style,
    text: Style,
    muted: Style,
    focused: Style,
    component: bmux_tui_components::theme::ComponentTheme,
}

impl SurfaceTheme {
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

impl ModelCommandSurface {
    fn render_themed(
        &self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&bcode_plugin_sdk::tui::PluginTuiTheme>,
    ) {
        let theme = SurfaceTheme::resolve(theme);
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
        let text = TextViewComponent::new("model.status.body", &lines, &self.text_view)
            .policy(TextViewPolicy::bare())
            .styles(TextViewStyles {
                text: theme.text,
                empty: theme.muted,
                background: theme.canvas,
                scrollbar: bmux_tui_components::scrollbar::ScrollbarStyles::default(),
            })
            .empty("No model status available");
        let body = Column::new()
            .child(text)
            .child(TextBlock::new(self.close_hint.as_str()));
        let component = PaneComponent::new("model.status", pane, &pane_state, body);
        let layout = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
        frame.with_child(
            i32::from(area.x),
            i64::from(area.y),
            LocalRect::new(0, 0, area.width, area.height),
            |cx| component.paint(&layout, cx),
        );
    }
}

impl bcode_plugin_sdk::tui::PluginTuiSurface for ModelCommandSurface {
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
        let keys = host.keymap_keys("model", "model.close").join("/");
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
        let keys = host.keymap_keys("model", "model.close").join("/");
        self.close_hint = if keys.is_empty() {
            "Close (unbound)".into()
        } else {
            format!("{keys} closes")
        };
        match event {
            Event::Key(key)
                if host.keymap_action("model", *key).as_deref() == Some("model.close") =>
            {
                bcode_plugin_sdk::tui::PluginTuiAction::Close { outcome: None }
            }
            _ => bcode_plugin_sdk::tui::PluginTuiAction::None,
        }
    }
}

fn model_surface_lines(surface_kind: &str, options: &serde_json::Value) -> Vec<String> {
    match surface_kind {
        "model.status" => model_status_lines(options, false),
        "model.serverStatus" => model_status_lines(options, true),
        "runtime.status" => runtime_status_lines(options),
        _ => vec!["Model command surface".to_string()],
    }
}

fn runtime_status_lines(options: &serde_json::Value) -> Vec<String> {
    let Some(status) = options.get("server_status") else {
        return vec!["Runtime status unavailable.".to_string()];
    };
    let mut lines = vec!["Runtime status".to_string()];
    if let Some(version) = status.get("version").and_then(serde_json::Value::as_str) {
        lines.push(format!("Version: {version}"));
    }
    if let Some(uptime) = status.get("uptime_ms").and_then(serde_json::Value::as_u64) {
        lines.push(format!("Uptime: {uptime} ms"));
    }
    if let Some(plugins) = status
        .get("plugin_runtime")
        .and_then(serde_json::Value::as_array)
    {
        let running = plugins
            .iter()
            .filter_map(|plugin| plugin.get("running").and_then(serde_json::Value::as_u64))
            .sum::<u64>();
        let queued = plugins
            .iter()
            .filter_map(|plugin| plugin.get("queued").and_then(serde_json::Value::as_u64))
            .sum::<u64>();
        lines.push(format!("Plugin work: {running} running, {queued} queued"));
        lines.extend(plugins.iter().filter_map(|plugin| {
            let plugin_id = plugin.get("plugin_id")?.as_str()?;
            let running = plugin.get("running")?.as_u64()?;
            let queued = plugin.get("queued")?.as_u64()?;
            (running > 0 || queued > 0)
                .then(|| format!("* {plugin_id}: {running} running, {queued} queued"))
        }));
    }
    lines
}

fn model_status_lines(options: &serde_json::Value, server_defaults: bool) -> Vec<String> {
    let session = options
        .get("session_model_status")
        .filter(|_| !server_defaults);
    if let Some(status) = session.or_else(|| options.get("default_model_status")) {
        let provider = status
            .get("provider_plugin_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("default provider");
        let model = status
            .get("model_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("default model");
        let mut lines = vec![if server_defaults {
            "Server default model status".to_string()
        } else if session.is_some() {
            "Session model status".to_string()
        } else if options.get("session_id").is_some() {
            "Default model status (session status unavailable)".to_string()
        } else {
            "Default model status (no active session)".to_string()
        }];
        lines.push(format!("Provider: {provider}"));
        lines.push(format!("Model: {model}"));
        for key in [
            "context_window",
            "max_output_tokens",
            "reasoning_effort",
            "reasoning_summary",
            "prompt_cache_mode",
            "conversation_reuse_mode",
            "compaction_mode",
        ] {
            if let Some(value) = status.get(key).filter(|value| !value.is_null()) {
                lines.push(format!("{key}: {value}"));
            }
        }
        return lines;
    }

    let config = match bcode_config::load_config() {
        Ok(config) => config,
        Err(error) => return vec![format!("model config unavailable: {error}")],
    };
    let provider = config
        .model
        .provider_plugin_id
        .as_deref()
        .unwrap_or("default provider");
    let model = config.model.model_id.as_deref().unwrap_or("default model");
    let mut lines = vec![if server_defaults {
        "Server default model configuration".to_string()
    } else {
        "Configured model status".to_string()
    }];
    lines.push(format!("Provider: {provider}"));
    lines.push(format!("Model: {model}"));
    if let Some(profile) = &config.model.profile {
        lines.push(format!("Profile: {profile}"));
    }
    if let Some(thinking) = config.model.default_thinking_level {
        lines.push(format!("Default thinking: {thinking:?}"));
    }
    lines.push(format!("Profiles: {}", config.model.profiles.len()));
    lines.push(format!("Aliases: {}", config.model.aliases.len()));
    lines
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
        let definitions = model_tui_registry();
        let mut registry = bcode_plugin_sdk::tui::keymap::KeymapRegistry::default();
        registry
            .register_all(definitions.keymap_actions().iter().cloned())
            .unwrap();
        registry
            .configure(std::collections::BTreeMap::from([(
                "model".into(),
                std::collections::BTreeMap::from([("ctrl+x".into(), "model.close".into())]),
            )]))
            .unwrap();
        let host = KeymapHost(registry);
        let mut surface = ModelCommandSurface {
            id: "model.status",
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
    fn model_surface_uses_shared_pane_and_text_view_with_host_theme() {
        use bcode_plugin_sdk::tui::{
            PluginTuiDiffTheme, PluginTuiSourceTheme, PluginTuiSyntaxColor, PluginTuiSyntaxTheme,
            PluginTuiTheme,
        };
        use bmux_tui::buffer::Buffer;
        use bmux_tui::style::Color;

        let style = Style::new();
        let syntax_color = PluginTuiSyntaxColor::from_tui(Color::Default);
        let theme = PluginTuiTheme {
            component_theme_version: bcode_plugin_sdk::tui::PLUGIN_TUI_COMPONENT_THEME_VERSION,
            terminal: None,
            canvas: style,
            text: style.fg(Color::Green),
            muted: style.fg(Color::BrightBlack),
            border: style.fg(Color::Blue),
            focused: style.fg(Color::Magenta),
            selection: style,
            source: PluginTuiSourceTheme {
                source: style,
                border: style,
                gutter: style,
                truncated: style,
            },
            diff: PluginTuiDiffTheme {
                text: style,
                muted: style,
                title: style,
                label: style,
                added: style,
                removed: style,
                hunk: style,
                added_row: style,
                removed_row: style,
                added_emphasis: style,
                removed_emphasis: style,
            },
            syntax: PluginTuiSyntaxTheme {
                text: syntax_color,
                comment: syntax_color,
                keyword: syntax_color,
                function: syntax_color,
                variable: syntax_color,
                string: syntax_color,
                number: syntax_color,
                type_name: syntax_color,
                operator: syntax_color,
                punctuation: syntax_color,
                heading: syntax_color,
                link: syntax_color,
                raw: syntax_color,
                constant: None,
                parameter: None,
                property: None,
                builtin: None,
                tag: None,
                attribute: None,
            },
            component: bcode_plugin_sdk::tui::ComponentTheme::terminal_default(),
        }
        .with_legacy_component();
        let surface = ModelCommandSurface {
            close_hint: "Close".into(),
            id: "model.status",
            title: "Model Status",
            lines: vec!["Provider: example".to_owned()],
            text_view: std::cell::Cell::new(
                bmux_tui_components::scroll_view::ScrollViewState::default(),
            ),
        };
        let area = Rect::new(0, 0, 40, 8);
        let mut buffer = Buffer::empty(area);
        surface.render_themed(
            area,
            &mut PaintCx::new(&mut Frame::new(&mut buffer)),
            Some(&theme),
        );

        assert_eq!(
            buffer
                .get(bmux_tui::geometry::Point::new(0, 0))
                .expect("top border")
                .style
                .fg,
            Some(Color::Blue)
        );
        let rendered = buffer
            .cells()
            .iter()
            .map(|cell| cell.symbol.as_str())
            .collect::<String>();
        assert!(rendered.contains("Provider: example"));
        assert!(
            buffer
                .cells()
                .iter()
                .any(|cell| cell.symbol == "P" && cell.style.fg == Some(Color::Green))
        );
    }

    #[test]
    fn model_plugin_registers_palette_commands_from_plugin_code() {
        let mut registry = bcode_command::CommandRegistry::new();
        for contribution in model_palette_command_contributions() {
            registry.register(contribution);
        }

        let commands = registry.commands_for_surface(&CommandSurface::Palette);

        assert!(commands.iter().any(|command| command.id == "model.status"));
        assert!(
            commands
                .iter()
                .any(|command| command.id == "model.serverStatus")
        );
        assert!(
            commands
                .iter()
                .any(|command| command.id == "runtime.status")
        );
        assert!(commands.iter().any(|command| command.id == "model.select"));
    }

    fn request(command_id: &str) -> InvokeCommandRequest {
        InvokeCommandRequest {
            command_id: command_id.into(),
            args: [("filter".into(), "active".into())].into(),
            context: None,
        }
    }

    #[test]
    fn selecting_a_model_runs_the_hosts_switcher_and_opens_no_surface() {
        let contributions = model_palette_command_contributions();
        let select = contributions
            .iter()
            .find(|command| command.id == "model.select")
            .expect("contributed");
        assert_eq!(
            select.action,
            CommandAction::Host {
                route: "model.select".into()
            }
        );
        assert!(invoke_command(&request("model.select")).is_err());
    }

    #[test]
    fn model_status_names_whose_status_it_shows() {
        use bmux_tui::buffer::Buffer;

        let status = |model: &str| serde_json::json!({ "model_id": model });
        let defaults = serde_json::json!({ "default_model_status": status("default") });
        let mut unavailable = defaults.clone();
        unavailable["session_id"] = "s".into();
        let mut session = unavailable.clone();
        session["session_model_status"] = status("own");
        for (options, kind, title, model) in [
            (&session, "model.status", "Session model status", "own"),
            (
                &unavailable,
                "model.status",
                "Default model status (session status unavailable)",
                "default",
            ),
            (
                &defaults,
                "model.status",
                "Default model status (no active session)",
                "default",
            ),
            (
                &session,
                "model.serverStatus",
                "Server default model status",
                "default",
            ),
        ] {
            let surface = ModelCommandSurface {
                close_hint: "Close".into(),
                id: "model.status",
                title: "Model Status",
                lines: model_surface_lines(kind, options),
                text_view: std::cell::Cell::new(
                    bmux_tui_components::scroll_view::ScrollViewState::default(),
                ),
            };
            for (width, height) in [(60, 10), (3, 2), (1, 1), (0, 0)] {
                let area = Rect::new(0, 0, width, height);
                let mut buffer = Buffer::empty(area);
                surface.render_themed(area, &mut PaintCx::new(&mut Frame::new(&mut buffer)), None);
                let drawn = buffer
                    .cells()
                    .iter()
                    .map(|cell| cell.symbol.as_str())
                    .collect::<String>();
                if width == 60 {
                    assert!(drawn.contains(title), "{drawn}");
                    assert!(drawn.contains(&format!("Model: {model}")), "{drawn}");
                }
            }
        }
    }

    #[test]
    fn every_plugin_command_opens_its_own_surface() {
        for command in model_palette_command_contributions()
            .into_iter()
            .filter(|command| matches!(command.action, CommandAction::Plugin { .. }))
        {
            let response = invoke_command(&request(&command.id)).expect("contributed command");
            assert!(response.success);
            assert_eq!(
                response.effects,
                [CommandEffect::OpenPluginSurface {
                    surface_kind: command.id.clone(),
                    instance_id: command.id,
                    options: serde_json::json!({ "filter": "active" }),
                }]
            );
        }
    }

    #[test]
    fn other_commands_are_refused_with_a_stable_code() {
        let error = invoke_command(&request("model.other")).expect_err("unknown command");
        assert_eq!(error.service_code(), Some("unknown_command"));
    }
}
