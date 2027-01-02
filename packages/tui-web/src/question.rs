//! Shared producer-owned question form, driven only by canonical snapshots.
use bcode_question_plugin::presentation::{
    DefaultQuestionInput, QuestionInputResult, QuestionInteractionController, QuestionPresentation,
    QuestionSnapshot,
};
use bcode_session_view_models::InteractionViewSummary;
use bcode_tool::{InteractionControlId, InteractionInput, InteractionOutput};
use bcode_tui_components::answer_guard::AnswerGuard;
use bmux_tui::{event::Event, geometry::Rect, paint::PaintCx};
use web_time::Instant;

/// Which control of the question has the focus here. It is never sent to the daemon.
#[derive(Clone)]
struct LocalFocus {
    control_id: InteractionControlId,
    /// An answer followed, when the daemon's controller had the focus here. If that moves with
    /// the answer, such as to what is wrong with it, the focus goes there.
    answered: Option<InteractionControlId>,
    /// Whether a committed frame showed it. Until then nobody knows what a key would do.
    seen: bool,
}

#[derive(Clone, Default)]
pub struct QuestionSurface {
    presentation: QuestionPresentation,
    /// The canonical question, and how it looks with the focus it has here.
    accepted: Option<(InteractionViewSummary, QuestionSnapshot)>,
    focus: Option<LocalFocus>,
    committed: Option<InteractionViewSummary>,
    inflight: bool,
    pub visible: bool,
    pub offset: u16,
    pub inline_item: Option<bcode_session_view_models::TranscriptViewItemId>,
    painted_area: Rect,
    committed_area: Rect,
    /// Whether the painted rows show the control that keys act on.
    painted_focus: bool,
    /// Whether keys may answer the question: its focused control has to be read first.
    key_guard: AnswerGuard,
    /// Whether clicks may answer it: any part of it has to be read first.
    pointer_guard: AnswerGuard,
}

struct EffectiveQuestionPort<'a>(&'a crate::policy::PolicyBindings);
impl bcode_question_plugin::presentation::QuestionInputPort for EffectiveQuestionPort<'_> {
    fn keymap_action(&self, scope: &str, stroke: bmux_keyboard::KeyStroke) -> Option<String> {
        if self.0.policy.is_none() {
            return bcode_question_plugin::presentation::QuestionInputPort::keymap_action(
                &DefaultQuestionInput,
                scope,
                stroke,
            );
        }
        match self.0.resolve(scope, stroke) {
            Some(crate::policy::BrowserResolvedBinding::Host { action }) => Some(action),
            _ => None,
        }
    }
    fn keymap_keys(&self, scope: &str, action: &str) -> Vec<String> {
        let Some(policy) = &self.0.policy else {
            return bcode_question_plugin::presentation::QuestionInputPort::keymap_keys(
                &DefaultQuestionInput,
                scope,
                action,
            );
        };
        policy.bindings.iter().filter(|binding| binding.scope == scope && matches!(&binding.binding, crate::policy::BrowserResolvedBinding::Host { action: id } if id == action))
            .map(|binding| binding.chord.iter().map(|key| format!("{}{}{}{}{}", if key.ctrl {"ctrl+"} else {""}, if key.alt {"alt+"} else {""}, if key.shift {"shift+"} else {""}, if key.meta {"meta+"} else {""}, key.key)).collect::<Vec<_>>().join(" ")).collect()
    }
    fn edit_key(
        &self,
        state: &mut bmux_tui_components::text_input::TextInputState,
        stroke: bmux_keyboard::KeyStroke,
    ) -> bool {
        if self.0.policy.is_none() {
            return bcode_question_plugin::presentation::QuestionInputPort::edit_key(
                &DefaultQuestionInput,
                state,
                stroke,
            );
        }
        let binding = self.0.resolve_text("question.text", stroke);
        let action = match binding.as_ref() {
            Some(crate::policy::BrowserResolvedBinding::Host { action }) => Some(action.as_str()),
            // Chord prefixes and explicit non-producer bindings are consumed,
            // not reinterpreted as literal input or native default bindings.
            Some(_) => Some(""),
            None => None,
        };
        bcode_question_plugin::presentation::edit_question_key(state, stroke, action)
    }
}

impl QuestionSurface {
    /// Fork all ephemeral input and render state for a speculative output frame.
    pub fn fork(&self) -> Self {
        Self {
            presentation: self.presentation.fork(),
            accepted: self.accepted.clone(),
            focus: self.focus.clone(),
            committed: self.committed.clone(),
            inflight: self.inflight,
            visible: self.visible,
            offset: self.offset,
            inline_item: self.inline_item.clone(),
            painted_area: self.painted_area,
            committed_area: self.committed_area,
            painted_focus: self.painted_focus,
            key_guard: self.key_guard,
            pointer_guard: self.pointer_guard,
        }
    }
    pub fn prepare(&mut self, bindings: &crate::policy::PolicyBindings) {
        self.presentation.set_theme(
            bindings
                .policy
                .as_ref()
                .map(crate::policy::BrowserPolicy::component_theme)
                .as_ref(),
        );
        self.presentation.prepare(&EffectiveQuestionPort(bindings));
    }
    pub fn accept(&mut self, interactions: &[InteractionViewSummary]) {
        let schema_valid = |interaction: &&InteractionViewSummary| {
            !interaction.resolved
                && interaction.producer_id.as_deref() == Some("bcode.question")
                && interaction.exchange_schema.as_deref() == Some("bcode.question.request")
                && interaction.exchange_schema_version == Some(1)
        };
        let next = interactions
            .iter()
            .find(schema_valid)
            .and_then(|interaction| {
                let snapshot =
                    serde_json::from_value::<QuestionSnapshot>(interaction.snapshot.clone()?)
                        .ok()?;
                // Validate through the producer checkpoint API, never by reconstructing
                // question transitions or controller fields in the browser adapter.
                QuestionInteractionController::from_snapshot(snapshot.clone()).ok()?;
                Some((interaction.clone(), snapshot))
            });
        if self
            .accepted
            .as_ref()
            .map(|(interaction, _)| &interaction.interaction_id)
            != next
                .as_ref()
                .map(|(interaction, _)| &interaction.interaction_id)
        {
            self.presentation = QuestionPresentation::default();
            self.focus = None;
            self.key_guard = AnswerGuard::Unseen;
            self.pointer_guard = AnswerGuard::Unseen;
            self.invalidate_geometry();
        }
        if self.accepted.as_ref().map(|(interaction, _)| interaction)
            != next.as_ref().map(|(interaction, _)| interaction)
        {
            self.inflight = false;
            if let (Some(focus), Some((_, snapshot))) = (&mut self.focus, &next)
                && let Some(before) = focus.answered.take()
                && before != snapshot.focused_control_id
            {
                self.focus = None;
            }
        }
        self.accepted = next;
        self.show_focus();
    }

    /// Show the focus that the question has here instead of the canonical one.
    fn show_focus(&mut self) {
        let (Some(focus), Some((_, snapshot))) = (&self.focus, &mut self.accepted) else {
            return;
        };
        if snapshot.focused_control_id == focus.control_id {
            return;
        }
        let Ok(mut controller) = QuestionInteractionController::from_snapshot(snapshot.clone())
        else {
            return;
        };
        controller.handle_input(InteractionInput::Focus {
            control_id: focus.control_id.clone(),
        });
        *snapshot = controller.snapshot();
    }

    pub const fn active(&self) -> bool {
        self.accepted.is_some()
    }

    pub fn height(&mut self, width: u16) -> u16 {
        self.accepted.as_ref().map_or(0, |(_, snapshot)| {
            self.presentation
                .preferred_height(snapshot, width)
                .min(4096)
        })
    }

    pub fn focused_rows(&mut self, width: u16) -> std::ops::Range<u16> {
        self.accepted.as_ref().map_or(0..0, |(_, snapshot)| {
            self.presentation.focused_rows(snapshot, width)
        })
    }

    pub fn interaction_id(&self) -> Option<&str> {
        Some(&self.accepted.as_ref()?.0.interaction_id)
    }

    /// The question on the screen that keys go to. There is none until it was read.
    pub fn owner_id(&self) -> Option<&str> {
        if !self.key_guard.is_open() {
            return None;
        }
        Some(&self.committed.as_ref()?.interaction_id)
    }

    /// The text selected in the custom answer that the last committed frame shows.
    pub fn selected_text(&self) -> Option<String> {
        self.committed.as_ref()?;
        self.presentation.selected_text(&self.accepted.as_ref()?.1)
    }

    pub fn invalidate_geometry(&mut self) {
        self.committed = None;
        self.visible = false;
        self.painted_area = Rect::default();
        self.committed_area = Rect::default();
    }

    pub fn paint_slice(&mut self, offset: u16, area: Rect, cx: &mut PaintCx<'_, '_>) {
        // Renderer hit/cursor caches are updated during paint; failed output
        // must not admit those caches against the previous visible scene.
        self.committed = None;
        let Some((_, snapshot)) = &self.accepted else {
            return;
        };
        self.painted_area = area;
        let focused = self.presentation.focused_rows(snapshot, area.width);
        self.painted_focus =
            focused.start < offset.saturating_add(area.height) && offset < focused.end;
        let cursor = cx.cursor();
        cx.with_child(0, 0, bmux_tui::paint::LocalRect::terminal(area), |cx| {
            self.presentation.render_slice(snapshot, offset, area, cx);
        });
        if !self.key_guard.is_open() && cx.cursor() != cursor {
            // Typing still goes to the composer, so its cursor is the one to show.
            match cursor {
                Some(cursor) => cx.set_cursor(cursor.position, cursor.visible),
                None => cx.hide_cursor(),
            }
        }
    }

    /// The user pressed something at `now`, whatever it was meant for.
    pub fn note_input(&mut self, now: Instant) {
        self.key_guard.input(now);
        self.pointer_guard.input(now);
    }

    /// Let answers in once the question was on the screen long enough. Returns whether that
    /// changed where the keys go.
    pub fn elapse(&mut self, now: Instant) -> bool {
        self.pointer_guard.elapse(now);
        self.key_guard.elapse(now)
    }

    /// When [`Self::elapse`] is due next.
    pub fn answerable_at(&self) -> Option<Instant> {
        match (self.key_guard.due(), self.pointer_guard.due()) {
            (Some(keys), Some(pointer)) => Some(keys.min(pointer)),
            (keys, pointer) => keys.or(pointer),
        }
    }

    /// Whether `event` may act on the question, which was read by then.
    pub const fn takes(&self, event: &Event) -> bool {
        match event {
            Event::Mouse(_) => self.pointer_guard.is_open(),
            _ => self.key_guard.is_open(),
        }
    }

    /// The frame painted last is on the screen since `now`: with the question `visible`, or with
    /// something that `covered` it, so that it has to be read again.
    pub fn commit(&mut self, visible: bool, covered: bool, now: Instant) {
        if covered {
            self.key_guard = AnswerGuard::Unseen;
            self.pointer_guard = AnswerGuard::Unseen;
        } else {
            let painted = visible && !self.painted_area.is_empty();
            self.key_guard.presented(painted && self.painted_focus, now);
            self.pointer_guard.presented(painted, now);
        }
        if let Some(focus) = &mut self.focus {
            focus.seen |= visible;
        }
        self.committed_area = if visible {
            self.painted_area
        } else {
            Rect::default()
        };
        self.committed = visible
            .then(|| {
                self.accepted
                    .as_ref()
                    .map(|(interaction, _)| interaction.clone())
            })
            .flatten();
    }

    pub fn acknowledge(&mut self) {
        self.inflight = false;
        self.committed = None;
    }

    pub const fn owns_pointer(&self, event: &Event) -> bool {
        match event {
            Event::Mouse(mouse) => {
                self.committed_area.contains(mouse.position)
                    && !matches!(
                        mouse.kind,
                        bmux_tui::event::MouseEventKind::ScrollUp
                            | bmux_tui::event::MouseEventKind::ScrollDown
                    )
            }
            _ => true,
        }
    }

    /// Whether the last committed frame shows this question and no answer is on its way.
    fn takes_input(&self) -> bool {
        !self.inflight
            && self.focus.as_ref().is_none_or(|focus| focus.seen)
            && self
                .accepted
                .as_ref()
                .is_some_and(|(interaction, _)| self.committed.as_ref() == Some(interaction))
    }

    /// Route `event`. `held`: it repeats a key that is held down, which moves and edits but does not
    /// answer, whatever key the keymap binds: the next question may be shown already.
    pub fn input(
        &mut self,
        event: &Event,
        held: bool,
        bindings: &crate::policy::PolicyBindings,
    ) -> Option<serde_json::Value> {
        if !self.takes_input()
            || (!self.visible && matches!(event, Event::Mouse(_)))
            || !self.takes(event)
        {
            return None;
        }
        let (_, snapshot) = self.accepted.as_ref()?;
        let result = self
            .presentation
            .input(event, snapshot, &EffectiveQuestionPort(bindings));
        self.intent(result, held)
    }

    /// Remove what is selected in the custom answer.
    pub fn delete_selection(&mut self) -> Option<serde_json::Value> {
        if !self.takes_input() || !self.key_guard.is_open() {
            return None;
        }
        let (_, snapshot) = self.accepted.as_ref()?;
        let result = self.presentation.delete_selection(snapshot);
        self.intent(result, false)
    }

    /// Move the focus, which only this surface knows, and show where it is.
    fn move_focus(&mut self, input: InteractionInput) {
        let Some((_, snapshot)) = &mut self.accepted else {
            return;
        };
        let Ok(mut controller) = QuestionInteractionController::from_snapshot(snapshot.clone())
        else {
            return;
        };
        if controller.handle_input(input) != InteractionOutput::Redraw {
            return;
        }
        *snapshot = controller.snapshot();
        self.focus = Some(LocalFocus {
            control_id: snapshot.focused_control_id.clone(),
            answered: None,
            seen: false,
        });
    }

    /// The intent that carries `result` to the question. A `held` key gives no answer.
    fn intent(&mut self, result: QuestionInputResult, held: bool) -> Option<serde_json::Value> {
        let QuestionInputResult::Semantic(input) = result else {
            return None;
        };
        if matches!(
            input,
            InteractionInput::Focus { .. }
                | InteractionInput::Navigate { .. }
                | InteractionInput::Blur { .. }
        ) {
            self.move_focus(input);
            return None;
        }
        let input = serde_json::to_value(input).ok()?;
        match input.get("type").and_then(serde_json::Value::as_str) {
            // Tick and host-owned final resolution are never browser actions.
            Some("tick") => return None,
            Some("activate" | "submit" | "cancel") if held => return None,
            _ => {}
        }
        let action = serde_json::json!({
            "type":"interaction", "interaction_id": self.interaction_id()?, "input": input,
        })
        .to_string();
        // Leave room for the envelope. The editor returns to the canonical answer.
        if action.len() > crate::MAX_REQUEST_BYTES - 1024 {
            return Some(serde_json::json!({"type":"unavailable",
                "message":"This answer is too long to send from the browser; the last change was not made."}));
        }
        self.inflight = true;
        if let Some(focus) = &mut self.focus {
            focus.answered = self.accepted.as_ref().and_then(|(interaction, _)| {
                let canonical = interaction.snapshot.as_ref()?.get("focused_control_id")?;
                serde_json::from_value(canonical.clone()).ok()
            });
        }
        Some(serde_json::json!({"type":"control", "action_json": action}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_question_plugin::presentation::QuestionInputPort;
    use bmux_keyboard::{KeyCode, KeyStroke};
    use bmux_text_edit::{TextEditBuffer, TextMotion};
    use bmux_tui_components::text_input::TextInputState;

    /// Commit the painted question, which the user then reads.
    fn commit_as_read(surface: &mut QuestionSurface) {
        let shown = Instant::now();
        surface.commit(true, false, shown);
        surface.elapse(shown + bcode_tui_components::answer_guard::READ_TIME);
    }

    fn bindings() -> crate::policy::PolicyBindings {
        let mut bindings = crate::policy::PolicyBindings::default();
        let stroke = |key: &str| crate::policy::BrowserStroke {
            key: key.into(),
            ctrl: false,
            alt: false,
            shift: false,
            meta: false,
        };
        bindings.replace(serde_json::from_value(serde_json::json!({
            "schema_version":1,"revision":"question-text-test","styles":{},
            "bindings":[
                {"scope":"question.text","chord":[stroke("h")],"binding":{"type":"host","action":"tui.control.left"}},
                {"scope":"question.text","chord":[stroke("d")],"binding":{"type":"host","action":"tui.control.delete"}},
                {"scope":"question.text","chord":[stroke("u")],"binding":{"type":"host","action":"unknown"}},
                {"scope":"question.text","chord":[stroke("e")],"binding":{"type":"host","action":""}},
                {"scope":"question.text","chord":[stroke("i")],"binding":{"type":"ignored"}},
                {"scope":"question.text","chord":[stroke("g"),stroke("g")],"binding":{"type":"host","action":"tui.control.line_start"}}
            ]
        })).unwrap());
        bindings
    }

    fn custom_submit_bindings(
        key: &str,
        binding: &serde_json::Value,
    ) -> crate::policy::PolicyBindings {
        let mut bindings = crate::policy::PolicyBindings::default();
        bindings.replace(
            serde_json::from_value(serde_json::json!({
                "schema_version":1,"revision":"custom-submit-test","styles":{},
                "bindings":[{"scope":"question","chord":[{"key":key,"ctrl":true,
                    "alt":false,"shift":false,"meta":false}],"binding":binding}]
            }))
            .unwrap(),
        );
        bindings
    }

    #[test]
    fn custom_submit_obeys_effective_binding_and_committed_inflight_fences() {
        let request = bcode_question_plugin::parse_question_request(serde_json::json!({
            "questions":[{"question":"Describe","required":true}]
        }))
        .unwrap();
        let mut checkpoint =
            serde_json::to_value(QuestionInteractionController::new(request).snapshot()).unwrap();
        checkpoint["answers"][0]["custom"] = serde_json::json!("browser custom 日本語 🦀 e\u{301}");
        let snapshot: QuestionSnapshot = serde_json::from_value(checkpoint).unwrap();
        let interaction: InteractionViewSummary = serde_json::from_value(serde_json::json!({
            "interaction_id":"custom-submit","producer_id":"bcode.question",
            "exchange_schema":"bcode.question.request","exchange_schema_version":1,
            "kind":"bcode.question","required":true,"snapshot":snapshot,"resolved":false,
            "tool_call_id":null,"title":null,"resolution":null
        }))
        .unwrap();
        for (submit_key, ctrl) in [("Enter", true), ("s", true)] {
            let mut bindings = custom_submit_bindings(
                submit_key,
                &serde_json::json!({"type":"host","action":"question.submit"}),
            );
            let mut surface = QuestionSurface::default();
            surface.accept(std::slice::from_ref(&interaction));
            surface.prepare(&bindings);
            let area = Rect::new(0, 0, 60, surface.height(60));
            let mut buffer = bmux_tui::buffer::Buffer::empty(area);
            let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
            surface.paint_slice(0, area, &mut PaintCx::new(&mut frame));
            surface.visible = true;
            commit_as_read(&mut surface);
            let submit = Event::Key(bmux_keyboard::KeyStroke::with_modifiers(
                if submit_key == "Enter" {
                    bmux_keyboard::KeyCode::Enter
                } else {
                    bmux_keyboard::KeyCode::Char('s')
                },
                bmux_keyboard::Modifiers {
                    ctrl,
                    ..bmux_keyboard::Modifiers::NONE
                },
            ));
            bindings.begin_event();
            assert!(
                surface
                    .input(
                        &Event::Key(KeyStroke::simple(KeyCode::Enter)),
                        false,
                        &bindings
                    )
                    .is_none()
            );
            if submit_key != "Enter" {
                bindings.begin_event();
                assert!(
                    surface
                        .input(
                            &Event::Key(bmux_keyboard::parse_key_stroke("ctrl+enter").unwrap()),
                            false,
                            &bindings
                        )
                        .is_none()
                );
            }
            bindings.begin_event();
            let intent = surface
                .input(&submit, false, &bindings)
                .expect("configured custom submit");
            let action: serde_json::Value =
                serde_json::from_str(intent["action_json"].as_str().unwrap()).unwrap();
            assert_eq!(action["interaction_id"], "custom-submit");
            assert_eq!(action["input"]["type"], "submit");
            let mut restored =
                QuestionInteractionController::from_snapshot(snapshot.clone()).unwrap();
            let output = serde_json::to_value(restored.handle_input_at_revision(
                snapshot.revision,
                serde_json::from_value(action["input"].clone()).unwrap(),
            ))
            .unwrap();
            assert_eq!(output["type"], "submitted");
            assert_eq!(
                output["payload"]["questions"][0]["custom"],
                "browser custom 日本語 🦀 e\u{301}"
            );
            assert!(surface.input(&submit, false, &bindings).is_none());
            surface.acknowledge();
            assert!(
                surface.input(&submit, false, &bindings).is_none(),
                "ack alone must not restore committed geometry"
            );
            commit_as_read(&mut surface);
            bindings = custom_submit_bindings(submit_key, &serde_json::json!({"type":"ignored"}));
            bindings.begin_event();
            assert!(
                surface.input(&submit, false, &bindings).is_none(),
                "explicit unbind must not fall back"
            );
        }
    }

    #[test]
    fn the_focus_stays_here_until_an_answer_moves_it() {
        let request = bcode_question_plugin::parse_question_request(serde_json::json!({
            "questions":[{"question":"Which?","options":[{"label":"A","value":"a"},{"label":"B","value":"b"}]}]
        }))
        .unwrap();
        let mut daemon = QuestionInteractionController::new(request);
        let asked = |daemon: &QuestionInteractionController| -> InteractionViewSummary {
            serde_json::from_value(serde_json::json!({
                "interaction_id":"focus","producer_id":"bcode.question",
                "exchange_schema":"bcode.question.request","exchange_schema_version":1,
                "kind":"bcode.question","required":true,"snapshot":daemon.snapshot(),
                "resolved":false,"tool_call_id":null,"title":null,"resolution":null
            }))
            .unwrap()
        };
        let bindings = crate::policy::PolicyBindings::default();
        let mut surface = QuestionSurface::default();
        let show = |surface: &mut QuestionSurface| {
            surface.prepare(&bindings);
            let area = Rect::new(0, 0, 60, surface.height(60));
            let mut buffer = bmux_tui::buffer::Buffer::empty(area);
            let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
            surface.paint_slice(0, area, &mut PaintCx::new(&mut frame));
            surface.visible = true;
            commit_as_read(surface);
        };
        let focused = |surface: &QuestionSurface| {
            let (_, snapshot) = surface.accepted.as_ref().unwrap();
            snapshot.focused_control_id.as_str().to_owned()
        };
        let down = Event::Key(KeyStroke::simple(KeyCode::Down));
        let choose = Event::Key(KeyStroke::simple(KeyCode::Space));
        surface.accept(&[asked(&daemon)]);
        show(&mut surface);
        let first = focused(&surface);
        assert!(surface.input(&down, false, &bindings).is_none());
        let second = focused(&surface);
        assert_ne!(second, first);
        assert!(
            surface.input(&choose, false, &bindings).is_none(),
            "nobody has seen yet what has the focus"
        );
        // The same question from the daemon says nothing about the focus here.
        surface.accept(&[asked(&daemon)]);
        assert_eq!(focused(&surface), second);
        show(&mut surface);
        let chosen = surface.input(&choose, false, &bindings).expect("a choice");
        let action: serde_json::Value =
            serde_json::from_str(chosen["action_json"].as_str().unwrap()).unwrap();
        assert_eq!(action["input"]["type"], "activate");
        assert_eq!(action["input"]["control_id"], second);

        // A durable question keeps its answers, and no focus that could move with them.
        daemon.handle_input(serde_json::from_value(action["input"].clone()).unwrap());
        daemon.handle_input(InteractionInput::Focus {
            control_id: InteractionControlId::new(first),
        });
        surface.accept(&[asked(&daemon)]);
        assert_eq!(focused(&surface), second);
        show(&mut surface);
        surface
            .input(&choose, false, &bindings)
            .expect("another choice");
        // A controller that moves the focus with the answer decides where it is.
        daemon.handle_input(InteractionInput::Focus {
            control_id: InteractionControlId::new("submit"),
        });
        surface.accept(&[asked(&daemon)]);
        assert_eq!(focused(&surface), "submit");
    }

    #[test]
    fn failed_candidate_question_geometry_restores_hits_and_editor_cursor() {
        let request = bcode_question_plugin::parse_question_request(serde_json::json!({
            "questions":[{"question":"Describe","required":true}]
        }))
        .unwrap();
        let mut snapshot =
            serde_json::to_value(QuestionInteractionController::new(request).snapshot()).unwrap();
        snapshot["answers"][0]["custom"] = serde_json::json!("界λ");
        let snapshot =
            QuestionInteractionController::from_snapshot(serde_json::from_value(snapshot).unwrap())
                .unwrap()
                .snapshot();
        let interaction: InteractionViewSummary = serde_json::from_value(serde_json::json!({
            "interaction_id":"rollback","producer_id":"bcode.question","exchange_schema":"bcode.question.request",
            "exchange_schema_version":1,"kind":"bcode.question","required":true,"snapshot":snapshot,"resolved":false,
            "tool_call_id":null,"title":null,"resolution":null
        })).unwrap();
        let bindings = crate::policy::PolicyBindings::default();
        let mut question = QuestionSurface::default();
        question.accept(&[interaction]);
        question.prepare(&bindings);
        let height = question.height(40);
        let mut buffer = bmux_tui::buffer::Buffer::empty(Rect::new(0, 0, 40, 80));
        let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
        let committed = Rect::new(0, 0, 40, height);
        question.paint_slice(0, committed, &mut PaintCx::new(&mut frame));
        question.visible = true;
        commit_as_read(&mut question);
        assert!(
            question
                .input(
                    &Event::Key(KeyStroke::simple(KeyCode::Home)),
                    false,
                    &bindings
                )
                .is_none()
        );
        let mut candidate_question = question.fork();
        let candidate = Rect::new(0, 40, 40, height);
        candidate_question.invalidate_geometry();
        candidate_question.paint_slice(0, candidate, &mut PaintCx::new(&mut frame));
        // The enclosing output failed: discard the producer fork without
        // repainting old pixels or resetting editor history/selection.
        drop(candidate_question);
        let mouse = |y| {
            Event::Mouse(bmux_tui::event::MouseEvent::new(
                bmux_tui::event::MouseEventKind::Down(bmux_tui::event::MouseButton::Left),
                bmux_tui::geometry::Point::new(1, y),
            ))
        };
        assert!(question.owns_pointer(&mouse(1)));
        assert!(!question.owns_pointer(&mouse(41)));
        let intent = question
            .input(
                &Event::Key(KeyStroke::simple(KeyCode::Char('X'))),
                false,
                &bindings,
            )
            .unwrap();
        let action: serde_json::Value =
            serde_json::from_str(intent["action_json"].as_str().unwrap()).unwrap();
        assert_eq!(action["input"]["type"], "change");
        assert_eq!(action["input"]["value"], "X界λ");
    }

    #[test]
    fn custom_text_remaps_unknown_bindings_chords_and_literals() {
        let bindings = bindings();
        let port = EffectiveQuestionPort(&bindings);
        let mut state = TextInputState::new(TextEditBuffer::from_text("界λ"));
        state.buffer_mut().move_cursor(TextMotion::End);
        for character in ['h', 'u', 'e', 'i', 'g'] {
            bindings.begin_event();
            assert!(port.edit_key(&mut state, KeyStroke::simple(KeyCode::Char(character))));
            assert_eq!(state.buffer().text(), "界λ");
        }
        bindings.cancel_chord();
        assert!(port.edit_key(&mut state, KeyStroke::simple(KeyCode::Char('d'))));
        assert_eq!(state.buffer().text(), "界");
        bindings.begin_event();
        assert!(port.edit_key(&mut state, KeyStroke::simple(KeyCode::Char('X'))));
        assert_eq!(state.buffer().text(), "界X");
    }

    #[test]
    fn cursor_and_unknown_actions_do_not_emit_semantic_changes() {
        let bindings = bindings();
        let port = EffectiveQuestionPort(&bindings);
        let request = bcode_question_plugin::parse_question_request(serde_json::json!({
            "questions":[{"question":"Describe","required":true}]
        }))
        .unwrap();
        let controller = QuestionInteractionController::new(request);
        let snapshot = controller.snapshot();
        let original = serde_json::to_value(&snapshot).unwrap();
        let mut form = QuestionPresentation::default();
        form.prepare(&port);
        let area = Rect::new(0, 0, 40, form.preferred_height(&snapshot, 40));
        let mut buffer = bmux_tui::buffer::Buffer::empty(area);
        let mut frame = bmux_tui::frame::Frame::new(&mut buffer);
        form.render_slice(&snapshot, 0, area, &mut PaintCx::new(&mut frame));
        for character in ['h', 'u', 'e', 'i', 'g'] {
            bindings.begin_event();
            assert!(matches!(
                form.input(
                    &Event::Key(KeyStroke::simple(KeyCode::Char(character))),
                    &snapshot,
                    &port
                ),
                QuestionInputResult::Consumed
            ));
            assert_eq!(
                serde_json::to_value(controller.snapshot()).unwrap(),
                original
            );
        }
    }
}
