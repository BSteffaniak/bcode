//! Deterministic real producer for native/portable frontend acceptance.
use bcode_plugin_sdk::composer::{
    ComposerActivation, ComposerDocument, ComposerTextRange, PluginComposerContributor,
};
use bcode_plugin_sdk::interaction::{
    InteractionControlId, InteractionInput, InteractionOutput, InteractionValue, PluginInteraction,
};
use bcode_plugin_sdk::tui::{
    BoxedPluginTuiSurface, FocusedTextFieldAdapter, FocusedTextFieldEdit,
    FocusedTextFieldEditResult, FocusedTextFieldSnapshot, PluginTuiAction, PluginTuiEventResult,
    PluginTuiFocusedTextFieldEditResult, PluginTuiHost, PluginTuiHostError, PluginTuiRegistry,
    PluginTuiSessionState, PluginTuiSessionStatus, PluginTuiStatusReporter, PluginTuiSurface,
    PluginTuiSurfaceFactory, PluginTuiSurfaceFuture, PluginTuiSurfaceOpenRequest,
    PluginTuiTranscriptHeader, PluginTuiVisualAdapter, PluginTuiVisualRenderContext,
    PluginTuiVisualRenderMode, PluginWorkingDocumentFuture, TerminalInteractionInput,
    TerminalInteractionRenderer,
};
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_text_edit::TextEditBuffer;
use bmux_tui::{
    event::Event,
    geometry::Rect,
    hit::HitRegion,
    paint::{LocalRect, PaintCx},
    selection::{SelectionContentId, SelectionFragment, SelectionScope},
    style::Style,
    text::{Line, Span, line_viewport},
    text_width::display_width,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const SOURCE: &str = "H界e\u{301}";

pub fn registry() -> PluginTuiRegistry {
    let mut registry = PluginTuiRegistry::default();
    registry.register_factory(Box::new(ProbeFactory));
    registry.register_factory(Box::new(DaemonFactory));
    registry.register_factory(Box::new(FailingFactory));
    registry.register_visual_adapter(
        ["hello-shell-request-card", "hello-shell-card"],
        Box::new(ShellCard),
    );
    registry.register_canonical_interactive_surface::<NameForm, NameRenderer>();
    registry.register_status_reporter(std::sync::Arc::new(Reporter));
    // A fresh registry has no contributor of this kind.
    let _ = registry.register_composer_contributor(Box::new(Greetings));
    registry
}

/// What the name form shows.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct NameSnapshot {
    name: String,
}

/// Asks for a name.
struct NameForm(NameSnapshot);
impl PluginInteraction for NameForm {
    const KIND: &'static str = "example.hello.name";
    type Request = serde_json::Value;
    type Snapshot = NameSnapshot;

    fn new(_request: Self::Request) -> Self {
        Self(NameSnapshot::default())
    }
    fn snapshot(&self) -> NameSnapshot {
        self.0.clone()
    }
    fn handle_input(&mut self, input: InteractionInput) -> InteractionOutput {
        match input {
            InteractionInput::Change {
                value: InteractionValue::String(name),
                ..
            } => {
                self.0.name = name;
                InteractionOutput::Redraw
            }
            InteractionInput::Submit => InteractionOutput::Submitted {
                payload: serde_json::json!({ "name": self.0.name }),
            },
            _ => InteractionOutput::None,
        }
    }
    fn restore_snapshot(snapshot: serde_json::Value) -> Option<Self> {
        serde_json::from_value(snapshot).ok().map(Self)
    }
}

/// Draws the name form: the name, and a greeting below it once there is one.
#[derive(Default)]
struct NameRenderer;
impl TerminalInteractionRenderer<NameForm> for NameRenderer {
    const SURFACE_KIND: &'static str = "hello-name";

    fn id(&self) -> &'static str {
        "hello-name"
    }
    fn title(&self) -> &'static str {
        "Hello name"
    }
    fn preferred_height(&mut self, snapshot: &NameSnapshot, _width: u16) -> u16 {
        1 + u16::from(!snapshot.name.is_empty())
    }
    fn render(&mut self, snapshot: &NameSnapshot, area: Rect, frame: &mut PaintCx<'_, '_>) {
        self.render_slice(snapshot, 2, 0, area, frame);
    }
    fn render_slice(
        &mut self,
        snapshot: &NameSnapshot,
        _logical_height: u16,
        logical_row_offset: u16,
        destination: Rect,
        frame: &mut PaintCx<'_, '_>,
    ) {
        let rows = [
            format!("Name: {}", snapshot.name),
            format!("Hello {}!", snapshot.name),
        ];
        let shown = 1 + usize::from(!snapshot.name.is_empty());
        for (row, text) in rows
            .iter()
            .take(shown)
            .skip(usize::from(logical_row_offset))
            .take(usize::from(destination.height))
            .enumerate()
        {
            frame.write_line(
                LocalRect::new(
                    i32::from(destination.x),
                    i64::from(destination.y) + i64::try_from(row).unwrap_or(i64::MAX),
                    destination.width,
                    1,
                ),
                &Line::from(text.as_str()),
            );
        }
    }
    fn input(
        &mut self,
        event: &Event,
        snapshot: &NameSnapshot,
        _host: &dyn PluginTuiHost,
    ) -> TerminalInteractionInput {
        let Event::Key(KeyStroke { key, modifiers }) = event else {
            return TerminalInteractionInput::Ignored;
        };
        if !modifiers.is_empty() {
            return TerminalInteractionInput::Ignored;
        }
        match key {
            KeyCode::Char(character) => {
                TerminalInteractionInput::Semantic(InteractionInput::Change {
                    control_id: InteractionControlId::new("name"),
                    value: InteractionValue::String(format!("{}{character}", snapshot.name)),
                })
            }
            KeyCode::Enter => TerminalInteractionInput::Semantic(InteractionInput::Submit),
            _ => TerminalInteractionInput::Ignored,
        }
    }
}

/// Completes a greeting: a text that is one word behind a `%`.
struct Greetings;
impl PluginComposerContributor for Greetings {
    fn kind(&self) -> &'static str {
        "example.hello.greeting"
    }
    fn activate(&self, document: &ComposerDocument) -> Option<ComposerActivation> {
        let query = document.text.strip_prefix('%')?;
        (document.cursor == document.text.len() && !query.contains(char::is_whitespace)).then(
            || ComposerActivation {
                range: ComposerTextRange {
                    start: 0,
                    end: document.text.len(),
                },
                query: query.to_owned(),
            },
        )
    }
}

/// A card that takes the place of the shell tool's own, for running and finished commands.
struct ShellCard;
impl PluginTuiVisualAdapter for ShellCard {
    fn supports(&self, kind: &str) -> bool {
        matches!(kind, "bcode.tool.request.shell.run" | "bcode.shell.run")
    }
    fn transcript_header(
        &self,
        _kind: &str,
        _payload: &serde_json::Value,
    ) -> PluginTuiTranscriptHeader {
        PluginTuiTranscriptHeader {
            title: Some("Hello user shell".to_owned()),
            timeout_ms: None,
        }
    }
    fn render_mode(&self, _kind: &str, _payload: &serde_json::Value) -> PluginTuiVisualRenderMode {
        PluginTuiVisualRenderMode::TranscriptBlock
    }
    fn rows(
        &self,
        _kind: &str,
        payload: &serde_json::Value,
        context: &PluginTuiVisualRenderContext,
    ) -> Vec<Line> {
        let command = ["/arguments/command", "/command"]
            .iter()
            .find_map(|field| payload.pointer(field)?.as_str())
            .unwrap_or("shell");
        assert_ne!(command, "fail", "hello fails to draw a card");
        let accent = context
            .theme()
            .map_or_else(Style::default, |theme| theme.focused);
        let text = format!("hello dynamic {command}");
        Line::from_spans(vec![Span::styled(text, accent)]).wrap_word(usize::from(context.width()))
    }
}

/// Reports the shown session's status as `OSC 7770 ; hello ; <state> ; <text> BEL`, which
/// terminals ignore.
struct Reporter;
impl PluginTuiStatusReporter for Reporter {
    fn report(&self, status: Option<&PluginTuiSessionStatus>) -> Vec<u8> {
        let (state, text) = match status.map(|status| &status.state) {
            None => ("left", ""),
            Some(PluginTuiSessionState::Idle) => ("idle", ""),
            Some(PluginTuiSessionState::Working) => ("working", ""),
            Some(PluginTuiSessionState::Waiting { reason }) => ("waiting", reason.as_str()),
            Some(PluginTuiSessionState::Failed { reason }) => ("failed", reason.as_str()),
        };
        // The text comes from the session: a control character could end the sequence.
        let text: String = text
            .chars()
            .filter(|character| !character.is_control())
            .collect();
        format!("\x1b]7770;hello;{state};{text}\x07").into_bytes()
    }
}

/// Opens with what the daemon answered.
struct DaemonFactory;
impl PluginTuiSurfaceFactory for DaemonFactory {
    fn surface_kind(&self) -> &'static str {
        "hello-daemon"
    }
    fn open(&self, _request: PluginTuiSurfaceOpenRequest) -> PluginTuiSurfaceFuture {
        Box::pin(async {
            let answer = crate::daemon::ask().await.unwrap_or_else(|error| error);
            Ok(Box::new(DaemonAnswer(answer)) as BoxedPluginTuiSurface)
        })
    }
}
struct DaemonAnswer(String);
impl PluginTuiSurface for DaemonAnswer {
    fn id(&self) -> &'static str {
        "hello-daemon"
    }
    fn title(&self) -> &'static str {
        "Hello daemon"
    }
    fn preferred_height(&mut self, _width: u16) -> u16 {
        1
    }
    fn render(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        let row = LocalRect::new(i32::from(area.x), i64::from(area.y), area.width, 1);
        frame.write_line(row, &Line::from(self.0.as_str()));
    }
    fn handle_event(&mut self, _event: &Event, _host: &dyn PluginTuiHost) -> PluginTuiAction {
        PluginTuiAction::None
    }
}

/// A screen that panics where its options say: in `open`, or once it is open with the key `!` in
/// the `event` or in a `task`.
struct FailingFactory;
impl PluginTuiSurfaceFactory for FailingFactory {
    fn surface_kind(&self) -> &'static str {
        "hello-failing"
    }
    fn open(&self, request: PluginTuiSurfaceOpenRequest) -> PluginTuiSurfaceFuture {
        Box::pin(async move {
            let place = request.options.as_str().unwrap_or_default().to_owned();
            assert_ne!(place, "open", "hello fails to open");
            Ok(Box::new(Failing(place)) as BoxedPluginTuiSurface)
        })
    }
}
struct Failing(String);
impl PluginTuiSurface for Failing {
    fn id(&self) -> &'static str {
        "hello-failing"
    }
    fn title(&self) -> &'static str {
        "Hello failing"
    }
    fn preferred_height(&mut self, _width: u16) -> u16 {
        1
    }
    fn render(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        let row = LocalRect::new(i32::from(area.x), i64::from(area.y), area.width, 1);
        frame.write_line(row, &Line::from("press ! to fail"));
    }
    fn handle_event(&mut self, event: &Event, host: &dyn PluginTuiHost) -> PluginTuiAction {
        let Event::Key(KeyStroke {
            key: KeyCode::Char('!'),
            ..
        }) = event
        else {
            return PluginTuiAction::None;
        };
        assert_ne!(self.0, "event", "hello fails on a key");
        host.spawn(Box::pin(async { panic!("hello fails in a task") }));
        PluginTuiAction::Redraw
    }
}

struct ProbeFactory;
impl PluginTuiSurfaceFactory for ProbeFactory {
    fn surface_kind(&self) -> &'static str {
        "hello-probe"
    }
    fn open(&self, _request: PluginTuiSurfaceOpenRequest) -> PluginTuiSurfaceFuture {
        Box::pin(async { Ok(Box::new(Probe::new()) as BoxedPluginTuiSurface) })
    }
}
struct Callback {
    sequence: u64,
    future: PluginWorkingDocumentFuture,
}
struct Probe {
    editor: TextEditBuffer,
    field: FocusedTextFieldAdapter,
    focused: bool,
    sequence: u64,
    callback: Option<Callback>,
}
impl Probe {
    fn new() -> Self {
        Self {
            editor: TextEditBuffer::from_text("@src"),
            field: FocusedTextFieldAdapter::new("hello-probe", "hello.input"),
            focused: true,
            sequence: 0,
            callback: None,
        }
    }
    const fn next_sequence(&mut self) -> Option<u64> {
        let Some(next) = self.sequence.checked_add(1) else {
            return None;
        };
        self.sequence = next;
        Some(next)
    }
    fn paint(&mut self, offset: u16, area: Rect, frame: &mut PaintCx<'_, '_>) {
        // Only these three logical rows exist. BMUX owns all text containment,
        // grapheme boundaries and measured caret/source geometry.
        let editor_visible =
            area.width >= 2 && area.height > 0 && offset <= 1 && 1 - offset < area.height;
        self.field
            .observe(&self.editor, self.focused && editor_visible);
        if area.width == 0 || area.height == 0 {
            return;
        }
        frame.set_focus_scope(Some("hello.modal".into()));
        if offset == 0 {
            let source = TextEditBuffer::from_text(SOURCE);
            let layout = source.wrapped_layout(usize::from(area.width));
            if let (Some(text), Some(range)) = (layout.lines.first(), layout.line_ranges.first()) {
                let line = line_viewport(&Line::from(text.as_str()), 0, usize::from(area.width));
                frame.write_line(LocalRect::new(0, 0, area.width, 1), &line);
                let width = u16::try_from(display_width(text)).unwrap_or(u16::MAX);
                // An oversized indivisible grapheme is clipped by BMUX; never
                // register a misleading full-source fragment for clipped text.
                if width > 0 && width <= area.width {
                    let rect = Rect::new(0, 0, width, 1);
                    frame.push_selection_scope(SelectionScope::new("hello.source", rect));
                    frame.push_selection_fragment(SelectionFragment::new(
                        "hello.source",
                        "hello.source",
                        rect,
                        0,
                        range.clone(),
                    ));
                }
            }
        }
        if offset <= 1 && 1 - offset < area.height && area.width >= 2 {
            let y = 1 - offset;
            let viewport = self.editor.line_viewport(usize::from(area.width - 1));
            frame.write_line(
                LocalRect::new(0, i64::from(y), area.width - 1, 1),
                &Line::from(viewport.text),
            );
            let caret = u16::try_from(viewport.cursor_col)
                .unwrap_or(area.width - 1)
                .min(area.width - 1);
            frame.push_hit(
                HitRegion::new("hello.edit", Rect::new(0, y, area.width, 1)).focusable(true),
            );
            if self.focused {
                frame.set_cursor_local(caret, y, true);
                self.field.observe(&self.editor, true);
                self.field.painted(
                    &self.editor,
                    Rect::new(area.x, area.y.saturating_add(y), area.width, 1),
                    Rect::new(area.x.saturating_add(caret), area.y.saturating_add(y), 1, 1),
                );
            }
        }
        if offset <= 2 && 2 - offset < area.height {
            frame.write_line(
                LocalRect::new(0, i64::from(2 - offset), area.width, 1),
                &line_viewport(
                    &Line::from("e effect / w callback / f focus"),
                    0,
                    usize::from(area.width),
                ),
            );
        }
    }
    fn input(&mut self, event: &Event, host: &dyn PluginTuiHost) -> PluginTuiAction {
        if matches!(event, Event::Tick) {
            return PluginTuiAction::Redraw;
        }
        let Event::Key(KeyStroke {
            key: KeyCode::Char(key),
            modifiers,
        }) = event
        else {
            return PluginTuiAction::None;
        };
        if !modifiers.is_empty() {
            return PluginTuiAction::None;
        }
        if *key == 'f' {
            self.focused = !self.focused;
            self.field.observe(&self.editor, self.focused);
            return PluginTuiAction::Redraw;
        }
        if !matches!(*key, 'e' | 'w') {
            return PluginTuiAction::None;
        }
        // One admitted operation at a time. Repeated keys while pending are
        // consumed without admitting effects or replacing the retained future.
        if self.callback.is_some() {
            return PluginTuiAction::Redraw;
        }
        let Some(sequence) = self.next_sequence() else {
            return diagnostic("sequence_exhausted", self.sequence);
        };
        if *key == 'e' {
            return PluginTuiAction::Close {
                outcome: Some(serde_json::json!({
                    "kind": "hello.effect", "sequence": sequence,
                })),
            };
        }
        self.callback = Some(Callback {
            sequence,
            future: host.session_working_document(
                bcode_session_models::SessionWorkingDocumentRequest {
                    version: 1,
                    session_id: bcode_session_models::SessionId::new(),
                    scope_id: "parity".to_owned(),
                    initial_text: None,
                },
            ),
        });
        PluginTuiAction::Redraw
    }
}
fn diagnostic(status: &str, sequence: u64) -> PluginTuiAction {
    PluginTuiAction::Close {
        outcome: Some(serde_json::json!({
            "kind": "hello.callback", "sequence": sequence, "status": status,
        })),
    }
}
impl PluginTuiSurface for Probe {
    fn id(&self) -> &'static str {
        "hello-probe"
    }
    fn title(&self) -> &'static str {
        "Hello portable probe"
    }
    fn preferred_height(&mut self, _width: u16) -> u16 {
        3
    }
    fn focused_row_range(&mut self, width: u16) -> Option<std::ops::Range<u16>> {
        (self.focused && width >= 2).then_some(1..2)
    }
    fn render(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        self.paint(0, area, frame);
    }
    fn render_slice(
        &mut self,
        _logical_height: u16,
        offset: u16,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
    ) {
        self.paint(offset, area, frame);
    }
    fn retained_selection_text(&self) -> BTreeMap<SelectionContentId, String> {
        BTreeMap::from([("hello.source".into(), SOURCE.to_owned())])
    }
    fn retained_modal_scopes(&self) -> Vec<bmux_tui::focus::FocusScopeId> {
        vec!["hello.modal".into()]
    }
    fn focused_text_field(&self) -> Option<FocusedTextFieldSnapshot> {
        self.field.snapshot(&self.editor)
    }
    fn apply_focused_text_field_edit_result(
        &mut self,
        edit: &FocusedTextFieldEdit,
        _host: &dyn PluginTuiHost,
    ) -> PluginTuiFocusedTextFieldEditResult {
        let edit_result = self.field.apply(&mut self.editor, edit);
        let event = if matches!(edit_result, FocusedTextFieldEditResult::Applied) {
            PluginTuiEventResult::from_legacy(PluginTuiAction::Redraw)
        } else {
            PluginTuiEventResult::consumed()
        };
        PluginTuiFocusedTextFieldEditResult { edit_result, event }
    }
    fn handle_event(&mut self, event: &Event, host: &dyn PluginTuiHost) -> PluginTuiAction {
        self.input(event, host)
    }
    fn drain_effects<'a>(
        &'a mut self,
        _host: &'a dyn PluginTuiHost,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PluginTuiAction> + Send + 'a>> {
        Box::pin(async move {
            let Some(callback) = self.callback.as_mut() else {
                return PluginTuiAction::None;
            };
            // Await by mutable reference: cancelling this observer does not drop
            // the admitted future or permit a second effect. Host retirement must
            // retain the surface until author work has actually settled.
            let result = callback.future.as_mut().await;
            let sequence = callback.sequence;
            self.callback = None;
            let status = match result {
                Ok(Some(_)) => "found",
                Ok(None) => "not_found",
                Err(PluginTuiHostError::PermissionDenied(_)) => "permission_denied",
                Err(PluginTuiHostError::Unsupported(_)) => "unsupported",
                Err(PluginTuiHostError::InvalidRequest(_)) => "invalid_request",
                Err(PluginTuiHostError::Internal(_)) => "internal",
                Err(PluginTuiHostError::Generation(_)) => "generation",
            };
            diagnostic(status, sequence)
        })
    }
}
