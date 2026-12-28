//! Live pages in the transcript: input forwarding, ticks and the `bcode` bridge, on the shared
//! page engine ([`bcode_page_engine::live`]).
//!
//! * **Keys.** A transcript page is named by its unit and block contribution ([`PageKey`]); the
//!   host's [`LiveScheduler`] runs one bounded job at a time outside drawing for queued input
//!   and ticks of visible scripted pages, and the host accepts the new renderings for the
//!   same visual slots.
//! * **Activations.** Links and script navigation the user's input caused follow the page
//!   link policy; form submissions and `bcode.send` calls propose a message, which the
//!   reader sends or discards in the composer ([`crate::page_proposals`]). Activations scripts
//!   request on their own are reported and dropped.

use std::sync::Arc;
use std::time::Instant;

use bcode_page_models::PageRef;
use bcode_session_models::SessionId;
use bcode_tui_transcript::units::UnitKey;
use bmux_html::models::InputEvent;

pub use bcode_page_engine::live::{
    ActivationEffect, BRIDGE_GLOBAL, LiveScheduler, LiveSlot, MAX_MESSAGES_PER_JOB,
    MIN_TICK_INTERVAL, PageEngineConfig, PageMessage, SlotLookup, activation_effect, dom_key,
    earliest, is_live,
};

use super::PageLayoutWorker;

/// A transcript page: the unit holding it and its block contribution.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PageKey {
    /// Unit owning the page block.
    pub unit: UnitKey,
    /// Page block contribution.
    pub contribution_id: String,
}

/// One live job for transcript pages.
pub type LiveWork = bcode_page_engine::live::LiveWork<PageKey>;
/// A finished live job for transcript pages.
pub type LiveCompletion = bcode_page_engine::live::LiveCompletion<PageKey>;

// ---- host state ----------------------------------------------------------------------------

/// Host state of live pages.
#[derive(Debug, Default)]
pub struct LiveState {
    /// Queued input, the running job and tick scheduling.
    scheduler: LiveScheduler<PageKey>,
    /// Messages pages proposed, not yet taken, with the session that showed the page.
    messages: Vec<(SessionId, PageMessage)>,
}

impl super::super::TranscriptV2Host {
    fn page_worker(&self) -> Option<PageLayoutWorker> {
        self.visuals.page_worker().cloned()
    }

    /// Whether `page` runs scripts here (cached per rendering).
    fn page_scripted(&mut self, page: &PageRef) -> bool {
        let Some(scripts) = self.page_worker().map(|worker| worker.config().scripts) else {
            return false;
        };
        self.pages.live.scheduler.scripted(scripts, page)
    }

    /// Whether the page block reacts to input beyond links.
    pub(super) fn page_is_live(&mut self, unit: &UnitKey, contribution_id: &str) -> bool {
        let Some((page, rendering)) = self.page_parts(unit, contribution_id) else {
            return false;
        };
        self.page_scripted(&page) || is_live(false, &page, rendering.as_ref())
    }

    /// The page, width and slot source key of a page block's current visual slot.
    fn live_slot(&self, unit: &UnitKey, contribution_id: &str) -> Option<LiveSlot> {
        let layout = self.engine.layouts().current(unit)?;
        layout
            .geometry
            .visual_slots
            .iter()
            .find_map(|slot| match &slot.request {
                bcode_tui_transcript::layout::producers::markdown::VisualSlotRequest::Page {
                    page,
                    width,
                } if slot.contribution_id == contribution_id => Some(LiveSlot {
                    page: Arc::clone(page),
                    width: *width,
                    source_key: slot.request.source_key(),
                }),
                _ => None,
            })
    }

    /// Where a page block shows now, for a live job.
    fn lookup_live_slot(&self, key: &PageKey) -> SlotLookup {
        match self.live_slot(&key.unit, &key.contribution_id) {
            Some(slot) => SlotLookup::Ready(slot),
            // The page's layout is being replaced: the input waits for the next schedule.
            None if self.engine.units().contains(&key.unit) => SlotLookup::Waiting,
            None => SlotLookup::Gone,
        }
    }

    /// The viewport cell of the top-left corner of a page block's content (its visual slot,
    /// inside the frame rules) in the last prepared frame (it may lie above the viewport when
    /// the block is scrolled partly out of view).
    pub(super) fn page_origin(&self, unit: &UnitKey, contribution_id: &str) -> Option<(i64, i64)> {
        let frame = self.last_frame.as_ref()?;
        let visible = frame
            .viewport
            .as_ref()?
            .units
            .iter()
            .find(|visible| &visible.key == unit)?;
        let layout = self.engine.layouts().current(unit)?;
        // The page content is the block's visual slot (inside its frame rules).
        layout
            .geometry
            .visual_slots
            .iter()
            .find(|slot| slot.contribution_id == contribution_id)
            .map(|slot| {
                (
                    i64::try_from(slot.rect.x).unwrap_or(i64::MAX),
                    visible
                        .top
                        .saturating_add(i64::try_from(slot.rect.y).unwrap_or(i64::MAX)),
                )
            })
    }

    /// The frame rows of a page block in the last prepared frame: the rows of its block
    /// region outside its visual slot ([`PageFrame`]).
    pub(super) fn page_frame(&self, unit: &UnitKey, contribution_id: &str) -> Option<PageFrame> {
        let frame = self.last_frame.as_ref()?;
        let visible = frame
            .viewport
            .as_ref()?
            .units
            .iter()
            .find(|visible| &visible.key == unit)?;
        let layout = self.engine.layouts().current(unit)?;
        let slot = layout
            .geometry
            .visual_slots
            .iter()
            .find(|slot| slot.contribution_id == contribution_id)?;
        let block = bcode_tui_transcript::layout::producers::page::block_action(contribution_id);
        let region = layout.geometry.hit_regions.iter().find(|region| {
            matches!(&region.action, bcode_tui_transcript::layout::geometry::ItemAction::Activate(key) if *key == block)
        })?;
        let row = |y: u64| {
            visible
                .top
                .saturating_add(i64::try_from(y).unwrap_or(i64::MAX))
        };
        Some(PageFrame {
            x: i32::try_from(region.rect.x).unwrap_or(i32::MAX),
            width: u16::try_from(region.rect.width).unwrap_or(u16::MAX),
            top: row(region.rect.y)..row(slot.rect.y),
            bottom: row(slot.rect.y.saturating_add(slot.rect.height))
                ..row(region.rect.y.saturating_add(region.rect.height)),
        })
    }

    /// Queue user input for a page block and start a job when none runs.
    pub(super) fn queue_page_input(
        &mut self,
        unit: &UnitKey,
        contribution_id: &str,
        event: InputEvent,
    ) {
        self.pages.live.scheduler.queue(
            PageKey {
                unit: unit.clone(),
                contribution_id: contribution_id.to_owned(),
            },
            event,
        );
        self.start_page_live();
    }

    /// Scripted page blocks visible in the last prepared frame.
    fn visible_scripted_pages(&mut self) -> std::collections::BTreeSet<PageKey> {
        let Some(frame) = self.last_frame.as_ref() else {
            return std::collections::BTreeSet::new();
        };
        let Some(viewport) = frame.viewport.as_ref() else {
            return std::collections::BTreeSet::new();
        };
        let height = i64::try_from(frame.geometry.height).unwrap_or(i64::MAX);
        let layouts = self.engine.layouts();
        let mut found = Vec::new();
        for unit in &viewport.units {
            let Some(layout) = layouts
                .current(&unit.key)
                .filter(|layout| Some(&layout.key) == unit.layout.as_ref())
            else {
                continue;
            };
            for slot in &layout.geometry.visual_slots {
                let bcode_tui_transcript::layout::producers::markdown::VisualSlotRequest::Page {
                    page,
                    ..
                } = &slot.request
                else {
                    continue;
                };
                let start = unit
                    .top
                    .saturating_add(i64::try_from(slot.rect.y).unwrap_or(i64::MAX));
                let end = start.saturating_add(i64::try_from(slot.rect.height).unwrap_or(i64::MAX));
                if end <= 0 || start >= height {
                    continue;
                }
                found.push((
                    PageKey {
                        unit: unit.key.clone(),
                        contribution_id: slot.contribution_id.clone(),
                    },
                    Arc::clone(page),
                ));
            }
        }
        found
            .into_iter()
            .filter(|(_, page)| self.page_scripted(page))
            .map(|(key, _)| key)
            .collect()
    }

    /// Reconcile live pages with the last prepared frame: pages that became visible get a
    /// tick, and nothing ticks while no scripted page is visible.
    pub(in crate::transcript_v2_host) fn reconcile_live_pages(&mut self) {
        // Without a session a page's storage ends with its document.
        if let Some(worker) = self.page_worker()
            && !self.is_foreign()
        {
            worker.set_session(self.session);
        }
        let visible = self.visible_scripted_pages();
        self.pages.live.scheduler.set_visible(visible);
        self.start_page_live();
    }

    /// Start a job for queued input and due ticks when none runs.
    fn start_page_live(&mut self) {
        let worker = self.page_worker();
        let policy = self.visuals.policy();
        let mut scheduler = std::mem::take(&mut self.pages.live.scheduler);
        scheduler.start(
            worker.as_ref(),
            |key| self.lookup_live_slot(key),
            policy.dark,
            policy.terminal_images,
        );
        self.pages.live.scheduler = scheduler;
    }

    /// Started live jobs not yet handed to the runtime (at most one runs at a time).
    pub fn drain_page_live_work(&mut self) -> Vec<LiveWork> {
        self.pages.live.scheduler.drain_work()
    }

    /// When visible scripted pages next need a tick, unless a job is running (its completion
    /// schedules the next one).
    #[must_use]
    pub const fn page_tick_deadline(&self) -> Option<Instant> {
        self.pages.live.scheduler.tick_deadline()
    }

    /// The tick deadline passed: tick the visible scripted pages.
    pub fn page_tick(&mut self) {
        self.pages.live.scheduler.tick_now();
        self.start_page_live();
    }

    /// Messages pages proposed since the last call, in order, each with its page's session.
    pub fn take_page_messages(&mut self) -> Vec<(SessionId, PageMessage)> {
        std::mem::take(&mut self.pages.live.messages)
    }

    /// Install a finished live job: accept new renderings of current slots, act on the
    /// user's activations, report activations scripts requested on their own, and schedule
    /// the next tick. Returns whether the transcript changed.
    pub fn complete_page_live(&mut self, completion: LiveCompletion, at: Instant) -> bool {
        if !self.pages.live.scheduler.finish(completion.id) {
            return false;
        }
        let ticked = completion
            .outcomes
            .iter()
            .any(|outcome| outcome.target.tick);
        let mut wake: Option<Instant> = None;
        let mut changed = false;
        for outcome in completion.outcomes {
            let bcode_page_engine::live::LiveOutcome {
                target,
                rendering,
                activations,
                background,
                focus,
                focus_changed,
                next_wake,
                error,
            } = outcome;
            let PageKey {
                unit,
                contribution_id,
            } = &target.key;
            if let Some(error) = error {
                tracing::debug!(target: "bcode_tui::page", page = %target.page.page_id, %error, "live page work failed");
            }
            let current = self
                .live_slot(unit, contribution_id)
                .is_some_and(|slot| slot.source_key == target.source_key);
            if !current {
                continue;
            }
            if self.pages.live.scheduler.visible().contains(&target.key) {
                wake = earliest(wake, next_wake);
            }
            if let Some(rendering) = rendering {
                changed |= self.visuals.accept_live_page(
                    unit,
                    contribution_id,
                    &target.source_key,
                    rendering,
                );
            }
            if focus_changed {
                self.mirror_page_focus(unit, contribution_id, focus);
            }
            let mut proposed = 0;
            for activation in &activations {
                let effect = activation_effect(&target.page, activation);
                // Scripts of another computer's page follow no links in the reader's name.
                let link = matches!(activation, bmux_html::models::Activation::Link { .. });
                if self.is_foreign() && !link {
                    if effect != ActivationEffect::None {
                        self.page_notice("Pages of another computer cannot send or navigate here");
                    }
                    continue;
                }
                match effect {
                    ActivationEffect::Follow(href) => self.follow_link(&href),
                    ActivationEffect::Propose(message) if proposed < MAX_MESSAGES_PER_JOB => {
                        proposed += 1;
                        if let Some(session) = self.session {
                            self.pages.live.messages.push((session, message));
                        } else {
                            self.page_notice(format!(
                                "Page {} wrote a message, but no session is attached",
                                message.title
                            ));
                        }
                    }
                    ActivationEffect::Propose(_) | ActivationEffect::None => {}
                }
            }
            if background.iter().any(|activation| {
                activation_effect(&target.page, activation) != ActivationEffect::None
            }) {
                self.page_notice(format!(
                    "Page {} asked to send or navigate without your input; ignored",
                    target.page.display_title()
                ));
            }
        }
        self.pages.live.scheduler.schedule(ticked, wake, at);
        self.start_page_live();
        changed |= self.flush_render_config(at);
        changed
    }
}

/// The frame rows of a page block in viewport coordinates (rows may lie outside the viewport).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PageFrame {
    /// Left column of the block.
    pub x: i32,
    /// Width of the block.
    pub width: u16,
    /// Rows above the page content (the top rule).
    pub top: std::ops::Range<i64>,
    /// Rows below the page content (the bottom rule).
    pub bottom: std::ops::Range<i64>,
}
