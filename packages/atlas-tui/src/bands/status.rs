//! A session's status as bands present it: one state chosen from the concurrent activity
//! facts, its glyph (a spinner while running), colour and words, plus attention counts.

use bcode_session_models::SessionActivityState;
use bmux_tui::style::{Color, Style};

use super::data::{Motion, SessionData};
use crate::theme::AtlasTheme;

/// Spinner frames of a running session.
pub const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The state a band shows, most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StatusKind {
    /// A permission decision is pending.
    Permission,
    /// User input is pending.
    Input,
    /// A failure was observed.
    Failed,
    /// Work is executing.
    Running,
    /// Work awaits admission.
    Queued,
    /// A usage limit ended the last turn, and its reset is waited for.
    Limited,
    /// Work was interrupted.
    Interrupted,
    /// The last turn completed.
    Settled,
    /// No active work.
    Idle,
    /// Activity is requested and not loaded yet.
    Loading,
    /// Nothing is known beyond the catalog row.
    Unknown,
}

impl StatusKind {
    pub(crate) const fn of_state(state: SessionActivityState) -> Self {
        match state {
            SessionActivityState::PermissionWait => Self::Permission,
            SessionActivityState::InputWait => Self::Input,
            SessionActivityState::Failed => Self::Failed,
            SessionActivityState::Running => Self::Running,
            SessionActivityState::Queued => Self::Queued,
            SessionActivityState::LimitWait => Self::Limited,
            SessionActivityState::Interrupted => Self::Interrupted,
            SessionActivityState::Settled => Self::Settled,
            SessionActivityState::Idle => Self::Idle,
            SessionActivityState::Unknown => Self::Unknown,
        }
    }

    /// Short words for the state.
    #[must_use]
    pub const fn words(self) -> &'static str {
        match self {
            Self::Permission => "needs permission",
            Self::Input => "needs input",
            Self::Failed => "failed",
            Self::Running => "running",
            Self::Queued => "queued",
            Self::Limited => "waits for its usage limit",
            Self::Interrupted => "interrupted",
            Self::Settled => "done",
            Self::Idle => "idle",
            Self::Loading => "loading…",
            Self::Unknown => "no activity yet",
        }
    }

    /// The state's still glyph (a running state's spinner is [`Status::glyph`]'s).
    #[must_use]
    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Permission => "⚠",
            Self::Input => "?",
            Self::Failed => "✗",
            Self::Running => SPINNER[0],
            Self::Queued => "◌",
            Self::Limited => "◔",
            Self::Interrupted => "◼",
            Self::Settled => "✓",
            Self::Idle => "○",
            Self::Loading => "…",
            Self::Unknown => "·",
        }
    }

    /// The state's style in `theme`.
    #[must_use]
    pub const fn style(self, theme: &AtlasTheme) -> Style {
        match self {
            Self::Permission | Self::Input => theme.attention,
            Self::Failed | Self::Interrupted => theme.tool_failed,
            Self::Running | Self::Queued => theme.tool_running,
            Self::Settled => theme.tool_ok,
            Self::Limited | Self::Idle | Self::Loading | Self::Unknown => theme.muted,
        }
    }
}

/// What a band shows about a session's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status<'a> {
    /// The state shown.
    pub kind: StatusKind,
    /// Pending permission requests as activity evidence counts them; without evidence, 1 when
    /// that is the state shown, else 0.
    pub permissions: u32,
    /// Pending input requests, counted as [`Self::permissions`] are.
    pub inputs: u32,
    /// All pending requests; without evidence a glance may count more than
    /// [`Self::permissions`] and [`Self::inputs`] together.
    pub pending: u32,
    /// The current operation, when observed.
    pub operation: Option<&'a str>,
}

impl<'a> Status<'a> {
    /// The status of `session`: its state from the glance, else the activity observation; its
    /// counts and operation from activity evidence first.
    #[must_use]
    pub fn of(session: &SessionData<'a>) -> Self {
        let states = session.states();
        let kind = states
            .iter()
            .map(|state| StatusKind::of_state(*state))
            .min()
            .unwrap_or_else(|| {
                if session.activity.is_pending() || session.glance.is_pending() {
                    StatusKind::Loading
                } else {
                    StatusKind::Unknown
                }
            });
        let evidence = session
            .activity
            .get()
            .and_then(|activity| activity.evidence.as_ref());
        let glance = session.glance.get();
        // Activity evidence is pushed live; a glance is a periodic sample. The live one wins.
        let operation = evidence
            .and_then(|evidence| evidence.current_operation.as_deref())
            .filter(|operation| !operation.trim().is_empty())
            .or_else(|| glance.and_then(|glance| glance.current_operation.as_deref()))
            .filter(|operation| !operation.trim().is_empty());
        let (permissions, inputs) = evidence.map_or_else(
            || {
                (
                    u32::from(kind == StatusKind::Permission),
                    u32::from(kind == StatusKind::Input),
                )
            },
            |evidence| (evidence.permission_waits, evidence.input_waits),
        );
        let pending = if evidence.is_some() {
            permissions.saturating_add(inputs)
        } else {
            glance
                .and_then(|glance| glance.pending_interactions)
                .unwrap_or(0)
                .max(permissions.saturating_add(inputs))
        };
        Self {
            kind,
            permissions,
            inputs,
            pending,
            operation,
        }
    }

    /// The spinner frame shown at `motion`, while running.
    #[must_use]
    pub fn spinner_frame(&self, motion: Motion) -> Option<usize> {
        (self.kind == StatusKind::Running).then(|| motion.frame(SPINNER.len()))
    }

    /// The glyph shown at `motion`.
    #[must_use]
    pub fn glyph(&self, motion: Motion) -> &'static str {
        self.spinner_frame(motion)
            .map_or_else(|| self.kind.glyph(), |frame| SPINNER[frame])
    }

    /// Whether the session waits for the user.
    #[must_use]
    pub const fn needs_attention(&self) -> bool {
        self.pending > 0 || matches!(self.kind, StatusKind::Permission | StatusKind::Input)
    }

    /// The attention badge's words, when the session waits for the user.
    #[must_use]
    pub fn attention(&self) -> Option<String> {
        if !self.needs_attention() {
            return None;
        }
        let plural = |count: u32, one: &str, many: &str| {
            if count == 1 {
                format!("1 {one}")
            } else {
                format!("{count} {many}")
            }
        };
        let mut parts = Vec::new();
        if self.permissions > 0 {
            parts.push(plural(
                self.permissions,
                "permission request",
                "permission requests",
            ));
        }
        if self.inputs > 0 {
            parts.push(plural(self.inputs, "question", "questions"));
        }
        let counted = self.permissions.saturating_add(self.inputs);
        if self.pending > counted {
            parts.push(plural(
                self.pending - counted,
                "pending request",
                "pending requests",
            ));
        }
        if parts.is_empty() {
            parts.push(self.kind.words().to_owned());
        }
        Some(parts.join(" · "))
    }
}

/// The colour a session's point (and its frame's dot) takes: its state's.
#[must_use]
pub fn session_tone(session: &SessionData<'_>, theme: &AtlasTheme) -> Color {
    let status = Status::of(session);
    status
        .kind
        .style(theme)
        .fg
        .or(theme.text.fg)
        .unwrap_or(Color::Default)
}
