//! A review's guides as the screen shows them.
//!
//! The version shown is read whole from the store (bounded by the guide document limits) and
//! flattened once into [`SectionEntry`] rows in reading order, with outline numbers (`3.1`) and
//! citation badge numbers (`[1]`, `[2]`, in first-use order). Everything the panel, the diff
//! markers, and navigation need is answered from that snapshot.

use bcode_code_review::document::ItemKey;
use bcode_code_review::guide::freshness::GuideFreshness;
use bcode_code_review_models::{
    Citation, CitationRelation, Freshness, GuideRecord, GuideSectionMark, GuideStatus, GuideThread,
    GuideThreadStatus, GuideVersion, GuideVersionRecord, GuideVersionSummary, ReviewGuide,
    ReviewLineInterval, ReviewLineSide, RevisionRef, SECTION_PART_SEPARATOR, Section, SectionKind,
    SectionState, Verification,
};
use std::collections::{BTreeMap, BTreeSet};

/// Guide jumps remembered for jumping back.
pub const MAX_JUMPS: usize = 64;

/// Where loading the review's guides stands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum GuideLoad {
    /// Not asked for yet.
    #[default]
    Idle,
    /// Reading.
    Loading,
    /// Read (the review may have no guide).
    Ready,
    /// Reading failed.
    Failed(String),
}

/// What one load read.
#[derive(Debug, Clone)]
pub struct GuideLoaded {
    /// The review's guides, most recently changed first.
    pub guides: Vec<GuideRecord>,
    /// The guide shown and its version.
    pub active: Option<(GuideRecord, GuideVersionRecord)>,
    /// The guide's reviewed sections.
    pub marks: Vec<GuideSectionMark>,
    /// Whether its citations still match the review, when that could be told.
    pub freshness: Option<GuideFreshness>,
    /// The ask threads about the version shown, oldest first.
    pub threads: Vec<GuideThread>,
    /// The versions of the guide shown, oldest first.
    pub versions: Vec<GuideVersionSummary>,
    /// The pages attached to the version shown, for a pages guide.
    pub pages: Vec<bcode_code_review_models::GuidePage>,
    /// For a pages guide, the changed hunks its links cover and the hunks examined, when that
    /// could be told.
    pub coverage: Option<(usize, usize)>,
}

/// Keys the guide's banners name (empty when unbound).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuideKeys {
    /// Refresh the current section.
    pub refresh: String,
    /// Refresh every stale section.
    pub refresh_stale: String,
    /// The versions picker.
    pub versions: String,
}

/// One section of the version shown, in reading order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionEntry {
    /// Section id.
    pub id: String,
    /// Outline number (`3.1`).
    pub number: String,
    /// Nesting depth (top-level sections are 0).
    pub depth: u16,
    /// Title.
    pub title: String,
    /// What it is.
    pub kind: SectionKind,
    /// Whether it is written.
    pub state: SectionState,
    /// Citation ids it uses (its own and its findings'), first use first.
    pub citations: Vec<String>,
    /// Whether it has child sections (or parts).
    pub has_children: bool,
    /// The part of its section's HTML body it is (`overview` of `s1#overview`), when it is one.
    pub part: Option<String>,
}

/// How a stack layer is named: its pull request number and title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerLabel {
    /// Pull request number.
    pub number: u64,
    /// Pull request title (empty when unknown).
    pub title: String,
}

impl LayerLabel {
    /// `#102 Add the parser`, or `#102` without a title.
    #[must_use]
    pub fn display(&self) -> String {
        if self.title.trim().is_empty() {
            format!("#{}", self.number)
        } else {
            format!("#{} {}", self.number, self.title.trim())
        }
    }
}

/// Stack layers by source id.
pub type LayerLabels = BTreeMap<String, LayerLabel>;

/// A cited range the screen moves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiteTarget {
    /// The citation.
    pub citation: String,
    /// Source cited, when one is.
    pub source_id: Option<String>,
    /// Repository-relative path.
    pub path: String,
    /// Side.
    pub side: ReviewLineSide,
    /// Lines in the review as it is now: the cited lines, or where they moved to.
    pub lines: ReviewLineInterval,
    /// How the range relates to the review.
    pub relation: CitationRelation,
    /// The revision it was cited at.
    pub revision: RevisionRef,
    /// The lines as cited, at [`Self::revision`].
    pub cited: ReviewLineInterval,
}

impl CiteTarget {
    /// Whether the cited lines have moved since the citation was written (so [`Self::lines`]
    /// number the source's current revision, not [`Self::revision`]).
    #[must_use]
    pub fn moved(&self) -> bool {
        self.lines != self.cited
    }
}

impl CiteTarget {
    /// The target of `citation`, at the lines it has moved to when its freshness says so.
    #[must_use]
    pub fn of(citation: &Citation, freshness: Option<&Freshness>) -> Self {
        let lines = match freshness {
            Some(Freshness::Moved { lines }) => (*lines).clone(),
            _ => citation.lines.clone(),
        };
        Self {
            citation: citation.id.clone(),
            source_id: citation.source_id.clone(),
            path: citation.path.clone(),
            side: citation.side,
            lines,
            relation: citation.relation,
            revision: citation.revision.clone(),
            cited: citation.lines.clone(),
        }
    }
}

/// Counts shown in the panel's title.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GuideCounts {
    /// Sections reviewed.
    pub reviewed: usize,
    /// Sections.
    pub sections: usize,
    /// Citations verified.
    pub verified: usize,
    /// Citations.
    pub citations: usize,
    /// Sections whose code changed since they were written.
    pub stale: usize,
}

/// The guide shown: one version, flattened.
#[derive(Debug, Clone)]
pub struct ActiveGuide {
    /// The guide.
    pub guide: ReviewGuide,
    /// The version shown.
    pub version: GuideVersion,
    /// Reviewed sections, by section id.
    pub marks: BTreeMap<String, GuideSectionMark>,
    /// Citation freshness, by citation id (empty when it could not be told).
    pub freshness: BTreeMap<String, Freshness>,
    /// Sections whose code changed since they were written.
    pub stale: BTreeSet<String>,
    /// Sections in reading order.
    pub entries: Vec<SectionEntry>,
    /// Badge numbers of citations, by id, in first-use order.
    pub numbers: BTreeMap<String, u16>,
    /// The section the reviewer is on (an index into `entries`).
    pub selected: usize,
    /// The citation of the selected section last shown, by position in its citations.
    pub cite: Option<usize>,
    /// The ask threads about the version, oldest first.
    pub threads: Vec<GuideThread>,
    /// In-diff files the guide cites that the review shows viewed (source id, path).
    pub viewed: BTreeSet<(String, String)>,
    /// Keys the banners name.
    pub keys: GuideKeys,
    /// The pages of a pages guide, by section id: their policy and libraries.
    pub pages: BTreeMap<String, std::sync::Arc<bcode_page_models::PageRef>>,
    /// The changed hunks a pages guide's links cover and the hunks examined, when known.
    pub coverage: Option<(usize, usize)>,
    /// Guide pages being written now (page tool calls in flight), in reading order.
    pub writing: Vec<WritingPage>,
}

/// A guide page being written: a page tool call of the conversation or a sub-agent whose
/// arguments are still streaming. It joins the guide once the call completes, and drops out if
/// the call fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WritingPage {
    /// The tool call.
    pub key: String,
    /// Its title (or page id) so far.
    pub title: String,
    /// Its `guide-order`, once written.
    pub order: Option<i64>,
}

impl WritingPage {
    /// The page a page tool call's partial arguments are writing.
    #[must_use]
    pub fn of_draft(key: &str, preview: &str) -> Self {
        let fields = bcode_plugin_models::partial_json::partial_json_object_strings(preview);
        let title = fields
            .get("title")
            .or_else(|| fields.get("page_id"))
            .cloned()
            .unwrap_or_else(|| "untitled page".to_owned());
        let order = fields
            .get("html")
            .and_then(|html| bcode_code_review::guide::pages::page_order(html));
        Self {
            key: key.to_owned(),
            title,
            order,
        }
    }

    /// `pages` in reading order: by `guide-order` (pages without one last), then as written.
    #[must_use]
    pub fn in_order(mut pages: Vec<Self>) -> Vec<Self> {
        pages.sort_by_key(|page| (page.order.is_none(), page.order));
        pages
    }
}

/// The trust summary of a pages guide: how its links resolved and whether their code changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkTrust {
    /// Review links of the pages (citations and navigation links).
    pub links: usize,
    /// Links that resolved and whose code did not change.
    pub ok: usize,
    /// Citations whose excerpt checked out.
    pub verified: usize,
    /// Citations whose code changed since the page was written.
    pub changed: usize,
    /// Links that name nothing in the review.
    pub broken: usize,
}

impl ActiveGuide {
    /// The guide shown from what a load read.
    #[must_use]
    pub fn new(
        guide: ReviewGuide,
        version: GuideVersion,
        marks: Vec<GuideSectionMark>,
        freshness: Option<GuideFreshness>,
    ) -> Self {
        let mut entries = Vec::new();
        flatten(&version.outline, "", 0, &mut entries);
        let mut numbers = BTreeMap::new();
        let ids = entries
            .iter()
            .flat_map(|entry| entry.citations.iter())
            .chain(version.citations.keys());
        for id in ids {
            if version.citations.contains_key(id) && !numbers.contains_key(id) {
                let next = u16::try_from(numbers.len() + 1).unwrap_or(u16::MAX);
                numbers.insert(id.clone(), next);
            }
        }
        let (freshness, stale) = freshness.map_or_else(Default::default, |freshness| {
            (
                freshness.citations,
                freshness.stale_sections.into_iter().collect(),
            )
        });
        Self {
            guide,
            version,
            marks: marks
                .into_iter()
                .map(|mark| (mark.section_id.clone(), mark))
                .collect(),
            freshness,
            stale,
            entries,
            numbers,
            selected: 0,
            cite: None,
            threads: Vec::new(),
            viewed: BTreeSet::new(),
            keys: GuideKeys::default(),
            pages: BTreeMap::new(),
            coverage: None,
            writing: Vec::new(),
        }
    }

    /// Whether the version shown is a pages guide's.
    #[must_use]
    pub fn is_pages(&self) -> bool {
        bcode_code_review::assistant::guide_pages::is_pages_version(&self.version)
    }

    /// The trust summary of the pages' links.
    #[must_use]
    pub fn link_trust(&self) -> LinkTrust {
        let mut trust = LinkTrust::default();
        for (id, citation) in &self.version.citations {
            trust.links += 1;
            if matches!(citation.verification, Verification::Problem { .. })
                || matches!(self.freshness(id), Some(Freshness::Gone))
            {
                trust.broken += 1;
            } else if self.freshness(id).is_some_and(Freshness::is_stale) {
                trust.changed += 1;
            } else {
                trust.ok += 1;
                if citation.verification.is_verified() {
                    trust.verified += 1;
                }
            }
        }
        for section in bcode_code_review_models::all_sections(&self.version.outline) {
            let other = bcode_code_review::guide::pages::other_links(&section.body);
            trust.links += other.resolved + other.broken;
            trust.ok += other.resolved;
            trust.broken += other.broken;
        }
        trust
    }

    /// The open ask threads about section `id`, oldest first.
    pub fn open_threads(&self, id: &str) -> impl Iterator<Item = &GuideThread> {
        self.threads.iter().filter(move |thread| {
            thread.section_id == id && thread.status == GuideThreadStatus::Open
        })
    }

    /// Whether section `id` is marked reviewed with its citations as they were then.
    #[must_use]
    pub fn marked(&self, id: &str) -> bool {
        let Some(mark) = self.marks.get(id) else {
            return false;
        };
        bcode_code_review::guide::document::entry_fingerprint(&self.version, id)
            .is_some_and(|fingerprint| fingerprint == mark.fingerprint)
    }

    /// The selected section.
    #[must_use]
    pub fn current(&self) -> Option<&SectionEntry> {
        self.entries.get(self.selected)
    }

    /// The section with `id`; for a part's entry (`s1#overview`), the section holding it.
    #[must_use]
    pub fn section(&self, id: &str) -> Option<&Section> {
        self.version
            .section(bcode_code_review_models::split_entry_id(id).0)
    }

    /// The citation with `id`.
    #[must_use]
    pub fn citation(&self, id: &str) -> Option<&Citation> {
        self.version.citations.get(id)
    }

    /// The badge number of citation `id`.
    #[must_use]
    pub fn number(&self, id: &str) -> Option<u16> {
        self.numbers.get(id).copied()
    }

    /// The citation with badge `number`.
    #[must_use]
    pub fn citation_numbered(&self, number: u16) -> Option<&str> {
        self.numbers
            .iter()
            .find(|(_, at)| **at == number)
            .map(|(id, _)| id.as_str())
    }

    /// Whether this is not the guide's current version.
    #[must_use]
    pub const fn is_old_version(&self) -> bool {
        self.version.version < self.guide.current_version
    }

    /// Whether section `id` is reviewed: marked with its citations as they were then, or
    /// every in-diff file it cites is viewed.
    #[must_use]
    pub fn reviewed(&self, id: &str) -> bool {
        if self.marked(id) {
            return true;
        }
        let files = bcode_code_review::guide::coverage::cited_files(&self.version, id);
        !files.is_empty() && files.is_subset(&self.viewed)
    }

    /// Whether `entry` shows as reviewed wherever sections are listed (the panel's outline and
    /// the assistant's guide card): written or provisional, not stale, and
    /// [`Self::reviewed`] — marked, or every in-diff file it cites viewed.
    #[must_use]
    pub fn shows_reviewed(&self, entry: &SectionEntry) -> bool {
        entry.state != SectionState::Planned
            && !self.stale.contains(&entry.id)
            && self.reviewed(&entry.id)
    }

    /// Where citation `id` is, at the lines it moved to when it moved.
    #[must_use]
    pub fn target(&self, id: &str) -> Option<CiteTarget> {
        let citation = self.citation(id)?;
        let mut target = CiteTarget::of(citation, self.freshness.get(id));
        target.source_id =
            bcode_code_review::guide::sources::citation_selector(citation, &self.version.heads)
                .map(str::to_owned);
        Some(target)
    }

    /// The freshness of citation `id`, when told.
    #[must_use]
    pub fn freshness(&self, id: &str) -> Option<&Freshness> {
        self.freshness.get(id)
    }

    /// The counts of the panel's title.
    #[must_use]
    pub fn counts(&self) -> GuideCounts {
        GuideCounts {
            reviewed: self
                .entries
                .iter()
                .filter(|entry| self.reviewed(&entry.id))
                .count(),
            sections: self.entries.len(),
            verified: self
                .version
                .citations
                .values()
                .filter(|citation| citation.verification.is_verified())
                .count(),
            citations: self.version.citations.len(),
            stale: self.stale.len(),
        }
    }

    /// Sections written so far.
    #[must_use]
    pub fn written(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.state != SectionState::Planned)
            .count()
    }

    /// The entry to show for citation `id`, the most specific one citing it: the selected
    /// entry's part that cites it, the selected entry, else the first part entry (a page's
    /// heading) citing it, else the first entry in reading order that does.
    #[must_use]
    pub fn entry_citing(&self, id: &str) -> Option<usize> {
        let cites = |entry: &SectionEntry| entry.citations.iter().any(|cited| cited == id);
        let is_part = |entry: &SectionEntry| entry.id.contains(SECTION_PART_SEPARATOR);
        if let Some(current) = self.current().filter(|entry| cites(entry)) {
            if is_part(current) {
                return Some(self.selected);
            }
            let prefix = format!("{}{SECTION_PART_SEPARATOR}", current.id);
            return self
                .entries
                .iter()
                .position(|entry| entry.id.starts_with(&prefix) && cites(entry))
                .or(Some(self.selected));
        }
        self.entries
            .iter()
            .position(|entry| is_part(entry) && cites(entry))
            .or_else(|| self.entries.iter().position(cites))
    }

    /// Citations covering `line` on `side` of `path` (in source `source_id`), first badge first.
    #[must_use]
    pub fn citations_at(
        &self,
        source_id: &str,
        path: &str,
        side: ReviewLineSide,
        line: u32,
    ) -> Vec<&str> {
        let mut found: Vec<(u16, &str)> = self
            .version
            .citations
            .values()
            .filter(|citation| {
                citation.path == path
                    && citation.side == side
                    && bcode_code_review::guide::sources::citation_selector(
                        citation,
                        &self.version.heads,
                    ) == Some(source_id)
            })
            .filter(|citation| {
                let lines = self
                    .target(&citation.id)
                    .map_or_else(|| citation.lines.clone(), |t| t.lines);
                (lines.start..=lines.end).contains(&line)
            })
            .map(|citation| {
                (
                    self.number(&citation.id).unwrap_or(u16::MAX),
                    citation.id.as_str(),
                )
            })
            .collect();
        found.sort_unstable();
        found.into_iter().map(|(_, id)| id).collect()
    }

    /// Select the section at `index`; the citation shown starts over. Returns whether it moved.
    pub const fn select(&mut self, index: usize) -> bool {
        if index >= self.entries.len() {
            return false;
        }
        let moved = index != self.selected;
        self.selected = index;
        if moved {
            self.cite = None;
        }
        moved
    }

    /// One line saying where writing the version stands, when it is not simply complete.
    #[must_use]
    pub fn banner(&self) -> Option<Banner> {
        let written = self.written();
        let total = self.entries.len();
        let status = match &self.version.status {
            GuideStatus::Planning => Some(Banner::busy("planning the outline…".to_owned())),
            GuideStatus::Generating => Some(Banner::busy(format!(
                "writing… {written} of {total} sections"
            ))),
            GuideStatus::Synthesizing => Some(Banner::busy("combining areas…".to_owned())),
            GuideStatus::Verifying => Some(Banner::busy("checking claims…".to_owned())),
            GuideStatus::Failed { message } => Some(Banner::problem(format!(
                "writing failed: {message} · written sections stay"
            ))),
            GuideStatus::Cancelled => Some(Banner::note(format!(
                "stopped · {written} of {total} sections written"
            ))),
            GuideStatus::Incomplete { message } => Some(Banner::problem(if message.is_empty() {
                format!("incomplete · {written} of {total} sections written")
            } else {
                format!("incomplete · {message}")
            })),
            GuideStatus::Complete | GuideStatus::Superseded => None,
        };
        if status.is_some() {
            return status;
        }
        if !self.writing.is_empty() {
            let titles = self
                .writing
                .iter()
                .map(|page| page.title.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Some(Banner::busy(format!("writing… {titles}")));
        }
        let hint = |key: &str, what: &str| {
            if key.is_empty() {
                String::new()
            } else {
                format!(" · {key} {what}")
            }
        };
        if self.is_old_version() {
            return Some(Banner::note(format!(
                "v{} · pinned to {} · read-only · current is v{}{}",
                self.version.version,
                self.pinned_label(),
                self.guide.current_version,
                hint(&self.keys.versions, "versions"),
            )));
        }
        if !self.stale.is_empty() {
            let count = self.stale.len();
            return Some(Banner::problem(format!(
                "{count} section{} stale since {}{}{}{}",
                if count == 1 { "" } else { "s" },
                self.pinned_label(),
                hint(&self.keys.refresh, "refresh"),
                hint(&self.keys.refresh_stale, "refresh stale"),
                hint(&self.keys.versions, "versions"),
            )));
        }
        self.explains_files()
            .then(|| Banner::note("explaining files (no diff)".to_owned()))
    }

    /// Whether the version explains files rather than a diff (the `explain` template, for
    /// file-set and repository reviews).
    #[must_use]
    pub fn explains_files(&self) -> bool {
        self.version.origin.template.as_deref() == Some("explain")
    }

    /// The code the version is pinned to, briefly: its first source's label and head
    /// (`#102 1a2b3c4`).
    #[must_use]
    pub fn pinned_label(&self) -> String {
        self.version.heads.values().next().map_or_else(
            || format!("v{}", self.version.version),
            |head| {
                let revision = bcode_code_review::guide::lifecycle::short_revision(&head.head);
                if head.label.is_empty() {
                    revision
                } else {
                    format!("{} {revision}", head.label)
                }
            },
        )
    }

    /// The stale sections in reading order.
    #[must_use]
    pub fn stale_in_order(&self) -> Vec<&SectionEntry> {
        self.entries
            .iter()
            .filter(|entry| self.stale.contains(&entry.id))
            .collect()
    }

    /// Whether a citation is verified, unverified, or has a problem (or went stale).
    #[must_use]
    pub fn citation_look(&self, id: &str) -> CitationLook {
        if self.freshness(id).is_some_and(Freshness::is_stale) {
            return CitationLook::Problem;
        }
        match self.citation(id).map(|citation| &citation.verification) {
            Some(Verification::Verified { .. }) => CitationLook::Verified,
            Some(Verification::Problem { .. }) => CitationLook::Problem,
            Some(Verification::Unverified) | None => CitationLook::Unverified,
        }
    }
}

/// How a citation shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CitationLook {
    /// Its quote checked out.
    Verified,
    /// Not checked.
    Unverified,
    /// A problem, or the code changed since.
    Problem,
}

/// What a banner line is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BannerKind {
    /// Writing is under way.
    Busy,
    /// Something to know.
    Note,
    /// Something went wrong or changed.
    Problem,
}

/// A line over the guide saying where it stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Banner {
    /// What it is.
    pub kind: BannerKind,
    /// Text.
    pub text: String,
}

impl Banner {
    const fn busy(text: String) -> Self {
        Self {
            kind: BannerKind::Busy,
            text,
        }
    }

    const fn note(text: String) -> Self {
        Self {
            kind: BannerKind::Note,
            text,
        }
    }

    const fn problem(text: String) -> Self {
        Self {
            kind: BannerKind::Problem,
            text,
        }
    }
}

/// Flatten `sections` (numbered under `prefix`) into `entries`, parents before children.
/// Sections in reading order: each section, then the parts of its HTML body (`<bc-section>`
/// elements, numbered first under it), then its child sections.
fn flatten(sections: &[Section], prefix: &str, depth: u16, entries: &mut Vec<SectionEntry>) {
    for (index, section) in sections.iter().enumerate() {
        let number = if prefix.is_empty() {
            (index + 1).to_string()
        } else {
            format!("{prefix}.{}", index + 1)
        };
        // A page's heading that repeats its title (its leading `h1`) is the page entry itself.
        let is_page = matches!(&section.kind, SectionKind::Topic { key }
            if key == bcode_code_review_models::GUIDE_PAGE_SECTION_KEY);
        let skip = usize::from(
            is_page
                && section
                    .parts
                    .first()
                    .is_some_and(|part| part.title.trim() == section.title.trim()),
        );
        entries.push(SectionEntry {
            id: section.id.clone(),
            number: number.clone(),
            depth,
            title: section.title.clone(),
            kind: section.kind.clone(),
            state: section.state.clone(),
            citations: section.cited_ids().into_iter().map(str::to_owned).collect(),
            has_children: !section.children.is_empty() || section.parts.len() > skip,
            part: None,
        });
        for (offset, part) in section.parts.iter().skip(skip).enumerate() {
            entries.push(SectionEntry {
                id: bcode_code_review_models::part_entry_id(&section.id, &part.id),
                number: format!("{number}.{}", offset + 1),
                depth: depth.saturating_add(1),
                title: part.title.clone(),
                kind: section.kind.clone(),
                state: section.state.clone(),
                citations: part.citations.clone(),
                has_children: false,
                part: Some(part.id.clone()),
            });
        }
        let children_prefix = number.clone();
        let mut children = Vec::new();
        flatten(
            &section.children,
            &children_prefix,
            depth.saturating_add(1),
            &mut children,
        );
        let parts = section.parts.len() - skip;
        if parts > 0 {
            // Child sections are numbered after the parts.
            for child in &mut children {
                child.number = renumber(&child.number, &children_prefix, parts);
            }
        }
        entries.extend(children);
    }
}

/// `number` (under `prefix`) with its first component below `prefix` moved past `offset`.
fn renumber(number: &str, prefix: &str, offset: usize) -> String {
    let Some(rest) = number
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('.'))
    else {
        return number.to_owned();
    };
    let (first, tail) = rest
        .split_once('.')
        .map_or((rest, None), |(a, b)| (a, Some(b)));
    let first = first
        .parse::<usize>()
        .map_or_else(|_| first.to_owned(), |n| (n + offset).to_string());
    tail.map_or_else(
        || format!("{prefix}.{first}"),
        |tail| format!("{prefix}.{first}.{tail}"),
    )
}

/// The review's guides on screen.
#[derive(Debug, Default)]
pub struct GuideState {
    /// Where loading stands.
    pub load: GuideLoad,
    /// The review's guides, most recently changed first.
    pub guides: Vec<GuideRecord>,
    /// The guide shown.
    pub active: Option<ActiveGuide>,
    /// The versions of the guide shown, oldest first.
    pub versions: Vec<GuideVersionSummary>,
    /// Keys the banners name.
    pub keys: GuideKeys,
    /// Changes whenever anything shown changes.
    pub revision: u64,
    /// Whether the reviewer is using the guide (the panel was opened or a guide key used): only
    /// then does the diff show its markers.
    pub engaged: bool,
    /// Cursor positions guide jumps left from, newest last.
    pub jumps: Vec<ItemKey>,
    /// A citation to move to once its file has loaded.
    pub pending: Option<CiteTarget>,
    /// A load was asked for and has not arrived.
    pub loading: bool,
}

impl GuideState {
    /// Apply what a load read, keeping the section the reviewer was on when it is still there.
    pub fn apply(&mut self, loaded: GuideLoaded) {
        let keep = self
            .active
            .as_ref()
            .and_then(|active| active.current().map(|entry| entry.id.clone()));
        self.guides = loaded.guides;
        self.versions = loaded.versions;
        let keys = self.keys.clone();
        self.active = loaded.active.map(|(guide, version)| {
            let viewed = self
                .active
                .as_ref()
                .map(|active| active.viewed.clone())
                .unwrap_or_default();
            let mut active =
                ActiveGuide::new(guide.guide, version.version, loaded.marks, loaded.freshness);
            active.threads = loaded.threads;
            active.coverage = loaded.coverage;
            active.pages = loaded
                .pages
                .into_iter()
                .map(|page| (page.section_id, std::sync::Arc::new(page.page)))
                .collect();
            active.viewed = viewed;
            active.keys = keys;
            if let Some(index) =
                keep.and_then(|id| active.entries.iter().position(|entry| entry.id == id))
            {
                active.selected = index;
            }
            active
        });
        self.load = GuideLoad::Ready;
        self.loading = false;
        self.bump();
    }

    /// Show `pages` as being written (see [`WritingPage`]). Returns whether that changed what
    /// the guide shows.
    pub fn set_writing(&mut self, pages: Vec<WritingPage>) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        if active.writing == pages {
            return false;
        }
        active.writing = pages;
        self.bump();
        true
    }

    /// Note a failed load.
    pub fn fail(&mut self, message: String) {
        self.load = GuideLoad::Failed(message);
        self.loading = false;
        self.bump();
    }

    /// Note that something shown changed.
    pub const fn bump(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// Remember `from` to jump back to (bounded; repeats of the newest are not kept twice).
    pub fn push_jump(&mut self, from: ItemKey) {
        if self.jumps.last() == Some(&from) {
            return;
        }
        if self.jumps.len() >= MAX_JUMPS {
            self.jumps.remove(0);
        }
        self.jumps.push(from);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_code_review_models::{GuideOrigin, GuideScope, REVIEW_GUIDE_SCHEMA_VERSION};

    fn section(id: &str, citations: &[&str], children: Vec<Section>) -> Section {
        Section {
            id: id.to_owned(),
            kind: SectionKind::Step,
            title: format!("title {id}"),
            body: String::new(),
            findings: Vec::new(),
            citations: citations.iter().map(|id| (*id).to_owned()).collect(),
            children,
            state: SectionState::Written,
            refreshed_from: None,
            body_format: bcode_code_review_models::BodyFormat::Markdown,
            parts: Vec::new(),
            checks: Vec::new(),
        }
    }

    fn citation(id: &str, start: u32, end: u32) -> Citation {
        Citation {
            id: id.to_owned(),
            source_id: Some("src".to_owned()),
            path: "a.rs".to_owned(),
            side: ReviewLineSide::New,
            lines: ReviewLineInterval { start, end },
            revision: RevisionRef::WorkingTree,
            blob_oid: None,
            quote_hash: String::new(),
            excerpt: String::new(),
            relation: CitationRelation::Changed,
            verification: Verification::Unverified,
        }
    }

    fn active(outline: Vec<Section>, citations: Vec<Citation>) -> ActiveGuide {
        let guide = ReviewGuide {
            guide_id: "g".to_owned(),
            review_key: "k".to_owned(),
            scope: GuideScope::Review,
            parent_guide_id: None,
            title: "t".to_owned(),
            current_version: 2,
            created_at_ms: 0,
            updated_at_ms: 0,
            archived_at_ms: None,
        };
        let version = GuideVersion {
            guide_id: "g".to_owned(),
            version: 1,
            schema_version: REVIEW_GUIDE_SCHEMA_VERSION,
            heads: BTreeMap::new(),
            based_on: None,
            origin: GuideOrigin::default(),
            status: GuideStatus::Complete,
            generation: None,
            outline,
            citations: citations
                .into_iter()
                .map(|citation| (citation.id.clone(), citation))
                .collect(),
            retired_sections: Vec::new(),
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        ActiveGuide::new(guide, version, Vec::new(), None)
    }

    #[test]
    fn pages_being_written_show_in_guide_order_and_leave_when_done() {
        let preview = |title: &str, order: Option<i64>| {
            let meta = order.map_or_else(String::new, |order| {
                format!("<meta name=\\\"guide-order\\\" content=\\\"{order}\\\">")
            });
            format!("{{\"title\":\"{title}\",\"html\":\"{meta}<h1>{title}")
        };
        let pages = WritingPage::in_order(vec![
            WritingPage::of_draft("c", &preview("Risks", None)),
            WritingPage::of_draft("b", &preview("Overview", Some(1))),
            WritingPage::of_draft("a", &preview("Engine", Some(2))),
        ]);
        let titles = pages
            .iter()
            .map(|page| page.title.as_str())
            .collect::<Vec<_>>();
        assert_eq!(titles, ["Overview", "Engine", "Risks"]);
        assert_eq!(
            WritingPage::of_draft("d", r#"{"html":"<p"#).title,
            "untitled page"
        );

        let mut state = GuideState::default();
        assert!(!state.set_writing(pages.clone()), "no guide shown yet");
        state.active = Some(active(Vec::new(), Vec::new()));
        assert!(state.set_writing(pages.clone()));
        let banner = state
            .active
            .as_ref()
            .and_then(ActiveGuide::banner)
            .expect("a banner");
        assert_eq!(banner.kind, BannerKind::Busy);
        assert_eq!(banner.text, "writing… Overview, Engine, Risks");
        assert!(!state.set_writing(pages), "unchanged");
        assert!(
            state.set_writing(Vec::new()),
            "the calls completed or failed"
        );
        assert!(
            state
                .active
                .as_ref()
                .and_then(ActiveGuide::banner)
                .is_none_or(|banner| !banner.text.starts_with("writing…"))
        );
    }

    #[test]
    fn sections_are_numbered_in_reading_order_and_badges_by_first_use() {
        let guide = active(
            vec![
                section("s1", &["c9"], Vec::new()),
                section(
                    "s3",
                    &[],
                    vec![
                        section("s3.1", &["c2", "c9"], Vec::new()),
                        section("s3.2", &["c1"], Vec::new()),
                    ],
                ),
            ],
            vec![
                citation("c1", 1, 2),
                citation("c2", 5, 9),
                citation("c9", 3, 3),
            ],
        );
        let numbers: Vec<&str> = guide
            .entries
            .iter()
            .map(|entry| entry.number.as_str())
            .collect();
        assert_eq!(numbers, ["1", "2", "2.1", "2.2"]);
        assert_eq!(guide.number("c9"), Some(1));
        assert_eq!(guide.number("c2"), Some(2));
        assert_eq!(guide.number("c1"), Some(3));
        assert_eq!(guide.citation_numbered(2), Some("c2"));
        assert_eq!(
            guide.citations_at("src", "a.rs", ReviewLineSide::New, 5),
            ["c2"]
        );
        assert_eq!(
            guide.citations_at("other", "a.rs", ReviewLineSide::New, 5),
            Vec::<&str>::new()
        );
        assert_eq!(guide.entry_citing("c9"), Some(0));
        assert!(guide.is_old_version());
        assert!(
            guide
                .banner()
                .is_some_and(|banner| banner.kind == BannerKind::Note)
        );
    }

    #[test]
    fn the_card_and_the_outline_agree_on_sections_reviewed_through_viewed_files() {
        use crate::guide::CardSectionState::{Provisional, Reviewed, Written};
        let mut provisional = section("s2", &["c2"], Vec::new());
        provisional.state = SectionState::Provisional {
            origin: bcode_code_review_models::ProvisionalOrigin::Expand,
            thread_id: None,
        };
        let mut guide = active(
            vec![section("s1", &["c1"], Vec::new()), provisional],
            vec![citation("c1", 1, 2), citation("c2", 5, 9)],
        );
        let card_states = |guide: &ActiveGuide| {
            crate::guide::GuideCard::of(guide, 0)
                .sections
                .iter()
                .map(|section| section.state)
                .collect::<Vec<_>>()
        };
        assert_eq!(card_states(&guide), [Written, Provisional]);
        // Viewing the file both sections cite reviews them, unmarked.
        guide.viewed.insert(("src".to_owned(), "a.rs".to_owned()));
        assert!(guide.marks.is_empty());
        for entry in &guide.entries {
            assert!(guide.shows_reviewed(entry), "{}", entry.id);
        }
        assert_eq!(card_states(&guide), [Reviewed, Reviewed]);
        // A stale section shows as stale in the outline, so the card does not count it.
        guide.stale.insert("s1".to_owned());
        assert!(!guide.shows_reviewed(&guide.entries[0]));
        assert_eq!(card_states(&guide), [Written, Reviewed]);
    }

    #[test]
    fn banners_say_where_writing_stands() {
        let mut guide = active(
            vec![section("s1", &[], Vec::new()), {
                let mut planned = section("s2", &[], Vec::new());
                planned.state = SectionState::Planned;
                planned
            }],
            Vec::new(),
        );
        guide.guide.current_version = 1;
        assert_eq!(guide.banner(), None, "a complete current version has none");
        guide.version.status = GuideStatus::Generating;
        let banner = guide.banner().unwrap();
        assert_eq!(banner.kind, BannerKind::Busy);
        assert!(banner.text.contains("1 of 2"), "{banner:?}");
        guide.version.status = GuideStatus::Failed {
            message: "provider down".to_owned(),
        };
        let banner = guide.banner().unwrap();
        assert_eq!(banner.kind, BannerKind::Problem);
        assert!(banner.text.contains("provider down"), "{banner:?}");
        guide.version.status = GuideStatus::Complete;
        guide.stale.insert("s1".to_owned());
        assert!(
            guide
                .banner()
                .unwrap()
                .text
                .contains("1 section stale since v1")
        );
        guide.keys = GuideKeys {
            refresh: "r".to_owned(),
            refresh_stale: "alt+r".to_owned(),
            versions: "V".to_owned(),
        };
        let banner = guide.banner().unwrap().text;
        assert!(
            banner.contains("r refresh · alt+r refresh stale · V versions"),
            "{banner}"
        );
    }

    #[test]
    fn jumps_are_bounded_and_skip_repeats() {
        let mut state = GuideState::default();
        for index in 0..(MAX_JUMPS + 10) {
            let key = ItemKey::Composer;
            state.push_jump(key.clone());
            if index == 0 {
                assert_eq!(state.jumps.len(), 1);
            }
        }
        assert_eq!(state.jumps.len(), 1);
        for index in 0..(MAX_JUMPS + 10) {
            state.push_jump(ItemKey::Thread {
                thread_id: index.to_string(),
            });
        }
        assert_eq!(state.jumps.len(), MAX_JUMPS);
    }
}
