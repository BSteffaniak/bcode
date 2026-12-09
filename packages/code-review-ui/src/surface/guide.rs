//! The guided review on the review screen (see `docs/code-review-guide.md`): reading the
//! review's guide, the guide panel and its keys, the diff's citation markers, guide navigation
//! with its jump-back stack, gap reveal for cited context, and the context peek of cited code
//! outside the review.
//!
//! * **Reading.** Once the review is open the guide is read from the store: the review's guides,
//!   the version shown (the guide's current one), its reviewed sections, and its citations'
//!   freshness against the revisions on screen. [`ReviewSurface::reload_guide`] reads it again.
//! * **Navigation.** A guide jump remembers where the cursor was ([`MAX_JUMPS`] deep) and moves
//!   to the cited line: a range in a hidden gap of a loaded file is revealed first, a file still
//!   loading is moved to once it loads, and code outside the review opens the peek.
//!
//! [`MAX_JUMPS`]: crate::guide::state::MAX_JUMPS

use super::{Focus, ReviewSurface, annotate};
use crate::action::Action;
use crate::context::UiContext;
use crate::guide::html_body::{BodyLink, GuideActivation};
use crate::guide::panel::{self, PanelClick, PanelModel, Peek, Placement};
use crate::guide::{CiteTarget, GuideLoad, GuideLoaded, GuideMarks};
use crate::loader::Message;
use crate::notes::NoteScope;
use crate::panels::SidePlacement;
use crate::services::ReviewServices;
use bcode_code_review::document::{FileLoad, FileRef, ItemKey, ReviewItem};
use bcode_code_review::guide::config::Markers;
use bcode_code_review_models::{
    CitationRelation, GetGuideVersionRequest, GetGuideVersionResponse, GuideRecord, GuideScope,
    ListGuidePagesRequest, ListGuideSectionMarksRequest, ListGuideSectionMarksResponse,
    ListGuideThreadsRequest, ListGuideVersionsRequest, ListReviewGuidesRequest,
    ListReviewGuidesResponse, ResolvedSource, ReviewLineInterval, ReviewLineSide, ReviewSourceKind,
    RevisionRef,
};
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::geometry::Rect;
use bmux_tui::text::{Line, Span};
use bmux_tui_components::pane::PaneState;
use bmux_tui_components::status_bar::StatusSeverity;
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fmt::Write as _;

/// Keymap scope of the guide panel (its own keys; the review's guide keys work everywhere).
pub const GUIDE_SCOPE: &str = "code-review-guide";
/// Pane of the guide panel.
pub const GUIDE_PANE_ID: &str = "review.guide";
/// The guide panel's content.
pub const GUIDE_VIEW_ID: &str = "guide";
/// The context peek in the document's place.
pub const PEEK_ID: &str = "review.guide.peek";
/// Footer hints while the guide panel has focus: action and label.
pub(super) const HINTS: [(&str, &str); 8] = [
    ("guide_down", "move"),
    ("guide_open", "show"),
    ("guide_cite_next", "next citation"),
    ("guide_fold", "fold"),
    ("guide_copy", "copy"),
    ("guide_back", "jump back"),
    ("focus_next", "next pane"),
    ("guide_leave", "back"),
];

/// The guide on screen: what was read, the markers and panel built from it, and the panel's
/// interaction state.
#[derive(Debug)]
pub(super) struct GuideUi {
    /// What was read.
    pub(super) state: crate::guide::GuideState,
    /// The diff's markers.
    pub(super) marks: GuideMarks,
    marks_stamp: Option<(u64, bool, Markers, super::series::CatalogStamp)>,
    /// What the panel says.
    pub(super) model: PanelModel,
    model_stamp: Option<(u64, Placement, u64, bool)>,
    /// What the panel says without a guide.
    pub(super) empty: Vec<Line>,
    /// Folded sections, by id.
    pub(super) folded: BTreeSet<String>,
    /// The panel's pane.
    pub(super) pane: Cell<PaneState>,
    /// Rows the current section is scrolled by.
    pub(super) scroll: Cell<u16>,
    /// Clicks the panel collected.
    pub(super) clicks: RefCell<Vec<PanelClick>>,
    /// The split between the outline and the current section, as dragged.
    pub(super) split: RefCell<bmux_tui_components::panel_group::PanelGroupState>,
    /// The context peek, when open.
    pub(super) peek: Option<Peek>,
    /// The guide load the next answer must come from.
    generation: u64,
    /// The guide the next load shows instead of the one on screen.
    pub(super) prefer: Option<Prefer>,
    /// A reload was asked for while a load ran.
    pub(super) reload_wanted: bool,
    /// The sources the last load assessed freshness against; a load is asked for again when the
    /// review's sources differ (a refresh picked up a push, or a filling review got a source).
    assessed: Vec<ResolvedSource>,
    /// A `guide_show` call waiting for the guide it names to be read.
    pub(super) pending_show: Option<crate::assistant::actions::GuideShowArguments>,
    /// The answer of a `guide_show` call that waited, once it has one.
    pub(super) show_answer: Option<Result<String, String>>,
    /// A guide jump happened since the app last asked (it then shows the assistant's Guide tab
    /// when the guide cannot dock).
    pub(super) stepped: bool,
    /// A guide was started (or its first section arrived) since the app last asked; it then
    /// shows the assistant's Guide tab, once the guide is read, when the guide cannot dock.
    pub(super) reveal: bool,
    /// The guide card as last built, with the state revision it was built at.
    pub(super) card: RefCell<Option<(u64, std::sync::Arc<crate::guide::GuideCard>)>>,
    /// Where the guide was painted on the assistant's Guide tab in the last frame.
    pub(super) tab_area: Cell<Option<Rect>>,
    /// The review actions' state.
    pub(super) review: super::guide_review::GuideReviewState,
    /// An older version picked to read (guide id and version); the current one when absent.
    pub(super) view: Option<(String, u32)>,
    /// What the review assistant's session may change in a guide, as this review grants it.
    pub(super) grant: Option<bcode_code_review_models::GuideGrant>,
    /// Changes whenever [`Self::grant`] changes, so the session is bound again.
    pub(super) grant_epoch: u64,
    /// A guide written by child agents.
    pub(super) fan_out: super::guide_fanout::FanOutUi,
    /// The layer whose guide the panel last followed (`guide.follow_layer`).
    pub(super) followed_layer: Option<String>,
    /// HTML section bodies laid out for the panel.
    pub(super) html: crate::guide::html_body::GuideHtml,
    /// The active citation's raised card.
    pub(super) lift: super::lift::LiftUi,
    /// The part anchor the panel last scrolled to.
    pub(super) anchored: RefCell<Option<String>>,
    /// The UI host the panel's HTML layouts run on (the one the surface is polled with).
    pub(super) layout_host: Option<LayoutHost>,
    /// Pages handed over to be attached.
    pub(super) attach: super::guide_pages::PageAttachments,
}

/// The UI host HTML layouts run on.
#[derive(Clone)]
pub(super) struct LayoutHost(pub(super) std::sync::Arc<dyn crate::host::ReviewHost>);

impl std::fmt::Debug for LayoutHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LayoutHost")
    }
}

/// Which guide the next load shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Prefer {
    /// This guide.
    Guide(String),
    /// The newest whole-review guide (one just started without an id).
    Newest,
}

impl GuideUi {
    /// A fresh guide state for a newly opened review.
    pub(super) fn new() -> Self {
        Self {
            state: crate::guide::GuideState::default(),
            marks: GuideMarks::default(),
            lift: super::lift::LiftUi::default(),
            marks_stamp: None,
            model: PanelModel::default(),
            model_stamp: None,
            empty: Vec::new(),
            folded: BTreeSet::new(),
            pane: Cell::new(PaneState::new(Rect::default())),
            scroll: Cell::new(0),
            clicks: RefCell::new(Vec::new()),
            split: RefCell::new(crate::guide::panel::split_state()),
            peek: None,
            generation: 0,
            prefer: None,
            reload_wanted: false,
            fan_out: super::guide_fanout::FanOutUi::default(),
            followed_layer: None,
            assessed: Vec::new(),
            pending_show: None,
            show_answer: None,
            stepped: false,
            reveal: false,
            card: RefCell::new(None),
            tab_area: Cell::new(None),
            review: super::guide_review::GuideReviewState::default(),
            view: None,
            grant: None,
            grant_epoch: 0,
            html: crate::guide::html_body::GuideHtml::new(),
            anchored: RefCell::new(None),
            attach: super::guide_pages::PageAttachments::default(),
            layout_host: None,
        }
    }
}

/// What the review shows, for choosing the guide that explains it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GuideContext {
    /// A review that is not a stack.
    Review,
    /// A whole stack (every layer, or the combined diff).
    Stack,
    /// One layer of a stack, by source id.
    Layer(String),
}

/// The guide to show: `preferred` when it still exists, else the most recently changed one
/// when `newest`, else the guide of what the review shows (`context`: the layer's guide, then
/// the stack guide, then a whole-review guide), else the most recently changed one.
pub(super) fn choose_guide(
    guides: &[GuideRecord],
    preferred: Option<&str>,
    newest: bool,
    context: &GuideContext,
) -> Option<GuideRecord> {
    let scoped = |wanted: &dyn Fn(&GuideScope) -> bool| {
        guides.iter().find(|record| wanted(&record.guide.scope))
    };
    let stack = || scoped(&|scope| matches!(scope, GuideScope::Stack { .. }));
    let review = || scoped(&|scope| *scope == GuideScope::Review);
    preferred
        .and_then(|id| guides.iter().find(|record| record.guide.guide_id == id))
        .or_else(|| guides.first().filter(|_| newest))
        .or_else(|| match context {
            GuideContext::Layer(source) => scoped(
                &|scope| matches!(scope, GuideScope::Layer { source_id } if source_id == source),
            )
            .or_else(stack)
            .or_else(review),
            GuideContext::Stack => stack().or_else(review),
            GuideContext::Review => review().or_else(stack),
        })
        .or_else(|| guides.first())
        .cloned()
}

/// Read the review's guide: its guides, the one shown ([`choose_guide`]), that guide's current
/// version (or the version `view` names for it) and reviewed sections, its versions, and its citations' freshness against `sources`.
///
/// `canonical` holds the same groups under their workspace source ids and `series` the
/// commits sources that resolved as series: a group the guide pins but the document does not
/// hold (a combined diff not computed yet, say) is assessed at its pinned pair, as the
/// assistant's citation checks do, rather than reported gone.
async fn read_guide(
    services: ReviewServices,
    scope: NoteScope,
    (sources, canonical, series): (Vec<ResolvedSource>, Vec<ResolvedSource>, BTreeSet<String>),
    workspace: Vec<bcode_code_review_models::ReviewSource>,
    (preferred, newest, view, context): (Option<String>, bool, Option<(String, u32)>, GuideContext),
) -> Result<Box<GuideLoaded>, String> {
    let listed: ListReviewGuidesResponse = services
        .call(ListReviewGuidesRequest {
            repo_path: scope.repo_path.clone(),
            target: scope.target.clone(),
            scope: scope.scope.clone(),
            include_archived: false,
        })
        .await
        .map_err(|error| error.message)?;
    let guides = listed.guides;
    let pages_mode =
        services.guide_config().mode == bcode_code_review::guide::config::GuideMode::Pages;
    let preferred = match preferred {
        None if !newest && pages_mode => pages_guide_id(&services, &scope, &guides).await,
        preferred => preferred,
    };
    let chosen = choose_guide(&guides, preferred.as_deref(), newest, &context);
    let Some(chosen) = chosen else {
        return Ok(Box::new(GuideLoaded {
            guides,
            active: None,
            marks: Vec::new(),
            freshness: None,
            threads: Vec::new(),
            versions: Vec::new(),
            pages: Vec::new(),
            coverage: None,
        }));
    };
    let guide_id = chosen.guide.guide_id.clone();
    let wanted = view
        .filter(|(id, number)| *id == guide_id && *number != chosen.guide.current_version)
        .map(|(_, number)| number);
    let version = read_version(&services, &scope, &guide_id, wanted).await?;
    let versions = services
        .call(ListGuideVersionsRequest {
            repo_path: scope.repo_path.clone(),
            guide_id: guide_id.clone(),
        })
        .await
        .map_err(|error| error.message)?
        .versions;
    let Some(version) = version.version else {
        return Ok(Box::new(GuideLoaded {
            guides,
            active: None,
            marks: Vec::new(),
            freshness: None,
            threads: Vec::new(),
            versions,
            pages: Vec::new(),
            coverage: None,
        }));
    };
    let marks: ListGuideSectionMarksResponse = services
        .call(ListGuideSectionMarksRequest {
            repo_path: scope.repo_path.clone(),
            guide_id,
        })
        .await
        .map_err(|error| error.message)?;
    let threads = services
        .call(ListGuideThreadsRequest {
            repo_path: scope.repo_path.clone(),
            guide_id: version.version.guide_id.clone(),
            version: Some(version.version.version),
        })
        .await
        .map_err(|error| error.message)?
        .threads;
    let pages = read_pages(&services, &scope, &version.version).await?;
    let data = services.data();
    let repo = scope.repo_path.clone();
    let shown = version.version.clone();
    // Freshness and coverage are best effort: a guide whose citations cannot be compared
    // still shows.
    let (freshness, coverage) = services
        .blocking(move || {
            Ok(assess(
                &data,
                &repo,
                &workspace,
                &shown,
                (sources, &canonical, &series),
            ))
        })
        .await
        .unwrap_or((None, None));
    Ok(Box::new(GuideLoaded {
        guides,
        active: Some((chosen, version)),
        marks: marks.marks,
        freshness,
        threads,
        versions,
        pages,
        coverage,
    }))
}

/// The freshness of `shown`'s citations against the review's groups as they resolve now, and
/// for a pages guide the changed hunks its links cover and the hunks examined. Both are best
/// effort (`None` when they cannot be told).
fn assess(
    data: &bcode_code_review::ReviewData,
    repo: &std::path::Path,
    workspace: &[bcode_code_review_models::ReviewSource],
    shown: &bcode_code_review_models::GuideVersion,
    (sources, canonical, series): (Vec<ResolvedSource>, &[ResolvedSource], &BTreeSet<String>),
) -> (
    Option<bcode_code_review::guide::freshness::GuideFreshness>,
    Option<(usize, usize)>,
) {
    let restored =
        bcode_code_review::guide::sources::restore_objects(data, repo, workspace, &shown.heads);
    let coverage = (restored.is_ok()
        && bcode_code_review::assistant::guide_pages::is_pages_version(shown))
    .then(|| {
        let groups = bcode_code_review::guide::sources::GuideSources::project(
            workspace,
            canonical,
            series,
            Some(&shown.heads),
        );
        let reader = bcode_code_review::guide::cite::ReviewDataReader::grouped(
            data,
            repo.to_path_buf(),
            &groups,
        );
        let coverage = bcode_code_review::guide::link_coverage::hunk_coverage(&reader, shown);
        (coverage.covered, coverage.hunks)
    });
    let sources = assessed_groups(sources, canonical, series, workspace, &shown.heads);
    let freshness = restored
        .and_then(|()| {
            bcode_code_review::guide::freshness::assess_version(data, repo, shown, &sources)
        })
        .ok();
    (freshness, coverage)
}

/// The groups a guide version's freshness is assessed against: the document's groups as
/// they resolve now (`sources`, keyed by selector), then each group the version pins that the
/// document does not hold at its pinned pair, then the plain ids of legacy commit pins.
fn assessed_groups(
    mut sources: Vec<ResolvedSource>,
    canonical: &[ResolvedSource],
    series: &BTreeSet<String>,
    workspace: &[bcode_code_review_models::ReviewSource],
    heads: &std::collections::BTreeMap<String, bcode_code_review_models::GuideHead>,
) -> Vec<ResolvedSource> {
    let pinned = bcode_code_review::guide::sources::GuideSources::project(
        workspace,
        canonical,
        series,
        Some(heads),
    );
    for group in pinned.sources {
        if !sources.iter().any(|s| s.source_id == group.source_id) {
            sources.push(group);
        }
    }
    bcode_code_review::guide::sources::with_legacy_pairs(sources, workspace, heads)
}

/// Read version `wanted` of `guide_id`, or its current version when `wanted` is absent or
/// the guide does not have it.
/// The pages attached to `version`, for a pages guide's version; none otherwise.
async fn read_pages(
    services: &ReviewServices,
    scope: &NoteScope,
    version: &bcode_code_review_models::GuideVersion,
) -> Result<Vec<bcode_code_review_models::GuidePage>, String> {
    if !bcode_code_review::assistant::guide_pages::is_pages_version(version) {
        return Ok(Vec::new());
    }
    Ok(services
        .call(ListGuidePagesRequest {
            repo_path: scope.repo_path.clone(),
            guide_id: version.guide_id.clone(),
            version: Some(version.version),
        })
        .await
        .map_err(|error| error.message)?
        .pages)
}

/// The review's pages guide among `guides`: the most recently changed whole-review guide whose
/// current version is a pages version.
async fn pages_guide_id(
    services: &ReviewServices,
    scope: &NoteScope,
    guides: &[GuideRecord],
) -> Option<String> {
    for record in guides
        .iter()
        .filter(|record| record.guide.scope == GuideScope::Review)
    {
        let Ok(found) = read_version(services, scope, &record.guide.guide_id, None).await else {
            continue;
        };
        if found.version.is_some_and(|version| {
            bcode_code_review::assistant::guide_pages::is_pages_version(&version.version)
        }) {
            return Some(record.guide.guide_id.clone());
        }
    }
    None
}

async fn read_version(
    services: &ReviewServices,
    scope: &NoteScope,
    guide_id: &str,
    wanted: Option<u32>,
) -> Result<GetGuideVersionResponse, String> {
    let read = |version| {
        services.call(GetGuideVersionRequest {
            repo_path: scope.repo_path.clone(),
            guide_id: guide_id.to_owned(),
            version,
        })
    };
    let found: GetGuideVersionResponse = read(wanted).await.map_err(|error| error.message)?;
    if found.version.is_none() && wanted.is_some() {
        return read(None).await.map_err(|error| error.message);
    }
    Ok(found)
}

/// Selector of this document file's group, unless the group is an alternate representation
/// the review does not show. A group hidden only by focus (another layer or member shown alone)
/// still counts: its files remain part of the review and its progress.
pub(super) fn guide_file_selector(
    doc: &bcode_code_review::document::ReviewDocument,
    file: &FileRef,
) -> Option<String> {
    let key = doc.group_of_key(&ItemKey::FileHeader(file.clone()))?;
    doc.groups()
        .find(|group| group.key == key)
        .filter(|group| !group.alternate)
        .map(|group| group.key.selector())
}

impl ReviewSurface {
    /// Read the review's guide when it was not read yet (or a reload was asked for).
    ///
    /// Freshness is assessed against the review's sources, so nothing is read while a refresh
    /// is opening new ones, and a read guide is read again once the sources it was assessed
    /// against are no longer the review's.
    pub(super) fn request_guide(&mut self, host: &UiContext) {
        if self.refreshing || self.guide.state.loading {
            return;
        }
        if self.review.is_none() {
            return;
        }
        let sources = self.guide_sources();
        if self.guide.state.load != GuideLoad::Idle && self.guide.assessed == sources {
            return;
        }
        let workspace = self
            .workspace
            .as_ref()
            .map(|w| w.sources.clone())
            .unwrap_or_default();
        self.guide.assessed.clone_from(&sources);
        let canonical: Vec<ResolvedSource> = self
            .review
            .iter()
            .flat_map(|review| review.doc.groups())
            .map(|group| group.source.clone())
            .collect();
        let series: BTreeSet<String> = self.commit_series.keys().cloned().collect();
        let newest = self.guide.prefer == Some(Prefer::Newest);
        let preferred = match self.guide.prefer.take() {
            Some(Prefer::Guide(id)) => Some(id),
            Some(Prefer::Newest) => None,
            None => self
                .guide
                .state
                .active
                .as_ref()
                .map(|active| active.guide.guide_id.clone()),
        };
        let scope = self.note_scope();
        self.guide.state.keys = self.guide_keys();
        self.guide.state.loading = true;
        self.guide.state.load = GuideLoad::Loading;
        self.guide.generation = self.guide.generation.wrapping_add(1);
        let generation = self.guide.generation;
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        let view = self.guide.view.clone();
        let context = match self.shown_stack_view() {
            Some(super::stack::StackView::OneLayer) => self
                .shown_layer_source()
                .map_or(GuideContext::Stack, GuideContext::Layer),
            Some(_) => GuideContext::Stack,
            None => GuideContext::Review,
        };
        host.spawn(Box::pin(async move {
            let result = read_guide(
                services,
                scope,
                (sources, canonical, series),
                workspace,
                (preferred, newest, view, context),
            )
            .await;
            inbox.push(Message::Guide { generation, result });
        }));
    }

    /// The header's guide chip (`Guide 3/9`): while the guide is open but its panel has no room
    /// in the body and the assistant's Guide tab does not show it either.
    pub(super) fn guide_chip(&self) -> Option<String> {
        let active = self.guide.state.active.as_ref()?;
        if !self.panels.guide_open
            || self.panels.guide_fits()
            || self.guide.tab_area.get().is_some()
        {
            return None;
        }
        let total = active.entries.len();
        Some(format!(
            "Guide {}/{total}",
            if total == 0 { 0 } else { active.selected + 1 }
        ))
    }

    /// Read the review's guide again (it was written, or the review changed). A reload asked
    /// for while a load runs reads again once that load is in.
    pub fn reload_guide(&mut self) {
        if self.guide.state.loading {
            self.guide.reload_wanted = true;
        } else {
            self.guide.state.load = GuideLoad::Idle;
        }
    }

    /// Apply a finished guide read.
    pub(super) fn apply_guide(
        &mut self,
        generation: u64,
        result: Result<Box<GuideLoaded>, String>,
    ) {
        if generation != self.guide.generation {
            return;
        }
        let before = self
            .guide
            .state
            .active
            .as_ref()
            .and_then(|active| active.current().map(|entry| entry.id.clone()));
        match result {
            Ok(loaded) => {
                self.guide.state.apply(*loaded);
                self.expire_guide_grant();
            }
            Err(error) => self.guide.state.fail(error),
        }
        if std::mem::take(&mut self.guide.reload_wanted) {
            self.guide.state.load = GuideLoad::Idle;
        }
        let after = self
            .guide
            .state
            .active
            .as_ref()
            .and_then(|active| active.current().map(|entry| entry.id.clone()));
        if before != after {
            self.guide.scroll.set(0);
        }
    }

    /// Apply a finished peek read.
    pub(super) fn apply_peek(&mut self, citation: &str, result: Result<Vec<String>, String>) {
        if let Some(peek) = self
            .guide
            .peek
            .as_mut()
            .filter(|peek| peek.citation == citation)
        {
            peek.content = Some(result);
        }
    }

    /// The guide shown, once read.
    #[must_use]
    pub const fn guide(&self) -> Option<&crate::guide::ActiveGuide> {
        self.guide.state.active.as_ref()
    }

    /// The guide's markers on the diff as last built.
    #[must_use]
    pub const fn guide_marks(&self) -> &GuideMarks {
        &self.guide.marks
    }

    /// The context peek, when open.
    #[must_use]
    pub const fn guide_peek(&self) -> Option<&Peek> {
        self.guide.peek.as_ref()
    }

    /// Rebuild the diff's markers when the guide, its section, the marker setting, or the
    /// document's groups changed (edits within the document, such as folding or expanding,
    /// leave the marks as they are).
    pub(super) fn sync_guide_marks(&mut self) {
        let markers = self.services.guide_config().markers;
        let stamp = (
            self.guide.state.revision,
            self.guide.state.engaged,
            markers,
            self.catalog_stamp(),
        );
        if self.guide.marks_stamp == Some(stamp) {
            return;
        }
        self.guide.marks_stamp = Some(stamp);
        self.guide.marks =
            self.guide
                .state
                .active
                .as_ref()
                .map_or_else(GuideMarks::default, |active| {
                    let mut marks = GuideMarks::build(
                        active,
                        markers,
                        self.guide.state.engaged,
                        self.guide.marks.revision().wrapping_add(1),
                    );
                    if let Some(review) = &self.review {
                        marks.bind_document(&review.doc);
                    }
                    marks
                });
    }

    /// Where the panel's HTML layouts run: the UI host, else the services' host.
    pub(super) fn guide_layout_runner(&self) -> crate::guide::panel::LayoutRunner<'_> {
        crate::guide::panel::LayoutRunner::Host(
            self.guide
                .layout_host
                .as_ref()
                .map_or_else(|| self.services.host(), |host| &*host.0),
        )
    }

    /// Rebuild what the panel says for `placement` when the guide or the theme changed.
    pub(super) fn sync_guide_model(&mut self, placement: SidePlacement) {
        let placement = if placement == SidePlacement::Bottom {
            Placement::Under
        } else {
            Placement::Beside
        };
        let fan_out = if self.fan_out_running() {
            self.agents.revision().rotate_left(29) ^ self.guide.fan_out.revision
        } else {
            self.guide.fan_out.revision
        };
        let stamp = (
            self.guide.state.revision,
            placement,
            self.paint_revision
                ^ self.guide_threads_revision()
                ^ fan_out.rotate_left(7)
                ^ self.guide.html.generation().rotate_left(41),
            self.comparing.active(),
        );
        if self.guide.model_stamp == Some(stamp) {
            return;
        }
        self.guide.model_stamp = Some(stamp);
        let layers = self.layer_labels();
        let theme = &self.theme;
        self.guide.model =
            self.guide
                .state
                .active
                .as_ref()
                .map_or_else(PanelModel::default, |active| {
                    panel::build_model(
                        active,
                        &self.guide.folded,
                        theme,
                        (placement, &layers),
                        self.guide.state.revision,
                    )
                });
        let extra = self.guide_review_lines();
        self.guide.model.detail.extend(extra);
        self.guide.model.progress = self.fan_out_rows();
        if let Some(trust) = self.pages_trust_row() {
            self.guide.model.progress.insert(0, trust);
        }
        self.guide.model.revision = self
            .guide
            .model
            .revision
            .wrapping_add(self.guide_threads_revision().rotate_left(17))
            .wrapping_add(self.guide.html.generation().rotate_left(29));
        self.guide.empty = self.guide_empty_lines();
    }

    /// What the panel says when no guide is shown.
    fn guide_empty_lines(&self) -> Vec<Line> {
        let theme = &self.theme;
        let assistant = self
            .action_keys
            .get("assistant_toggle")
            .cloned()
            .unwrap_or_else(|| "the Ask AI button".to_owned());
        match &self.guide.state.load {
            GuideLoad::Failed(error) => vec![Line::from_spans(vec![Span::styled(
                format!("The guide could not be read: {error}"),
                theme.error,
            )])],
            GuideLoad::Idle | GuideLoad::Loading => vec![Line::from_spans(vec![Span::styled(
                "Reading the guide…",
                theme.muted,
            )])],
            GuideLoad::Ready => {
                let directions = self
                    .action_keys
                    .get("guide_walkthrough_directions")
                    .cloned()
                    .filter(|key| !key.is_empty());
                let mut lines: Vec<Line> = self
                    .fan_out_rows()
                    .into_iter()
                    .map(|(line, _)| line)
                    .collect();
                if self.comparing.active() {
                    lines.push(Line::from_spans(vec![
                        Span::styled("enter", theme.accent),
                        Span::styled(
                            format!(
                                " guides these changes (since {})",
                                self.baseline_labels()[1]
                            ),
                            theme.muted,
                        ),
                    ]));
                }
                lines.extend([
                    Line::from_spans(vec![
                        Span::styled(
                            if self.comparing.active() {
                                "palette"
                            } else {
                                "enter"
                            },
                            theme.accent,
                        ),
                        Span::styled(
                            format!(
                                " asks the review assistant ({assistant}) to walk you through it"
                            ),
                            theme.muted,
                        ),
                    ]),
                    Line::from_spans(vec![Span::styled(
                        directions.map_or_else(
                            || {
                                "with directions: “Guide: walk me through this review, with \
                                 directions” in the palette"
                                    .to_owned()
                            },
                            |key| format!("{key} adds directions first"),
                        ),
                        theme.muted,
                    )]),
                ]);
                if let Some(key) = self
                    .action_keys
                    .get("guide_fan_out")
                    .cloned()
                    .filter(|key| !key.is_empty() && !self.guide.fan_out_confirming())
                    .filter(|_| {
                        self.services.guide_config().mode
                            == bcode_code_review::guide::config::GuideMode::Pipeline
                    })
                {
                    lines.push(Line::from_spans(vec![
                        Span::styled(key, theme.accent),
                        Span::styled(
                            " has child agents write it, one per area or stack layer",
                            theme.muted,
                        ),
                    ]));
                }
                if self.is_transient() {
                    lines.push(Line::from_spans(vec![Span::styled(
                        "Save the review to keep its guide.",
                        theme.notice,
                    )]));
                }
                lines
            }
        }
    }

    /// How `guide` is titled: a layer guide by its pull request number and title when the
    /// review knows the layer, every other guide by its own title.
    pub(super) fn guide_display_title(
        &self,
        guide: &bcode_code_review_models::ReviewGuide,
    ) -> String {
        if let GuideScope::Layer { source_id } = &guide.scope
            && let Some(label) = self.layer_labels().get(source_id)
        {
            return label.display();
        }
        guide.title.clone()
    }

    /// Show the guide a stack map's layer links to: by id, or the guide of the layer whose
    /// pull request has that number.
    fn show_linked_guide(&mut self, target: &bcode_page::components::GuideTarget) {
        use bcode_page::components::GuideTarget;
        let labels = self.layer_labels();
        let found = self.guide.state.guides.iter().find(|record| {
            record.guide.archived_at_ms.is_none()
                && match target {
                    GuideTarget::Guide(id) => record.guide.guide_id == *id,
                    GuideTarget::PullRequest(number) => matches!(
                        &record.guide.scope,
                        GuideScope::Layer { source_id }
                            if labels.get(source_id).is_some_and(|label| label.number == *number)
                    ),
                }
        });
        let Some(guide_id) = found.map(|record| record.guide.guide_id.clone()) else {
            self.set_status("that layer has no guide yet", StatusSeverity::Info);
            return;
        };
        self.guide.prefer = Some(Prefer::Guide(guide_id));
        self.guide.view = None;
        self.reload_guide();
        self.set_status("showing the layer's guide", StatusSeverity::Info);
    }

    /// The trust summary row of a pages guide: how its links resolved and whether their code
    /// changed since (`links 41 · 38 ok · ◈12 · 2 changed · 1 broken`).
    fn pages_trust_row(&self) -> Option<(Line, Line)> {
        let active = self
            .guide
            .state
            .active
            .as_ref()
            .filter(|active| active.is_pages())?;
        let trust = active.link_trust();
        let theme = &self.theme;
        let mut spans = vec![
            Span::styled(format!("links {}", trust.links), theme.muted),
            Span::styled(format!(" · {} ok", trust.ok), theme.guide.badge),
            Span::styled(
                format!(" · {}{}", theme.icons.guide_verified, trust.verified),
                theme.guide.badge,
            ),
        ];
        let style = |count: usize| {
            if count > 0 {
                theme.guide.problem
            } else {
                theme.muted
            }
        };
        spans.push(Span::styled(
            format!(" · {} changed", trust.changed),
            style(trust.changed),
        ));
        spans.push(Span::styled(
            format!(" · {} broken", trust.broken),
            style(trust.broken),
        ));
        if let Some((covered, hunks)) = active.coverage.filter(|(_, hunks)| *hunks > 0) {
            spans.push(Span::styled(
                format!(" · covers {covered}/{hunks} hunks"),
                theme.muted,
            ));
        }
        Some((Line::from_spans(spans), Line::default()))
    }

    /// Show the stack layer a page's pull request link names.
    fn show_linked_layer(&mut self, number: u64, source: Option<String>) {
        let labels = self.layer_labels();
        let found = source
            .filter(|source| labels.contains_key(source))
            .or_else(|| {
                labels
                    .iter()
                    .find(|(_, label)| label.number == number)
                    .map(|(source, _)| source.clone())
            });
        let Some(source) = found else {
            self.set_status(
                format!("#{number} is not a layer of this review"),
                StatusSeverity::Info,
            );
            return;
        };
        self.show_stack_layer(Some(&source));
        self.set_status(format!("showing #{number}"), StatusSeverity::Info);
    }

    /// Select the guide entry of `section` at `anchor` (its heading's part), else the section.
    fn show_section_anchor(&mut self, section: &str, anchor: Option<&str>) {
        let Some(active) = self.guide.state.active.as_ref() else {
            return;
        };
        let part = anchor.map(|anchor| bcode_code_review_models::part_entry_id(section, anchor));
        let index = part
            .and_then(|part| active.entries.iter().position(|entry| entry.id == part))
            .or_else(|| active.entries.iter().position(|entry| entry.id == section));
        match index {
            Some(index) => self
                .guide
                .clicks
                .borrow_mut()
                .push(PanelClick::Section(index)),
            None => self.set_status("the guide has no such page", StatusSeverity::Info),
        }
    }

    /// The review's stack layers by source id: pull request number and title.
    pub(super) fn layer_labels(&self) -> crate::guide::state::LayerLabels {
        let mut labels = crate::guide::state::LayerLabels::new();
        if let Some(review) = self.review.as_ref() {
            for group in review.doc.groups() {
                if let Some(top) = group.stack.and_then(|stack| stack.stack.layers.last()) {
                    labels
                        .entry(group.source.source_id.clone())
                        .or_insert_with(|| crate::guide::state::LayerLabel {
                            number: top.number,
                            title: top.title.clone(),
                        });
                }
            }
        }
        for source in &self.sources {
            if let ReviewSourceKind::StackLayer { number, .. } = &source.kind {
                labels.entry(source.id.clone()).or_insert_with(|| {
                    crate::guide::state::LayerLabel {
                        number: *number,
                        title: String::new(),
                    }
                });
            }
        }
        labels
    }

    /// The guide panel's title and status.
    pub(super) fn guide_titles(&self) -> (String, String) {
        let Some(active) = self.guide.state.active.as_ref() else {
            return ("Guide".to_owned(), String::new());
        };
        let icons = &self.theme.icons;
        let counts = active.counts();
        if active.is_pages() {
            let trust = active.link_trust();
            let status = format!(
                "{}{}/{}  links {} · {} ok · {}{} · {} changed · {} broken",
                icons.viewed,
                counts.reviewed,
                counts.sections,
                trust.links,
                trust.ok,
                icons.guide_verified,
                trust.verified,
                trust.changed,
                trust.broken,
            );
            return (
                format!(
                    "Guide · v{} · {}",
                    active.version.version,
                    self.guide_display_title(&active.guide)
                ),
                status,
            );
        }
        let mut status = format!(
            "{}{}/{}  {}{}/{}",
            icons.viewed,
            counts.reviewed,
            counts.sections,
            icons.guide_verified,
            counts.verified,
            counts.citations
        );
        if counts.stale > 0 {
            let _ = write!(status, "  {}{}", icons.guide_stale, counts.stale);
        }
        (
            format!(
                "Guide · v{} · {}",
                active.version.version,
                self.guide_display_title(&active.guide)
            ),
            status,
        )
    }

    // ----------------------------------------------------------------------------------------
    // Navigation
    // ----------------------------------------------------------------------------------------

    /// The document file a citation cites, when the review shows it.
    fn guide_file(&self, target: &CiteTarget) -> Option<FileRef> {
        if target.relation == CitationRelation::OutsideReview {
            return None;
        }
        let review = self.review.as_ref()?;
        review
            .doc
            .file_keys()
            .find(|file| {
                file.path == target.path
                    && target.source_id.as_ref().is_some_and(|source| {
                        guide_file_selector(&review.doc, file).as_ref() == Some(source)
                    })
            })
            .cloned()
    }

    /// Move the document to `target`: its first line, revealing a hidden gap first; or the
    /// file's header while it loads, moving on once it has. Returns whether the document has
    /// the file at all.
    fn guide_move(&mut self, file: &FileRef, target: &CiteTarget) -> bool {
        let Some(review) = self.review.as_mut() else {
            return false;
        };
        let key = ItemKey::Line {
            file: file.clone(),
            side: target.side,
            line: target.lines.start,
        };
        let loaded = !matches!(
            review.doc.load_state(file),
            Some(FileLoad::Unloaded | FileLoad::Loading) | None
        );
        if review.doc.index_of(&key).is_none()
            && loaded
            && review
                .doc
                .reveal_lines(file, target.lines.start, target.lines.end)
        {
            review.note_splices();
        }
        if review.doc.jump_to(&key).is_none() {
            return false;
        }
        annotate::jump_to_annotation(review, &key);
        self.guide.state.pending =
            (review.doc.index_of(&key).is_none() && !loaded).then(|| target.clone());
        true
    }

    /// Go to `target`, remembering where the cursor was: in the document when it shows the
    /// file, else in the context peek.
    fn guide_jump(&mut self, target: &CiteTarget, host: &UiContext) {
        if let Some(cursor) = self
            .review
            .as_ref()
            .and_then(|review| review.cursor.clone())
        {
            self.guide.state.push_jump(cursor);
        }
        self.guide.state.engaged = true;
        self.guide.stepped = true;
        self.guide.state.bump();
        if let Some(file) = self.guide_file(target)
            && self.guide_move(&file, target)
        {
            self.guide.peek = None;
            self.focus_document_for_guide();
            return;
        }
        self.open_peek(target, host);
    }

    /// Keyboard focus stays where it is, except that the document takes it from the composer
    /// or search when a guide jump moves it.
    const fn focus_document_for_guide(&mut self) {
        if matches!(self.focus, Focus::Composer | Focus::Search) {
            self.focus = Focus::Review;
        }
    }

    /// The revision and lines a peek of `target` shows: where the lines moved to at the source's
    /// current revision, or the lines as cited at the revision they were cited at (also when the
    /// source is no longer in the review).
    fn peek_place(&self, target: &CiteTarget) -> (RevisionRef, ReviewLineInterval) {
        let current = self
            .review
            .as_ref()
            .filter(|_| target.moved())
            .and_then(|review| {
                let id = target.source_id.as_deref()?;
                review
                    .doc
                    .groups()
                    .find(|group| !group.hidden && !group.alternate && group.key.selector() == id)
                    .map(|group| match target.side {
                        ReviewLineSide::New => group.source.head.clone(),
                        ReviewLineSide::Old => group.source.base.clone(),
                    })
            });
        current.map_or_else(
            || (target.revision.clone(), target.cited),
            |revision| (revision, target.lines),
        )
    }

    /// Show cited code outside the review read-only in the document's place.
    fn open_peek(&mut self, target: &CiteTarget, host: &UiContext) {
        let relation = match target.relation {
            CitationRelation::OutsideReview => "unchanged · outside this review",
            _ => "not shown in this review",
        };
        let (revision, lines) = self.peek_place(target);
        self.guide.peek = Some(Peek {
            citation: target.citation.clone(),
            title: format!("{}:{}-{} · {relation}", target.path, lines.start, lines.end),
            lines: (lines.start, lines.end),
            content: None,
            scroll: 0,
        });
        let data = self.services.data();
        let services = self.services.clone();
        let repo = self.repo_path.clone();
        let inbox = self.inbox.clone();
        let citation = target.citation.clone();
        let path = target.path.clone();
        let workspace = self
            .workspace
            .as_ref()
            .map(|w| w.sources.clone())
            .unwrap_or_default();
        let heads = self
            .guide
            .state
            .active
            .as_ref()
            .map(|g| g.version.heads.clone())
            .unwrap_or_default();
        host.spawn(Box::pin(async move {
            let result = services
                .blocking(move || {
                    Ok(bcode_code_review::guide::sources::restore_objects(
                        &data, &repo, &workspace, &heads,
                    )
                    .map_err(|e| e.to_string())
                    .and_then(|()| {
                        bcode_code_review::guide::cite::read_file(&data, &repo, &revision, &path)
                    })
                    .and_then(|lines| {
                        lines.ok_or_else(|| format!("{path} is not in the repository there"))
                    }))
                })
                .await
                .unwrap_or_else(|error| Err(error.message));
            inbox.push(Message::Peek { citation, result });
        }));
    }

    /// Close the peek. Returns whether it was open.
    fn close_peek(&mut self) -> bool {
        self.guide.peek.take().is_some()
    }

    /// Move once a file a guide jump waits for has loaded.
    pub(super) fn retry_guide_jump(&mut self) -> bool {
        let Some(target) = self.guide.state.pending.clone() else {
            return false;
        };
        let Some(file) = self.guide_file(&target) else {
            self.guide.state.pending = None;
            return false;
        };
        let loading = self.review.as_ref().is_some_and(|review| {
            matches!(
                review.doc.load_state(&file),
                Some(FileLoad::Unloaded | FileLoad::Loading)
            )
        });
        if loading {
            return false;
        }
        self.guide.state.pending = None;
        self.guide_move(&file, &target)
    }

    /// Go to `path` (at `line`) in the review, from a file link of an HTML section body.
    fn guide_open_file(&mut self, path: &str, line: Option<u32>, host: &UiContext) {
        let linked = line;
        let line = line.unwrap_or(1).max(1);
        let lines = ReviewLineInterval {
            start: line,
            end: line,
        };
        let file = self.review.as_ref().and_then(|review| {
            review
                .doc
                .file_keys()
                .find(|file| file.path == path)
                .cloned()
        });
        let Some(file) = file else {
            self.set_status(
                format!("{path} is not in this review"),
                StatusSeverity::Info,
            );
            return;
        };
        let target = CiteTarget {
            citation: String::new(),
            source_id: None,
            path: path.to_owned(),
            side: ReviewLineSide::New,
            lines,
            relation: CitationRelation::InReview,
            revision: RevisionRef::WorkingTree,
            cited: lines,
        };
        if let Some(cursor) = self
            .review
            .as_ref()
            .and_then(|review| review.cursor.clone())
        {
            self.guide.state.push_jump(cursor);
        }
        let _ = host;
        if self.guide_move(&file, &target) {
            self.guide.peek = None;
            self.lift_file_line(path, linked);
            self.focus_document_for_guide();
        }
    }

    /// Select section `entry` and show its citation at `cite` (when it has one).
    pub(super) fn guide_show(&mut self, entry: usize, cite: Option<usize>, host: &UiContext) {
        let Some(active) = self.guide.state.active.as_mut() else {
            return;
        };
        if active.select(entry) {
            self.guide.scroll.set(0);
        }
        let id = cite.and_then(|cite| {
            active
                .current()
                .and_then(|entry| entry.citations.get(cite).cloned())
        });
        active.cite = id.as_ref().and(cite);
        let target = id.and_then(|id| active.target(&id));
        self.lift_citation();
        self.guide.state.engaged = true;
        self.guide.state.bump();
        if let Some(target) = target {
            self.guide_jump(&target, host);
        }
    }

    /// `guide_next` / `guide_previous`: the current section's next (previous) citation, else
    /// the next (previous) section and its first citation.
    pub(super) fn guide_step(&mut self, forward: bool, host: &UiContext) -> Action {
        let Some(active) = self.guide.state.active.as_ref() else {
            self.no_guide();
            return Action::Redraw;
        };
        if active.is_pages() {
            return self.guide_step_page(forward, host);
        }
        let count = active.current().map_or(0, |entry| entry.citations.len());
        let within = match (forward, active.cite) {
            (true, None) if count > 0 && self.guide.state.engaged => Some(0),
            (true, Some(cite)) if cite + 1 < count => Some(cite + 1),
            (false, Some(cite)) if cite > 0 => Some(cite - 1),
            _ => None,
        };
        let selected = active.selected;
        if let Some(cite) = within {
            self.guide_show(selected, Some(cite), host);
            return Action::Redraw;
        }
        if !self.guide.state.engaged && forward {
            // The first step shows where the guide starts.
            self.guide_show(selected, (count > 0).then_some(0), host);
            return Action::Redraw;
        }
        let next = if forward {
            selected + 1
        } else if let Some(previous) = selected.checked_sub(1) {
            previous
        } else {
            self.set_status("start of the guide", StatusSeverity::Info);
            return Action::Redraw;
        };
        let Some(entry) = active.entries.get(next) else {
            self.set_status("end of the guide", StatusSeverity::Info);
            return Action::Redraw;
        };
        let cite = (!entry.citations.is_empty()).then_some(0);
        self.guide_show(next, cite, host);
        Action::Redraw
    }

    /// `guide_next` / `guide_previous` in a pages guide: the next (previous) page. Headings
    /// are entries within their page, selected from the outline; stepping back from one shows
    /// the top of its page.
    fn guide_step_page(&mut self, forward: bool, host: &UiContext) -> Action {
        let Some(active) = self.guide.state.active.as_ref() else {
            return Action::Redraw;
        };
        let selected = active.selected.min(active.entries.len().saturating_sub(1));
        let page_of = |index: usize| {
            active.entries[..=index]
                .iter()
                .rposition(|entry| entry.part.is_none())
                .unwrap_or(0)
        };
        if active.entries.is_empty() {
            return Action::Redraw;
        }
        let current = page_of(selected);
        let target = if !self.guide.state.engaged && forward {
            // The first step shows where the guide starts.
            Some(current)
        } else if forward {
            active.entries[current + 1..]
                .iter()
                .position(|entry| entry.part.is_none())
                .map(|offset| current + 1 + offset)
        } else if selected != current {
            Some(current)
        } else {
            current.checked_sub(1).map(page_of)
        };
        match target {
            Some(index) => self.guide_show(index, None, host),
            None => self.set_status(
                if forward {
                    "end of the guide"
                } else {
                    "start of the guide"
                },
                StatusSeverity::Info,
            ),
        }
        Action::Redraw
    }

    /// `guide_next_unreviewed`: the next written section not reviewed, after the current one.
    pub(super) fn guide_next_unreviewed(&mut self, host: &UiContext) -> Action {
        let Some(active) = self.guide.state.active.as_ref() else {
            self.no_guide();
            return Action::Redraw;
        };
        let total = active.entries.len();
        let found = (1..=total)
            .map(|offset| (active.selected + offset) % total.max(1))
            .find(|index| {
                let entry = &active.entries[*index];
                entry.state != bcode_code_review_models::SectionState::Planned
                    && !active.reviewed(&entry.id)
            });
        let Some(index) = found else {
            self.set_status("every section is reviewed", StatusSeverity::Info);
            return Action::Redraw;
        };
        let cite = (!active.entries[index].citations.is_empty()).then_some(0);
        self.guide_show(index, cite, host);
        Action::Redraw
    }

    /// `guide_at_line`: show the section citing the line at the cursor.
    fn guide_at_line(&mut self) -> Action {
        let Some(active) = self.guide.state.active.as_ref() else {
            self.no_guide();
            return Action::Redraw;
        };
        let line =
            self.review
                .as_ref()
                .and_then(|review| match review.doc.item(review.cursor_index)? {
                    ReviewItem::Line(line) => {
                        let (side, number) = line.key_side();
                        Some((line.file.clone(), side, number))
                    }
                    ReviewItem::LinePair(pair) => pair
                        .new
                        .as_ref()
                        .map(|side| (ReviewLineSide::New, side.line))
                        .or_else(|| {
                            pair.old
                                .as_ref()
                                .map(|side| (ReviewLineSide::Old, side.line))
                        })
                        .map(|(side, number)| (pair.file.clone(), side, number)),
                    _ => None,
                });
        let Some((file, side, number)) = line else {
            self.set_status("move to a line to see its section", StatusSeverity::Info);
            return Action::Redraw;
        };
        let Some(selector) = self
            .review
            .as_ref()
            .and_then(|r| guide_file_selector(&r.doc, &file))
        else {
            return Action::Redraw;
        };
        let found = active
            .citations_at(&selector, &file.path, side, number)
            .into_iter()
            .find_map(|id| {
                let entry = active.entry_citing(id)?;
                let cite = active.entries[entry]
                    .citations
                    .iter()
                    .position(|cited| cited == id);
                Some((entry, cite))
            });
        let Some((entry, cite)) = found else {
            self.set_status(
                "no section of the guide cites this line",
                StatusSeverity::Info,
            );
            return Action::Redraw;
        };
        self.focus_guide_section(entry, cite);
        Action::Redraw
    }

    /// Select section `entry` (at citation `cite`) and show it in the panel, without moving
    /// the document.
    pub(super) fn focus_guide_section(&mut self, entry: usize, cite: Option<usize>) {
        let Some(active) = self.guide.state.active.as_mut() else {
            return;
        };
        if active.select(entry) {
            self.guide.scroll.set(0);
        }
        active.cite = cite;
        self.guide.state.engaged = true;
        self.guide.state.bump();
        self.lift_citation();
        if !self.panels.guide_open {
            self.panels.show_guide();
            self.persist_panels();
        }
    }

    /// A click on badge `number` in the diff: show the section citing it.
    pub(super) fn guide_badge_click(&mut self, number: u16) {
        let found = self.guide.state.active.as_ref().and_then(|active| {
            let id = active.citation_numbered(number)?;
            let entry = active.entry_citing(id)?;
            let cite = active.entries[entry]
                .citations
                .iter()
                .position(|cited| cited == id);
            Some((entry, cite))
        });
        if let Some((entry, cite)) = found {
            self.focus_guide_section(entry, cite);
        }
    }

    /// `guide_back`: close the peek, else go back to where the last guide jump left.
    fn guide_back(&mut self) -> Action {
        if self.close_peek() {
            return Action::Redraw;
        }
        let Some(key) = self.guide.state.jumps.pop() else {
            self.set_status("no guide jump to go back from", StatusSeverity::Info);
            return Action::Redraw;
        };
        if let Some(review) = self.review.as_mut() {
            annotate::jump_to_annotation(review, &key);
        }
        Action::Redraw
    }

    pub(super) fn no_guide(&mut self) {
        let message = match &self.guide.state.load {
            GuideLoad::Idle | GuideLoad::Loading => "reading the guide…".to_owned(),
            GuideLoad::Failed(error) => format!("the guide could not be read: {error}"),
            GuideLoad::Ready => "no guide for this review yet".to_owned(),
        };
        self.set_status(message, StatusSeverity::Info);
    }

    /// `guide_toggle`: open and focus the panel, focus it when open elsewhere, or close it.
    fn guide_toggle(&mut self) -> Action {
        if !self.panels.guide_open {
            self.panels.show_guide();
            self.focus = Focus::Guide;
            self.guide.state.engaged = true;
            self.guide.state.bump();
        } else if self.focus != Focus::Guide {
            self.focus = Focus::Guide;
            // Focused from the keyboard, a minimized panel is restored.
            self.panels.show_guide();
        } else {
            self.panels.toggle_guide();
            self.focus = Focus::Review;
        }
        self.persist_panels();
        Action::Redraw
    }

    /// The review's guide actions (keys that work from every pane). `None` for other actions.
    pub(super) fn guide_action(&mut self, action: &str, host: &UiContext) -> Option<Action> {
        if let Some(done) = self.guide_share_action(action, host) {
            return Some(done);
        }
        Some(match action {
            "guide_toggle" => self.guide_toggle(),
            "guide_next" => self.guide_step(true, host),
            "guide_previous" => self.guide_step(false, host),
            "guide_next_unreviewed" => self.guide_next_unreviewed(host),
            "guide_at_line" => self.guide_at_line(),
            "guide_back" => self.guide_back(),
            "guide_walkthrough" => {
                self.walk_me_through(true);
                Action::Redraw
            }
            "guide_walkthrough_directions" => {
                self.walk_me_through(false);
                Action::Redraw
            }
            "guide_refresh_all" => self.guide_refresh(true, host),
            "guide_since" => self.guide_since(host),
            "guide_fan_out_start" => self.guide_fan_out_key(host),
            "guide_fan_out_stop" => self.stop_fan_out(host),
            "guide_fan_out_continue_start" => self.continue_fan_out(host),
            "guide_versions_list" => self.open_guide_versions(),
            _ => return None,
        })
    }

    /// Keys while the peek is open in the document's place: scrolling and leaving it; the
    /// guide's own keys keep working. `None` for keys it leaves to the review.
    pub(super) fn peek_key(&mut self, stroke: KeyStroke, host: &UiContext) -> Option<Action> {
        let peek = self.guide.peek.as_mut()?;
        let action = host.keymap_action(super::SCOPE, stroke)?;
        let action = action.strip_prefix("bcode.code_review.").unwrap_or(&action);
        let rows = |peek: &mut Peek, delta: i64| {
            peek.scroll = if delta < 0 {
                peek.scroll
                    .saturating_sub(u32::try_from(-delta).unwrap_or(0))
            } else {
                peek.scroll
                    .saturating_add(u32::try_from(delta).unwrap_or(0))
            };
        };
        match action {
            "exit" | "guide_back" => {
                self.close_peek();
            }
            "down" => rows(peek, 1),
            "up" => rows(peek, -1),
            "half_page_down" | "page_down" => rows(peek, 10),
            "half_page_up" | "page_up" => rows(peek, -10),
            action if action.starts_with("guide_") => return None,
            _ => return Some(Action::None),
        }
        Some(Action::Redraw)
    }

    /// Keys of the guide panel. `None` for keys the panel does not use.
    pub(super) fn guide_key(&mut self, stroke: KeyStroke, host: &UiContext) -> Option<Action> {
        if let Some(answered) = self.fan_out_permission_key(stroke, host) {
            return Some(answered);
        }
        let action = host.keymap_action(GUIDE_SCOPE, stroke)?;
        let action = action.strip_prefix("bcode.code_review.").unwrap_or(&action);
        if action == "guide_leave" {
            if !self.decline_fan_out() && !self.panels.restore_maximized() {
                self.focus = Focus::Review;
            }
            return Some(Action::Redraw);
        }
        match action {
            "guide_fan_out" => return Some(self.guide_fan_out_key(host)),
            "guide_open" if self.guide.fan_out_confirming() => {
                return Some(self.guide_fan_out_key(host));
            }
            "guide_fan_out_cancel" => return Some(self.stop_fan_out(host)),
            "guide_fan_out_continue" => return Some(self.continue_fan_out(host)),
            "guide_open" if self.open_layer_link() => return Some(Action::Redraw),
            _ => {}
        }
        if self.guide.state.active.is_none() {
            if action == "guide_open" && self.guide.state.load == GuideLoad::Ready {
                if self.comparing.active() {
                    self.guide_since(host);
                } else {
                    self.walk_me_through(true);
                }
            } else {
                self.no_guide();
            }
            return Some(Action::Redraw);
        }
        let action = if action == "guide_unreviewed" {
            "guide_next_unreviewed"
        } else {
            action
        };
        if self.guide_review_key(action, host).is_some() {
            return Some(Action::Redraw);
        }
        match action {
            "guide_down" | "guide_up" => self.guide_select_row(action == "guide_down"),
            "guide_open" => {
                let (selected, cite) = self.guide_current_first_cite();
                self.guide_show(selected, cite, host);
            }
            "guide_fold" => self.guide_fold(),
            "guide_cite_next" | "guide_cite_previous" => {
                self.guide_cite(action == "guide_cite_next", host);
            }
            "guide_copy" => self.guide_copy_markdown(true),
            "guide_refresh" => return Some(self.guide_refresh(false, host)),
            "guide_refresh_stale" => return Some(self.guide_refresh(true, host)),
            "guide_versions" => return Some(self.open_guide_versions()),
            _ => return Some(Action::None),
        }
        Some(Action::Redraw)
    }

    /// The current section and its first citation, when it has one.
    fn guide_current_first_cite(&self) -> (usize, Option<usize>) {
        self.guide
            .state
            .active
            .as_ref()
            .map_or((0, None), |active| {
                let cite = active
                    .current()
                    .is_some_and(|entry| !entry.citations.is_empty())
                    .then_some(0);
                (active.selected, cite)
            })
    }

    /// Move the panel's selection to the next (previous) outline row shown, without moving the
    /// document.
    fn guide_select_row(&mut self, forward: bool) {
        let rows: Vec<usize> = self
            .guide
            .model
            .outline
            .iter()
            .map(|row| row.entry)
            .collect();
        let Some(active) = self.guide.state.active.as_mut() else {
            return;
        };
        let position = rows.iter().position(|entry| *entry == active.selected);
        let next = match (position, forward) {
            (Some(at), true) => rows.get(at + 1).copied(),
            (Some(at), false) => at.checked_sub(1).and_then(|at| rows.get(at).copied()),
            (None, _) => rows.first().copied(),
        };
        if let Some(entry) = next
            && active.select(entry)
        {
            self.guide.scroll.set(0);
            self.guide.state.engaged = true;
            self.guide.state.bump();
        }
    }

    /// Fold or unfold the current section's children.
    fn guide_fold(&mut self) {
        let Some(entry) = self
            .guide
            .state
            .active
            .as_ref()
            .and_then(|active| active.current())
            .filter(|entry| entry.has_children)
            .map(|entry| entry.id.clone())
        else {
            return;
        };
        if !self.guide.folded.remove(&entry) {
            self.guide.folded.insert(entry);
        }
        self.guide.state.bump();
    }

    /// The current section's next (previous) citation, wrapping around.
    fn guide_cite(&mut self, forward: bool, host: &UiContext) {
        let Some(active) = self.guide.state.active.as_ref() else {
            return;
        };
        let count = active.current().map_or(0, |entry| entry.citations.len());
        if count == 0 {
            self.set_status("this section cites no code", StatusSeverity::Info);
            return;
        }
        let cite = match (active.cite, forward) {
            (None, true) => 0,
            (None, false) => count - 1,
            (Some(cite), true) => (cite + 1) % count,
            (Some(cite), false) => (cite + count - 1) % count,
        };
        let selected = active.selected;
        self.guide_show(selected, Some(cite), host);
    }

    /// Keep the outline and section split as dragged with the review's presentation state.
    fn keep_guide_split(&mut self) {
        let share = panel::split_share(
            &self.guide.split.borrow(),
            bcode_code_review_models::PANEL_SHARE_SCALE,
        );
        if let Some(share) = share
            && self.panels.set_guide_outline_share(share)
        {
            self.persist_panels();
        }
    }

    /// Keys of an HTML body that takes input: `esc` gives the keys back to the guide, `tab` /
    /// `shift+tab` move the body's focus, and keys a page understands go to it. `None` when no
    /// body has the keys, or for keys the body leaves to the guide.
    pub(super) fn guide_page_key(&self, stroke: KeyStroke, host: &UiContext) -> Option<Action> {
        let (key, _) = self.guide.html.focused()?;
        let runner = self.guide_layout_runner();
        let spawn = |task| runner.run(task);
        let plain = stroke.modifiers.is_empty();
        match stroke.key {
            KeyCode::Escape => {
                self.guide.html.focus(None);
                return Some(Action::Redraw);
            }
            KeyCode::Tab if plain => {
                self.guide.html.step_focus(false, &spawn);
                return Some(Action::Redraw);
            }
            KeyCode::Tab if stroke.modifiers.shift => {
                self.guide.html.step_focus(true, &spawn);
                return Some(Action::Redraw);
            }
            _ => {}
        }
        // Scrolling the section keeps working unless a text field takes the keys.
        if !self.guide.html.typing()
            && host
                .keymap_action(GUIDE_SCOPE, stroke)
                .is_some_and(|action| action.contains("page") || action.contains("scroll"))
        {
            return None;
        }
        let event = bcode_page_engine::live::dom_key(stroke)?;
        self.guide.html.input(key, event, &spawn);
        Some(Action::None)
    }

    /// A paste while an HTML body takes input goes to it as text. Returns whether it did.
    pub(super) fn guide_page_paste(&self, text: &str) -> bool {
        let Some((key, _)) = self.guide.html.focused() else {
            return false;
        };
        let runner = self.guide_layout_runner();
        self.guide.html.input(
            key,
            bmux_html_models::InputEvent::Text {
                text: text.to_owned(),
            },
            &|task| runner.run(task),
        );
        true
    }

    /// Act on what the user's input activated in HTML bodies: citations drive the diff, files
    /// open, web links open in the browser, and messages go to the review assistant. Returns
    /// whether anything happened.
    pub(super) fn apply_guide_activations(&mut self, host: &UiContext) -> bool {
        let activations = self.guide.html.take_activations();
        if activations.is_empty() {
            return false;
        }
        for activation in activations {
            match activation {
                GuideActivation::Link(BodyLink::Citation(id)) => {
                    self.guide
                        .clicks
                        .borrow_mut()
                        .push(PanelClick::Citation(id));
                }
                GuideActivation::Link(BodyLink::File(path, line)) => {
                    self.guide
                        .clicks
                        .borrow_mut()
                        .push(PanelClick::File(path, line));
                }
                GuideActivation::Link(BodyLink::Web(url)) => {
                    self.guide.clicks.borrow_mut().push(PanelClick::Web(url));
                }
                GuideActivation::Link(BodyLink::Guide(target)) => {
                    self.guide
                        .clicks
                        .borrow_mut()
                        .push(PanelClick::Guide(target));
                }
                GuideActivation::Link(BodyLink::Layer(number, source)) => {
                    self.guide
                        .clicks
                        .borrow_mut()
                        .push(PanelClick::Layer(number, source));
                }
                GuideActivation::Link(BodyLink::Section(section, anchor)) => {
                    self.guide
                        .clicks
                        .borrow_mut()
                        .push(PanelClick::SectionAnchor(section, anchor));
                }
                GuideActivation::Message(message) => {
                    self.link
                        .requests
                        .push(crate::assistant::LinkRequest::Message {
                            text: message.text,
                            send: true,
                        });
                    self.set_status(
                        format!("{} sent a message to the assistant", message.title),
                        StatusSeverity::Info,
                    );
                }
                GuideActivation::Notice(text) => self.set_status(text, StatusSeverity::Info),
            }
        }
        self.after_guide_event(host);
        true
    }

    /// Apply the clicks the panel collected.
    pub(super) fn after_guide_event(&mut self, host: &UiContext) -> bool {
        self.keep_guide_split();
        let clicks: Vec<PanelClick> = self.guide.clicks.borrow_mut().drain(..).collect();
        let changed = !clicks.is_empty();
        for click in clicks {
            self.focus = Focus::Guide;
            if matches!(
                click,
                PanelClick::Section(_) | PanelClick::Previous | PanelClick::Next
            ) {
                // Moving to another section gives the keys back to the guide.
                self.guide.html.focus(None);
            }
            match click {
                PanelClick::Section(entry) => {
                    let cite = self.guide.state.active.as_ref().and_then(|active| {
                        active
                            .entries
                            .get(entry)
                            .is_some_and(|entry| !entry.citations.is_empty())
                            .then_some(0)
                    });
                    self.guide_show(entry, cite, host);
                }
                PanelClick::Citation(id) => {
                    let found = self.guide.state.active.as_ref().and_then(|active| {
                        let cite = active
                            .current()?
                            .citations
                            .iter()
                            .position(|cited| *cited == id)?;
                        Some((active.selected, cite))
                    });
                    if let Some((entry, cite)) = found {
                        self.guide_show(entry, Some(cite), host);
                    }
                }
                PanelClick::Page { key, event } => {
                    let runner = self.guide_layout_runner();
                    self.guide.html.focus(Some(key.clone()));
                    self.guide.html.input(key, event, &|task| runner.run(task));
                }
                PanelClick::File(path, line) => self.guide_open_file(&path, line, host),
                PanelClick::Guide(target) => self.show_linked_guide(&target),
                PanelClick::Layer(number, source) => self.show_linked_layer(number, source),
                PanelClick::SectionAnchor(section, anchor) => {
                    self.show_section_anchor(&section, anchor.as_deref());
                }
                PanelClick::Web(url) => {
                    if let Err(error) = host.host().open_external(&url) {
                        self.set_status(
                            format!("Could not open {url}: {}", error.message),
                            StatusSeverity::Warning,
                        );
                    }
                }
                PanelClick::Previous | PanelClick::Next
                    if self
                        .guide
                        .state
                        .active
                        .as_ref()
                        .is_some_and(crate::guide::ActiveGuide::is_pages) =>
                {
                    self.guide.state.engaged = true;
                    self.guide_step_page(click == PanelClick::Next, host);
                }
                PanelClick::Previous | PanelClick::Next => {
                    let forward = click == PanelClick::Next;
                    let next = self.guide.state.active.as_ref().and_then(|active| {
                        let index = if forward {
                            active.selected + 1
                        } else {
                            active.selected.checked_sub(1)?
                        };
                        let entry = active.entries.get(index)?;
                        Some((index, (!entry.citations.is_empty()).then_some(0)))
                    });
                    if let Some((index, cite)) = next {
                        self.guide_show(index, cite, host);
                    }
                }
            }
        }
        changed
    }
}

#[cfg(test)]
mod choose_tests {
    use super::*;

    fn record(id: &str, scope: GuideScope) -> GuideRecord {
        GuideRecord {
            guide: bcode_code_review_models::ReviewGuide {
                guide_id: id.to_owned(),
                review_key: "r".to_owned(),
                scope,
                parent_guide_id: None,
                title: id.to_owned(),
                current_version: 1,
                created_at_ms: 0,
                updated_at_ms: 0,
                archived_at_ms: None,
            },
            revision: 0,
        }
    }

    /// Layer guides were written last, so a list ordered by last change starts with them.
    fn guides() -> Vec<GuideRecord> {
        vec![
            record(
                "layer-7",
                GuideScope::Layer {
                    source_id: "source-7".to_owned(),
                },
            ),
            record(
                "layer-27",
                GuideScope::Layer {
                    source_id: "source-27".to_owned(),
                },
            ),
            record("stack", GuideScope::Stack { layers: Vec::new() }),
        ]
    }

    fn chosen(context: &GuideContext, preferred: Option<&str>) -> String {
        choose_guide(&guides(), preferred, false, context)
            .expect("a guide")
            .guide
            .guide_id
    }

    #[test]
    fn the_guide_of_what_the_review_shows_opens() {
        assert_eq!(
            chosen(&GuideContext::Stack, None),
            "stack",
            "the whole stack opens its stack guide, not the last layer guide written"
        );
        assert_eq!(
            chosen(&GuideContext::Layer("source-7".to_owned()), None),
            "layer-7"
        );
        assert_eq!(
            chosen(&GuideContext::Layer("source-3".to_owned()), None),
            "stack",
            "a layer without a guide shows its stack guide"
        );
        assert_eq!(chosen(&GuideContext::Review, None), "stack");
        assert_eq!(
            chosen(&GuideContext::Stack, Some("layer-27")),
            "layer-27",
            "the guide the reviewer is on stays"
        );
        assert_eq!(
            choose_guide(&guides(), None, true, &GuideContext::Stack)
                .unwrap()
                .guide
                .guide_id,
            "layer-7",
            "newest asks for the most recently changed"
        );
    }
}
