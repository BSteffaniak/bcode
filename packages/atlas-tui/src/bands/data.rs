//! What a band draws from: [`BandData`], borrowed from the world graph's cached tiers.
//!
//! Every field states whether its tier is loaded ([`Cached`]), so a band can draw the best
//! lower tier it has and say that more is on its way, rather than drawing a blank.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};

use bcode_atlas::graph::{SessionNode, SessionOutline};
use bcode_atlas::source::{SessionGlance, SubtreeProbe};
use bcode_atlas_models::plugin::{PanelDecoration, PluginNode, contract};
use bcode_atlas_models::{DataTier, DetailBand, PluginNodeKey};
use bcode_plugin_models::tui_visual::SerializedTuiRow;
use bcode_session_models::{SessionActivity, SessionActivityState, SessionId, SessionSummary};
use bcode_session_view_models::SessionViewSnapshot;
use bmux_tui::component::ComponentRevision;
use bmux_tui_components::plane::ActivityClock;

use crate::theme::AtlasTheme;

/// One tier's data for a band: loaded or not, and why not.
#[derive(Debug)]
pub enum Cached<'a, T> {
    /// Not loaded, and not wanted at the band being drawn.
    Absent,
    /// Not loaded yet, but requested: the band shows that it is on its way.
    Pending,
    /// Loaded and current.
    Ready(&'a T),
    /// Loaded, but reported out of date; a refresh is due.
    Stale(&'a T),
}

impl<T> Clone for Cached<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Cached<'_, T> {}

impl<'a, T> Cached<'a, T> {
    /// `value` when loaded; otherwise [`Self::Pending`] when `wanted`, else [`Self::Absent`].
    #[must_use]
    pub const fn of(value: Option<&'a T>, wanted: bool) -> Self {
        match (value, wanted) {
            (Some(value), _) => Self::Ready(value),
            (None, true) => Self::Pending,
            (None, false) => Self::Absent,
        }
    }

    /// The data, current or stale.
    #[must_use]
    pub const fn get(self) -> Option<&'a T> {
        match self {
            Self::Ready(value) | Self::Stale(value) => Some(value),
            Self::Absent | Self::Pending => None,
        }
    }

    /// Whether the data is requested and not loaded yet.
    #[must_use]
    pub const fn is_pending(self) -> bool {
        matches!(self, Self::Pending)
    }

    /// Whether the data is loaded but out of date.
    #[must_use]
    pub const fn is_stale(self) -> bool {
        matches!(self, Self::Stale(_))
    }

    /// This value marked stale when `stale` (loaded data only).
    #[must_use]
    pub const fn stale_if(self, stale: bool) -> Self {
        match self {
            Self::Ready(value) if stale => Self::Stale(value),
            other => other,
        }
    }
}

/// The caller's clock for animated status (spinners and pulses).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Motion {
    /// The phase clock; [`ActivityClock::REDUCED`] holds every animation still.
    pub clock: ActivityClock,
    /// When the plane's animations began (a fixed origin shared by every panel).
    pub since: Instant,
    /// The frame's instant.
    pub now: Instant,
}

impl Motion {
    /// No motion at `now`: every phase is 0.
    #[must_use]
    pub const fn still(now: Instant) -> Self {
        Self {
            clock: ActivityClock::REDUCED,
            since: now,
            now,
        }
    }

    /// Which of `frames` spinner frames to show.
    #[must_use]
    pub fn frame(&self, frames: usize) -> usize {
        self.clock.frame(self.since, self.now, frames)
    }

    /// When the next frame is due while something animated is drawn, `frame_interval` after
    /// now (`None` with reduced motion).
    #[must_use]
    pub fn next_frame(&self, frame_interval: Duration) -> Option<Instant> {
        self.clock.next_frame(self.now, frame_interval)
    }
}

/// A child session drawn inside its parent's `Condensed` band, at its spawn item.
#[derive(Debug, Clone, Copy)]
pub struct ChildRef<'a> {
    /// The child's own data.
    pub data: SessionData<'a>,
    /// Canonical parent event sequence that spawned it, when known. Children without one are
    /// listed after the transcript.
    pub anchor: Option<u64>,
}

/// Everything a session panel's bands may draw, each tier explicitly loaded or not.
#[derive(Debug, Clone, Copy)]
pub struct SessionData<'a> {
    /// The session.
    pub id: SessionId,
    /// Catalog row (`Point` and up).
    pub summary: Cached<'a, SessionSummary>,
    /// Activity observation (`Label` and up).
    pub activity: Cached<'a, SessionActivity>,
    /// Glance: runtime summary for the card (`Card` and up).
    pub glance: Cached<'a, SessionGlance>,
    /// Rolled-up subtree state, when probed.
    pub probe: Option<&'a SubtreeProbe>,
    /// Direct children known from child listings, when no glance or probe counts them.
    pub known_children: Option<u64>,
    /// Milestones (`Outline` and up).
    pub outline: Cached<'a, SessionOutline>,
    /// A followed projection window (`Outline` previews, `Condensed`).
    pub view: Cached<'a, SessionViewSnapshot>,
    /// Plugin decorations, one per contributing plugin.
    pub decorations: &'a [(&'a str, &'a PanelDecoration)],
    /// Children drawn inline at `Condensed`.
    pub children: &'a [ChildRef<'a>],
    /// Why the session's state could not be read (damaged, unreadable, or its window failed
    /// to attach), shown instead of a load that never finishes.
    pub issue: Option<&'a str>,
}

impl<'a> SessionData<'a> {
    /// Data for session `id` with nothing loaded, every tier up to `wanted` pending.
    #[must_use]
    pub fn empty(id: SessionId, wanted: DataTier) -> Self {
        Self {
            id,
            summary: Cached::of(None, true),
            activity: Cached::of(None, wanted >= DataTier::Activity),
            glance: Cached::of(None, wanted >= DataTier::Glance),
            probe: None,
            known_children: None,
            outline: Cached::of(None, wanted >= DataTier::Outline),
            view: Cached::of(None, wanted >= DataTier::Window),
            decorations: &[],
            children: &[],
            issue: None,
        }
    }

    /// The tiers cached for `node` in the world graph, with tiers up to `wanted` that are not
    /// loaded yet marked pending.
    ///
    /// The graph does not hold windows or plugin data: add them with [`Self::with_view`],
    /// [`Self::with_decorations`] and [`Self::with_children`].
    #[must_use]
    pub fn from_node(node: &'a SessionNode, wanted: DataTier) -> Self {
        let evidence = node
            .activity
            .as_ref()
            .is_some_and(|activity| activity.evidence.is_some());
        Self {
            id: node.id(),
            summary: Cached::Ready(&node.summary).stale_if(node.stale),
            activity: Cached::of(node.activity.as_ref(), wanted >= DataTier::Activity),
            // Activity evidence stands in for a glance until glance batches arrive, so a card
            // that has evidence is not "loading".
            glance: Cached::of(
                node.glance.as_ref(),
                wanted >= DataTier::Glance && !evidence,
            ),
            probe: node.children.probe.as_ref(),
            known_children: node.children.loaded.then_some(0),
            outline: Cached::of(node.outline.as_ref(), wanted >= DataTier::Outline),
            view: Cached::of(None, wanted >= DataTier::Window),
            decorations: &[],
            children: &[],
            issue: node.issue.as_deref(),
        }
    }

    /// This data with `issue` reported (see [`Self::issue`]); a reported issue replaces an
    /// earlier one.
    #[must_use]
    pub const fn with_issue(mut self, issue: Option<&'a str>) -> Self {
        if issue.is_some() {
            self.issue = issue;
        }
        self
    }

    /// This data with a followed window's snapshot.
    #[must_use]
    pub const fn with_view(mut self, view: Cached<'a, SessionViewSnapshot>) -> Self {
        self.view = view;
        self
    }

    /// This data with the plugin decorations of the session.
    #[must_use]
    pub const fn with_decorations(
        mut self,
        decorations: &'a [(&'a str, &'a PanelDecoration)],
    ) -> Self {
        self.decorations = decorations;
        self
    }

    /// This data with the children drawn inline at `Condensed`, and their number as the
    /// known child count when nothing better counts them.
    #[must_use]
    pub fn with_children(mut self, children: &'a [ChildRef<'a>]) -> Self {
        self.children = children;
        let known = u64::try_from(children.len()).unwrap_or(u64::MAX);
        self.known_children = Some(self.known_children.map_or(known, |count| count.max(known)));
        self
    }

    /// Activity facts from the glance when loaded, else the activity observation, else none.
    #[must_use]
    pub fn states(&self) -> &'a [SessionActivityState] {
        match (self.glance.get(), self.activity.get()) {
            (Some(glance), _) => &glance.states,
            (None, Some(activity)) => &activity.states,
            (None, None) => &[],
        }
    }

    /// The display title: the catalog's, else the window's, else `None`.
    #[must_use]
    pub fn title(&self) -> Option<&'a str> {
        self.summary
            .get()
            .and_then(SessionSummary::title)
            .or_else(|| self.view.get().and_then(|view| view.title.as_deref()))
    }

    /// Direct child count from the best source: glance, probe, then listings. `None` when
    /// unknown or zero.
    #[must_use]
    pub fn child_count(&self) -> Option<u64> {
        self.glance
            .get()
            .and_then(|glance| glance.child_count)
            .or_else(|| self.probe.and_then(|probe| probe.child_count))
            .or(self.known_children)
            .filter(|count| *count > 0)
    }
}

/// How the rich adapter of a plugin node's kind answered, when the kind declares one.
#[derive(Debug, Clone, Copy)]
pub enum AdapterVisual<'a> {
    /// The kind declares no visual, no adapter is installed, or no render has been requested:
    /// the generic presentation.
    Unavailable,
    /// The adapter's answer is on its way: the generic presentation meanwhile.
    Pending,
    /// The adapter's rows, and the revision they were rendered for.
    Ready {
        /// Rendered rows.
        rows: &'a [SerializedTuiRow],
        /// Revision of the rendered visual (for picture caching).
        revision: u64,
    },
    /// The adapter failed: the generic presentation.
    Failed,
}

/// A plugin-contributed node.
#[derive(Debug, Clone, Copy)]
pub struct PluginData<'a> {
    /// Its key.
    pub key: &'a PluginNodeKey,
    /// The node.
    pub node: &'a PluginNode,
    /// The rich adapter's rendering for `Condensed` and `Live`.
    pub adapter: AdapterVisual<'a>,
}

/// What a band draws.
#[derive(Debug, Clone, Copy)]
pub enum BandSubject<'a> {
    /// A session panel.
    Session(SessionData<'a>),
    /// A plugin-contributed node.
    Plugin(PluginData<'a>),
}

/// Everything one band of one item may draw. Cheap to copy: it only borrows.
#[derive(Debug, Clone, Copy)]
pub struct BandData<'a> {
    /// The item.
    pub subject: BandSubject<'a>,
    /// Atlas's semantic styles.
    pub theme: &'a AtlasTheme,
    /// The animation clock.
    pub motion: Motion,
    /// Whether the plane frames the item (the default): its title is in the frame's border,
    /// so bands do not repeat it. Unframed, bands draw the title themselves.
    pub framed: bool,
}

impl<'a> BandData<'a> {
    /// A session panel's data.
    #[must_use]
    pub const fn session(data: SessionData<'a>, theme: &'a AtlasTheme, motion: Motion) -> Self {
        Self {
            subject: BandSubject::Session(data),
            theme,
            motion,
            framed: true,
        }
    }

    /// A plugin node's data.
    #[must_use]
    pub const fn plugin(data: PluginData<'a>, theme: &'a AtlasTheme, motion: Motion) -> Self {
        Self {
            subject: BandSubject::Plugin(data),
            theme,
            motion,
            framed: true,
        }
    }

    /// This data drawn framed or bare (see [`Self::framed`]).
    #[must_use]
    pub const fn framed(mut self, framed: bool) -> Self {
        self.framed = framed;
        self
    }

    /// The revision of what `band` draws from this data: the plane records each band's picture
    /// once per revision and size, and replays it while panning.
    ///
    /// It does not cover [`SessionData::issue`], a child's spinner frame, nor, below `Outline`,
    /// the window (whose title a band may fall back to): a change to those alone keeps the
    /// revision.
    #[must_use]
    pub fn revision(&self, band: DetailBand) -> ComponentRevision {
        let mut hasher = DefaultHasher::new();
        band.hash(&mut hasher);
        self.theme.hash(&mut hasher);
        self.framed.hash(&mut hasher);
        match &self.subject {
            BandSubject::Session(session) => {
                hash_session(session, band, &mut hasher);
                // Spinners advance with the clock: only the frame shown changes the picture.
                crate::bands::status::Status::of(session)
                    .spinner_frame(self.motion)
                    .hash(&mut hasher);
            }
            BandSubject::Plugin(plugin) => {
                plugin.key.hash(&mut hasher);
                // Plugin nodes are bounded; their wire JSON is their identity.
                serde_json::to_string(&contract::PluginNode::from(plugin.node.clone()))
                    .unwrap_or_default()
                    .hash(&mut hasher);
                match plugin.adapter {
                    AdapterVisual::Ready { revision, rows } => {
                        (1u8, revision, rows.len()).hash(&mut hasher);
                    }
                    AdapterVisual::Pending => 2u8.hash(&mut hasher),
                    AdapterVisual::Failed => 3u8.hash(&mut hasher),
                    AdapterVisual::Unavailable => 4u8.hash(&mut hasher),
                }
            }
        }
        let value = hasher.finish();
        ComponentRevision::new(value, value)
    }
}

fn hash_cached<T>(
    value: Cached<'_, T>,
    hasher: &mut DefaultHasher,
    hash: impl Fn(&T, &mut DefaultHasher),
) {
    match value {
        Cached::Absent => 0u8.hash(hasher),
        Cached::Pending => 1u8.hash(hasher),
        Cached::Ready(value) => {
            2u8.hash(hasher);
            hash(value, hasher);
        }
        Cached::Stale(value) => {
            3u8.hash(hasher);
            hash(value, hasher);
        }
    }
}

fn hash_states(states: &[SessionActivityState], hasher: &mut DefaultHasher) {
    for state in states {
        crate::bands::status::StatusKind::of_state(*state).hash(hasher);
    }
}

fn hash_session(session: &SessionData<'_>, band: DetailBand, hasher: &mut DefaultHasher) {
    session.id.hash(hasher);
    hash_cached(session.summary, hasher, |summary, hasher| {
        summary.updated_at_ms.hash(hasher);
        summary.title().hash(hasher);
    });
    hash_cached(session.activity, hasher, |activity, hasher| {
        hash_states(&activity.states, hasher);
        activity
            .evidence
            .as_ref()
            .map(|evidence| {
                (
                    evidence.running,
                    evidence.queued,
                    evidence.permission_waits,
                    evidence.input_waits,
                    evidence.current_operation.as_deref(),
                )
            })
            .hash(hasher);
    });
    hash_cached(session.glance, hasher, |glance, hasher| {
        glance.observed_at_ms.hash(hasher);
        hash_states(&glance.states, hasher);
    });
    session.child_count().hash(hasher);
    for (plugin, decoration) in session.decorations {
        plugin.hash(hasher);
        serde_json::to_string(&contract::PanelDecoration::from((*decoration).clone()))
            .unwrap_or_default()
            .hash(hasher);
    }
    if band >= DetailBand::Outline {
        hash_cached(session.outline, hasher, |outline, hasher| {
            outline.read_at_ms.hash(hasher);
            outline
                .milestones
                .iter()
                .map(|entry| entry.event_sequence)
                .for_each(|sequence| sequence.hash(hasher));
        });
        hash_cached(session.view, hasher, |view, hasher| {
            view.revision.hash(hasher);
            view.transcript.items.len().hash(hasher);
        });
    }
    if band >= DetailBand::Condensed {
        for child in session.children {
            child.anchor.hash(hasher);
            hash_session(&child.data, DetailBand::Card, hasher);
        }
    }
}
