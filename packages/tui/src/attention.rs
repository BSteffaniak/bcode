//! What waits on a person, as this terminal announces it: the status-line indicator, arrival
//! notices and desktop notifications.
//!
//! The source is the inbox plugin's `summary` operation (`inbox/v1`), polled at a modest
//! interval and soon after relevant session events. The watch is presentation state of this
//! TUI process only: it decides what to show and when to notify, never what is pending or how
//! an item is resolved. When the inbox is unavailable (the plugin is disabled, or the daemon
//! cannot be reached) nothing is shown and polling backs off quietly.
//!
//! Notices and desktop notifications track items by their stable inbox id. They cover the
//! items the summary lists (the first [`MAX_SUMMARY_ITEMS`] in inbox order, related items
//! first); the indicator counts everything.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use bcode_config::notifications::{
    DesktopNotificationProtocol, DesktopNotificationScope, NotificationsConfig,
};
use bcode_inbox_plugin_models::{
    AttentionAction, AttentionCounts, AttentionGroup, AttentionItemBrief, AttentionKind,
    AttentionRelation, INBOX_CONTRACT_VERSION, InboxSummary, MAX_SUMMARY_ITEMS, SummaryRequest,
};
use bcode_session_models::SessionId;

/// Keymap action that opens the inbox surface from the chat.
pub const OPEN_INBOX_ACTION: &str = "tui.inbox.open";

/// How long polling waits after the inbox could not be read.
const UNAVAILABLE_BACKOFF: Duration = Duration::from_secs(15);

/// How long a poll may stay unanswered before another may start.
const POLL_TIMEOUT: Duration = Duration::from_secs(30);

/// Delay before the first poll, so startup work goes first.
const FIRST_POLL_DELAY: Duration = Duration::from_millis(500);

/// Item ids remembered as already announced.
const REMEMBERED_IDS: usize = 512;

/// Items a notice lists before summarizing the rest.
const NOTICE_ITEMS: usize = 5;

/// Most characters of a desktop notification's text.
const DESKTOP_TEXT_CHARS: usize = 240;

/// A bounded set of ids, forgetting the oldest first.
#[derive(Debug, Clone, Default)]
struct RememberedIds {
    ids: BTreeSet<String>,
    order: VecDeque<String>,
}

impl RememberedIds {
    fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    fn insert(&mut self, id: &str) {
        if self.ids.insert(id.to_owned()) {
            self.order.push_back(id.to_owned());
            while self.order.len() > REMEMBERED_IDS {
                if let Some(oldest) = self.order.pop_front() {
                    self.ids.remove(&oldest);
                }
            }
        }
    }
}

/// One desktop notification to send through the terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopNotification {
    /// Short title.
    pub title: String,
    /// One-line body.
    pub body: String,
}

/// What one poll result asks the frontend to show.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AttentionUpdate {
    /// Plain-text transcript notices, in order.
    pub notices: Vec<String>,
    /// Desktop notifications (and bells) due now.
    pub desktop: Vec<DesktopNotification>,
    /// Whether the indicator or badges changed.
    pub changed: bool,
}

/// The inbox watch of one TUI process.
#[derive(Debug, Clone)]
pub struct AttentionWatch {
    config: NotificationsConfig,
    summary: Option<InboxSummary>,
    started: bool,
    noticed: RememberedIds,
    notified: RememberedIds,
    first_seen: BTreeMap<String, Instant>,
    in_flight_since: Option<Instant>,
    next_poll_at: Option<Instant>,
}

impl Default for AttentionWatch {
    fn default() -> Self {
        Self::new(NotificationsConfig::default(), Instant::now())
    }
}

impl AttentionWatch {
    /// A watch whose first poll is due shortly after `now`.
    #[must_use]
    pub fn new(config: NotificationsConfig, now: Instant) -> Self {
        Self {
            config,
            summary: None,
            started: false,
            noticed: RememberedIds::default(),
            notified: RememberedIds::default(),
            first_seen: BTreeMap::new(),
            in_flight_since: None,
            next_poll_at: Some(now + FIRST_POLL_DELAY),
        }
    }

    /// The settings in effect.
    #[must_use]
    pub const fn config(&self) -> &NotificationsConfig {
        &self.config
    }

    /// Apply new settings; returns whether what is shown changed.
    pub fn set_config(&mut self, config: NotificationsConfig, now: Instant) -> bool {
        if self.config == config {
            return false;
        }
        let indicator_changed = self.config.indicator != config.indicator;
        self.config = config;
        if self.next_poll_at.is_none() && self.in_flight_since.is_none() {
            self.next_poll_at = Some(now);
        }
        indicator_changed
    }

    /// When the next poll may start, or `None` when nothing is enabled. While one is in
    /// flight, that is when it times out.
    #[must_use]
    pub fn next_poll_at(&self) -> Option<Instant> {
        if !self.config.any_enabled() {
            return None;
        }
        self.in_flight_since
            .map_or(self.next_poll_at, |since| Some(since + POLL_TIMEOUT))
    }

    /// Ask for a poll as soon as possible, such as after a permission request.
    pub fn request_soon(&mut self, now: Instant) {
        if self.in_flight_since.is_none() {
            self.next_poll_at = Some(self.next_poll_at.map_or(now, |at| at.min(now)));
        }
    }

    /// Start a poll when one is due: returns the request to send, related to `viewer`.
    pub fn begin_poll(
        &mut self,
        now: Instant,
        viewer: Option<SessionId>,
    ) -> Option<SummaryRequest> {
        if now < self.next_poll_at()? {
            return None;
        }
        self.in_flight_since = Some(now);
        Some(SummaryRequest {
            session_id: viewer.map(Into::into),
            limit: Some(MAX_SUMMARY_ITEMS),
        })
    }

    /// Absorb a poll result. `viewer` is the session this TUI shows now; `open_hint` the key
    /// that opens the inbox, when one is bound.
    pub fn apply(
        &mut self,
        now: Instant,
        viewer: Option<SessionId>,
        open_hint: Option<&str>,
        result: Result<InboxSummary, String>,
    ) -> AttentionUpdate {
        self.in_flight_since = None;
        let summary = match result {
            Ok(summary) if summary.version == INBOX_CONTRACT_VERSION => summary,
            // Unavailable, failed, or a contract this build does not know: show nothing.
            Ok(_) | Err(_) => {
                self.next_poll_at = Some(now + UNAVAILABLE_BACKOFF);
                let changed = self.summary.take().is_some();
                self.first_seen.clear();
                return AttentionUpdate {
                    changed,
                    ..AttentionUpdate::default()
                };
            }
        };
        let mut update = AttentionUpdate {
            changed: self.summary.as_ref() != Some(&summary),
            ..AttentionUpdate::default()
        };
        self.first_seen
            .retain(|id, _| summary.items.iter().any(|item| item.id == *id));
        for item in &summary.items {
            self.first_seen.entry(item.id.clone()).or_insert(now);
        }
        if self.started {
            let fresh: Vec<&AttentionItemBrief> = summary
                .items
                .iter()
                .filter(|item| !self.noticed.contains(&item.id))
                // The viewed session shows its own requests itself, and the requests routed to
                // it (a sub-agent's or a workflow agent step's) pop up there too.
                .filter(|item| {
                    !shown_by_viewer(item, viewer, summary.viewer_session_id.map(Into::into))
                })
                .collect();
            if self.config.notices && !fresh.is_empty() {
                update.notices.push(arrival_notice(&fresh, open_hint));
            }
        } else {
            self.started = true;
            if self.config.notices && !summary.items.is_empty() {
                update
                    .notices
                    .push(startup_notice(&summary, viewer.is_some(), open_hint));
            }
            // Items already waiting at startup were just announced; they raise no desktop
            // notification of their own.
            for item in &summary.items {
                self.notified.insert(&item.id);
            }
        }
        for item in &summary.items {
            self.noticed.insert(&item.id);
        }
        if self.config.desktop || self.config.bell {
            for item in &summary.items {
                let due = self
                    .first_seen
                    .get(&item.id)
                    .is_some_and(|seen| now.duration_since(*seen) >= self.delay());
                if due && self.desktop_eligible(item) && !self.notified.contains(&item.id) {
                    self.notified.insert(&item.id);
                    update.desktop.push(desktop_notification(item));
                }
            }
        }
        let interval = Duration::from_millis(self.config.effective_poll_interval_ms());
        self.next_poll_at = Some(
            self.next_desktop_due(&summary)
                .map_or(now + interval, |due| due.max(now).min(now + interval)),
        );
        self.summary = Some(summary);
        update
    }

    const fn delay(&self) -> Duration {
        Duration::from_millis(self.config.delay_ms)
    }

    fn desktop_eligible(&self, item: &AttentionItemBrief) -> bool {
        let kinds = self.config.kinds;
        let kind = match item.kind {
            AttentionKind::Permission => kinds.permission,
            AttentionKind::Question => kinds.question,
            AttentionKind::WorkflowGate => kinds.workflow_gate,
        };
        kind && (self.config.desktop_scope == DesktopNotificationScope::All
            || item.group == AttentionGroup::Mine)
    }

    /// When the earliest pending desktop notification becomes due.
    fn next_desktop_due(&self, summary: &InboxSummary) -> Option<Instant> {
        if !(self.config.desktop || self.config.bell) {
            return None;
        }
        summary
            .items
            .iter()
            .filter(|item| self.desktop_eligible(item) && !self.notified.contains(&item.id))
            .filter_map(|item| self.first_seen.get(&item.id))
            .map(|seen| *seen + self.delay())
            .min()
    }

    /// Counts for the status-line indicator, when it is enabled and anything is pending.
    #[must_use]
    pub fn indicator_counts(&self) -> Option<&AttentionCounts> {
        self.summary
            .as_ref()
            .filter(|_| self.config.indicator)
            .map(|summary| &summary.counts)
            .filter(|counts| counts.total > 0)
    }

    /// Where the pending permission `permission_id` comes from (its session, workflow run and
    /// step), when the last summary lists it.
    #[must_use]
    pub fn permission_origin(&self, permission_id: &str) -> Option<String> {
        let id = bcode_inbox_plugin_models::permission_item_id(permission_id);
        self.summary
            .as_ref()?
            .items
            .iter()
            .find(|item| item.id == id)
            .map(origin_text)
    }

    /// Sessions with pending items and how many each has, when the indicator is enabled.
    #[must_use]
    pub fn sessions(&self) -> BTreeMap<SessionId, u32> {
        self.summary
            .as_ref()
            .filter(|_| self.config.indicator)
            .map_or_default(|summary| {
                summary
                    .counts
                    .by_session
                    .iter()
                    .map(|(session, count)| (SessionId::from(*session), *count))
                    .collect()
            })
    }
}

/// Whether the session this TUI shows already presents `item` itself: its own request, or one
/// routed to it. The summary's relations are relative to `related_to`, the session it was asked
/// about, so a routed relation counts only while that is still the shown session.
fn shown_by_viewer(
    item: &AttentionItemBrief,
    viewer: Option<SessionId>,
    related_to: Option<SessionId>,
) -> bool {
    let Some(viewer) = viewer else {
        return false;
    };
    item.session_id.map(SessionId::from) == Some(viewer)
        || (related_to == Some(viewer)
            && item.relation == Some(AttentionRelation::RoutedToCurrentSession))
}

fn plural(count: u32, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// The pending kinds, such as `1 approval, 2 questions`.
fn kinds_text(counts: &AttentionCounts) -> String {
    [
        (AttentionKind::Permission, "approval", "approvals"),
        (AttentionKind::Question, "question", "questions"),
        (AttentionKind::WorkflowGate, "gate", "gates"),
    ]
    .into_iter()
    .filter_map(|(kind, one, many)| {
        let count = counts.of(kind);
        (count > 0).then(|| plural(count, one, many))
    })
    .collect::<Vec<_>>()
    .join(", ")
}

/// The indicator's forms, longest first, for a status line to choose from by width.
#[must_use]
pub fn indicator_forms(counts: &AttentionCounts, open_hint: Option<&str>) -> Vec<String> {
    let mine = if counts.mine > 0 {
        format!(" ({} for you)", counts.mine)
    } else {
        String::new()
    };
    let kinds = kinds_text(counts);
    let open = open_hint.map_or_else(|| "/inbox".to_owned(), |key| format!("{key} inbox"));
    let short_mine = if counts.mine > 0 {
        format!(" ({})", counts.mine)
    } else {
        String::new()
    };
    vec![
        format!("⚠ {kinds}{mine} · {open}"),
        format!("⚠ {kinds}{mine}"),
        format!("⚠ {} waiting{mine}", counts.total),
        format!("⚠ {}{short_mine}", counts.total),
    ]
}

const fn kind_heading(item: &AttentionItemBrief) -> &'static str {
    match item.kind {
        AttentionKind::Permission => "approval needed",
        AttentionKind::Question => "question waiting",
        AttentionKind::WorkflowGate => "workflow gate waiting",
    }
}

/// Where an item comes from: its session, workflow run and step, as known.
fn origin_text(item: &AttentionItemBrief) -> String {
    let mut parts = Vec::new();
    match (&item.session_name, item.session_id) {
        (Some(name), _) => parts.push(format!("session \"{name}\"")),
        (None, Some(id)) => parts.push(format!("session {}", short(&id.to_string()))),
        (None, None) => {}
    }
    if let Some(workflow) = &item.workflow {
        let mut run = format!("workflow run {}", short(&workflow.run_id));
        if let Some(definition) = &workflow.definition {
            let _ = write!(run, " ({definition})");
        }
        parts.push(run);
        if let Some(step) = &workflow.step_key {
            parts.push(format!("step {step}"));
        }
    }
    if parts.is_empty() {
        "origin unknown".to_owned()
    } else {
        parts.join(" · ")
    }
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

/// The commands that act on an item from a shell.
fn action_commands(item: &AttentionItemBrief) -> Vec<String> {
    let id = &item.id;
    let mut commands = Vec::new();
    if item.actions.contains(&AttentionAction::Approve) {
        commands.push(format!("`bcode inbox approve {id}`"));
    }
    if item.actions.contains(&AttentionAction::Deny) {
        commands.push(format!("`bcode inbox deny {id}`"));
    }
    if item.actions.contains(&AttentionAction::Answer) {
        commands.push(format!("`bcode inbox answer {id} <value>`"));
    }
    if item.actions.contains(&AttentionAction::RespondInSession)
        || item.actions.contains(&AttentionAction::OpenSession) && commands.is_empty()
    {
        commands.push(format!("`bcode inbox open {id}`"));
    }
    commands
}

fn open_text(open_hint: Option<&str>) -> String {
    open_hint.map_or_else(
        || "open /inbox".to_owned(),
        |key| format!("open /inbox ({key})"),
    )
}

/// The notice for items that appeared since the last poll.
fn arrival_notice(items: &[&AttentionItemBrief], open_hint: Option<&str>) -> String {
    if let [item] = items {
        let mut text = format!(
            "Inbox: {} · {}\n  from {}\n  {}",
            kind_heading(item),
            item.summary,
            origin_text(item),
            open_text(open_hint),
        );
        let commands = action_commands(item);
        if !commands.is_empty() {
            let _ = write!(text, ", or run {}", commands.join(" or "));
        }
        return text;
    }
    let mut text = format!("Inbox: {} new items wait on a person", items.len());
    push_item_lines(&mut text, items.iter().copied(), items.len());
    let _ = write!(
        text,
        "\n  {}, or run `bcode inbox` to list them with their commands",
        open_text(open_hint)
    );
    text
}

/// The one notice summarizing what was already waiting when this TUI started.
fn startup_notice(summary: &InboxSummary, has_viewer: bool, open_hint: Option<&str>) -> String {
    let counts = &summary.counts;
    let mut text = format!(
        "Inbox: {} waiting on a person ({})",
        plural(counts.total, "item is", "items are"),
        kinds_text(counts)
    );
    if has_viewer && counts.mine > 0 {
        let _ = write!(text, ", {} related to this session", counts.mine);
    }
    push_item_lines(
        &mut text,
        summary.items.iter(),
        usize::try_from(counts.total).unwrap_or(usize::MAX),
    );
    let _ = write!(
        text,
        "\n  {}, or run `bcode inbox` to list them with their commands",
        open_text(open_hint)
    );
    text
}

fn push_item_lines<'a>(
    text: &mut String,
    items: impl Iterator<Item = &'a AttentionItemBrief>,
    total: usize,
) {
    let mut shown = 0;
    for item in items.take(NOTICE_ITEMS) {
        shown += 1;
        let _ = write!(
            text,
            "\n  • {} · {} · {}",
            item.kind.label(),
            item.summary,
            origin_text(item)
        );
    }
    if total > shown {
        let _ = write!(text, "\n  • and {} more", total - shown);
    }
}

fn desktop_notification(item: &AttentionItemBrief) -> DesktopNotification {
    let heading = match item.kind {
        AttentionKind::Permission => "Approval needed",
        AttentionKind::Question => "Question waiting",
        AttentionKind::WorkflowGate => "Workflow gate waiting",
    };
    DesktopNotification {
        title: format!("Bcode: {heading}"),
        body: format!("{} ({})", item.summary, origin_text(item)),
    }
}

/// Text made safe inside a terminal control sequence: control characters become spaces and the
/// text is bounded.
fn control_safe(text: &str, forbidden: &[char]) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() || forbidden.contains(&character) {
                ' '
            } else {
                character
            }
        })
        .take(DESKTOP_TEXT_CHARS)
        .collect()
}

/// Encode desktop notifications and bells as terminal output, written outside frame
/// presentation. Inside tmux the notification is passed through to the outer terminal.
#[must_use]
pub fn encode_desktop_output(
    notifications: &[DesktopNotification],
    config: &NotificationsConfig,
    in_tmux: bool,
) -> Vec<u8> {
    let mut output = Vec::new();
    for notification in notifications {
        if config.desktop {
            let sequence = match config.desktop_protocol {
                DesktopNotificationProtocol::Osc9 => format!(
                    "\x1b]9;{}: {}\x07",
                    control_safe(&notification.title, &[]),
                    control_safe(&notification.body, &[])
                ),
                DesktopNotificationProtocol::Osc777 => format!(
                    "\x1b]777;notify;{};{}\x07",
                    control_safe(&notification.title, &[';']),
                    control_safe(&notification.body, &[])
                ),
            };
            if in_tmux {
                output.extend_from_slice(b"\x1bPtmux;");
                output.extend_from_slice(sequence.replace('\x1b', "\x1b\x1b").as_bytes());
                output.extend_from_slice(b"\x1b\\");
            } else {
                output.extend_from_slice(sequence.as_bytes());
            }
        }
        if config.bell {
            output.push(0x07);
        }
    }
    output
}

#[cfg(test)]
#[path = "attention_tests.rs"]
mod tests;

/// Summaries for tests elsewhere in the crate.
#[cfg(test)]
pub mod fixtures {
    use bcode_session_models::SessionId;

    /// One approval and two questions pending, one approval from `session` listed.
    #[must_use]
    pub fn summary_for(session: SessionId, mine: bool) -> bcode_inbox_plugin_models::InboxSummary {
        use bcode_inbox_plugin_models::{
            AttentionAction, AttentionCounts, AttentionGroup, AttentionItemBrief, AttentionKind,
            INBOX_CONTRACT_VERSION, InboxSummary,
        };
        InboxSummary {
            version: INBOX_CONTRACT_VERSION,
            viewer_session_id: None,
            counts: AttentionCounts {
                total: 3,
                mine: u32::from(mine),
                by_kind: std::collections::BTreeMap::from([
                    (AttentionKind::Permission.as_str().to_owned(), 1),
                    (AttentionKind::Question.as_str().to_owned(), 2),
                ]),
                by_session: std::collections::BTreeMap::from([(session.into(), 1)]),
            },
            items: vec![AttentionItemBrief {
                id: "perm:p1".to_owned(),
                kind: AttentionKind::Permission,
                group: if mine {
                    AttentionGroup::Mine
                } else {
                    AttentionGroup::Other
                },
                relation: None,
                summary: "shell: cargo test".to_owned(),
                session_id: Some(session.into()),
                session_name: None,
                workflow: None,
                since_ms: None,
                actions: vec![AttentionAction::Approve, AttentionAction::Deny],
            }],
            diagnostics: Vec::new(),
        }
    }
}
