use std::time::{Duration, Instant};

use bcode_config::{
    PresentationStreamingConfig, StreamingInterpolationCurveConfig, StreamingKindLiveConfig,
    StreamingKindSmoothConfig, StreamingLiveModeConfig, StreamingPresentationOverride,
};
use bcode_session_models::{
    ModelTurnOutcome, SessionEvent, SessionEventKind, SessionId, SessionLiveEvent,
    SessionLiveEventKind, TextStreamOperation, TextStreamTerminalStatus, TextStreamUpdate,
};
use bcode_session_view::SessionView;
use bcode_session_view_models::{StreamingKind, StreamingPresentationPolicy};
use bmux_keyboard::KeyStroke;
use bmux_tui::event::{Event, MouseEvent};
use bmux_tui::geometry::Rect;
use bmux_tui_components::action_row::{ActionButton, ActionRow, ActionRowOutcome, ActionRowState};

use super::streaming_source_scenario::{
    StreamingSamplePart, StreamingSourcePolicy, StreamingSourcePreset, StreamingSourceScenario,
};

const TURN_ID: &str = "streaming-configurator-turn";
const SEGMENT_ID: &str = "streaming-configurator-segment";
const TOOL_CALL_ID: &str = "streaming-configurator-write";
const COMPLETED_HOLD: Duration = Duration::from_millis(1_500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaybackPhase {
    Running,
    Paused,
    Completed,
}

/// The settings the configurator edits: the global values, or one streaming kind's.
pub const CONFIGURATOR_KINDS: [Option<StreamingKind>; 5] = [
    None,
    Some(StreamingKind::Markdown),
    Some(StreamingKind::Reasoning),
    Some(StreamingKind::Pages),
    Some(StreamingKind::ToolPreviews),
];

/// Display name of a configurator kind (`None` is the global settings).
#[must_use]
pub const fn kind_name(kind: Option<StreamingKind>) -> &'static str {
    match kind {
        None => "Global",
        Some(StreamingKind::Markdown) => "Markdown",
        Some(StreamingKind::Reasoning) => "Reasoning",
        Some(StreamingKind::Pages) => "Pages",
        Some(StreamingKind::ToolPreviews) => "Tool previews",
    }
}

/// Configurator setting row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamingConfiguratorFocus {
    /// Which settings the live and smoothing rows edit.
    Kind,
    /// Live mode of the selected kind.
    Live,
    /// Smoothing of the selected kind.
    Smooth,
    /// Interpolation curve.
    Curve,
    /// Nominal grapheme rate.
    GraphemesPerSecond,
    /// Maximum accepted-text backlog age.
    MaxLag,
    /// Provider simulation preset.
    SourcePreset,
    /// Target provider chunk size.
    SourceChunkSize,
    /// Provider chunk-size variation.
    SourceSizeVariation,
    /// Base provider chunk interval.
    SourceInterval,
    /// Provider interval variation.
    SourceIntervalVariation,
    /// Return the selected kind's settings to their declarative values.
    ResetKind,
    /// Apply declarative fallback by clearing the override.
    Reset,
}

impl StreamingConfiguratorFocus {
    const ALL: [Self; 13] = [
        Self::Kind,
        Self::Live,
        Self::Smooth,
        Self::Curve,
        Self::GraphemesPerSecond,
        Self::MaxLag,
        Self::SourcePreset,
        Self::SourceChunkSize,
        Self::SourceSizeVariation,
        Self::SourceInterval,
        Self::SourceIntervalVariation,
        Self::ResetKind,
        Self::Reset,
    ];

    const fn is_source(self) -> bool {
        matches!(
            self,
            Self::SourcePreset
                | Self::SourceChunkSize
                | Self::SourceSizeVariation
                | Self::SourceInterval
                | Self::SourceIntervalVariation
        )
    }
}

/// Result of handling one configurator key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamingConfiguratorOutcome {
    /// State changed and the surface remains open.
    Handled,
    /// Apply the selected override and close.
    Apply(StreamingPresentationOverride),
    /// Clear the override, apply the declarative fallback, and close.
    Reset,
    /// Close without changing active or persisted policy.
    Cancel,
    /// The key is not owned by the configurator.
    Ignored,
}

/// Committed geometry for component-owned configurator controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamingConfiguratorGeometry {
    /// Kind selector action row area.
    pub kind: Rect,
    /// Live mode action row area.
    pub live: Rect,
    /// Smoothing action row area.
    pub smooth: Rect,
    /// Curve action row area.
    pub curve: Rect,
    /// Rate decrement/increment action row area.
    pub rate: Rect,
    /// Lag decrement/increment action row area.
    pub lag: Rect,
    /// Preset action row area.
    pub source_preset: Rect,
    /// Source chunk-size action row area.
    pub source_chunk_size: Rect,
    /// Source size-variation action row area.
    pub source_size_variation: Rect,
    /// Source interval action row area.
    pub source_interval: Rect,
    /// Source interval-variation action row area.
    pub source_interval_variation: Rect,
    /// Reset kind/reset all/apply/cancel action row area.
    pub outcomes: Rect,
    /// Complete opaque surface area used to capture otherwise-ignored mouse events.
    pub surface: Rect,
}

/// Inputs the preview panes render the sample with: the session's theme and structure.
#[derive(Clone)]
pub struct StreamingPreviewInputs {
    /// Theme the transcript renders with.
    pub theme: std::sync::Arc<bcode_tui_theme::definition::ResolvedThemeDefinition>,
    /// Structure configuration of the transcript.
    pub structure: bcode_tui_transcript::units::structure::StructureConfig,
}

impl Default for StreamingPreviewInputs {
    fn default() -> Self {
        let theme = std::sync::Arc::new(
            bcode_tui_theme::definition::ResolvedThemeDefinition::empty("default", "Default"),
        );
        let structure = crate::appearance_picker_sample::theme_structure_config(&theme);
        Self { theme, structure }
    }
}

/// Complete local state for the streaming configurator surface.
pub struct StreamingConfiguratorState {
    controller: StreamingPreviewController,
    selected: PresentationStreamingConfig,
    declarative_fallback: PresentationStreamingConfig,
    kind: Option<StreamingKind>,
    focus: StreamingConfiguratorFocus,
    reset_pending: bool,
    kind_actions: ActionRowState,
    live_actions: ActionRowState,
    smooth_actions: ActionRowState,
    curve_actions: ActionRowState,
    rate_actions: ActionRowState,
    lag_actions: ActionRowState,
    source_preset_actions: ActionRowState,
    source_chunk_size_actions: ActionRowState,
    source_size_variation_actions: ActionRowState,
    source_interval_actions: ActionRowState,
    source_interval_variation_actions: ActionRowState,
    outcome_actions: ActionRowState,
    committed_geometry: Option<StreamingConfiguratorGeometry>,
    preview_scroll_rows: usize,
    follow_latest: bool,
    preview_inputs: StreamingPreviewInputs,
    preview_cache: std::cell::RefCell<PreviewCache>,
}

/// Laid-out preview panes, kept while their inputs are unchanged.
#[derive(Default)]
struct PreviewCache {
    raw: Option<(
        PreviewKey,
        std::sync::Arc<bcode_tui_transcript::sample::SampleLayout>,
    )>,
    selected: Option<(
        PreviewKey,
        std::sync::Arc<bcode_tui_transcript::sample::SampleLayout>,
    )>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PreviewKey {
    revision: u64,
    width: u16,
    live: bcode_tui_transcript::layout::context::StreamingLive,
}

impl StreamingConfiguratorState {
    /// Create configurator state from the effective and declarative settings.
    #[must_use]
    pub fn new(
        now: Instant,
        effective: PresentationStreamingConfig,
        declarative_fallback: PresentationStreamingConfig,
    ) -> Self {
        let mut state = Self {
            controller: StreamingPreviewController::new(now, effective.policy()),
            selected: effective,
            declarative_fallback,
            kind: None,
            focus: StreamingConfiguratorFocus::Kind,
            reset_pending: false,
            kind_actions: ActionRowState::new(),
            live_actions: ActionRowState::new(),
            smooth_actions: ActionRowState::new(),
            curve_actions: ActionRowState::new(),
            rate_actions: ActionRowState::new(),
            lag_actions: ActionRowState::new(),
            source_preset_actions: ActionRowState::new(),
            source_chunk_size_actions: ActionRowState::new(),
            source_size_variation_actions: ActionRowState::new(),
            source_interval_actions: ActionRowState::new(),
            source_interval_variation_actions: ActionRowState::new(),
            outcome_actions: ActionRowState::new(),
            committed_geometry: None,
            preview_scroll_rows: 0,
            follow_latest: true,
            preview_inputs: StreamingPreviewInputs::default(),
            preview_cache: std::cell::RefCell::default(),
        };
        state.sync_component_focus();
        state
    }

    /// Render the preview panes with the session's theme and structure.
    #[must_use]
    pub fn with_preview_inputs(mut self, inputs: StreamingPreviewInputs) -> Self {
        self.preview_inputs = inputs;
        self.preview_cache = std::cell::RefCell::default();
        self
    }

    /// Return the preview controller.
    #[must_use]
    pub const fn controller(&self) -> &StreamingPreviewController {
        &self.controller
    }

    /// The settings Apply saves: the declarative fallback while reset is pending, else the
    /// edited settings.
    #[must_use]
    pub const fn selected_settings(&self) -> PresentationStreamingConfig {
        if self.reset_pending {
            self.declarative_fallback
        } else {
            self.selected
        }
    }

    /// The renderer-neutral policy of [`Self::selected_settings`].
    #[must_use]
    pub const fn selected_policy(&self) -> StreamingPresentationPolicy {
        self.selected_settings().policy()
    }

    /// The override Apply persists.
    #[must_use]
    pub fn selected_override(&self) -> StreamingPresentationOverride {
        StreamingPresentationOverride::between(&self.declarative_fallback, &self.selected)
    }

    /// The kind the live and smoothing rows edit (`None` is the global settings).
    #[must_use]
    pub const fn selected_kind(&self) -> Option<StreamingKind> {
        self.kind
    }

    /// Return whether Apply will clear the user-state override.
    #[must_use]
    pub const fn reset_pending(&self) -> bool {
        self.reset_pending
    }

    /// Return the focused row.
    #[cfg(test)]
    #[must_use]
    pub const fn focus(&self) -> StreamingConfiguratorFocus {
        self.focus
    }

    /// Return kind selector interaction state.
    #[must_use]
    pub const fn kind_actions(&self) -> &ActionRowState {
        &self.kind_actions
    }

    /// Return live mode interaction state.
    #[must_use]
    pub const fn live_actions(&self) -> &ActionRowState {
        &self.live_actions
    }

    /// Return smoothing interaction state.
    #[must_use]
    pub const fn smooth_actions(&self) -> &ActionRowState {
        &self.smooth_actions
    }

    /// Return curve action interaction state.
    #[must_use]
    pub const fn curve_actions(&self) -> &ActionRowState {
        &self.curve_actions
    }

    /// Return rate action interaction state.
    #[must_use]
    pub const fn rate_actions(&self) -> &ActionRowState {
        &self.rate_actions
    }

    /// Return lag action interaction state.
    #[must_use]
    pub const fn lag_actions(&self) -> &ActionRowState {
        &self.lag_actions
    }

    /// Return current source-simulation policy.
    #[must_use]
    pub const fn source_policy(&self) -> StreamingSourcePolicy {
        self.controller.source_policy()
    }

    /// Return preset action interaction state.
    #[must_use]
    pub const fn source_preset_actions(&self) -> &ActionRowState {
        &self.source_preset_actions
    }

    /// Return chunk-size action interaction state.
    #[must_use]
    pub const fn source_chunk_size_actions(&self) -> &ActionRowState {
        &self.source_chunk_size_actions
    }

    /// Return size-variation action interaction state.
    #[must_use]
    pub const fn source_size_variation_actions(&self) -> &ActionRowState {
        &self.source_size_variation_actions
    }

    /// Return interval action interaction state.
    #[must_use]
    pub const fn source_interval_actions(&self) -> &ActionRowState {
        &self.source_interval_actions
    }

    /// Return interval-variation action interaction state.
    #[must_use]
    pub const fn source_interval_variation_actions(&self) -> &ActionRowState {
        &self.source_interval_variation_actions
    }

    /// Return outcome action interaction state.
    #[must_use]
    pub const fn outcome_actions(&self) -> &ActionRowState {
        &self.outcome_actions
    }

    /// Return shared preview scroll rows.
    #[must_use]
    pub const fn preview_scroll_rows(&self) -> usize {
        self.preview_scroll_rows
    }

    /// Return whether previews follow latest output.
    #[must_use]
    pub const fn follows_latest(&self) -> bool {
        self.follow_latest
    }

    /// The immediate (`raw`) or selected preview laid out at `width` through the transcript
    /// producers. The immediate pane shows every kind rendered; the selected pane uses the
    /// selected live modes.
    pub fn preview_layout(
        &self,
        raw: bool,
        width: u16,
    ) -> std::sync::Arc<bcode_tui_transcript::sample::SampleLayout> {
        let view = if raw {
            &self.controller.raw
        } else {
            &self.controller.smoothed
        };
        let live = if raw {
            bcode_tui_transcript::layout::context::StreamingLive::default()
        } else {
            bcode_tui_transcript::layout::context::StreamingLive::of(&self.selected_policy())
        };
        let key = PreviewKey {
            revision: view.snapshot().transcript.revision,
            width,
            live,
        };
        let mut cache = self.preview_cache.borrow_mut();
        let slot = if raw {
            &mut cache.raw
        } else {
            &mut cache.selected
        };
        if let Some((cached, layout)) = slot.as_ref()
            && *cached == key
        {
            return std::sync::Arc::clone(layout);
        }
        let mut render = bcode_tui_transcript::layout::RenderConfig::for_theme(
            std::sync::Arc::clone(&self.preview_inputs.theme),
        );
        render.markdown.streaming = live;
        let layout = std::sync::Arc::new(bcode_tui_transcript::sample::SampleLayout::new(
            &view.snapshot().transcript.items,
            self.preview_inputs.structure.clone(),
            &render,
            width,
        ));
        *slot = Some((key, std::sync::Arc::clone(&layout)));
        layout
    }

    /// Return the earliest controller deadline.
    #[must_use]
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        self.controller.next_deadline(now)
    }

    /// Advance due preview work.
    pub fn advance(&mut self, now: Instant) -> bool {
        let was_completed = self.controller.is_completed();
        let changed = self.controller.advance(now);
        if was_completed && !self.controller.is_completed() {
            self.preview_scroll_rows = 0;
            self.follow_latest = true;
        }
        changed
    }

    /// Commit geometry produced by the most recent rendered frame.
    pub const fn commit_geometry(&mut self, geometry: Option<StreamingConfiguratorGeometry>) {
        self.committed_geometry = geometry;
    }

    /// Handle one mouse event using the most recently committed component geometry.
    pub fn handle_committed_mouse(
        &mut self,
        mouse: MouseEvent,
        now: Instant,
    ) -> StreamingConfiguratorOutcome {
        let Some(geometry) = self.committed_geometry else {
            return StreamingConfiguratorOutcome::Handled;
        };
        self.handle_mouse(mouse, geometry, now)
    }

    /// Handle one mouse event through BMUX interactive components.
    pub fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        geometry: StreamingConfiguratorGeometry,
        now: Instant,
    ) -> StreamingConfiguratorOutcome {
        let event = Event::Mouse(mouse);
        if let Some(outcome) = self.handle_choice_mouse(&event, geometry, now) {
            return outcome;
        }
        if let Some(outcome) = self.handle_numeric_mouse(
            &event,
            geometry.rate,
            StreamingConfiguratorFocus::GraphemesPerSecond,
            now,
        ) {
            return outcome;
        }
        if let Some(outcome) = self.handle_numeric_mouse(
            &event,
            geometry.lag,
            StreamingConfiguratorFocus::MaxLag,
            now,
        ) {
            return outcome;
        }

        if let Some(outcome) = self.handle_source_mouse(&event, geometry, now) {
            return outcome;
        }

        let actions = outcome_action_buttons(self.reset_pending);
        match ActionRow::new(&actions).handle_event(
            geometry.outcomes,
            &mut self.outcome_actions,
            &event,
        ) {
            ActionRowOutcome::Activated { id, .. } if id == "reset-kind" => {
                self.focus = StreamingConfiguratorFocus::ResetKind;
                self.reset_kind(now);
                StreamingConfiguratorOutcome::Handled
            }
            ActionRowOutcome::Activated { id, .. } if id == "reset" => {
                self.focus = StreamingConfiguratorFocus::Reset;
                self.reset_all();
                StreamingConfiguratorOutcome::Handled
            }
            ActionRowOutcome::Activated { id, .. } if id == "apply" => self.apply_outcome(),
            ActionRowOutcome::Activated { id, .. } if id == "cancel" => {
                StreamingConfiguratorOutcome::Cancel
            }
            outcome if outcome.is_handled() => StreamingConfiguratorOutcome::Handled,
            _ if geometry.surface.contains(mouse.position) => StreamingConfiguratorOutcome::Handled,
            _ => StreamingConfiguratorOutcome::Ignored,
        }
    }

    /// Mouse input on the kind, live, smoothing and curve rows.
    fn handle_choice_mouse(
        &mut self,
        event: &Event,
        geometry: StreamingConfiguratorGeometry,
        now: Instant,
    ) -> Option<StreamingConfiguratorOutcome> {
        for (focus, area) in [
            (StreamingConfiguratorFocus::Kind, geometry.kind),
            (StreamingConfiguratorFocus::Live, geometry.live),
            (StreamingConfiguratorFocus::Smooth, geometry.smooth),
            (StreamingConfiguratorFocus::Curve, geometry.curve),
        ] {
            let buttons = self.choice_buttons(focus);
            if buttons.is_empty() {
                continue;
            }
            let state = match focus {
                StreamingConfiguratorFocus::Kind => &mut self.kind_actions,
                StreamingConfiguratorFocus::Live => &mut self.live_actions,
                StreamingConfiguratorFocus::Smooth => &mut self.smooth_actions,
                _ => &mut self.curve_actions,
            };
            match ActionRow::new(&buttons).handle_event(area, state, event) {
                ActionRowOutcome::Activated { index, .. } => {
                    self.focus = focus;
                    self.choose(focus, index, now);
                    return Some(StreamingConfiguratorOutcome::Handled);
                }
                outcome if outcome.is_handled() => {
                    return Some(StreamingConfiguratorOutcome::Handled);
                }
                _ => {}
            }
        }
        None
    }

    fn handle_source_mouse(
        &mut self,
        event: &Event,
        geometry: StreamingConfiguratorGeometry,
        now: Instant,
    ) -> Option<StreamingConfiguratorOutcome> {
        let presets = source_preset_buttons();
        match ActionRow::new(&presets).handle_event(
            geometry.source_preset,
            &mut self.source_preset_actions,
            event,
        ) {
            ActionRowOutcome::Activated { index, .. } => {
                if let Some(preset) = StreamingSourcePreset::NAMED.get(index) {
                    self.focus = StreamingConfiguratorFocus::SourcePreset;
                    self.controller.set_source_policy(preset.policy(), now);
                    self.sync_component_focus();
                }
                return Some(StreamingConfiguratorOutcome::Handled);
            }
            outcome if outcome.is_handled() => return Some(StreamingConfiguratorOutcome::Handled),
            _ => {}
        }
        for (area, focus) in [
            (
                geometry.source_chunk_size,
                StreamingConfiguratorFocus::SourceChunkSize,
            ),
            (
                geometry.source_size_variation,
                StreamingConfiguratorFocus::SourceSizeVariation,
            ),
            (
                geometry.source_interval,
                StreamingConfiguratorFocus::SourceInterval,
            ),
            (
                geometry.source_interval_variation,
                StreamingConfiguratorFocus::SourceIntervalVariation,
            ),
        ] {
            if let Some(outcome) = self.handle_numeric_mouse(event, area, focus, now) {
                return Some(outcome);
            }
        }
        None
    }

    fn handle_numeric_mouse(
        &mut self,
        event: &Event,
        area: Rect,
        focus: StreamingConfiguratorFocus,
        now: Instant,
    ) -> Option<StreamingConfiguratorOutcome> {
        let actions = numeric_action_buttons();
        let state = match focus {
            StreamingConfiguratorFocus::GraphemesPerSecond => &mut self.rate_actions,
            StreamingConfiguratorFocus::MaxLag => &mut self.lag_actions,
            StreamingConfiguratorFocus::SourceChunkSize => &mut self.source_chunk_size_actions,
            StreamingConfiguratorFocus::SourceSizeVariation => {
                &mut self.source_size_variation_actions
            }
            StreamingConfiguratorFocus::SourceInterval => &mut self.source_interval_actions,
            StreamingConfiguratorFocus::SourceIntervalVariation => {
                &mut self.source_interval_variation_actions
            }
            _ => return None,
        };
        let outcome = ActionRow::new(&actions).handle_event(area, state, event);
        match outcome {
            ActionRowOutcome::Activated { index, .. } => {
                self.focus = focus;
                self.sync_component_focus();
                if focus.is_source() {
                    self.adjust_source(if index == 0 { -1 } else { 1 }, false, now);
                } else {
                    self.adjust(if index == 0 { -1 } else { 1 }, false, now);
                }
                Some(StreamingConfiguratorOutcome::Handled)
            }
            outcome if outcome.is_handled() => Some(StreamingConfiguratorOutcome::Handled),
            _ => None,
        }
    }

    /// The buttons of a choice row for the selected kind; empty when the row has no choices
    /// (smoothing of kinds without their own).
    #[must_use]
    pub fn choice_buttons(&self, focus: StreamingConfiguratorFocus) -> Vec<ActionButton> {
        match focus {
            StreamingConfiguratorFocus::Kind => CONFIGURATOR_KINDS
                .iter()
                .map(|kind| ActionButton::new(kind_name(*kind), kind_name(*kind)))
                .collect(),
            StreamingConfiguratorFocus::Live => {
                let mut buttons = Vec::with_capacity(4);
                if self.kind.is_some() {
                    buttons.push(ActionButton::new("inherit", "Inherit"));
                }
                buttons.extend([
                    ActionButton::new("render", "Render"),
                    ActionButton::new("source", "Source"),
                    ActionButton::new("hidden", "Hidden"),
                ]);
                buttons
            }
            StreamingConfiguratorFocus::Smooth => match self.kind {
                None => vec![
                    ActionButton::new("on", "On"),
                    ActionButton::new("off", "Off"),
                ],
                Some(kind) if kind.has_smoothing() => vec![
                    ActionButton::new("inherit", "Inherit"),
                    ActionButton::new("on", "On"),
                    ActionButton::new("off", "Off"),
                ],
                Some(_) => Vec::new(),
            },
            StreamingConfiguratorFocus::Curve => curve_action_buttons().to_vec(),
            _ => Vec::new(),
        }
    }

    /// Index of the current value among a choice row's buttons.
    #[must_use]
    pub fn choice_index(&self, focus: StreamingConfiguratorFocus) -> Option<usize> {
        let settings = self.selected;
        match focus {
            StreamingConfiguratorFocus::Kind => CONFIGURATOR_KINDS
                .iter()
                .position(|kind| *kind == self.kind),
            StreamingConfiguratorFocus::Live => Some(self.kind.map_or(
                match settings.live {
                    StreamingLiveModeConfig::Render => 0,
                    StreamingLiveModeConfig::Source => 1,
                    StreamingLiveModeConfig::Hidden => 2,
                },
                |kind| match settings.kind_live(kind) {
                    StreamingKindLiveConfig::Inherit => 0,
                    StreamingKindLiveConfig::Render => 1,
                    StreamingKindLiveConfig::Source => 2,
                    StreamingKindLiveConfig::Hidden => 3,
                },
            )),
            StreamingConfiguratorFocus::Smooth => self.kind.map_or_else(
                || Some(usize::from(!settings.smooth)),
                |kind| {
                    settings.kind_smooth(kind).map(|smooth| match smooth {
                        StreamingKindSmoothConfig::Inherit => 0,
                        StreamingKindSmoothConfig::On => 1,
                        StreamingKindSmoothConfig::Off => 2,
                    })
                },
            ),
            StreamingConfiguratorFocus::Curve => Some(curve_index(settings.curve)),
            _ => None,
        }
    }

    /// Choose button `index` of a choice row.
    fn choose(&mut self, focus: StreamingConfiguratorFocus, index: usize, now: Instant) {
        if focus == StreamingConfiguratorFocus::Kind {
            if let Some(kind) = CONFIGURATOR_KINDS.get(index) {
                self.kind = *kind;
            }
            self.sync_component_focus();
            return;
        }
        let mut settings = self.selected;
        match (focus, self.kind) {
            (StreamingConfiguratorFocus::Live, None) => {
                settings.live = match index {
                    0 => StreamingLiveModeConfig::Render,
                    1 => StreamingLiveModeConfig::Source,
                    _ => StreamingLiveModeConfig::Hidden,
                };
            }
            (StreamingConfiguratorFocus::Live, Some(kind)) => settings.set_kind_live(
                kind,
                match index {
                    0 => StreamingKindLiveConfig::Inherit,
                    1 => StreamingKindLiveConfig::Render,
                    2 => StreamingKindLiveConfig::Source,
                    _ => StreamingKindLiveConfig::Hidden,
                },
            ),
            (StreamingConfiguratorFocus::Smooth, None) => settings.smooth = index == 0,
            (StreamingConfiguratorFocus::Smooth, Some(kind)) => settings.set_kind_smooth(
                kind,
                match index {
                    0 => StreamingKindSmoothConfig::Inherit,
                    1 => StreamingKindSmoothConfig::On,
                    _ => StreamingKindSmoothConfig::Off,
                },
            ),
            (StreamingConfiguratorFocus::Curve, _) => {
                settings.curve = CURVES.get(index).copied().unwrap_or(settings.curve);
            }
            _ => return,
        }
        self.apply_selected(settings, now);
    }

    fn apply_selected(&mut self, settings: PresentationStreamingConfig, now: Instant) {
        self.reset_pending = false;
        let became_smoothing =
            self.selected.policy().is_immediate() && !settings.policy().is_immediate();
        self.selected = settings;
        self.sync_component_focus();
        let _ = self.controller.set_policy(self.selected.policy());
        if became_smoothing && self.controller.is_completed() {
            self.controller.restart(now);
        }
    }

    /// Return the selected kind's settings (the global ones when no kind is selected) to
    /// their declarative values.
    fn reset_kind(&mut self, now: Instant) {
        let declarative = self.declarative_fallback;
        let mut settings = self.selected;
        match self.kind {
            None => {
                settings.live = declarative.live;
                settings.smooth = declarative.smooth;
                settings.curve = declarative.curve;
                settings.graphemes_per_second = declarative.graphemes_per_second;
                settings.max_lag_ms = declarative.max_lag_ms;
            }
            Some(kind) => {
                settings.set_kind_live(kind, declarative.kind_live(kind));
                if let Some(smooth) = declarative.kind_smooth(kind) {
                    settings.set_kind_smooth(kind, smooth);
                }
            }
        }
        self.apply_selected(settings, now);
    }

    /// Toggle clearing the whole override on Apply.
    fn reset_all(&mut self) {
        self.reset_pending = !self.reset_pending;
        let _ = self.controller.set_policy(self.selected_policy());
        self.sync_component_focus();
    }

    fn apply_outcome(&self) -> StreamingConfiguratorOutcome {
        if self.reset_pending {
            StreamingConfiguratorOutcome::Reset
        } else {
            StreamingConfiguratorOutcome::Apply(self.selected_override())
        }
    }

    /// Handle one keyboard input event.
    #[cfg(test)]
    pub fn handle_key(&mut self, stroke: KeyStroke, now: Instant) -> StreamingConfiguratorOutcome {
        self.handle_key_with_keymap(
            stroke,
            now,
            &super::keymap::BmuxKeyMap::from_config(&bcode_config::TuiConfig::default()),
        )
    }

    /// Route configurable input without inspecting raw shortcut keys.
    pub fn handle_key_with_keymap(
        &mut self,
        stroke: KeyStroke,
        now: Instant,
        keymap: &super::keymap::BmuxKeyMap,
    ) -> StreamingConfiguratorOutcome {
        match keymap.action("streaming_configurator", stroke) {
            Some("tui.control.up") => {
                self.move_focus(-1);
                StreamingConfiguratorOutcome::Handled
            }
            Some("tui.control.down") => {
                self.move_focus(1);
                StreamingConfiguratorOutcome::Handled
            }
            Some(action @ ("tui.control.left" | "tui.streaming.coarseLeft")) => {
                self.adjust_focused(-1, action.starts_with("tui.streaming.coarse"), now);
                StreamingConfiguratorOutcome::Handled
            }
            Some(action @ ("tui.control.right" | "tui.streaming.coarseRight")) => {
                self.adjust_focused(1, action.starts_with("tui.streaming.coarse"), now);
                StreamingConfiguratorOutcome::Handled
            }
            Some("tui.control.toggle") => {
                self.adjust_focused(1, false, now);
                StreamingConfiguratorOutcome::Handled
            }
            Some("tui.streaming.restart") => {
                self.controller.restart(now);
                self.preview_scroll_rows = 0;
                self.follow_latest = true;
                StreamingConfiguratorOutcome::Handled
            }
            Some("tui.streaming.pause") => {
                if self.controller.is_paused() {
                    self.controller.resume(now);
                } else {
                    self.controller.pause(now);
                }
                StreamingConfiguratorOutcome::Handled
            }
            Some("tui.control.page_up") => {
                self.preview_scroll_rows = self.preview_scroll_rows.saturating_add(8);
                self.follow_latest = false;
                StreamingConfiguratorOutcome::Handled
            }
            Some("tui.control.page_down") => {
                self.preview_scroll_rows = self.preview_scroll_rows.saturating_sub(8);
                self.follow_latest = self.preview_scroll_rows == 0;
                StreamingConfiguratorOutcome::Handled
            }
            Some("tui.control.end") => {
                self.preview_scroll_rows = 0;
                self.follow_latest = true;
                StreamingConfiguratorOutcome::Handled
            }
            Some("tui.control.submit") => self.apply_outcome(),
            Some("tui.control.cancel") => StreamingConfiguratorOutcome::Cancel,
            _ => StreamingConfiguratorOutcome::Ignored,
        }
    }

    fn move_focus(&mut self, delta: isize) {
        let current = StreamingConfiguratorFocus::ALL
            .iter()
            .position(|focus| *focus == self.focus)
            .unwrap_or_default();
        let len = StreamingConfiguratorFocus::ALL.len();
        let next = if delta < 0 {
            current.checked_sub(1).unwrap_or(len - 1)
        } else {
            (current + 1) % len
        };
        self.focus = StreamingConfiguratorFocus::ALL[next];
        self.sync_component_focus();
    }

    fn sync_component_focus(&mut self) {
        let focused = |row: StreamingConfiguratorFocus, index: Option<usize>| {
            if self.focus == row { index } else { None }
        };
        let kind = focused(
            StreamingConfiguratorFocus::Kind,
            self.choice_index(StreamingConfiguratorFocus::Kind),
        );
        let live = focused(
            StreamingConfiguratorFocus::Live,
            self.choice_index(StreamingConfiguratorFocus::Live),
        );
        let smooth = focused(
            StreamingConfiguratorFocus::Smooth,
            self.choice_index(StreamingConfiguratorFocus::Smooth),
        );
        let curve = focused(
            StreamingConfiguratorFocus::Curve,
            self.choice_index(StreamingConfiguratorFocus::Curve),
        );
        let preset = focused(
            StreamingConfiguratorFocus::SourcePreset,
            StreamingSourcePreset::NAMED
                .iter()
                .position(|preset| *preset == self.controller.source_policy().preset)
                .or(Some(0)),
        );
        self.kind_actions.set_focused(kind);
        self.live_actions.set_focused(live);
        self.smooth_actions.set_focused(smooth);
        self.curve_actions.set_focused(curve);
        self.rate_actions.set_focused(focused(
            StreamingConfiguratorFocus::GraphemesPerSecond,
            Some(1),
        ));
        self.lag_actions
            .set_focused(focused(StreamingConfiguratorFocus::MaxLag, Some(1)));
        self.source_preset_actions.set_focused(preset);
        self.source_chunk_size_actions.set_focused(focused(
            StreamingConfiguratorFocus::SourceChunkSize,
            Some(1),
        ));
        self.source_size_variation_actions.set_focused(focused(
            StreamingConfiguratorFocus::SourceSizeVariation,
            Some(1),
        ));
        self.source_interval_actions
            .set_focused(focused(StreamingConfiguratorFocus::SourceInterval, Some(1)));
        self.source_interval_variation_actions.set_focused(focused(
            StreamingConfiguratorFocus::SourceIntervalVariation,
            Some(1),
        ));
        self.outcome_actions.set_focused(match self.focus {
            StreamingConfiguratorFocus::ResetKind => Some(0),
            StreamingConfiguratorFocus::Reset => Some(1),
            _ => None,
        });
    }

    fn adjust_focused(&mut self, direction: i32, coarse: bool, now: Instant) {
        if self.focus.is_source() {
            self.adjust_source(direction, coarse, now);
        } else {
            self.adjust(direction, coarse, now);
        }
    }

    fn adjust_source(&mut self, direction: i32, coarse: bool, now: Instant) {
        let mut policy = self.controller.source_policy();
        match self.focus {
            StreamingConfiguratorFocus::SourcePreset => {
                let current = StreamingSourcePreset::NAMED
                    .iter()
                    .position(|preset| *preset == policy.preset)
                    .unwrap_or_default();
                policy = StreamingSourcePreset::NAMED
                    [cycle(current, StreamingSourcePreset::NAMED.len(), direction)]
                .policy();
            }
            StreamingConfiguratorFocus::SourceChunkSize => {
                let step = if coarse { 16 } else { 2 };
                policy.target_chunk_chars = adjust_u16(
                    policy.target_chunk_chars,
                    direction,
                    step,
                    StreamingSourcePolicy::MIN_CHUNK_CHARS,
                    StreamingSourcePolicy::MAX_CHUNK_CHARS,
                );
                policy = policy.custom();
            }
            StreamingConfiguratorFocus::SourceSizeVariation => {
                let step = if coarse { 20 } else { 5 };
                policy.chunk_size_variation_percent =
                    adjust_u8(policy.chunk_size_variation_percent, direction, step, 0, 100);
                policy = policy.custom();
            }
            StreamingConfiguratorFocus::SourceInterval => {
                let step = if coarse { 100 } else { 10 };
                policy.base_interval_ms = adjust_u16(
                    policy.base_interval_ms,
                    direction,
                    step,
                    StreamingSourcePolicy::MIN_INTERVAL_MS,
                    StreamingSourcePolicy::MAX_INTERVAL_MS,
                );
                policy = policy.custom();
            }
            StreamingConfiguratorFocus::SourceIntervalVariation => {
                let step = if coarse { 20 } else { 5 };
                policy.interval_variation_percent =
                    adjust_u8(policy.interval_variation_percent, direction, step, 0, 100);
                policy = policy.custom();
            }
            _ => return,
        }
        self.controller.set_source_policy(policy, now);
        self.sync_component_focus();
    }

    fn adjust(&mut self, direction: i32, coarse: bool, now: Instant) {
        match self.focus {
            StreamingConfiguratorFocus::ResetKind => {
                self.reset_kind(now);
                return;
            }
            StreamingConfiguratorFocus::Reset => {
                self.reset_all();
                return;
            }
            focus @ (StreamingConfiguratorFocus::Kind
            | StreamingConfiguratorFocus::Live
            | StreamingConfiguratorFocus::Smooth
            | StreamingConfiguratorFocus::Curve) => {
                let count = self.choice_buttons(focus).len();
                if count == 0 {
                    return;
                }
                let current = self.choice_index(focus).unwrap_or_default();
                self.choose(focus, cycle(current, count, direction), now);
                return;
            }
            _ => {}
        }
        let mut settings = self.selected;
        match self.focus {
            StreamingConfiguratorFocus::GraphemesPerSecond => {
                let step = if coarse { 100 } else { 25 };
                settings.graphemes_per_second = adjust_u32(
                    settings.graphemes_per_second,
                    direction,
                    step,
                    StreamingPresentationPolicy::MAX_GRAPHEMES_PER_SECOND,
                );
            }
            StreamingConfiguratorFocus::MaxLag => {
                let step = if coarse { 100 } else { 10 };
                settings.max_lag_ms = adjust_u64(
                    settings.max_lag_ms,
                    direction,
                    step,
                    StreamingPresentationPolicy::MAX_LAG_MS,
                );
            }
            _ => return,
        }
        self.apply_selected(settings, now);
    }
}

const CURVES: [StreamingInterpolationCurveConfig; 4] = [
    StreamingInterpolationCurveConfig::Linear,
    StreamingInterpolationCurveConfig::EaseIn,
    StreamingInterpolationCurveConfig::EaseOut,
    StreamingInterpolationCurveConfig::EaseInOut,
];

pub fn curve_action_buttons() -> [ActionButton; 4] {
    [
        ActionButton::new("linear", "Linear"),
        ActionButton::new("ease_in", "Ease in"),
        ActionButton::new("ease_out", "Ease out"),
        ActionButton::new("ease_in_out", "Ease in/out"),
    ]
}

pub fn numeric_action_buttons() -> [ActionButton; 2] {
    [
        ActionButton::new("decrement", "−"),
        ActionButton::new("increment", "+"),
    ]
}

pub fn outcome_action_buttons(reset_pending: bool) -> [ActionButton; 4] {
    [
        ActionButton::new("reset-kind", "Reset kind"),
        ActionButton::new(
            "reset",
            if reset_pending {
                "Reset all pending"
            } else {
                "Reset all"
            },
        ),
        ActionButton::new("apply", "Apply"),
        ActionButton::new("cancel", "Cancel"),
    ]
}

const fn curve_index(curve: StreamingInterpolationCurveConfig) -> usize {
    match curve {
        StreamingInterpolationCurveConfig::Linear => 0,
        StreamingInterpolationCurveConfig::EaseIn => 1,
        StreamingInterpolationCurveConfig::EaseOut => 2,
        StreamingInterpolationCurveConfig::EaseInOut => 3,
    }
}

/// Step `current` by `direction` among `count` choices, wrapping around.
const fn cycle(current: usize, count: usize, direction: i32) -> usize {
    if direction < 0 {
        (current + count - 1) % count
    } else {
        (current + 1) % count
    }
}

fn adjust_u16(value: u16, direction: i32, step: u16, minimum: u16, maximum: u16) -> u16 {
    if direction < 0 {
        value.saturating_sub(step).max(minimum)
    } else {
        value.saturating_add(step).min(maximum)
    }
}

fn adjust_u8(value: u8, direction: i32, step: u8, minimum: u8, maximum: u8) -> u8 {
    if direction < 0 {
        value.saturating_sub(step).max(minimum)
    } else {
        value.saturating_add(step).min(maximum)
    }
}

/// Return provider source preset buttons.
pub fn source_preset_buttons() -> [ActionButton; 4] {
    [
        ActionButton::new("balanced", "Balanced"),
        ActionButton::new("choppy", "Choppy"),
        ActionButton::new("bursty", "Bursty"),
        ActionButton::new("sparse", "Sparse"),
    ]
}

fn adjust_u32(value: u32, direction: i32, step: u32, maximum: u32) -> u32 {
    if direction < 0 {
        value.saturating_sub(step)
    } else {
        value.saturating_add(step).min(maximum)
    }
}

fn adjust_u64(value: u64, direction: i32, step: u64, maximum: u64) -> u64 {
    if direction < 0 {
        value.saturating_sub(step)
    } else {
        value.saturating_add(step).min(maximum)
    }
}

/// Bounded deterministic controller for the streaming configurator preview.
pub struct StreamingPreviewController {
    session_id: SessionId,
    /// Next canonical event sequence of the preview projections.
    sequence: u64,
    raw: SessionView,
    smoothed: SessionView,
    selected_policy: StreamingPresentationPolicy,
    source: StreamingSourceScenario,
    paused_at: Option<Instant>,
    phase: PlaybackPhase,
    revision: u64,
    completion_at: Option<Instant>,
}

impl StreamingPreviewController {
    /// Create a preview using the selected normalized smoothing policy.
    #[must_use]
    pub fn new(now: Instant, policy: StreamingPresentationPolicy) -> Self {
        let mut raw = SessionView::new();
        let mut smoothed = SessionView::new();
        let _ = raw.set_streaming_presentation_policy(StreamingPresentationPolicy::immediate());
        let selected_policy = policy.normalized();
        let _ = smoothed.set_streaming_presentation_policy(selected_policy);
        Self {
            session_id: SessionId::new(),
            sequence: 1,
            raw,
            smoothed,
            selected_policy,
            source: StreamingSourceScenario::new(now, StreamingSourcePolicy::default()),
            paused_at: None,
            phase: PlaybackPhase::Running,
            revision: 0,
            completion_at: None,
        }
    }

    /// Return the raw preview's currently visible text: reasoning, reply and tool arguments.
    #[cfg(test)]
    #[must_use]
    pub fn raw_text(&self) -> String {
        projected_text(&self.raw)
    }

    /// Return the smoothed preview's currently visible text: reasoning, reply and tool
    /// arguments.
    #[cfg(test)]
    #[must_use]
    pub fn smoothed_text(&self) -> String {
        projected_text(&self.smoothed)
    }

    /// Return the number of source chunks already accepted.
    #[must_use]
    pub const fn delivered_chunks(&self) -> usize {
        self.source.delivered_chunks()
    }

    /// Return accepted source byte count.
    #[must_use]
    pub const fn accepted_bytes(&self) -> usize {
        self.source.accepted_bytes()
    }

    /// Return source policy.
    #[must_use]
    pub const fn source_policy(&self) -> StreamingSourcePolicy {
        self.source.policy()
    }

    /// Apply a source policy to only the undispatched suffix.
    pub fn set_source_policy(&mut self, policy: StreamingSourcePolicy, now: Instant) {
        self.source.set_policy(policy, now);
    }

    /// Return whether playback is paused.
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        matches!(self.phase, PlaybackPhase::Paused)
    }

    /// Return whether the current loop reached authoritative completion.
    #[must_use]
    pub const fn is_completed(&self) -> bool {
        matches!(self.phase, PlaybackPhase::Completed)
    }

    /// Apply a live normalized policy to the real shared smoothed projection.
    pub fn set_policy(&mut self, policy: StreamingPresentationPolicy) -> bool {
        let policy = policy.normalized();
        self.selected_policy = policy;
        self.smoothed.set_streaming_presentation_policy(policy)
    }

    /// Pause all source and shared-presentation deadlines without discarding state.
    pub const fn pause(&mut self, now: Instant) {
        if matches!(self.phase, PlaybackPhase::Running) {
            self.phase = PlaybackPhase::Paused;
            self.paused_at = Some(now);
        }
    }

    /// Resume from the same logical playback instant.
    pub fn resume(&mut self, now: Instant) {
        if !matches!(self.phase, PlaybackPhase::Paused) {
            return;
        }
        if let Some(paused_at) = self.paused_at.take() {
            let paused_for = now.saturating_duration_since(paused_at);
            self.source.shift_deadline(paused_for);
            if let Some(completion_at) = self.completion_at.as_mut() {
                *completion_at += paused_for;
            }
        }
        self.phase = PlaybackPhase::Running;
    }

    /// Restart the deterministic scenario from its initial state.
    pub fn restart(&mut self, now: Instant) {
        let source_policy = self.source.policy();
        *self = Self::new(now, self.selected_policy);
        self.source.set_policy(source_policy, now);
    }

    /// Return the earliest semantic source, presentation, or loop deadline.
    #[must_use]
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        if self.is_paused() {
            return None;
        }
        if self.is_completed() {
            return self.completion_at.map(|at| at + COMPLETED_HOLD);
        }
        let source = self.source.next_deadline();
        [
            source,
            self.smoothed.next_streaming_presentation_deadline(now),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Advance all work due at `now`; returns whether renderer-visible state changed.
    pub fn advance(&mut self, now: Instant) -> bool {
        if self.is_paused() {
            return false;
        }
        if self.is_completed() {
            if self
                .completion_at
                .is_some_and(|completed| now >= completed + COMPLETED_HOLD)
            {
                self.restart(now);
                return true;
            }
            return false;
        }

        let mut changed = self.smoothed.advance_streaming_presentation(now);
        while let Some(chunk) = self.source.take_due(now) {
            for event in self.chunk_events(chunk) {
                self.raw.apply_live_event(&event);
                self.smoothed.apply_live_event(&event);
            }
            if let Some(kind) = completion_event(chunk) {
                self.apply_durable(kind);
            }
            changed = true;
        }

        if self.source.is_complete() {
            self.finish(now);
            changed = true;
        }
        changed
    }

    /// The live events delivering one sample chunk: reasoning deltas, reply stream appends
    /// (with the reply's terminal update after its last chunk) and tool argument appends.
    fn chunk_events(
        &mut self,
        chunk: super::streaming_source_scenario::SampleChunk,
    ) -> Vec<SessionLiveEvent> {
        // Each stream counts its own revisions from its first chunk.
        if chunk.offset == 0 {
            self.revision = 0;
        }
        self.revision = self.revision.saturating_add(1);
        let live = |kind| SessionLiveEvent {
            session_id: self.session_id,
            kind,
        };
        let reply_update = |operation| SessionLiveEventKind::AssistantTextStreamUpdated {
            output_position: None,
            turn_id: TURN_ID.to_owned(),
            segment_id: SEGMENT_ID.to_owned(),
            segment_order: 0,
            update: TextStreamUpdate {
                generation: 0,
                first_revision: self.revision,
                revision: self.revision,
                operation,
            },
        };
        match chunk.part {
            StreamingSamplePart::Reasoning => {
                vec![live(SessionLiveEventKind::AssistantReasoningDelta {
                    turn_id: TURN_ID.to_owned(),
                    text: chunk.text.to_owned(),
                })]
            }
            StreamingSamplePart::Reply => {
                let mut events = vec![live(reply_update(TextStreamOperation::Append {
                    expected_offset: chunk.offset,
                    text: chunk.text.to_owned(),
                }))];
                if chunk.offset + chunk.text.len()
                    == super::streaming_source_scenario::LONG_RESPONSE.len()
                {
                    events.push(live(reply_update(TextStreamOperation::Terminal {
                        status: TextStreamTerminalStatus::Completed,
                    })));
                }
                events
            }
            StreamingSamplePart::WriteArguments => {
                vec![live(SessionLiveEventKind::ToolRequestDraft {
                    event: bcode_session_models::ToolRequestDraftEvent {
                        output_position: None,
                        turn_id: TURN_ID.to_owned(),
                        tool_call_id: TOOL_CALL_ID.to_owned(),
                        tool_name: "write".to_owned(),
                        producer_plugin_id: None,
                        schema: "bcode.streaming-configurator.request-draft".to_owned(),
                        schema_version: 1,
                        placement: bcode_session_models::ToolContributionPlacement::Request,
                        generation: 1,
                        revision: self.revision,
                        operation: bcode_session_models::ToolRequestDraftOperation::Append {
                            offset: chunk.offset,
                            text: chunk.text.to_owned(),
                        },
                        argument_bytes: chunk.offset + chunk.text.len(),
                        truncated: false,
                    },
                })]
            }
        }
    }

    /// Apply one durable event to both projections.
    fn apply_durable(&mut self, kind: SessionEventKind) {
        let event = SessionEvent {
            schema_version: bcode_session_models::CURRENT_SESSION_EVENT_SCHEMA_VERSION,
            sequence: self.sequence,
            timestamp_ms: 0,
            session_id: self.session_id,
            provenance: None,
            kind,
        };
        self.sequence += 1;
        self.raw.apply_event(&event);
        self.smoothed.apply_event(&event);
    }

    fn finish(&mut self, now: Instant) {
        self.apply_durable(SessionEventKind::ModelTurnFinished {
            turn_id: TURN_ID.to_owned(),
            outcome: ModelTurnOutcome::Completed,
            message: None,
        });
        self.phase = PlaybackPhase::Completed;
        self.completion_at = Some(now);
    }
}

/// The durable event that completes a sample part, after its last chunk: the reasoning
/// message, the reply segment and the tool call, as a provider turn records them.
fn completion_event(
    chunk: super::streaming_source_scenario::SampleChunk,
) -> Option<SessionEventKind> {
    let (_, text) = super::streaming_source_scenario::SAMPLE_PARTS
        .into_iter()
        .find(|(part, _)| *part == chunk.part)?;
    if chunk.offset + chunk.text.len() != text.len() {
        return None;
    }
    Some(match chunk.part {
        StreamingSamplePart::Reasoning => SessionEventKind::AssistantReasoningMessage {
            text: text.to_owned(),
        },
        StreamingSamplePart::Reply => SessionEventKind::AssistantResponseSegment {
            turn_id: TURN_ID.to_owned(),
            segment_id: SEGMENT_ID.to_owned(),
            segment_order: 0,
            text: text.to_owned(),
        },
        StreamingSamplePart::WriteArguments => SessionEventKind::ToolCallRequested {
            tool_call_id: TOOL_CALL_ID.to_owned(),
            producer_plugin_id: None,
            tool_name: "write".to_owned(),
            arguments_json: text.to_owned(),
            working_directory: None,
        },
    })
}

#[cfg(test)]
/// Visible text of the sample's items in order: reasoning, the reply, the tool arguments.
fn projected_text(view: &SessionView) -> String {
    view.snapshot()
        .transcript
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            bcode_session_view_models::TranscriptViewItemKind::ReasoningMessage { message }
            | bcode_session_view_models::TranscriptViewItemKind::AssistantMessage { message } => {
                Some(message.text.as_str())
            }
            bcode_session_view_models::TranscriptViewItemKind::ToolRequestDraft { draft } => {
                Some(draft.preview.as_str())
            }
            bcode_session_view_models::TranscriptViewItemKind::ToolInvocation { tool } => tool
                .request_draft
                .as_ref()
                .map(|draft| draft.preview.as_str())
                .or(tool.arguments_json.as_deref()),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_view_models::StreamingLiveMode;
    use bmux_keyboard::KeyCode;

    fn key(state: &mut StreamingConfiguratorState, code: KeyCode, now: Instant) {
        assert_eq!(
            state.handle_key(KeyStroke::simple(code), now),
            StreamingConfiguratorOutcome::Handled
        );
    }

    fn focus(
        state: &mut StreamingConfiguratorState,
        row: StreamingConfiguratorFocus,
        now: Instant,
    ) {
        for _ in 0..StreamingConfiguratorFocus::ALL.len() {
            if state.focus() == row {
                return;
            }
            key(state, KeyCode::Down, now);
        }
        panic!("row {row:?} is not reachable");
    }

    fn select_kind(
        state: &mut StreamingConfiguratorState,
        kind: Option<StreamingKind>,
        now: Instant,
    ) {
        focus(state, StreamingConfiguratorFocus::Kind, now);
        while state.selected_kind() != kind {
            key(state, KeyCode::Right, now);
        }
    }

    fn declarative_with_source_pages() -> PresentationStreamingConfig {
        let mut declarative = PresentationStreamingConfig::default();
        declarative.pages.live = StreamingKindLiveConfig::Source;
        declarative
    }

    #[test]
    fn kinds_edit_their_own_live_mode_and_show_what_they_inherit() {
        let now = Instant::now();
        let declarative = declarative_with_source_pages();
        let mut state = StreamingConfiguratorState::new(now, declarative, declarative);
        assert_eq!(state.focus(), StreamingConfiguratorFocus::Kind);
        assert_eq!(state.selected_kind(), None);

        select_kind(&mut state, Some(StreamingKind::Markdown), now);
        focus(&mut state, StreamingConfiguratorFocus::Live, now);
        assert_eq!(
            state.choice_buttons(StreamingConfiguratorFocus::Live).len(),
            4,
            "kinds offer inherit"
        );
        assert_eq!(
            state.choice_index(StreamingConfiguratorFocus::Live),
            Some(0)
        );
        key(&mut state, KeyCode::Right, now);
        key(&mut state, KeyCode::Right, now);
        assert_eq!(
            state.selected_policy().live_mode(StreamingKind::Markdown),
            StreamingLiveMode::Source
        );

        // Flipping the global mode keeps the kinds set explicitly.
        select_kind(&mut state, None, now);
        focus(&mut state, StreamingConfiguratorFocus::Live, now);
        assert_eq!(
            state.choice_buttons(StreamingConfiguratorFocus::Live).len(),
            3
        );
        key(&mut state, KeyCode::Left, now);
        let policy = state.selected_policy();
        assert_eq!(policy.live, StreamingLiveMode::Hidden);
        assert_eq!(
            policy.live_mode(StreamingKind::Reasoning),
            StreamingLiveMode::Hidden
        );
        assert_eq!(
            policy.live_mode(StreamingKind::Markdown),
            StreamingLiveMode::Source
        );
        assert_eq!(
            policy.live_mode(StreamingKind::Pages),
            StreamingLiveMode::Source
        );

        // Apply saves only what changed: the global mode and the Markdown kind.
        let StreamingConfiguratorOutcome::Apply(saved) =
            state.handle_key(KeyStroke::simple(KeyCode::Enter), now)
        else {
            panic!("apply saves an override");
        };
        assert_eq!(saved.live, Some(StreamingLiveModeConfig::Hidden));
        assert_eq!(saved.markdown.live, Some(StreamingKindLiveConfig::Source));
        assert!(saved.pages.is_empty() && saved.reasoning.is_empty());
        assert_eq!(saved.apply(&declarative).policy(), policy);
    }

    #[test]
    fn smoothing_rows_follow_the_selected_kind() {
        let now = Instant::now();
        let defaults = PresentationStreamingConfig::default();
        let mut state = StreamingConfiguratorState::new(now, defaults, defaults);
        focus(&mut state, StreamingConfiguratorFocus::Smooth, now);
        key(&mut state, KeyCode::Right, now);
        assert!(!state.selected_settings().smooth);
        assert!(state.selected_policy().is_immediate());

        select_kind(&mut state, Some(StreamingKind::Reasoning), now);
        focus(&mut state, StreamingConfiguratorFocus::Smooth, now);
        key(&mut state, KeyCode::Right, now);
        assert!(state.selected_policy().smooths(StreamingKind::Reasoning));
        assert!(!state.selected_policy().smooths(StreamingKind::Markdown));

        // Pages and tool previews have no smoothing of their own.
        for kind in [StreamingKind::Pages, StreamingKind::ToolPreviews] {
            select_kind(&mut state, Some(kind), now);
            assert_eq!(
                state.choice_buttons(StreamingConfiguratorFocus::Smooth),
                Vec::new()
            );
            focus(&mut state, StreamingConfiguratorFocus::Smooth, now);
            let before = state.selected_settings();
            key(&mut state, KeyCode::Right, now);
            assert_eq!(state.selected_settings(), before);
        }
    }

    #[test]
    fn reset_kind_restores_one_kind_and_reset_all_clears_the_override() {
        let now = Instant::now();
        let declarative = declarative_with_source_pages();
        let mut effective = declarative;
        effective.pages.live = StreamingKindLiveConfig::Hidden;
        effective.reasoning.live = StreamingKindLiveConfig::Hidden;
        let mut state = StreamingConfiguratorState::new(now, effective, declarative);
        select_kind(&mut state, Some(StreamingKind::Pages), now);
        focus(&mut state, StreamingConfiguratorFocus::ResetKind, now);
        key(&mut state, KeyCode::Space, now);
        let settings = state.selected_settings();
        assert_eq!(settings.pages.live, StreamingKindLiveConfig::Source);
        assert_eq!(settings.reasoning.live, StreamingKindLiveConfig::Hidden);
        assert!(!state.reset_pending());

        key(&mut state, KeyCode::Down, now);
        assert_eq!(state.focus(), StreamingConfiguratorFocus::Reset);
        key(&mut state, KeyCode::Space, now);
        assert!(state.reset_pending());
        assert_eq!(state.selected_settings(), declarative);
        assert_eq!(
            state.handle_key(KeyStroke::simple(KeyCode::Enter), now),
            StreamingConfiguratorOutcome::Reset
        );
        assert_eq!(
            state.handle_key(KeyStroke::simple(KeyCode::Escape), now),
            StreamingConfiguratorOutcome::Cancel
        );
    }

    #[test]
    fn bmux_components_own_mouse_choices_adjust_apply_reset_and_capture() {
        use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
        use bmux_tui::geometry::Point;

        let now = Instant::now();
        let defaults = PresentationStreamingConfig::default();
        let mut state = StreamingConfiguratorState::new(now, defaults, defaults);
        let geometry = StreamingConfiguratorGeometry {
            kind: Rect::new(2, 1, 70, 1),
            live: Rect::new(2, 2, 50, 1),
            smooth: Rect::new(2, 3, 40, 1),
            curve: Rect::new(2, 4, 60, 1),
            rate: Rect::new(2, 5, 10, 1),
            lag: Rect::new(2, 6, 10, 1),
            source_preset: Rect::new(2, 7, 60, 1),
            source_chunk_size: Rect::new(2, 8, 10, 1),
            source_size_variation: Rect::new(2, 9, 10, 1),
            source_interval: Rect::new(2, 10, 10, 1),
            source_interval_variation: Rect::new(2, 11, 10, 1),
            outcomes: Rect::new(2, 12, 70, 1),
            surface: Rect::new(0, 0, 80, 24),
        };
        let click = |state: &mut StreamingConfiguratorState, point: Point| {
            assert_eq!(
                state.handle_mouse(
                    MouseEvent::new(MouseEventKind::Down(MouseButton::Left), point),
                    geometry,
                    now,
                ),
                StreamingConfiguratorOutcome::Handled
            );
            state.handle_mouse(
                MouseEvent::new(MouseEventKind::Up(MouseButton::Left), point),
                geometry,
                now,
            )
        };
        let button = |state: &StreamingConfiguratorState,
                      row: StreamingConfiguratorFocus,
                      area: Rect,
                      index: usize| {
            let buttons = state.choice_buttons(row);
            let areas = ActionRow::new(&buttons).action_areas(area);
            Point::new(areas[index].x, areas[index].y)
        };

        let pages = button(&state, StreamingConfiguratorFocus::Kind, geometry.kind, 3);
        let _ = click(&mut state, pages);
        assert_eq!(state.selected_kind(), Some(StreamingKind::Pages));
        let hidden = button(&state, StreamingConfiguratorFocus::Live, geometry.live, 3);
        let _ = click(&mut state, hidden);
        assert_eq!(
            state.selected_policy().live_mode(StreamingKind::Pages),
            StreamingLiveMode::Hidden
        );
        let before_rate = state.selected_policy().graphemes_per_second;
        let _ = click(&mut state, Point::new(8, 5));
        assert!(state.selected_policy().graphemes_per_second > before_rate);
        assert_eq!(
            state.handle_mouse(
                MouseEvent::new(MouseEventKind::Down(MouseButton::Left), Point::new(70, 20)),
                geometry,
                now,
            ),
            StreamingConfiguratorOutcome::Handled
        );

        let outcomes = outcome_action_buttons(false);
        let areas = ActionRow::new(&outcomes).action_areas(geometry.outcomes);
        let _ = click(&mut state, Point::new(areas[1].x, areas[1].y));
        assert!(state.reset_pending());
        let outcomes = outcome_action_buttons(true);
        let areas = ActionRow::new(&outcomes).action_areas(geometry.outcomes);
        let apply = click(&mut state, Point::new(areas[2].x, areas[2].y));
        assert_eq!(apply, StreamingConfiguratorOutcome::Reset);
    }

    #[test]
    fn every_key_path_and_numeric_boundary_is_owned_and_bounded() {
        let now = Instant::now();
        let defaults = PresentationStreamingConfig::default();
        let mut state = StreamingConfiguratorState::new(
            now,
            PresentationStreamingConfig {
                graphemes_per_second: 0,
                max_lag_ms: 0,
                ..defaults
            },
            defaults,
        );
        key(&mut state, KeyCode::Up, now);
        assert_eq!(state.focus(), StreamingConfiguratorFocus::Reset);
        key(&mut state, KeyCode::Down, now);
        assert_eq!(state.focus(), StreamingConfiguratorFocus::Kind);
        key(&mut state, KeyCode::Char('p'), now);
        assert!(state.controller().is_paused());
        assert!(state.next_deadline(now).is_none());
        key(&mut state, KeyCode::Char('p'), now);
        assert!(!state.controller().is_paused());
        key(&mut state, KeyCode::Char('r'), now);
        assert_eq!(state.controller().delivered_chunks(), 0);
        assert_eq!(
            state.handle_key(KeyStroke::simple(KeyCode::Enter), now),
            StreamingConfiguratorOutcome::Apply(state.selected_override())
        );
        assert_eq!(
            state.handle_key(KeyStroke::simple(KeyCode::Char('x')), now),
            StreamingConfiguratorOutcome::Ignored
        );

        let mut maximum = StreamingConfiguratorState::new(
            now,
            PresentationStreamingConfig {
                graphemes_per_second: StreamingPresentationPolicy::MAX_GRAPHEMES_PER_SECOND,
                max_lag_ms: StreamingPresentationPolicy::MAX_LAG_MS,
                ..defaults
            },
            defaults,
        );
        focus(
            &mut maximum,
            StreamingConfiguratorFocus::GraphemesPerSecond,
            now,
        );
        key(&mut maximum, KeyCode::Right, now);
        assert_eq!(
            maximum.selected_policy().graphemes_per_second,
            StreamingPresentationPolicy::MAX_GRAPHEMES_PER_SECOND
        );
        key(&mut maximum, KeyCode::Down, now);
        key(&mut maximum, KeyCode::Right, now);
        assert_eq!(
            maximum.selected_policy().max_lag_ms,
            StreamingPresentationPolicy::MAX_LAG_MS
        );
    }

    #[test]
    fn source_controls_change_future_delivery_and_viewport_following() {
        let now = Instant::now();
        let defaults = PresentationStreamingConfig::default();
        let mut state = StreamingConfiguratorState::new(now, defaults, defaults);
        focus(&mut state, StreamingConfiguratorFocus::SourcePreset, now);
        key(&mut state, KeyCode::Right, now);
        assert_eq!(state.source_policy().preset, StreamingSourcePreset::Choppy);
        key(&mut state, KeyCode::Down, now);
        key(&mut state, KeyCode::Right, now);
        assert_eq!(state.source_policy().preset, StreamingSourcePreset::Custom);
        assert_eq!(state.source_policy().target_chunk_chars, 10);

        assert!(state.follows_latest());
        key(&mut state, KeyCode::PageUp, now);
        assert!(!state.follows_latest());
        assert_eq!(state.preview_scroll_rows(), 8);
        key(&mut state, KeyCode::PageDown, now);
        assert!(state.follows_latest());
        key(&mut state, KeyCode::PageUp, now);
        key(&mut state, KeyCode::End, now);
        assert!(state.follows_latest());
        assert_eq!(state.preview_scroll_rows(), 0);
    }

    #[test]
    fn numeric_controls_use_fine_and_coarse_bounded_steps() {
        let now = Instant::now();
        let defaults = PresentationStreamingConfig::default();
        let mut state = StreamingConfiguratorState::new(now, defaults, defaults);
        focus(
            &mut state,
            StreamingConfiguratorFocus::GraphemesPerSecond,
            now,
        );
        key(&mut state, KeyCode::Right, now);
        assert_eq!(state.selected_policy().graphemes_per_second, 325);
        let coarse = KeyStroke::with_modifiers(
            KeyCode::Right,
            bmux_keyboard::Modifiers {
                shift: true,
                ..bmux_keyboard::Modifiers::NONE
            },
        );
        let _ = state.handle_key(coarse, now);
        assert_eq!(state.selected_policy().graphemes_per_second, 425);
        key(&mut state, KeyCode::Down, now);
        for _ in 0..20 {
            let _ = state.handle_key(coarse, now);
        }
        assert_eq!(
            state.selected_policy().max_lag_ms,
            StreamingPresentationPolicy::MAX_LAG_MS
        );
    }

    fn run_to_completion(controller: &mut StreamingPreviewController, started: Instant) {
        let mut now = started;
        let mut previous_raw = String::new();
        let mut previous_smoothed = String::new();
        while let Some(deadline) = controller.next_deadline(now) {
            now = deadline;
            let _ = controller.advance(now);
            assert!(controller.raw_text().starts_with(&previous_raw));
            assert!(controller.smoothed_text().starts_with(&previous_smoothed));
            previous_raw = controller.raw_text();
            previous_smoothed = controller.smoothed_text();
            if controller.is_completed() {
                break;
            }
        }
    }

    #[test]
    fn deterministic_preview_is_bounded_monotonic_and_converges() {
        let started = Instant::now();
        let mut controller =
            StreamingPreviewController::new(started, StreamingPresentationPolicy::default());
        run_to_completion(&mut controller, started);
        assert!(controller.is_completed());
        assert!(controller.delivered_chunks() > 20);
        let whole = super::super::streaming_source_scenario::SAMPLE_PARTS
            .iter()
            .map(|(_, text)| *text)
            .collect::<String>();
        assert_eq!(controller.raw_text(), whole);
        assert_eq!(controller.smoothed_text(), controller.raw_text());
    }

    /// Text of a preview pane laid out at `width`, row by row.
    fn pane_text(state: &StreamingConfiguratorState, raw: bool, width: u16) -> String {
        use bmux_tui::buffer::Buffer;
        use bmux_tui::frame::Frame;
        let layout = state.preview_layout(raw, width);
        let height = u16::try_from(layout.height()).unwrap_or(u16::MAX).max(1);
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
        layout.paint(&mut bmux_tui::paint::PaintCx::new(&mut Frame::new(
            &mut buffer,
        )));
        (0..height)
            .filter_map(|row| buffer.row_symbols(row))
            .map(|row| row.trim_end().to_owned())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn previews_show_each_mode_mid_stream_and_converge_when_complete() {
        let started = Instant::now();
        let mut hidden = PresentationStreamingConfig {
            live: StreamingLiveModeConfig::Hidden,
            smooth: false,
            ..PresentationStreamingConfig::default()
        };
        hidden.pages.live = StreamingKindLiveConfig::Hidden;
        let mut state = StreamingConfiguratorState::new(started, hidden, hidden);
        // Mid-stream: reasoning delivered, the reply partly written.
        let mut now = started;
        while !state
            .controller()
            .raw_text()
            .contains("## Start with explicit ownership")
        {
            now = state.next_deadline(now).expect("more chunks");
            let _ = state.advance(now);
        }
        let raw = pane_text(&state, true, 80);
        let selected = pane_text(&state, false, 80);

        assert!(raw.contains("Start with explicit ownership"), "{raw}");
        assert!(
            !selected.contains("Start with explicit ownership"),
            "{selected}"
        );
        assert!(selected.contains("writing…"), "{selected}");

        while !state.controller().is_completed() {
            now = state.next_deadline(now).expect("more chunks");
            let _ = state.advance(now);
        }
        assert_eq!(pane_text(&state, false, 80), pane_text(&state, true, 80));
    }

    #[test]
    fn pause_resume_and_restart_preserve_logical_playback() {
        let started = Instant::now();
        let mut controller =
            StreamingPreviewController::new(started, StreamingPresentationPolicy::default());
        let first_due = controller.next_deadline(started).expect("first deadline");
        assert!(controller.advance(first_due));
        let raw = controller.raw_text();
        controller.pause(first_due);
        assert!(controller.next_deadline(first_due).is_none());
        assert!(!controller.advance(first_due + Duration::from_secs(5)));
        assert_eq!(controller.raw_text(), raw);
        controller.resume(first_due + Duration::from_secs(5));
        let _ = controller.advance(first_due + Duration::from_secs(5));
        assert_eq!(controller.raw_text(), raw);
        controller.restart(first_due + Duration::from_secs(6));
        assert_eq!(controller.raw_text(), "");
        assert_eq!(controller.delivered_chunks(), 0);
    }

    #[test]
    fn live_source_policy_change_preserves_prefix_and_restart_retains_policy() {
        let started = Instant::now();
        let mut controller =
            StreamingPreviewController::new(started, StreamingPresentationPolicy::default());
        let first_due = controller.next_deadline(started).expect("first deadline");
        assert!(controller.advance(first_due));
        let raw_prefix = controller.raw_text();
        let accepted = controller.accepted_bytes();
        let sparse = StreamingSourcePreset::Sparse.policy();
        controller.set_source_policy(sparse, first_due);
        assert_eq!(controller.raw_text(), raw_prefix);
        assert_eq!(controller.accepted_bytes(), accepted);
        let next_due = controller
            .next_deadline(first_due)
            .expect("replacement deadline");
        assert!(next_due > first_due);
        assert!(controller.advance(next_due));
        assert!(controller.raw_text().starts_with(&raw_prefix));

        controller.restart(next_due);
        assert_eq!(controller.source_policy(), sparse);
        assert_eq!(controller.raw_text(), "");
        assert_eq!(controller.accepted_bytes(), 0);
    }

    #[test]
    fn live_policy_update_uses_shared_projection_without_changing_raw() {
        let started = Instant::now();
        let mut controller =
            StreamingPreviewController::new(started, StreamingPresentationPolicy::default());
        let due = started + Duration::from_millis(800);
        assert!(controller.advance(due));
        let raw = controller.raw_text();
        let _ = controller.set_policy(StreamingPresentationPolicy::immediate());
        assert_eq!(controller.raw_text(), raw);
        assert_eq!(controller.smoothed_text(), raw);
    }
}
