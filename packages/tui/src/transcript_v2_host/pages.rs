//! Agent-authored HTML pages in the transcript: layout workers, page focus, links, the page
//! panel and open requests.
//!
//! * **Layout.** Page blocks ([`bcode_tui_transcript::layout::producers::page`]) expose one
//!   visual slot each. The `page` lane of [`super::visuals`] runs [`PageLayoutWorker::layout`]
//!   on a blocking task: it loads the page into a `bmux_html` document (cached per page
//!   rendering, bounded), lays it out at the slot's width with the theme's light/dark color
//!   scheme, and rasterizes its image islands when the terminal shows images. Engine panics
//!   are caught by the engine and reported as error snapshots; the host panic hook keeps
//!   their messages out of the terminal.
//! * **Focus.** A click on a page's link or on a control of a live page, or
//!   `tui.control.focus_next` on a transcript-focused unit that holds a page, focuses the page.
//!   While focused, `tui.control.focus_next` / `focus_previous` move through its links,
//!   `tui.control.submit` follows the focused link, `o` opens the page in a browser, `p` opens
//!   the panel and `tui.control.cancel` returns. Transcript scroll keys keep scrolling; any
//!   other key releases the page. A live page receives the other keys instead, including
//!   scroll keys that it uses itself.
//! * **Links.** HTTP(S) links open through the host's safe activation boundary;
//!   `bcode://open?file=<path>` and citations that name a file open a file under the working
//!   directory the same way; everything else is inert.
//! * **Panel.** `p` paints the page over the transcript viewport from its accepted snapshot,
//!   scrollable with the `visual` scope's up/down/page/home/end keys.
//! * **Open.** `o` queues a [`PageOpenRequest`] the host shell executes outside input
//!   handling: the page plugin serves it on its own localhost origin (`[page] browser =
//!   "server"`), or a self-contained export is written to a temporary file and opened.

use std::sync::Arc;

use bcode_session_view_models::pages::PageRef;
use bcode_tui_transcript::layout::geometry::ItemAction;
use bcode_tui_transcript::layout::producers::markdown::{MarkdownVisual, VisualSlotRequest};
use bcode_tui_transcript::layout::producers::page::{PageAction, PageRendering, parse_action};
use bcode_tui_transcript::units::UnitKey;
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::event::{MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Line, Span};
use bmux_tui::style::{Modifier, Style};

use super::TranscriptV2Host;
use super::input::TranscriptInputOutcome;
use crate::keymap::BmuxKeyMap;

pub use bcode_page_engine::{PageCancellation, PageLayoutWorker};

/// The page engine of this build: the built-in engine with the `html-pages` feature (tests
/// use the simulator backend), none otherwise.
#[must_use]
#[cfg_attr(
    all(test, not(any(feature = "html-pages", feature = "html-pages-quickjs"))),
    expect(
        clippy::unnecessary_wraps,
        reason = "builds without a test engine have no worker"
    )
)]
pub fn builtin_worker() -> Option<PageLayoutWorker> {
    #[cfg(all(test, not(any(feature = "html-pages", feature = "html-pages-quickjs"))))]
    {
        Some(PageLayoutWorker::with_engine(
            bmux_html::HtmlEngine::simulator(),
        ))
    }
    #[cfg(not(all(test, not(any(feature = "html-pages", feature = "html-pages-quickjs")))))]
    {
        PageLayoutWorker::builtin()
    }
}

pub use bcode_page_engine::libraries::ClientLibraryReader;

/// The base stylesheet's palette ([`bcode_page::style`]) of the transcript theme: the
/// markdown roles agent pages should match (links, inline code, table borders, code blocks,
/// callouts). Text keeps the terminal's foreground and the page background stays unset; roles
/// the theme leaves to the terminal fall back to a neutral palette of the same lightness.
#[must_use]
pub fn page_palette(
    theme: Option<&bcode_tui_theme::definition::ResolvedThemeDefinition>,
    dark: bool,
) -> bcode_page::style::PagePalette {
    use bmux_tui::style::Color;
    let mut palette = if dark {
        bcode_page::style::PagePalette::dark()
    } else {
        bcode_page::style::PagePalette::light()
    };
    let Some(theme) = theme else {
        return palette;
    };
    let rgb = |color: Option<Color>| match color {
        Some(Color::Rgb(r, g, b)) => Some([r, g, b]),
        _ => None,
    };
    let fg = |role: &str| rgb(theme.style(role).and_then(|style| style.fg));
    let bg = |role: &str| rgb(theme.style(role).and_then(|style| style.bg));
    let set = |slot: &mut bcode_page::style::Rgb, color: Option<bcode_page::style::Rgb>| {
        if let Some(color) = color {
            *slot = color;
        }
    };
    set(&mut palette.muted, fg("text.muted"));
    set(
        &mut palette.accent,
        fg("markdown.link").or_else(|| fg("accent")),
    );
    set(&mut palette.accent_alt, fg("markdown.inline_code"));
    set(&mut palette.surface, bg("markdown.code_block_text"));
    set(&mut palette.border, fg("markdown.table_border"));
    set(&mut palette.added, fg("markdown.alert_tip"));
    set(&mut palette.removed, fg("markdown.alert_caution"));
    set(&mut palette.warning, fg("markdown.alert_warning"));
    palette
}

/// Whether this build lays pages out.
#[must_use]
pub const fn pages_available() -> bool {
    cfg!(test) || PageLayoutWorker::builtin_available()
}

/// A page focused in the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FocusedPage {
    unit: UnitKey,
    contribution_id: String,
    /// Focused link (index into the accepted snapshot's links).
    link: Option<u32>,
    /// Focused node of a live page (links, buttons and form controls).
    node: Option<bmux_html::models::NodeId>,
    /// The page takes its input ([`live::is_live`]); kept while its layout is being
    /// replaced.
    live: bool,
}

/// The open page panel.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PagePanel {
    unit: UnitKey,
    contribution_id: String,
    scroll_row: u32,
    link: Option<u32>,
    /// Focused node of a live page.
    node: Option<bmux_html::models::NodeId>,
    /// Terminal area of the last painted panel.
    area: Option<Rect>,
}

/// Where a pointer gesture on a live page goes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PagePointerTarget {
    /// A page block in the transcript.
    Block {
        unit: UnitKey,
        contribution_id: String,
    },
    /// The page panel.
    Panel,
}

/// A pointer gesture a live page received the press of: its drags and release go to the
/// same page wherever the pointer moves.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PagePointer {
    target: PagePointerTarget,
    /// The page owns the whole gesture (the press landed on one of its controls or links, or
    /// was not the primary button), so the transcript does not select text with it.
    owned: bool,
}

/// Open a page outside the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageOpenRequest {
    /// The page rendering.
    pub page: Arc<PageRef>,
}

/// Host page state.
#[derive(Debug, Default)]
pub struct PageHost {
    focused: Option<FocusedPage>,
    panel: Option<PagePanel>,
    open_requests: Vec<PageOpenRequest>,
    /// Fences (page id, sanitized-HTML digest) whose waiting resources the user asked to
    /// approve.
    resource_requests: Vec<(String, String)>,
    notice: Option<String>,
    /// Live pages: input forwarding, ticks and bridge messages ([`live`]).
    live: live::LiveState,
    /// The pointer gesture a live page received the press of.
    pointer: Option<PagePointer>,
    /// Whether a page was focused when the host shell last took damage.
    reported_focus: bool,
    /// Destinations handed to the opener (tests record instead of opening).
    #[cfg(test)]
    pub opened: Vec<String>,
}

/// What a link `href` of a page does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageLinkTarget {
    /// An HTTP(S) URL.
    Web(String),
    /// A file under the working directory (`bcode://open?file=<path>[&line=<n>]`).
    File(String),
    /// A review citation (`bcode://cite?…`): the cited file when it names one, and the
    /// citation id of a review guide.
    Cite {
        /// The cited file.
        file: Option<String>,
        /// The citation id.
        id: Option<String>,
    },
    /// Nothing (fragments, page-relative and unsupported links).
    Inert,
}

/// Classify a page link.
#[must_use]
pub fn page_link_target(href: &str) -> PageLinkTarget {
    let lower = href.trim().to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return PageLinkTarget::Web(href.trim().to_owned());
    }
    if lower.starts_with("bcode://cite?") {
        let query = &href.trim()["bcode://cite?".len()..];
        let mut file = None;
        let mut id = None;
        for pair in query.split('&') {
            if let Some(value) = pair.strip_prefix("file=") {
                file = Some(decode_component(value)).filter(|file| !file.is_empty());
            } else if let Some(value) = pair.strip_prefix("id=") {
                id = Some(decode_component(value)).filter(|id| !id.is_empty());
            }
        }
        return if file.is_none() && id.is_none() {
            PageLinkTarget::Inert
        } else {
            PageLinkTarget::Cite { file, id }
        };
    }
    if let Some(query) = lower
        .starts_with("bcode://open?")
        .then(|| &href.trim()["bcode://open?".len()..])
    {
        for pair in query.split('&') {
            if let Some(file) = pair.strip_prefix("file=") {
                let file = decode_component(file);
                if !file.is_empty() {
                    return PageLinkTarget::File(file);
                }
            }
        }
    }
    PageLinkTarget::Inert
}

/// A percent-encoded URL query component, decoded.
fn decode_component(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = text.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn plain(stroke: KeyStroke, c: char) -> bool {
    stroke.key == KeyCode::Char(c) && stroke.modifiers.is_empty()
}

impl TranscriptV2Host {
    /// The page and accepted rendering of a contribution of `unit`.
    fn page_parts(
        &self,
        unit: &UnitKey,
        contribution_id: &str,
    ) -> Option<(Arc<PageRef>, Option<PageRendering>)> {
        let layout = self.engine.layouts().current(unit)?;
        let page = layout.geometry.visual_slots.iter().find_map(|slot| {
            match (&slot.request, slot.contribution_id == contribution_id) {
                (VisualSlotRequest::Page { page, .. }, true) => Some(Arc::clone(page)),
                _ => None,
            }
        })?;
        let rendering = match self
            .visuals
            .accepted()
            .accepted(contribution_id)
            .map(|accepted| &accepted.visual)
        {
            Some(MarkdownVisual::Page(rendering)) => Some(rendering.clone()),
            _ => None,
        };
        Some((page, rendering))
    }

    /// The waiting-resources action of `unit`, when one of its fences waits for approval.
    fn unit_resources_action(&self, unit: &UnitKey) -> Option<String> {
        self.engine
            .layouts()
            .current(unit)?
            .geometry
            .hit_regions
            .iter()
            .find_map(|region| match &region.action {
                ItemAction::Activate(key)
                    if bcode_tui_transcript::layout::producers::page::parse_resources_action(
                        key,
                    )
                    .is_some() =>
                {
                    Some(key.clone())
                }
                _ => None,
            })
    }

    /// Ask to approve the waiting resources a fence's action key names (its line was
    /// activated, or `a` pressed on its unit). Returns whether a request was queued.
    pub(super) fn request_page_resources(&mut self, key: &str) -> bool {
        let Some((page_id, digest)) =
            bcode_tui_transcript::layout::producers::page::parse_resources_action(key)
        else {
            return false;
        };
        if self.is_foreign() {
            self.page_notice(super::markdown::ELSEWHERE);
            return true;
        }
        self.pages
            .resource_requests
            .push((page_id.to_owned(), digest.to_owned()));
        self.page_notice("Asking to fetch the page's external resources…");
        true
    }

    /// Fences whose waiting resources the user asked to approve since the last call.
    pub fn take_page_resource_requests(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.pages.resource_requests)
    }

    /// The first page contribution of `unit`, if it holds one.
    fn unit_page(&self, unit: &UnitKey) -> Option<String> {
        self.engine
            .layouts()
            .current(unit)?
            .geometry
            .visual_slots
            .iter()
            .find(|slot| matches!(slot.request, VisualSlotRequest::Page { .. }))
            .map(|slot| slot.contribution_id.clone())
    }

    /// Drop page focus (a click outside any page). Returns whether a page was focused.
    pub(super) fn pages_focus_clear(&mut self) -> bool {
        self.pages.focused.take().is_some()
    }

    /// Whether a page is focused (keys go to it).
    #[must_use]
    pub const fn page_focused(&self) -> bool {
        self.pages.focused.is_some() || self.pages.panel.is_some()
    }

    /// Whether page focus (focused or not) changed since the last call.
    pub(super) const fn take_page_focus_change(&mut self) -> bool {
        let focused = self.page_focused();
        let changed = focused != self.pages.reported_focus;
        self.pages.reported_focus = focused;
        changed
    }

    /// The status notice of the last page action, once.
    pub const fn take_page_notice(&mut self) -> Option<String> {
        self.pages.notice.take()
    }

    /// Page open requests queued since the last call.
    pub fn take_page_open_requests(&mut self) -> Vec<PageOpenRequest> {
        std::mem::take(&mut self.pages.open_requests)
    }

    pub(super) fn page_notice(&mut self, notice: impl Into<String>) {
        self.pages.notice = Some(notice.into());
        self.full_damage = true;
    }

    /// Handle a click on a page region (block or link). A click on a link focuses the page
    /// and follows the link (a live page received the press and release itself
    /// ([`Self::page_pointer`])). A click on a page's text or background never takes keyboard
    /// focus: like a click elsewhere in the transcript it leaves a focused page. Returns
    /// whether anything changed.
    pub(super) fn page_hit(&mut self, unit: &UnitKey, key: &str) -> bool {
        let Some(action) = parse_action(key) else {
            return false;
        };
        let PageAction::Link {
            contribution_id,
            link,
        } = action
        else {
            return self.pages_focus_clear();
        };
        let contribution_id = contribution_id.to_owned();
        if self.page_is_live(unit, &contribution_id) {
            self.focus_live_page(unit, &contribution_id);
            self.invalidated = true;
            return true;
        }
        self.pages.focused = Some(FocusedPage {
            unit: unit.clone(),
            contribution_id,
            link: Some(link),
            node: None,
            live: false,
        });
        self.invalidated = true;
        self.follow_focused_link();
        true
    }

    /// Whether `stroke` is a page key in the current state (it must not release transcript
    /// focus before reaching [`Self::page_key`]).
    #[must_use]
    pub fn page_claims_key(&self, keymap: &BmuxKeyMap, stroke: KeyStroke) -> bool {
        if self.page_focused() {
            return true;
        }
        self.engine
            .focus()
            .transcript_target()
            .and_then(|target| self.unit_page(&target.unit))
            .is_some()
            && (plain(stroke, 'o')
                || plain(stroke, 'p')
                || keymap.action("visual", stroke) == Some("tui.control.focus_next"))
    }

    /// Route a key to the focused page or panel. `None` leaves it to the transcript.
    pub(super) fn page_key(
        &mut self,
        keymap: &BmuxKeyMap,
        stroke: KeyStroke,
    ) -> Option<TranscriptInputOutcome> {
        let action = keymap.action("visual", stroke);
        if self.pages.panel.is_some() {
            return Some(self.panel_key(action, stroke));
        }
        if let Some(focused) = self.pages.focused.clone() {
            if focused.live || self.page_is_live(&focused.unit, &focused.contribution_id) {
                return Some(self.live_page_key(keymap, &focused, action, stroke));
            }
            let changed = match action {
                Some("tui.control.cancel") => {
                    self.pages.focused = None;
                    true
                }
                Some("tui.control.focus_next") => self.step_link(false),
                Some("tui.control.focus_previous") => self.step_link(true),
                Some("tui.control.submit") => {
                    self.follow_focused_link();
                    true
                }
                _ if plain(stroke, 'o') => {
                    self.request_open(&focused.unit, &focused.contribution_id);
                    false
                }
                _ if plain(stroke, 'p') => {
                    self.open_panel(focused.unit, focused.contribution_id);
                    true
                }
                _ if plain(stroke, 'a') && self.unit_resources_action(&focused.unit).is_some() => {
                    let key = self
                        .unit_resources_action(&focused.unit)
                        .unwrap_or_default();
                    self.request_page_resources(&key)
                }
                _ if super::focus::resolve_key(keymap, stroke, false)
                    .is_some_and(|key| matches!(key, super::focus::TranscriptKey::Scroll(_))) =>
                {
                    return None;
                }
                _ => {
                    self.pages.focused = None;
                    self.invalidated = true;
                    return None;
                }
            };
            self.invalidated |= changed;
            return Some(if changed {
                TranscriptInputOutcome::Redraw
            } else {
                TranscriptInputOutcome::Consumed
            });
        }
        let unit = self.engine.focus().transcript_target()?.unit.clone();
        if plain(stroke, 'a')
            && let Some(key) = self.unit_resources_action(&unit)
        {
            self.request_page_resources(&key);
            return Some(TranscriptInputOutcome::Redraw);
        }
        let contribution_id = self.unit_page(&unit)?;
        if plain(stroke, 'o') {
            self.request_open(&unit, &contribution_id);
            return Some(TranscriptInputOutcome::Consumed);
        }
        if plain(stroke, 'p') {
            self.open_panel(unit, contribution_id);
            return Some(TranscriptInputOutcome::Redraw);
        }
        if action == Some("tui.control.focus_next") {
            let live = self.page_is_live(&unit, &contribution_id);
            self.pages.focused = Some(FocusedPage {
                unit: unit.clone(),
                contribution_id: contribution_id.clone(),
                link: None,
                node: None,
                live,
            });
            if live {
                let _ = self.step_page_focus(false);
            } else {
                let _ = self.step_link(false);
            }
            self.invalidated = true;
            return Some(TranscriptInputOutcome::Redraw);
        }
        None
    }

    /// Route a key to a focused live page: `esc` returns to the transcript, `tab` /
    /// `shift+tab` move the page's focus, page scroll keys keep scrolling the transcript, `o`
    /// and `p` open the page unless a text field has focus (then `esc` first, and `o` / `p`
    /// act on the transcript-focused unit), and every other key goes to the page.
    fn live_page_key(
        &mut self,
        keymap: &BmuxKeyMap,
        focused: &FocusedPage,
        action: Option<&str>,
        stroke: KeyStroke,
    ) -> TranscriptInputOutcome {
        let typing = self.page_focus_is_text_field(focused);
        match action {
            Some("tui.control.cancel") => {
                self.pages.focused = None;
                self.invalidated = true;
                return TranscriptInputOutcome::Redraw;
            }
            Some("tui.control.focus_next") => {
                let _ = self.step_page_focus(false);
                return TranscriptInputOutcome::Redraw;
            }
            Some("tui.control.focus_previous") => {
                let _ = self.step_page_focus(true);
                return TranscriptInputOutcome::Redraw;
            }
            _ => {}
        }
        if !typing && plain(stroke, 'o') {
            self.request_open(&focused.unit, &focused.contribution_id);
            return TranscriptInputOutcome::Consumed;
        }
        if !typing && plain(stroke, 'p') {
            self.open_panel(focused.unit.clone(), focused.contribution_id.clone());
            return TranscriptInputOutcome::Redraw;
        }
        if let Some(event) = live::dom_key(stroke) {
            self.queue_page_input(&focused.unit, &focused.contribution_id, event);
            return TranscriptInputOutcome::Consumed;
        }
        if super::focus::resolve_key(keymap, stroke, false)
            .is_some_and(|key| matches!(key, super::focus::TranscriptKey::Scroll(_)))
        {
            // Page keys the page has no use for keep scrolling the transcript.
            return TranscriptInputOutcome::Ignored;
        }
        TranscriptInputOutcome::Consumed
    }

    /// Whether the focused node of a live page is a text field (keys type into it).
    fn page_focus_is_text_field(&self, focused: &FocusedPage) -> bool {
        let Some(node) = focused.node else {
            return false;
        };
        self.page_parts(&focused.unit, &focused.contribution_id)
            .and_then(|(_, rendering)| rendering)
            .is_some_and(|rendering| {
                rendering.snapshot.focusables.iter().any(|focusable| {
                    focusable.node == node && focusable.role == bmux_html::models::FocusRole::Input
                })
            })
    }

    /// Move a focused live page's focus to its next (or previous) focus target: the document
    /// steps through every one, those its own scroll panes hide included (it scrolls them
    /// there), and the new focus is mirrored when the job completes.
    fn step_page_focus(&mut self, backwards: bool) -> bool {
        let Some(focused) = self.pages.focused.clone() else {
            return false;
        };
        let Some((_, Some(_))) = self.page_parts(&focused.unit, &focused.contribution_id) else {
            return false;
        };
        self.queue_page_input(
            &focused.unit,
            &focused.contribution_id,
            bmux_html::models::InputEvent::FocusStep { backwards },
        );
        self.invalidated = true;
        true
    }

    /// Mirror the document focus of a live page into the host's focus highlight.
    fn mirror_page_focus(
        &mut self,
        unit: &UnitKey,
        contribution_id: &str,
        node: Option<bmux_html::models::NodeId>,
    ) {
        let link = node.and_then(|node| {
            self.page_parts(unit, contribution_id)
                .and_then(|(_, rendering)| rendering)
                .and_then(|rendering| {
                    rendering
                        .snapshot
                        .links
                        .iter()
                        .position(|link| link.node == node)
                        .and_then(|index| u32::try_from(index).ok())
                })
        });
        if let Some(focused) = self.pages.focused.as_mut()
            && &focused.unit == unit
            && focused.contribution_id == contribution_id
        {
            focused.node = node;
            focused.link = link;
            self.invalidated = true;
        }
        if let Some(panel) = self.pages.panel.as_mut()
            && &panel.unit == unit
            && panel.contribution_id == contribution_id
        {
            panel.link = link;
            panel.node = node;
            self.full_damage = true;
            self.invalidated = true;
        }
    }

    /// A paste while a live page (or its panel) is focused goes to the page as text.
    /// Returns whether the page took it.
    pub fn page_paste(&mut self, text: &str) -> bool {
        let target = self
            .pages
            .panel
            .as_ref()
            .map(|panel| (panel.unit.clone(), panel.contribution_id.clone()))
            .or_else(|| {
                self.pages
                    .focused
                    .as_ref()
                    .map(|focused| (focused.unit.clone(), focused.contribution_id.clone()))
            });
        let Some((unit, contribution_id)) = target else {
            return false;
        };
        if !self.page_is_live(&unit, &contribution_id) {
            return false;
        }
        self.queue_page_input(
            &unit,
            &contribution_id,
            bmux_html::models::InputEvent::Text {
                text: text.to_owned(),
            },
        );
        true
    }

    /// A click at `position` (terminal cells) on the page panel: a live page receives it, a
    /// link of another page is followed. Returns whether anything changed.
    pub(super) fn page_panel_click(&mut self, position: Point) -> bool {
        let Some(panel) = self.pages.panel.clone() else {
            return false;
        };
        let Some(area) = panel.area else {
            return false;
        };
        if position.y <= area.y || !area.contains(position) {
            return false;
        }
        let point = bmux_html::models::CellPoint::new(
            u32::from(position.x - area.x),
            u32::from(position.y - area.y - 1) + panel.scroll_row,
        );
        if self.page_is_live(&panel.unit, &panel.contribution_id) {
            // The page received the gesture's press and release ([`Self::page_pointer`]).
            return true;
        }
        let href = self
            .page_parts(&panel.unit, &panel.contribution_id)
            .and_then(|(_, rendering)| rendering)
            .and_then(|rendering| {
                rendering
                    .snapshot
                    .links
                    .iter()
                    .find(|link| link.rects.iter().any(|rect| rect.contains(point)))
                    .map(|link| link.href.clone())
            });
        if let Some(href) = href {
            self.follow_link(&href);
            return true;
        }
        false
    }

    /// The live page under `position` (terminal cells), as a pointer target with the
    /// document cell there and whether that cell is one of the page's controls or links.
    /// Geometry comes from the accepted snapshot the page was painted from and the
    /// transcript's visible hit regions, so a page scrolled partly out of view or clipped
    /// takes only its painted cells.
    fn live_page_at(
        &mut self,
        position: Point,
    ) -> Option<(PagePointerTarget, bmux_html::models::CellPoint, bool)> {
        if self.page_panel_contains(position) {
            let panel = self.pages.panel.clone()?;
            let area = panel.area?;
            if position.y <= area.y || !self.page_is_live(&panel.unit, &panel.contribution_id) {
                return None;
            }
            let point = bmux_html::models::CellPoint::new(
                u32::from(position.x - area.x),
                u32::from(position.y - area.y - 1) + panel.scroll_row,
            );
            let control = self.page_control_at(&panel.unit, &panel.contribution_id, point);
            return Some((PagePointerTarget::Panel, point, control));
        }
        let viewport = self.regions.viewport?;
        if !viewport.contains(position)
            || self
                .regions
                .scrollbar
                .is_some_and(|track| track.contains(position))
            || self.markdown_overlay_contains(position)
        {
            return None;
        }
        let column = u64::from(position.x - viewport.x);
        let row = u64::from(position.y - viewport.y);
        let hit = self
            .engine
            .hit_test(self.last_frame.as_ref()?, column, row)?;
        let ItemAction::Activate(key) = &hit.action else {
            return None;
        };
        let contribution_id = match parse_action(key)? {
            PageAction::Block { contribution_id }
            | PageAction::Link {
                contribution_id, ..
            } => contribution_id.to_owned(),
        };
        if !self.page_is_live(&hit.unit, &contribution_id) {
            return None;
        }
        let (left, top) = self.page_origin(&hit.unit, &contribution_id)?;
        let col = u32::try_from(i64::try_from(column).ok()? - left).ok()?;
        let row = u32::try_from(i64::try_from(row).ok()? - top).ok()?;
        let point = bmux_html::models::CellPoint::new(col, row);
        let control = self.page_control_at(&hit.unit, &contribution_id, point);
        Some((
            PagePointerTarget::Block {
                unit: hit.unit,
                contribution_id,
            },
            point,
            control,
        ))
    }

    /// Whether document cell `point` of a page lies on one of its controls or links.
    fn page_control_at(
        &self,
        unit: &UnitKey,
        contribution_id: &str,
        point: bmux_html::models::CellPoint,
    ) -> bool {
        self.page_parts(unit, contribution_id)
            .and_then(|(_, rendering)| rendering)
            .is_some_and(|rendering| {
                let snapshot = &rendering.snapshot;
                snapshot
                    .focusables
                    .iter()
                    .any(|focusable| focusable.rect.contains(point))
                    || snapshot
                        .links
                        .iter()
                        .any(|link| link.rects.iter().any(|rect| rect.contains(point)))
            })
    }

    /// The document cell of terminal cell `position` on a pointer target (clamped to the
    /// document's top-left edge when the pointer left the page).
    fn page_pointer_point(
        &self,
        target: &PagePointerTarget,
        position: Point,
    ) -> Option<bmux_html::models::CellPoint> {
        let clamp = |value: i64| u32::try_from(value.max(0)).unwrap_or(u32::MAX);
        match target {
            PagePointerTarget::Panel => {
                let panel = self.pages.panel.as_ref()?;
                let area = panel.area?;
                Some(bmux_html::models::CellPoint::new(
                    clamp(i64::from(position.x) - i64::from(area.x)),
                    clamp(
                        i64::from(position.y) - i64::from(area.y) - 1 + i64::from(panel.scroll_row),
                    ),
                ))
            }
            PagePointerTarget::Block {
                unit,
                contribution_id,
            } => {
                let viewport = self.regions.viewport?;
                let (left, top) = self.page_origin(unit, contribution_id)?;
                Some(bmux_html::models::CellPoint::new(
                    clamp(i64::from(position.x) - i64::from(viewport.x) - left),
                    clamp(i64::from(position.y) - i64::from(viewport.y) - top),
                ))
            }
        }
    }

    /// Queue document input for a pointer target.
    fn queue_pointer_input(
        &mut self,
        target: &PagePointerTarget,
        event: bmux_html::models::InputEvent,
    ) {
        let (unit, contribution_id) = match target {
            PagePointerTarget::Panel => {
                let Some(panel) = self.pages.panel.as_ref() else {
                    return;
                };
                (panel.unit.clone(), panel.contribution_id.clone())
            }
            PagePointerTarget::Block {
                unit,
                contribution_id,
            } => (unit.clone(), contribution_id.clone()),
        };
        self.queue_page_input(&unit, &contribution_id, event);
    }

    /// Forward pointer input to live pages: a press on a live page goes to it (a press on one
    /// of its controls or links focuses the page; the document focuses what was pressed) and
    /// captures the gesture, whose drags and
    /// release follow to the same page; moves over a live page hover it and wheel notches
    /// reach it. `pressable` says the pointer is over the transcript's own presented content
    /// (not under another painter's overlay). Returns `Some` when the page owns the event;
    /// `None` lets the transcript handle it too (text selection on a page's plain text, wheel
    /// scrolling).
    pub(super) fn page_pointer(
        &mut self,
        mouse: MouseEvent,
        pressable: bool,
    ) -> Option<TranscriptInputOutcome> {
        match mouse.kind {
            MouseEventKind::Down(button) => {
                self.pages.pointer = None;
                if !pressable {
                    return None;
                }
                let (target, point, control) = self.live_page_at(mouse.position)?;
                // Only a press on a control or link takes keyboard focus; a press on the
                // page's text or background selects text like the rest of the transcript.
                if control
                    && let PagePointerTarget::Block {
                        unit,
                        contribution_id,
                    } = &target
                {
                    self.focus_live_page(unit, contribution_id);
                }
                let event = bmux_html_view::pointer_input(&mouse, point)?;
                self.queue_pointer_input(&target, event);
                let owned = control || button != MouseButton::Left;
                self.pages.pointer = Some(PagePointer { target, owned });
                self.invalidated = true;
                owned.then_some(TranscriptInputOutcome::Redraw)
            }
            MouseEventKind::Drag(_) | MouseEventKind::Up(_) => {
                let pointer = self.pages.pointer.clone()?;
                if matches!(mouse.kind, MouseEventKind::Up(_)) {
                    self.pages.pointer = None;
                }
                if let Some(point) = self.page_pointer_point(&pointer.target, mouse.position)
                    && let Some(event) = bmux_html_view::pointer_input(&mouse, point)
                {
                    self.queue_pointer_input(&pointer.target, event);
                }
                pointer.owned.then_some(TranscriptInputOutcome::Consumed)
            }
            MouseEventKind::Move
            | MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight => {
                if !pressable {
                    return None;
                }
                let (target, point, _) = self.live_page_at(mouse.position)?;
                let event = bmux_html_view::pointer_input(&mouse, point)?;
                self.queue_pointer_input(&target, event);
                None
            }
        }
    }

    /// Give a live page block focus (keys and clicks go to it).
    fn focus_live_page(&mut self, unit: &UnitKey, contribution_id: &str) {
        let keep = self.pages.focused.as_ref().is_some_and(|focused| {
            &focused.unit == unit && focused.contribution_id == contribution_id
        });
        if keep {
            return;
        }
        self.pages.focused = Some(FocusedPage {
            unit: unit.clone(),
            contribution_id: contribution_id.to_owned(),
            link: None,
            node: None,
            live: true,
        });
        self.page_notice(
            "Page focused; keys and clicks go to the page, tab moves focus, esc returns",
        );
    }

    fn step_link(&mut self, backwards: bool) -> bool {
        let Some(focused) = self.pages.focused.clone() else {
            return false;
        };
        let Some((_, Some(rendering))) = self.page_parts(&focused.unit, &focused.contribution_id)
        else {
            return false;
        };
        let count = u32::try_from(rendering.snapshot.links.len()).unwrap_or(u32::MAX);
        if count == 0 {
            return false;
        }
        let next = match (focused.link, backwards) {
            (None, false) => 0,
            (None, true) => count - 1,
            (Some(link), false) => (link + 1) % count,
            (Some(link), true) => (link + count - 1) % count,
        };
        if let Some(focused) = self.pages.focused.as_mut() {
            focused.link = Some(next);
        }
        true
    }

    fn follow_focused_link(&mut self) {
        let Some(focused) = self.pages.focused.clone() else {
            return;
        };
        let href = self
            .page_parts(&focused.unit, &focused.contribution_id)
            .and_then(|(_, rendering)| {
                let link = focused.link?;
                rendering?
                    .snapshot
                    .links
                    .get(link as usize)
                    .map(|link| link.href.clone())
            });
        if let Some(href) = href {
            self.follow_link(&href);
        }
    }

    fn follow_link(&mut self, href: &str) {
        use bcode_markdown_render::{MarkdownDestination, resolve_markdown_destination};
        let target = page_link_target(href);
        if self.is_foreign()
            && matches!(
                target,
                PageLinkTarget::File(_) | PageLinkTarget::Cite { .. }
            )
        {
            self.page_notice(super::markdown::ELSEWHERE);
            return;
        }
        let destination = match target {
            PageLinkTarget::Web(url) => resolve_markdown_destination(&url, None),
            PageLinkTarget::Cite { file: None, id } => {
                // A citation id resolves only against its review guide, which the
                // transcript does not hold.
                self.page_notice(format!(
                    "Citation {} needs its review guide",
                    id.as_deref().unwrap_or_default()
                ));
                return;
            }
            PageLinkTarget::File(path)
            | PageLinkTarget::Cite {
                file: Some(path), ..
            } => {
                let context = self.render_base_directory().map(|base| {
                    bcode_markdown_render::MarkdownDocumentContext {
                        base_directory: Some(base),
                        ..bcode_markdown_render::MarkdownDocumentContext::default()
                    }
                });
                resolve_markdown_destination(&path, context.as_ref())
            }
            PageLinkTarget::Inert => {
                self.page_notice("This page link does nothing here");
                return;
            }
        };
        if !matches!(
            destination,
            MarkdownDestination::Web(_) | MarkdownDestination::LocalPath(_)
        ) {
            self.page_notice("This page link is not allowed");
            return;
        }
        match self.open_page_destination(&destination) {
            Ok(_) => self.page_notice("Opened page link"),
            Err(error) => self.page_notice(format!("Could not open page link: {error}")),
        }
    }

    #[cfg(not(test))]
    #[expect(
        clippy::unused_self,
        reason = "tests replace the opener with a recorder on the host"
    )]
    fn open_page_destination(
        &self,
        destination: &bcode_markdown_render::MarkdownDestination,
    ) -> Result<
        crate::markdown_activation::MarkdownActivation,
        crate::markdown_activation::MarkdownActivationError,
    > {
        crate::markdown_activation::activate_markdown_destination(destination)
    }

    #[cfg(test)]
    fn open_page_destination(
        &mut self,
        destination: &bcode_markdown_render::MarkdownDestination,
    ) -> Result<
        crate::markdown_activation::MarkdownActivation,
        crate::markdown_activation::MarkdownActivationError,
    > {
        let opened = &mut self.pages.opened;
        crate::markdown_activation::activate_markdown_destination_with(destination, |target| {
            opened.push(target.to_string_lossy().into_owned());
            Ok(())
        })
    }

    fn request_open(&mut self, unit: &UnitKey, contribution_id: &str) {
        if self.is_foreign() {
            self.page_notice(super::markdown::ELSEWHERE);
            return;
        }
        if let Some((page, _)) = self.page_parts(unit, contribution_id) {
            self.pages.open_requests.push(PageOpenRequest { page });
            self.page_notice("Opening the page in a browser…");
        }
    }

    fn open_panel(&mut self, unit: UnitKey, contribution_id: String) {
        let link = self.pages.focused.as_ref().and_then(|focused| focused.link);
        let node = self.pages.focused.as_ref().and_then(|focused| focused.node);
        self.pages.panel = Some(PagePanel {
            unit,
            contribution_id,
            scroll_row: 0,
            link,
            node,
            area: None,
        });
        self.full_damage = true;
        self.invalidated = true;
    }

    /// Move the panel's focus (links, and on live pages buttons and fields too); returns the
    /// new scroll row and focused link.
    fn panel_focus_step(
        &mut self,
        panel: &PagePanel,
        rendering: &PageRendering,
        rows: u32,
        backwards: bool,
        live: bool,
    ) -> (u32, Option<u32>) {
        let mut state = bmux_html_view::HtmlViewState {
            scroll_row: panel.scroll_row,
            focus: panel.node.or_else(|| {
                panel
                    .link
                    .and_then(|link| rendering.snapshot.links.get(link as usize))
                    .map(|link| link.node)
            }),
        };
        let node = state.focus_next(&rendering.snapshot, rows, backwards);
        if live {
            if let Some(open) = self.pages.panel.as_mut() {
                open.node = node;
            }
            self.queue_page_input(
                &panel.unit,
                &panel.contribution_id,
                bmux_html::models::InputEvent::Focus { node },
            );
        }
        let link = node.and_then(|node| {
            rendering
                .snapshot
                .links
                .iter()
                .position(|link| link.node == node)
                .and_then(|index| u32::try_from(index).ok())
        });
        (state.scroll_row, link)
    }

    fn panel_key(&mut self, action: Option<&str>, stroke: KeyStroke) -> TranscriptInputOutcome {
        let Some(panel) = self.pages.panel.clone() else {
            return TranscriptInputOutcome::Ignored;
        };
        let live = self.page_is_live(&panel.unit, &panel.contribution_id);
        let typing = live
            && self.page_focus_is_text_field(&FocusedPage {
                unit: panel.unit.clone(),
                contribution_id: panel.contribution_id.clone(),
                link: None,
                node: panel.node,
                live: true,
            });
        let rendering = self
            .page_parts(&panel.unit, &panel.contribution_id)
            .and_then(|(_, rendering)| rendering);
        let rows = panel
            .area
            .map_or(1, |area| u32::from(area.height.saturating_sub(1)).max(1));
        let max = rendering
            .as_ref()
            .map_or(0, |rendering| rendering.snapshot.rows.saturating_sub(rows));
        let scroll = |delta: i64| {
            u32::try_from((i64::from(panel.scroll_row) + delta).clamp(0, i64::from(max)))
                .unwrap_or(0)
        };
        let (scroll_row, link) = match action {
            Some("tui.control.cancel") => {
                self.pages.panel = None;
                self.full_damage = true;
                self.invalidated = true;
                return TranscriptInputOutcome::Redraw;
            }
            Some("tui.control.up") => (scroll(-1), panel.link),
            Some("tui.control.down") => (scroll(1), panel.link),
            Some("tui.control.page_up") => (scroll(-i64::from(rows)), panel.link),
            Some("tui.control.page_down") => (scroll(i64::from(rows)), panel.link),
            Some("tui.control.home") => (0, panel.link),
            Some("tui.control.end") => (max, panel.link),
            Some(step @ ("tui.control.focus_next" | "tui.control.focus_previous")) => {
                let Some(rendering) = rendering.as_ref() else {
                    return TranscriptInputOutcome::Consumed;
                };
                self.panel_focus_step(
                    &panel,
                    rendering,
                    rows,
                    step == "tui.control.focus_previous",
                    live,
                )
            }
            Some("tui.control.submit") if live && panel.link.is_none() => {
                if let Some(event) = live::dom_key(stroke) {
                    self.queue_page_input(&panel.unit, &panel.contribution_id, event);
                }
                return TranscriptInputOutcome::Consumed;
            }
            Some("tui.control.submit") => {
                if let Some(href) = panel.link.and_then(|link| {
                    rendering
                        .as_ref()?
                        .snapshot
                        .links
                        .get(link as usize)
                        .map(|link| link.href.clone())
                }) {
                    self.follow_link(&href);
                }
                return TranscriptInputOutcome::Redraw;
            }
            _ if plain(stroke, 'o') && !typing => {
                self.request_open(&panel.unit, &panel.contribution_id);
                return TranscriptInputOutcome::Consumed;
            }
            _ => {
                if live && let Some(event) = live::dom_key(stroke) {
                    self.queue_page_input(&panel.unit, &panel.contribution_id, event);
                }
                return TranscriptInputOutcome::Consumed;
            }
        };
        if let Some(open) = self.pages.panel.as_mut() {
            open.scroll_row = scroll_row;
            open.link = link;
        }
        self.full_damage = true;
        self.invalidated = true;
        TranscriptInputOutcome::Redraw
    }

    /// Whether `point` (terminal cells) lies on the painted page panel.
    #[must_use]
    pub fn page_panel_contains(&self, point: Point) -> bool {
        self.pages
            .panel
            .as_ref()
            .and_then(|panel| panel.area)
            .is_some_and(|area| area.contains(point))
    }

    /// Drop page focus and the panel when their page is gone (unit evicted or replaced).
    pub(super) fn reconcile_pages(&mut self) {
        // A unit whose layout is being replaced (a live page changed) keeps its page.
        let alive = |host: &Self, unit: &UnitKey, id: &str| {
            host.page_parts(unit, id).is_some()
                || (host.engine.units().contains(unit)
                    && host.engine.layouts().current(unit).is_none())
        };
        if let Some(focused) = self.pages.focused.clone()
            && !alive(self, &focused.unit, &focused.contribution_id)
        {
            self.pages.focused = None;
        }
        if let Some(panel) = self.pages.panel.clone()
            && !alive(self, &panel.unit, &panel.contribution_id)
        {
            self.pages.panel = None;
            self.full_damage = true;
        }
    }

    /// Paint the focus highlight of the focused page into the viewport context (paint-only):
    /// its frame rules in `accent` with a "focused" label on the top rule, and reversed cells
    /// over its focused link or control.
    pub(super) fn paint_page_focus(&self, cx: &mut PaintCx<'_, '_>, accent: Style) {
        let (Some(focused), Some(snapshot)) = (&self.pages.focused, self.last_frame.as_ref())
        else {
            return;
        };
        self.paint_page_frame(cx, focused, accent);
        if focused.link.is_none()
            && let Some(node) = focused.node
        {
            // A focused button or form control of a live page: reverse its painted cells.
            let rect = self
                .page_parts(&focused.unit, &focused.contribution_id)
                .and_then(|(_, rendering)| rendering)
                .and_then(|rendering| {
                    rendering
                        .snapshot
                        .focusables
                        .iter()
                        .find(|focusable| focusable.node == node)
                        .map(|focusable| focusable.rect)
                });
            if let (Some(rect), Some((left, top))) = (
                rect,
                self.page_origin(&focused.unit, &focused.contribution_id),
            ) {
                cx.restyle(
                    LocalRect::new(
                        i32::try_from(left + i64::from(rect.col)).unwrap_or(i32::MAX),
                        top + i64::from(rect.row),
                        u16::try_from(rect.width).unwrap_or(u16::MAX),
                        u16::try_from(rect.height).unwrap_or(u16::MAX),
                    ),
                    Style::new().add_modifier(Modifier::REVERSED),
                );
            }
            return;
        }
        let Some(link) = focused.link else {
            return;
        };
        let wanted = format!(
            "{}#{link}",
            bcode_tui_transcript::layout::producers::page::block_action(&focused.contribution_id)
        );
        for region in &snapshot.hit_regions {
            if region.hit.unit != focused.unit {
                continue;
            }
            let ItemAction::Activate(key) = &region.hit.action else {
                continue;
            };
            if *key != wanted {
                continue;
            }
            let rect = region.rect;
            cx.restyle(
                LocalRect::new(
                    i32::try_from(rect.x).unwrap_or(i32::MAX),
                    i64::try_from(rect.y).unwrap_or(i64::MAX),
                    u16::try_from(rect.width).unwrap_or(u16::MAX),
                    u16::try_from(rect.height).unwrap_or(u16::MAX),
                ),
                Style::new().add_modifier(Modifier::REVERSED),
            );
        }
    }

    /// Repaint the frame rules of the focused page in `accent`, heavier, with the focus label
    /// on the top rule.
    fn paint_page_frame(&self, cx: &mut PaintCx<'_, '_>, focused: &FocusedPage, accent: Style) {
        use bcode_tui_transcript::layout::producers::page::{PageBlock, paint_frame_rule};
        let Some(frame) = self.page_frame(&focused.unit, &focused.contribution_id) else {
            return;
        };
        let label = self
            .page_parts(&focused.unit, &focused.contribution_id)
            .map(|(page, _)| format!("{} · focused · esc returns", PageBlock::frame_title(&page)));
        let style = accent.add_modifier(Modifier::BOLD);
        let rule = |cx: &mut PaintCx<'_, '_>, row: i64, label: Option<&str>| {
            paint_frame_rule(
                cx,
                LocalRect::new(frame.x, row, frame.width, 1),
                "━",
                label,
                style,
            );
        };
        for (index, row) in frame.top.clone().enumerate() {
            rule(cx, row, (index == 0).then_some(label.as_deref()).flatten());
        }
        for row in frame.bottom.clone() {
            rule(cx, row, None);
        }
    }

    /// Lay out the panel area for the prepared frame (inside the viewport).
    pub(super) fn prepare_page_panel(&mut self, viewport: Rect) {
        let Some(panel) = self.pages.panel.as_mut() else {
            return;
        };
        panel.area = (!viewport.is_empty()).then_some(viewport);
    }

    /// Paint the page panel over the viewport (terminal coordinates): a title row naming the
    /// keys, then the page from its accepted snapshot at the panel's scroll position. Output
    /// under it is occluded, so no hidden region stays interactive (B7).
    pub(super) fn paint_page_panel(
        &self,
        cx: &mut PaintCx<'_, '_>,
        background: Style,
        title: Style,
    ) {
        let Some(panel) = &self.pages.panel else {
            return;
        };
        let Some(area) = panel.area else {
            return;
        };
        let local = LocalRect::terminal(area);
        cx.occlude(local);
        cx.fill(local, " ", background);
        let parts = self.page_parts(&panel.unit, &panel.contribution_id);
        let name = parts
            .as_ref()
            .map_or("page", |(page, _)| page.display_title())
            .to_owned();
        let heading = Line::from_spans(vec![Span::styled(
            format!(" ▤ {name} · ↑↓ scroll · tab links · enter follow · o browser · esc close "),
            title.add_modifier(Modifier::BOLD),
        )]);
        cx.write_line(
            LocalRect::terminal(Rect::new(area.x, area.y, area.width, 1)),
            &heading,
        );
        let body = Rect::new(
            area.x,
            area.y.saturating_add(1),
            area.width,
            area.height.saturating_sub(1),
        );
        if body.is_empty() {
            return;
        }
        let Some((page, Some(rendering))) = parts else {
            cx.write_line(
                LocalRect::terminal(Rect::new(body.x, body.y, body.width, 1)),
                &Line::from_spans(vec![Span::styled("laying out page…", title)]),
            );
            return;
        };
        let state = bmux_html_view::HtmlViewState {
            scroll_row: panel.scroll_row,
            focus: panel.node.or_else(|| {
                panel
                    .link
                    .and_then(|link| rendering.snapshot.links.get(link as usize))
                    .map(|link| link.node)
            }),
        };
        let mut options =
            bmux_html_view::HtmlViewOptions::new(format!("page-panel:{}", page.render_key()));
        options.base = background;
        let view = bmux_html_view::HtmlView::new(&rendering.snapshot, &state, &options)
            .with_rasters(&rendering.rasters);
        cx.with_child(
            i32::from(body.x),
            i64::from(body.y),
            LocalRect::new(0, 0, body.width, body.height),
            |child| {
                let node = bmux_tui::component::LayoutNode::leaf(
                    bmux_tui::component::LayoutId::new("page-panel"),
                    bmux_tui::component::LogicalSize::new(
                        u64::from(body.width),
                        u64::from(body.height),
                    ),
                );
                bmux_tui::component::Component::paint(&view, &node, child);
            },
        );
    }
}

/// Write a self-contained export of `page` to a private directory below the temporary one and
/// return its path.
///
/// # Errors
///
/// Returns an error when the page has no HTML or the file cannot be written.
pub fn export_to_temp_file(page: &PageRef) -> Result<std::path::PathBuf, String> {
    let html = page
        .html
        .as_deref()
        .ok_or_else(|| "the page carries no renderable HTML".to_owned())?;
    let export = bcode_page::export_html(html, &std::collections::BTreeMap::new(), &page.policy);
    bcode_desktop_open::write_private_file(&format!("{}.html", page.page_id), export.as_bytes())
        .map_err(|error| error.to_string())
}

pub mod live;

#[cfg(test)]
mod tests;
