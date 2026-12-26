//! Worktree terminal presentation and local actions; never model tool routing.

use super::{
    PathBuf, WORKTREE_CREATE_SCHEMA, WORKTREE_LIST_SCHEMA, WORKTREE_REMOVE_SCHEMA,
    WORKTREE_REQUEST_SCHEMA, WorktreeCreateRequest, display,
};
use bcode_plugin_sdk::tui::{
    PluginTuiAction, PluginTuiHost, PluginTuiSurfaceOutcome, PluginTuiText,
};
use bcode_session_models::SessionId;
use bcode_tui_components::tool_card::{ToolCardStyle, push_tool_card_detail, tool_card_header};
use bcode_worktree_models::WorktreeInfo;
use bmux_text_edit::TextEditBuffer;
use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::event::Event;
#[cfg(test)]
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui_components::key_hint_bar::{KeyHint, KeyHintBarComponent, KeyHintBarStyles};
use bmux_tui_components::selectable_list::{
    SelectableList, SelectableListItem, SelectableListOutcome, SelectableListState,
    SelectableListStyles,
};
use bmux_tui_components::text_input::{TextInputPolicy, TextInputState};
use bmux_tui_components::text_input_box::{
    TextInputBoxComponent, TextInputBoxPolicy, TextInputBoxStyles,
};
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};

/// The plugin's terminal contributions: keymap actions, the attach, create and remove surfaces,
/// and the cards for worktree tool requests and results.
#[must_use]
pub fn worktree_tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    use bcode_plugin_sdk::tui::keymap::controls::ControlAction;
    let mut registry = bcode_plugin_sdk::tui::PluginTuiRegistry::default();
    for (scope, actions) in [
        ("worktree.list", ControlAction::NAVIGATION),
        ("worktree.create", ControlAction::TEXT),
    ] {
        for action in actions {
            let mut definition = action.definition(scope);
            if scope == "worktree.list" {
                match *action {
                    ControlAction::Up => definition.defaults.push("k".into()),
                    ControlAction::Down => definition.defaults.push("j".into()),
                    _ => {}
                }
            }
            registry.register_keymap_action(definition);
        }
        if scope == "worktree.list" {
            registry.register_keymap_action(ControlAction::Toggle.definition(scope));
        }
        for action in [ControlAction::Submit, ControlAction::Cancel] {
            let mut definition = action.definition(scope);
            if scope == "worktree.list" && action == ControlAction::Cancel {
                definition.defaults.push("q".into());
            }
            registry.register_keymap_action(definition);
        }
    }
    registry.register_factory(Box::new(WorktreeCommandSurfaceFactory {
        surface_kind: "command.work-tree.attach",
        title: "Attach Worktree",
    }));
    registry.register_factory(Box::new(WorktreeCommandSurfaceFactory {
        surface_kind: CREATE_SURFACE,
        title: "Create Worktree and Open a Session",
    }));
    registry.register_factory(Box::new(WorktreeCommandSurfaceFactory {
        surface_kind: "command.work-tree.remove",
        title: "Remove Worktree",
    }));
    registry.register_visual_adapter(
        [
            "worktree-request-card",
            "worktree-list-card",
            "worktree-create-result-card",
            "worktree-remove-result-card",
        ],
        Box::new(WorktreeTuiVisualAdapter),
    );
    registry
}

struct WorktreeTuiVisualAdapter;

impl bcode_plugin_sdk::tui::PluginTuiVisualAdapter for WorktreeTuiVisualAdapter {
    fn supports(&self, kind: &str) -> bool {
        matches!(
            kind,
            WORKTREE_REQUEST_SCHEMA
                | WORKTREE_LIST_SCHEMA
                | WORKTREE_CREATE_SCHEMA
                | WORKTREE_REMOVE_SCHEMA
        )
    }

    fn render_mode(
        &self,
        _kind: &str,
        _payload: &serde_json::Value,
    ) -> bcode_plugin_sdk::tui::PluginTuiVisualRenderMode {
        bcode_plugin_sdk::tui::PluginTuiVisualRenderMode::TranscriptBlock
    }

    fn rows(
        &self,
        kind: &str,
        payload: &serde_json::Value,
        context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
    ) -> Vec<Line> {
        let style = worktree_tool_card_style(context);
        match kind {
            WORKTREE_REQUEST_SCHEMA => worktree_request_rows(payload, context, style),
            WORKTREE_LIST_SCHEMA => worktree_list_rows(payload, context, style),
            WORKTREE_CREATE_SCHEMA => {
                worktree_result_rows("Worktree created", payload, context, style)
            }
            WORKTREE_REMOVE_SCHEMA => {
                worktree_result_rows("Worktree removed", payload, context, style)
            }
            _ => Vec::new(),
        }
    }
}

fn worktree_request_rows(
    payload: &serde_json::Value,
    context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
    style: ToolCardStyle,
) -> Vec<Line> {
    let arguments = payload.get("arguments").unwrap_or(payload);
    let mut rows = worktree_header("Worktree request", style);
    for key in [
        "operation",
        "cwd",
        "name",
        "path",
        "branch",
        "new_branch",
        "base_ref",
        "revision",
        "detach",
        "force",
        "no_setup",
    ] {
        push_visual_kv(
            &mut rows,
            key,
            if matches!(key, "cwd" | "path") {
                visual_text(arguments, key).map(|path| context.display_path(path).to_string())
            } else {
                visual_value(arguments, key)
            },
            style,
        );
    }
    rows
}

fn worktree_list_rows(
    payload: &serde_json::Value,
    context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
    style: ToolCardStyle,
) -> Vec<Line> {
    let values = payload
        .get("worktrees")
        .or_else(|| payload.get("entries"))
        .and_then(serde_json::Value::as_array);
    let count = values.map_or(0, Vec::len);
    let mut rows = worktree_header(&format!("Worktrees ({count})"), style);
    if let Some(values) = values {
        for value in values.iter().take(20) {
            let path = visual_text(value, "path").unwrap_or("<path>");
            let branch = visual_text(value, "branch").or_else(|| visual_text(value, "name"));
            rows.push(Line::from_spans(vec![
                Span::styled("  ◆ ", style.accent),
                Span::styled(context.display_path(path).to_string(), style.value),
                Span::styled(
                    branch.map_or_else(String::new, |branch| format!("  {branch}")),
                    style.muted,
                ),
            ]));
        }
        if values.len() > 20 {
            rows.push(Line::from_spans(vec![Span::styled(
                format!("  … {} more worktrees", values.len() - 20),
                style.muted,
            )]));
        }
    }
    rows
}

fn worktree_result_rows(
    title: &str,
    payload: &serde_json::Value,
    context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
    style: ToolCardStyle,
) -> Vec<Line> {
    let mut rows = worktree_header(title, style);
    for key in ["path", "branch", "name", "session_id", "removed", "force"] {
        push_visual_kv(
            &mut rows,
            key,
            if key == "path" {
                visual_text(payload, key).map(|path| context.display_path(path).to_string())
            } else {
                visual_value(payload, key)
            },
            style,
        );
    }
    let warnings = payload
        .get("warnings")
        .and_then(serde_json::Value::as_array);
    for warning in warnings
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
    {
        push_visual_kv(&mut rows, "warning", Some(warning), style);
    }
    rows
}

fn worktree_header(title: &str, style: ToolCardStyle) -> Vec<Line> {
    vec![tool_card_header(
        Span::styled("◆ ", style.accent),
        Span::styled(title.to_string(), style.title),
    )]
}

fn push_visual_kv<T>(rows: &mut Vec<Line>, key: &str, value: Option<T>, style: ToolCardStyle)
where
    T: Into<String>,
{
    if let Some(value) = value.map(Into::into) {
        push_tool_card_detail(rows, key, Some(&value), style.muted, style.value);
    }
}

fn visual_value(payload: &serde_json::Value, key: &str) -> Option<String> {
    payload.get(key).and_then(|value| {
        value
            .as_str()
            .map(ToOwned::to_owned)
            .or_else(|| {
                value
                    .as_bool()
                    .map(|value| if value { "yes" } else { "no" }.to_string())
            })
            .or_else(|| value.as_u64().map(|value| value.to_string()))
    })
}

fn visual_text<'a>(payload: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(serde_json::Value::as_str)
}

fn worktree_tool_card_style(
    context: &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext,
) -> ToolCardStyle {
    ToolCardStyle::from_component_theme(context.theme().and_then(|theme| theme.component_theme()))
}

struct WorktreeCommandSurfaceFactory {
    surface_kind: &'static str,
    title: &'static str,
}

impl bcode_plugin_sdk::tui::PluginTuiSurfaceFactory for WorktreeCommandSurfaceFactory {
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
            let Some(repo_path) = request.repo_path else {
                return Err("worktree surfaces require an explicit repo path".into());
            };
            let (lines, worktrees) = worktree_surface_state(surface_kind, &repo_path);
            let session_id = request
                .options
                .get("session_id")
                .and_then(serde_json::Value::as_str)
                .and_then(|value| SessionId::from_str(value).ok());
            let title = if surface_kind == CREATE_SURFACE && session_id.is_some() {
                "Create Worktree for This Session"
            } else {
                title
            };
            Ok(Box::new(WorktreeCommandSurface {
                hints: Vec::new(),
                id: surface_kind,
                title,
                repo_path,
                lines,
                worktrees,
                selected: 0,
                list_area: Rect::new(0, 0, 0, 0),
                status: None,
                create_name: "new-session".to_string(),
                create_input: TextInputState::new(TextEditBuffer::from_text("new-session")),
                input_area: Rect::new(0, 0, 0, 0),
                session_id,
                creation: Creation::Idle,
                inbound: Arc::default(),
                open_session: Arc::new(open_daemon_session),
            })
                as bcode_plugin_sdk::tui::BoxedPluginTuiSurface)
        })
    }
}

/// The surface that creates a worktree and gives it a session.
const CREATE_SURFACE: &str = "command.work-tree.createSession";

/// Creates a session with a name in a directory.
type OpenSession = Arc<dyn Fn(String, PathBuf) -> OpenSessionFuture + Send + Sync>;
type OpenSessionFuture =
    std::pin::Pin<Box<dyn Future<Output = Result<SessionId, String>> + Send + 'static>>;

fn open_daemon_session(name: String, directory: PathBuf) -> OpenSessionFuture {
    Box::pin(async move {
        bcode_client::BcodeClient::default_endpoint()
            .create_session_in_working_directory(Some(name), directory)
            .await
            .map(|session| session.id)
            .map_err(|error| error.to_string())
    })
}

/// How far a creation has come. Its steps run as host tasks and report through [`Inbound`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum Creation {
    Idle,
    Worktree,
    /// The worktree exists; its session is being created.
    Session(CreatedWorktree),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CreatedWorktree {
    path: PathBuf,
    warnings: Vec<String>,
}

impl CreatedWorktree {
    /// Transcript text that names the worktree, then `more`, then every warning.
    fn note(&self, repo_path: &std::path::Path, more: Option<String>) -> PluginTuiText {
        let mut lines = vec![format!(
            "Created worktree: {}",
            display(&self.path, repo_path)
        )];
        lines.extend(more);
        lines.extend(
            self.warnings
                .iter()
                .map(|warning| format!("Warning: {warning}")),
        );
        PluginTuiText::Plain(lines.join("\n"))
    }
}

/// Results of host tasks. The host polls the surface when a task ends.
#[derive(Default)]
struct Inbound {
    worktree: Option<Result<CreatedWorktree, String>>,
    session: Option<Result<SessionId, String>>,
}

struct WorktreeCommandSurface {
    hints: Vec<(String, String)>,
    id: &'static str,
    title: &'static str,
    repo_path: PathBuf,
    lines: Vec<String>,
    worktrees: Vec<WorktreeInfo>,
    selected: usize,
    list_area: Rect,
    status: Option<String>,
    create_name: String,
    create_input: TextInputState,
    input_area: Rect,
    /// The session shown when the surface opened. It moves into a new worktree; without one, a
    /// new session is opened there.
    session_id: Option<SessionId>,
    creation: Creation,
    inbound: Arc<Mutex<Inbound>>,
    open_session: OpenSession,
}

struct WorktreeSurfaceTheme {
    canvas: Style,
    text: Style,
    muted: Style,
    focused: Style,
    selection: Style,
}

impl WorktreeSurfaceTheme {
    fn resolve(theme: Option<&bcode_plugin_sdk::tui::PluginTuiTheme>) -> Self {
        theme.map_or_else(
            || Self {
                canvas: Style::new(),
                text: Style::new(),
                muted: Style::new().add_modifier(Modifier::DIM),
                focused: Style::new().add_modifier(Modifier::BOLD),
                selection: Style::new().add_modifier(Modifier::REVERSED),
            },
            |theme| Self {
                canvas: theme.canvas,
                text: theme.text,
                muted: theme.muted,
                focused: theme.focused,
                selection: theme.selection,
            },
        )
    }
}

impl WorktreeCommandSurface {
    fn render_themed(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&bcode_plugin_sdk::tui::PluginTuiTheme>,
    ) {
        let theme = WorktreeSurfaceTheme::resolve(theme);
        frame.fill(LocalRect::terminal(area), " ", theme.canvas);
        write_line(
            frame,
            area,
            area.y,
            Line::from_spans(vec![Span::styled(
                self.title,
                theme.focused.add_modifier(Modifier::BOLD),
            )]),
        );
        write_line(
            frame,
            area,
            area.y.saturating_add(1),
            Line::from_spans(vec![Span::styled(
                format!("Repo: {}", display(&self.repo_path, &self.repo_path)),
                theme.muted,
            )]),
        );
        let mut y = area.y.saturating_add(3);
        if self.is_selectable() {
            write_line(
                frame,
                area,
                y,
                Line::from_spans(vec![Span::styled(&self.lines[0], theme.text)]),
            );
            y = y.saturating_add(1);
            let items = self
                .worktrees
                .iter()
                .enumerate()
                .map(|(index, _)| {
                    SelectableListItem::new(index.to_string(), self.lines[index + 1].clone())
                })
                .collect::<Vec<_>>();
            let list = SelectableList::new(&items).styles(worktree_list_styles(&theme));
            let list_height = u16::try_from(items.len()).unwrap_or(u16::MAX);
            self.list_area = Rect::new(
                area.x,
                y,
                area.width,
                list_height.min(area.bottom().saturating_sub(y).saturating_sub(2)),
            );
            let state = worktree_list_state(self.selected);
            list.paint(self.list_area, &state, theme.canvas, frame);
        } else {
            self.list_area = Rect::new(0, 0, 0, 0);
            for line in &self.lines {
                write_line(
                    frame,
                    area,
                    y,
                    Line::from_spans(vec![Span::styled(line, theme.text)]),
                );
                y = y.saturating_add(1);
            }
        }
        if self.id == CREATE_SURFACE {
            let retained = std::cell::RefCell::new(self.create_input.clone());
            let input =
                TextInputBoxComponent::new("worktree.name", single_line_text_policy(), &retained)
                    .label("Name")
                    .policy(TextInputBoxPolicy::field().focused(true).rows(1, Some(1)))
                    .styles(worktree_input_styles(&theme));
            self.input_area = Rect::new(
                area.x,
                y,
                area.width,
                4.min(area.bottom().saturating_sub(y).saturating_sub(2)),
            );
            let area = self.input_area;
            let layout = input.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
            frame.with_child(
                i32::from(area.x),
                i64::from(area.y),
                LocalRect::new(0, 0, area.width, area.height),
                |cx| input.paint(&layout, cx),
            );
            self.create_input = retained.into_inner();
            let local = self.create_input.content_area();
            self.create_input.set_content_area(
                Rect::new(
                    area.x.saturating_add(local.x),
                    area.y.saturating_add(local.y),
                    local.width,
                    local.height,
                ),
                &single_line_text_policy(),
            );
            self.create_name = self.create_input.buffer().text().to_owned();
        } else {
            self.input_area = Rect::new(0, 0, 0, 0);
        }
        self.render_footer(area, frame, &theme);
    }

    fn render_footer(&self, area: Rect, frame: &mut PaintCx<'_, '_>, theme: &WorktreeSurfaceTheme) {
        if let Some(status) = &self.status {
            write_line(
                frame,
                area,
                area.y.saturating_add(area.height.saturating_sub(2)),
                Line::from_spans(vec![Span::styled(status.clone(), theme.focused)]),
            );
        }
        let hints = self
            .hints
            .iter()
            .filter(|(keys, _)| !keys.is_empty())
            .map(|(keys, label)| KeyHint::new(keys.as_str(), label.as_str()))
            .collect::<Vec<_>>();
        let hints =
            KeyHintBarComponent::new("worktree.hints", &hints).styles(worktree_hint_styles(theme));
        let layout = hints.layout(
            Constraints::tight(bmux_tui::geometry::Size::new(area.width, 1)),
            &mut LayoutCx::new(),
        );
        frame.with_child(
            i32::from(area.x),
            i64::from(area.bottom().saturating_sub(1)),
            LocalRect::new(0, 0, area.width, 1),
            |cx| hints.paint(&layout, cx),
        );
    }
}

fn worktree_list_styles(theme: &WorktreeSurfaceTheme) -> SelectableListStyles {
    SelectableListStyles {
        background: theme.canvas,
        scrollbar: bmux_tui_components::scrollbar::ScrollbarStyles::default(),
        normal: theme.text,
        focused: theme.selection,
        selected: theme.selection,
        hovered: theme.focused,
        pressed: theme.selection.add_modifier(Modifier::BOLD),
        disabled: theme.muted,
    }
}

const fn worktree_list_state(selected: usize) -> SelectableListState {
    let mut state = SelectableListState::new(None);
    state.set_focused(Some(selected));
    state
}

const fn single_line_text_policy() -> TextInputPolicy {
    let mut policy = TextInputPolicy::chat_composer();
    policy.keyboard.shift_enter = None;
    policy.viewport.max_rows = Some(1);
    policy
}

const fn worktree_input_styles(theme: &WorktreeSurfaceTheme) -> TextInputBoxStyles {
    TextInputBoxStyles {
        text: theme.text,
        focused_text: theme.focused,
        disabled_text: theme.muted,
        placeholder: theme.muted,
        selection: theme.selection,
        border: theme.muted,
        focused_border: theme.focused,
        background: theme.canvas,
        focused_background: theme.canvas,
        disabled_background: theme.canvas,
    }
}

const fn worktree_hint_styles(theme: &WorktreeSurfaceTheme) -> KeyHintBarStyles {
    KeyHintBarStyles {
        key: theme.focused,
        label: theme.text,
        separator: theme.muted,
        disabled: theme.muted,
        background: theme.canvas,
    }
}

impl bcode_plugin_sdk::tui::PluginTuiSurface for WorktreeCommandSurface {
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
        use bcode_plugin_sdk::tui::keymap::controls::ControlAction;
        let scope = if self.id == CREATE_SURFACE {
            "worktree.create"
        } else {
            "worktree.list"
        };
        self.hints = [
            ControlAction::Up,
            ControlAction::Down,
            ControlAction::Submit,
            ControlAction::Cancel,
        ]
        .map(|action| {
            (
                host.keymap_keys(scope, &action.id()).join("/"),
                action.definition(scope).description,
            )
        })
        .into();
        self.render_themed(area, frame, theme);
    }

    fn handle_event(
        &mut self,
        event: &Event,
        host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
    ) -> PluginTuiAction {
        use bcode_plugin_sdk::tui::keymap::controls::{ControlAction, ControlInput};
        let creating = self.id == CREATE_SURFACE;
        let scope = if creating {
            "worktree.create"
        } else {
            "worktree.list"
        };
        let supported = if creating {
            ControlAction::TEXT
        } else {
            ControlAction::NAVIGATION
        };
        let event = match event {
            Event::Key(stroke) => {
                if host.keymap_action(scope, *stroke).as_deref()
                    == Some(ControlAction::Cancel.id().as_str())
                {
                    return self.cancel();
                }
                if self.creation != Creation::Idle {
                    return PluginTuiAction::None;
                }
                if host.keymap_action(scope, *stroke).as_deref()
                    == Some(ControlAction::Submit.id().as_str())
                    || !creating
                        && host.keymap_action(scope, *stroke).as_deref()
                            == Some(ControlAction::Toggle.id().as_str())
                {
                    if creating {
                        self.create_name = self.create_input.buffer().text().to_owned();
                        return self.create_worktree(host);
                    }
                    return self.activate_selected();
                }
                let Some(stroke) =
                    ControlInput::from_host(host, scope, *stroke, supported, creating)
                        .native_stroke()
                else {
                    return PluginTuiAction::None;
                };
                Event::Key(stroke)
            }
            _ if self.creation != Creation::Idle => return PluginTuiAction::None,
            event => event.clone(),
        };
        let event = &event;
        if self.id == CREATE_SURFACE {
            let policy = single_line_text_policy();
            let input = bmux_tui_components::text_input::TextInputControl::new(&policy);
            return match input.handle_event(&mut self.create_input, event) {
                bmux_tui_components::text_input::TextInputOutcome::Submitted => {
                    self.create_name = self.create_input.buffer().text().to_owned();
                    self.create_worktree(host)
                }
                bmux_tui_components::text_input::TextInputOutcome::Edited
                | bmux_tui_components::text_input::TextInputOutcome::Redraw => {
                    self.create_name = self.create_input.buffer().text().to_owned();
                    PluginTuiAction::Redraw
                }
                bmux_tui_components::text_input::TextInputOutcome::Ignored
                | bmux_tui_components::text_input::TextInputOutcome::EdgeUp
                | bmux_tui_components::text_input::TextInputOutcome::EdgeDown => {
                    PluginTuiAction::None
                }
            };
        }
        if self.is_selectable() {
            let items = self
                .worktrees
                .iter()
                .enumerate()
                .map(|(index, _)| {
                    SelectableListItem::new(index.to_string(), self.lines[index + 1].clone())
                })
                .collect::<Vec<_>>();
            let list = SelectableList::new(&items);
            let mut state = worktree_list_state(self.selected);
            return match list.handle_event(self.list_area, &mut state, event) {
                SelectableListOutcome::Focused(index) => {
                    self.selected = index;
                    PluginTuiAction::Redraw
                }
                SelectableListOutcome::Redraw => {
                    self.selected = state.focused().unwrap_or(self.selected);
                    PluginTuiAction::Redraw
                }
                SelectableListOutcome::Selected(index) => {
                    self.selected = index;
                    self.activate_selected()
                }
                SelectableListOutcome::Ignored => PluginTuiAction::None,
            };
        }
        PluginTuiAction::None
    }

    fn poll(&mut self, host: &dyn PluginTuiHost) -> PluginTuiAction {
        let (worktree, session) = {
            let mut inbound = self.inbound.lock().unwrap_or_else(PoisonError::into_inner);
            (inbound.worktree.take(), inbound.session.take())
        };
        match (worktree, session) {
            (Some(result), _) => self.worktree_created(result, host),
            (None, Some(result)) => self.session_created(result),
            (None, None) => PluginTuiAction::None,
        }
    }
}

impl WorktreeCommandSurface {
    /// Start creating the worktree. [`Self::poll`] takes the result.
    fn create_worktree(&mut self, host: &dyn PluginTuiHost) -> PluginTuiAction {
        let name = self.create_name.trim().to_string();
        if name.is_empty() {
            self.status = Some("worktree name is required".to_string());
            return PluginTuiAction::Redraw;
        }
        let request = WorktreeCreateRequest {
            name,
            cwd: Some(self.repo_path.clone()),
            path: None,
            branch: None,
            new_branch: None,
            base_ref: Some(bcode_worktree_models::WorktreeBaseRef::Head),
            revision: None,
            detach: false,
            force: false,
            // Creation through Git acts on neither. The session follows once the worktree exists.
            attach_session_id: None,
            new_session: false,
            no_setup: false,
            unique_name: false,
        };
        self.creation = Creation::Worktree;
        self.status = Some("creating worktree…".to_string());
        let repo_path = self.repo_path.clone();
        let inbound = Arc::clone(&self.inbound);
        host.spawn_blocking(Box::new(move || {
            let result = create_configured_worktree(&request, &repo_path);
            inbound
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .worktree = Some(result);
        }));
        PluginTuiAction::Redraw
    }

    fn worktree_created(
        &mut self,
        result: Result<CreatedWorktree, String>,
        host: &dyn PluginTuiHost,
    ) -> PluginTuiAction {
        let created = match result {
            Ok(created) => created,
            Err(error) => {
                self.creation = Creation::Idle;
                self.status = Some(error);
                return PluginTuiAction::Redraw;
            }
        };
        if self.session_id.is_some() {
            return close(PluginTuiSurfaceOutcome {
                status: Some(format!(
                    "created worktree {}",
                    display(&created.path, &self.repo_path)
                )),
                append_text: Some(created.note(&self.repo_path, None)),
                set_session_working_directory: Some(created.path.display().to_string()),
                ..PluginTuiSurfaceOutcome::default()
            });
        }
        self.status = Some("opening a session in the worktree…".to_string());
        let session = (self.open_session)(self.create_name.trim().to_owned(), created.path.clone());
        self.creation = Creation::Session(created);
        let inbound = Arc::clone(&self.inbound);
        host.spawn(Box::pin(async move {
            let result = session.await;
            inbound
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .session = Some(result);
        }));
        PluginTuiAction::Redraw
    }

    fn session_created(&self, result: Result<SessionId, String>) -> PluginTuiAction {
        let Creation::Session(created) = &self.creation else {
            return PluginTuiAction::None;
        };
        let shown = display(&created.path, &self.repo_path);
        close(match result {
            Ok(session_id) => PluginTuiSurfaceOutcome {
                status: Some(format!("created worktree {shown}")),
                append_text: Some(created.note(&self.repo_path, None)),
                open_session: Some(session_id),
                ..PluginTuiSurfaceOutcome::default()
            },
            // Creating the worktree again would fail, so the surface has nothing more to offer.
            Err(error) => PluginTuiSurfaceOutcome {
                status: Some(format!(
                    "created worktree {shown}, but no session in it: {error}"
                )),
                append_text: Some(created.note(
                    &self.repo_path,
                    Some(format!("No session was created in it: {error}")),
                )),
                ..PluginTuiSurfaceOutcome::default()
            },
        })
    }

    /// Close the surface. A running creation is not interrupted, so say that it goes on.
    fn cancel(&self) -> PluginTuiAction {
        let status = match &self.creation {
            Creation::Idle => return PluginTuiAction::Close { outcome: None },
            Creation::Worktree => {
                "the worktree is still being created; no session will use it".to_owned()
            }
            Creation::Session(created) => format!(
                "created worktree {}; its new session is not opened",
                display(&created.path, &self.repo_path)
            ),
        };
        close(PluginTuiSurfaceOutcome {
            status: Some(status),
            ..PluginTuiSurfaceOutcome::default()
        })
    }

    fn is_selectable(&self) -> bool {
        matches!(
            self.id,
            "command.work-tree.attach" | "command.work-tree.remove"
        ) && !self.worktrees.is_empty()
    }

    fn activate_selected(&mut self) -> PluginTuiAction {
        match self.id {
            "command.work-tree.remove" => self.remove_selected(),
            "command.work-tree.attach" => self.attach_selected(),
            _ => PluginTuiAction::Close { outcome: None },
        }
    }

    fn attach_selected(&self) -> PluginTuiAction {
        let Some(worktree) = self.worktrees.get(self.selected) else {
            return PluginTuiAction::None;
        };
        PluginTuiAction::Close {
            outcome: Some(serde_json::json!({
                "status": format!("attaching worktree {}", display(&worktree.path, &self.repo_path)),
                "append_text": format!("Attaching session to worktree: {}", display(&worktree.path, &self.repo_path)),
                "set_session_working_directory": worktree.path.display().to_string(),
            })),
        }
    }

    fn remove_selected(&mut self) -> PluginTuiAction {
        let Some(worktree) = self.worktrees.get(self.selected) else {
            return PluginTuiAction::None;
        };
        if worktree.is_main {
            self.status = Some("refusing to remove main worktree".to_string());
            return PluginTuiAction::Redraw;
        }
        match bcode_worktree::remove_worktree(&self.repo_path, &worktree.path, false) {
            Ok(response) => PluginTuiAction::Close {
                outcome: Some(serde_json::json!({
                    "status": format!("removed worktree {}", display(&response.path, &self.repo_path)),
                    "append_text": format!("Removed worktree: {}", display(&response.path, &self.repo_path)),
                })),
            },
            Err(error) => {
                self.status = Some(format!("worktree remove failed: {error}"));
                PluginTuiAction::Redraw
            }
        }
    }
}

fn close(outcome: PluginTuiSurfaceOutcome) -> PluginTuiAction {
    PluginTuiAction::Close {
        outcome: serde_json::to_value(outcome).ok(),
    }
}

/// Create the worktree with the configuration that applies at `repo_path`.
fn create_configured_worktree(
    request: &WorktreeCreateRequest,
    repo_path: &std::path::Path,
) -> Result<CreatedWorktree, String> {
    let config_paths = bcode_config::default_config_paths_from(repo_path);
    let config = bcode_config::load_config_from_paths(&config_paths)
        .map_err(|error| format!("worktree config unavailable: {error}"))?;
    bcode_worktree::create_worktree(&config, request, repo_path)
        .map(|response| CreatedWorktree {
            path: response.path,
            warnings: response.warnings,
        })
        .map_err(|error| format!("worktree create failed: {error}"))
}

fn worktree_surface_state(
    surface_kind: &str,
    repo_path: &std::path::Path,
) -> (Vec<String>, Vec<WorktreeInfo>) {
    match bcode_worktree::list_worktrees(repo_path) {
        Ok(response) => {
            let worktrees = response.worktrees;
            let mut lines = match surface_kind {
                "command.work-tree.attach" => vec!["Select a worktree to attach:".to_string()],
                "command.work-tree.remove" => vec!["Select a worktree to remove:".to_string()],
                // The footer names the keys as they are bound.
                CREATE_SURFACE => vec!["Name the new worktree.".to_string()],
                _ => vec!["Worktree command surface".to_string()],
            };
            lines.extend(worktrees.iter().map(|worktree| {
                let marker = if worktree.is_main { "main" } else { "linked" };
                let branch = worktree.branch.as_deref().unwrap_or("<detached>");
                format!(
                    "* {marker} {branch} — {}",
                    display(&worktree.path, repo_path)
                )
            }));
            (lines, worktrees)
        }
        Err(error) => (vec![format!("worktrees unavailable: {error}")], Vec::new()),
    }
}

fn write_line(frame: &mut PaintCx<'_, '_>, area: Rect, y: u16, line: impl Into<Line>) {
    if y >= area.y.saturating_add(area.height) {
        return;
    }
    frame.write_line(
        LocalRect::terminal(Rect::new(area.x, y, area.width, 1)),
        &line.into(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree_request_payload;
    use bcode_plugin_sdk::tui::PluginTuiSurface;

    fn test_plugin_theme() -> bcode_plugin_sdk::tui::PluginTuiTheme {
        use bcode_plugin_sdk::tui::{
            PluginTuiDiffTheme, PluginTuiSourceTheme, PluginTuiSyntaxColor, PluginTuiSyntaxTheme,
            PluginTuiTheme,
        };
        let style = Style::new();
        let syntax = PluginTuiSyntaxColor::from_tui(bmux_tui::style::Color::Default);
        PluginTuiTheme {
            component_theme_version: bcode_plugin_sdk::tui::PLUGIN_TUI_COMPONENT_THEME_VERSION,
            terminal: None,
            canvas: style.bg(bmux_tui::style::Color::Blue),
            text: style.fg(bmux_tui::style::Color::White),
            muted: style.fg(bmux_tui::style::Color::Yellow),
            border: style.fg(bmux_tui::style::Color::Cyan),
            focused: style.fg(bmux_tui::style::Color::Magenta),
            selection: style
                .fg(bmux_tui::style::Color::Black)
                .bg(bmux_tui::style::Color::Green),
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
                text: syntax,
                comment: syntax,
                keyword: syntax,
                function: syntax,
                variable: syntax,
                string: syntax,
                number: syntax,
                type_name: syntax,
                operator: syntax,
                punctuation: syntax,
                heading: syntax,
                link: syntax,
                raw: syntax,
                constant: None,
                parameter: None,
                property: None,
                builtin: None,
                tag: None,
                attribute: None,
            },
            component: bcode_plugin_sdk::tui::ComponentTheme::terminal_default(),
        }
        .with_legacy_component()
    }

    struct KeymapHost(bcode_plugin_sdk::tui::keymap::KeymapRegistry);
    impl bcode_plugin_sdk::tui::PluginTuiHost for KeymapHost {
        fn spawn(&self, _task: bcode_plugin_sdk::tui::PluginTask) {}
        fn spawn_blocking(&self, _task: Box<dyn FnOnce() + Send + 'static>) {}
        fn request_redraw(&self) {}
        fn keymap_action(&self, scope: &str, stroke: bmux_keyboard::KeyStroke) -> Option<String> {
            self.0.action_for_key(scope, stroke).map(str::to_owned)
        }
        fn keymap_is_overridden(&self, scope: &str, stroke: bmux_keyboard::KeyStroke) -> bool {
            self.0.is_overridden_key(scope, stroke)
        }
    }

    #[test]
    fn worktree_navigation_remap_preserves_home_page_and_space_activation() {
        use bcode_plugin_sdk::tui::keymap::controls::{
            ControlAction, ControlInput, resolve_registry,
        };
        let definitions = worktree_tui_registry();
        let registry = resolve_registry(
            definitions.keymap_actions().iter().cloned(),
            std::collections::BTreeMap::from([(
                "worktree.list".into(),
                std::collections::BTreeMap::from([
                    ("ctrl+p".into(), ControlAction::Up.id()),
                    ("down".into(), String::new()),
                ]),
            )]),
        )
        .unwrap();
        let host = KeymapHost(registry);
        let input = |key| {
            ControlInput::from_host(
                &host as &dyn bcode_plugin_sdk::tui::PluginTuiHost,
                "worktree.list",
                bmux_keyboard::parse_key_stroke(key).unwrap(),
                ControlAction::NAVIGATION,
                false,
            )
        };
        assert_eq!(input("up"), ControlInput::Ignored);
        assert_eq!(input("k"), ControlInput::Ignored);
        assert_eq!(input("down"), ControlInput::Ignored);
        assert_eq!(input("ctrl+p"), ControlInput::Action(ControlAction::Up));
        assert_eq!(input("home"), ControlInput::Action(ControlAction::Home));
        assert_eq!(
            input("page_down"),
            ControlInput::Action(ControlAction::PageDown)
        );
        assert_eq!(
            host.0.action_for_key(
                "worktree.list",
                bmux_keyboard::parse_key_stroke("space").unwrap()
            ),
            Some(ControlAction::Toggle.id().as_str())
        );
    }

    #[test]
    fn worktree_surface_uses_host_theme_at_narrow_sizes() {
        let worktree = WorktreeInfo {
            path: PathBuf::from("/tmp/repo"),
            is_main: true,
            branch: Some("main".to_owned()),
            commit: Some("abc123".to_owned()),
        };
        let mut surface = WorktreeCommandSurface {
            hints: Vec::new(),
            id: "command.work-tree.attach",
            title: "Attach worktree",
            repo_path: PathBuf::from("/tmp/repo"),
            lines: vec!["Choose a worktree".to_owned(), "main".to_owned()],
            worktrees: vec![worktree],
            selected: 0,
            list_area: Rect::new(0, 0, 0, 0),
            status: None,
            create_name: String::new(),
            create_input: TextInputState::new(TextEditBuffer::from_text("")),
            input_area: Rect::new(0, 0, 0, 0),
            session_id: None,
            creation: Creation::Idle,
            inbound: Arc::default(),
            open_session: Arc::new(open_daemon_session),
        };
        let area = Rect::new(0, 0, 18, 8);
        let mut buffer = bmux_tui::buffer::Buffer::empty(area);
        let theme = test_plugin_theme();
        surface.render_with_theme(
            area,
            &mut PaintCx::new(&mut Frame::new(&mut buffer)),
            Some(&theme),
        );

        assert!(
            buffer
                .cells()
                .iter()
                .any(|cell| cell.style.bg == theme.canvas.bg)
        );
        assert!(
            buffer
                .cells()
                .iter()
                .any(|cell| cell.style.bg == theme.selection.bg)
        );
        assert!(surface.list_area.width <= area.width);
        assert!(surface.list_area.height <= area.height);
    }

    /// Runs tasks at once, so a poll after each step sees its result.
    struct InlineHost(bcode_plugin_sdk::tui::keymap::KeymapRegistry);
    impl PluginTuiHost for InlineHost {
        fn spawn(&self, task: bcode_plugin_sdk::tui::PluginTask) {
            futures::executor::block_on(task);
        }
        fn spawn_blocking(&self, task: Box<dyn FnOnce() + Send + 'static>) {
            task();
        }
        fn request_redraw(&self) {}
        fn keymap_action(&self, scope: &str, stroke: bmux_keyboard::KeyStroke) -> Option<String> {
            self.0.action_for_key(scope, stroke).map(str::to_owned)
        }
        fn keymap_is_overridden(&self, scope: &str, stroke: bmux_keyboard::KeyStroke) -> bool {
            self.0.is_overridden_key(scope, stroke)
        }
    }

    fn inline_host() -> InlineHost {
        InlineHost(
            bcode_plugin_sdk::tui::keymap::controls::resolve_registry(
                worktree_tui_registry().keymap_actions().iter().cloned(),
                std::collections::BTreeMap::new(),
            )
            .unwrap(),
        )
    }

    fn key(name: &str) -> Event {
        Event::Key(bmux_keyboard::parse_key_stroke(name).unwrap())
    }

    fn create_surface(
        repo_path: &std::path::Path,
        name: &str,
        session_id: Option<SessionId>,
        open_session: OpenSession,
    ) -> WorktreeCommandSurface {
        WorktreeCommandSurface {
            hints: Vec::new(),
            id: CREATE_SURFACE,
            title: "Create",
            repo_path: repo_path.to_path_buf(),
            lines: Vec::new(),
            worktrees: Vec::new(),
            selected: 0,
            list_area: Rect::new(0, 0, 0, 0),
            status: None,
            create_name: name.to_owned(),
            create_input: TextInputState::new(TextEditBuffer::from_text(name)),
            input_area: Rect::new(0, 0, 0, 0),
            session_id,
            creation: Creation::Idle,
            inbound: Arc::default(),
            open_session,
        }
    }

    fn outcome(action: PluginTuiAction) -> PluginTuiSurfaceOutcome {
        let PluginTuiAction::Close {
            outcome: Some(outcome),
        } = action
        else {
            panic!("the surface closes with an outcome: {action:?}");
        };
        serde_json::from_value(outcome).unwrap()
    }

    #[test]
    fn creating_without_a_session_opens_a_new_one_in_the_worktree() {
        let repo = crate::tests::committed_repository();
        let host = inline_host();
        let created = SessionId::new();
        let requested = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&requested);
        let mut surface = create_surface(
            repo.path(),
            "修正",
            None,
            Arc::new(move |name, directory| {
                *seen.lock().unwrap() = Some((name, directory));
                Box::pin(std::future::ready(Ok(created)))
            }),
        );

        assert_eq!(
            surface.handle_event(&key("enter"), &host),
            PluginTuiAction::Redraw
        );
        surface.handle_event(&key("x"), &host);
        surface.handle_event(&Event::Paste("late".to_owned()), &host);
        assert_eq!(surface.poll(&host), PluginTuiAction::Redraw);
        let outcome = outcome(surface.poll(&host));

        assert_eq!(outcome.open_session, Some(created));
        let (note, _) = outcome.append_text.unwrap().into_parts();
        assert!(note.starts_with("Created worktree: "), "{note}");
        assert_eq!(outcome.set_session_working_directory, None);
        let (name, directory) = requested.lock().unwrap().take().expect("session requested");
        assert_eq!(name, "修正");
        assert!(directory.join("README.md").is_file());
        assert!(directory.parent().unwrap().ends_with(".bcode/worktrees"));
    }

    #[test]
    fn creating_with_a_session_moves_it_and_creates_no_other() {
        let repo = crate::tests::committed_repository();
        let host = inline_host();
        let mut surface = create_surface(
            repo.path(),
            "mine",
            Some(SessionId::new()),
            Arc::new(|_, _| panic!("no session is created")),
        );

        surface.handle_event(&key("enter"), &host);
        let outcome = outcome(surface.poll(&host));

        assert_eq!(outcome.open_session, None);
        let directory = PathBuf::from(outcome.set_session_working_directory.unwrap());
        assert!(directory.join("README.md").is_file());
    }

    #[test]
    fn failures_are_told_and_leave_a_failed_name_to_edit() {
        let repo = crate::tests::committed_repository();
        let host = inline_host();
        let refuse: OpenSession =
            Arc::new(|_, _| Box::pin(std::future::ready(Err("daemon is away".to_owned()))));
        let mut surface = create_surface(repo.path(), "taken", None, Arc::clone(&refuse));
        surface.handle_event(&key("enter"), &host);
        assert_eq!(surface.poll(&host), PluginTuiAction::Redraw);
        let status = outcome(surface.poll(&host)).status.unwrap();
        assert!(status.contains("daemon is away"), "{status}");
        assert!(status.contains("taken"), "{status}");

        let mut again = create_surface(repo.path(), "taken", None, refuse);
        again.handle_event(&key("enter"), &host);
        assert_eq!(again.poll(&host), PluginTuiAction::Redraw);
        assert_eq!(again.creation, Creation::Idle);
        assert!(again.status.unwrap().contains("worktree create failed"));
    }

    #[test]
    fn q_types_into_the_name_and_escape_cancels() {
        let host = inline_host();
        let mut surface = create_surface(
            std::path::Path::new("/tmp/repo"),
            "",
            None,
            Arc::new(open_daemon_session),
        );

        assert_eq!(
            surface.handle_event(&key("q"), &host),
            PluginTuiAction::Redraw
        );
        assert_eq!(surface.create_name, "q");
        assert_eq!(
            surface.handle_event(&key("escape"), &host),
            PluginTuiAction::Close { outcome: None }
        );
    }

    #[test]
    fn worktree_selectable_list_supports_mouse_activation() {
        let items = [
            SelectableListItem::new("first", "first"),
            SelectableListItem::new("second", "second"),
        ];
        let list = SelectableList::new(&items);
        let mut state = worktree_list_state(0);
        let area = Rect::new(4, 3, 20, 2);
        let point = bmux_tui::geometry::Point::new(6, 4);

        assert_eq!(
            list.handle_event(
                area,
                &mut state,
                &Event::Mouse(bmux_tui::event::MouseEvent::new(
                    bmux_tui::event::MouseEventKind::Down(bmux_tui::event::MouseButton::Left,),
                    point,
                )),
            ),
            SelectableListOutcome::Redraw
        );
        assert_eq!(
            list.handle_event(
                area,
                &mut state,
                &Event::Mouse(bmux_tui::event::MouseEvent::new(
                    bmux_tui::event::MouseEventKind::Up(bmux_tui::event::MouseButton::Left),
                    point,
                )),
            ),
            SelectableListOutcome::Selected(1)
        );
    }

    #[test]
    fn worktree_name_input_handles_unicode_editing() {
        let mut state = TextInputState::new(TextEditBuffer::from_text("tree"));
        let policy = single_line_text_policy();
        let input = bmux_tui_components::text_input::TextInputControl::new(&policy);

        assert_eq!(
            input.handle_event(&mut state, &Event::Paste("-🙂".to_owned())),
            bmux_tui_components::text_input::TextInputOutcome::Edited
        );
        assert_eq!(state.buffer().text(), "tree-🙂");
    }

    #[test]
    fn worktree_requests_use_durable_generic_contributions_without_legacy_visuals() {
        let arguments = serde_json::json!({"name": "feature", "base_ref": "head"});
        let payload = worktree_request_payload("worktree.create", &arguments);
        assert_eq!(payload["operation"], "worktree.create");
        assert_eq!(payload["name"], "feature");
    }

    #[test]
    fn worktree_request_adapter_renders_generic_contribution_payload() {
        let arguments = serde_json::json!({"name": "feature", "base_ref": "head"});
        let payload = worktree_request_payload("worktree.create", &arguments);
        let rows = bcode_plugin_sdk::tui::PluginTuiVisualAdapter::rows(
            &WorktreeTuiVisualAdapter,
            WORKTREE_REQUEST_SCHEMA,
            &payload,
            &bcode_plugin_sdk::tui::PluginTuiVisualRenderContext::new(
                80,
                bcode_plugin_sdk::tui::PluginTuiDiffLayout::Unified,
                None,
            ),
        );
        let rendered = rows
            .iter()
            .flat_map(|line| &line.spans)
            .map(|span| span.content.as_str())
            .collect::<String>();
        assert!(rendered.contains("worktree.create"));
        assert!(rendered.contains("feature"));
        assert!(rendered.contains("head"));
    }
}
