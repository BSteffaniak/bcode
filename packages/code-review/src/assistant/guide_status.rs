//! The state of a review's pages guide for its author (`code_review.guide_status`).
//!
//! It lists the pages in reading order with their headings and sizes, how their links resolved,
//! and which changed hunks no page links to (see `docs/agent-authored-guides.md`).

use super::{AssistantError, OpenReview, ReviewTools};
use crate::guide::cite::ReviewDataReader;
use crate::guide::freshness::assess_version;
use crate::guide::link_coverage::{HunkCoverage, hunk_coverage};
use crate::guide::pages::LINK_KIND_ATTRIBUTE;
use bcode_code_review_models::{
    Freshness, GetGuideVersionRequest, GuideVersion, ListGuidePagesRequest, Section, Verification,
    all_sections,
};
use bcode_page::html::{ElementRewriter, ElementStart, rewrite_elements};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Broken links listed per page at most.
const MAX_LISTED_BROKEN: usize = 30;

/// How the links of one page (or of the whole guide) resolved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LinkStats {
    /// Review links (file ranges, files, layers, pages, anchors).
    pub links: usize,
    /// Of those, resolved and unchanged since the guide was pinned.
    pub resolved: usize,
    /// File range links whose code excerpt was checked against the file.
    pub excerpt_checked: usize,
    /// Of those, the excerpts found in the file and unchanged since the guide was pinned.
    pub excerpt_verified: usize,
    /// Links whose lines changed since the guide was pinned.
    pub changed: usize,
    /// Links that name nothing (or whose excerpt was not found).
    pub broken: usize,
}

impl LinkStats {
    const fn add(&mut self, other: &Self) {
        self.links += other.links;
        self.resolved += other.resolved;
        self.excerpt_checked += other.excerpt_checked;
        self.excerpt_verified += other.excerpt_verified;
        self.changed += other.changed;
        self.broken += other.broken;
    }
}

/// A broken link and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrokenLinkView {
    /// The `href` as written, or for a file range the path, lines and side it resolved to.
    pub href: String,
    /// Machine-readable reason.
    pub code: String,
    /// What is wrong.
    pub message: String,
}

/// The review links of a stored page body that are not citations: navigation links that
/// resolved, and broken ones with their reasons.
fn body_links(body: &str) -> (usize, Vec<BrokenLinkView>) {
    struct Scan {
        resolved: usize,
        broken: Vec<BrokenLinkView>,
    }
    impl ElementRewriter for Scan {
        fn wants(&self, name: &str) -> bool {
            name == "a" || name == "bc-file"
        }
        fn start(&mut self, element: &ElementStart) -> Option<String> {
            if element.name == "bc-file" || element.attribute(LINK_KIND_ATTRIBUTE).is_some() {
                self.resolved += 1;
            } else if let Some(code) = element.attribute("data-bc-broken") {
                let message = element
                    .attribute("title")
                    .unwrap_or_default()
                    .trim_start_matches("broken link: ")
                    .to_owned();
                self.broken.push(BrokenLinkView {
                    href: element.attribute("href").unwrap_or_default().to_owned(),
                    code: code.to_owned(),
                    message,
                });
            }
            None
        }
    }
    let mut scan = Scan {
        resolved: 0,
        broken: Vec::new(),
    };
    if body.contains("<a") || body.contains("<bc-file") {
        let _ = rewrite_elements(body, &mut scan);
    }
    (scan.resolved, scan.broken)
}

/// The citation ids a stored page body references (`<bc-cite ref>`), with the section's own.
fn cited_ids(section: &Section) -> BTreeSet<String> {
    struct Refs(BTreeSet<String>);
    impl ElementRewriter for Refs {
        fn wants(&self, name: &str) -> bool {
            name == "bc-cite"
        }
        fn start(&mut self, element: &ElementStart) -> Option<String> {
            if let Some(reference) = element.attribute("ref") {
                self.0.insert(reference.to_owned());
            }
            None
        }
    }
    let mut refs = Refs(section.cited_ids().into_iter().map(str::to_owned).collect());
    let _ = rewrite_elements(&section.body, &mut refs);
    for part in &section.parts {
        refs.0.extend(part.citations.iter().cloned());
    }
    refs.0
}

/// The link stats and broken links of one page section.
fn page_links(
    version: &GuideVersion,
    section: &Section,
    freshness: Option<&BTreeMap<String, Freshness>>,
) -> (LinkStats, Vec<BrokenLinkView>) {
    let mut stats = LinkStats::default();
    let mut broken = Vec::new();
    for id in cited_ids(section) {
        let Some(citation) = version.citations.get(&id) else {
            continue;
        };
        stats.links += 1;
        let fresh = freshness.and_then(|known| known.get(&id));
        let quote_problem = matches!(&citation.verification,
            Verification::Problem { code, .. } if code.starts_with("quote_"));
        if citation.verification.is_verified() || quote_problem {
            stats.excerpt_checked += 1;
        }
        let href = format!(
            "{}#L{}-L{}{}",
            citation.path,
            citation.lines.start,
            citation.lines.end,
            match citation.side {
                bcode_code_review_models::ReviewLineSide::New => "",
                bcode_code_review_models::ReviewLineSide::Old => "?side=old",
            }
        );
        if let Verification::Problem { code, message } = &citation.verification {
            stats.broken += 1;
            broken.push(BrokenLinkView {
                href,
                code: code.clone(),
                message: message.clone(),
            });
        } else if matches!(fresh, Some(Freshness::Gone)) {
            stats.broken += 1;
            broken.push(BrokenLinkView {
                href,
                code: "gone".to_owned(),
                message: "its file or source is no longer in the review".to_owned(),
            });
        } else if fresh.is_some_and(Freshness::is_stale) {
            stats.changed += 1;
        } else {
            stats.resolved += 1;
            if citation.verification.is_verified() {
                stats.excerpt_verified += 1;
            }
        }
    }
    let (resolved, mut others) = body_links(&section.body);
    stats.links += resolved + others.len();
    stats.resolved += resolved;
    stats.broken += others.len();
    broken.append(&mut others);
    broken.truncate(MAX_LISTED_BROKEN);
    (stats, broken)
}

/// Heading entries of a page section, as `{id, title}`.
fn headings(section: &Section) -> Vec<Value> {
    section
        .parts
        .iter()
        .map(|part| json!({"id": part.id, "title": part.title}))
        .collect()
}

impl ReviewTools<'_> {
    /// The hunk coverage of `version` of the review's pages guide.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Data`] when the pinned objects cannot be restored.
    pub fn pages_coverage(
        &self,
        review: &OpenReview,
        version: &GuideVersion,
    ) -> Result<HunkCoverage, AssistantError> {
        crate::guide::sources::restore_objects(
            self.data,
            &review.repo_root,
            &review.workspace.sources,
            &version.heads,
        )?;
        let groups = Self::guide_groups(review, Some(&version.heads));
        let reader = ReviewDataReader::grouped(self.data, review.repo_root.clone(), &groups);
        Ok(hunk_coverage(&reader, version))
    }

    /// The state of the review's pages guide (`guide_id`, else its current pages guide) at
    /// `version` (else the current one): pages in reading order, link stats per page and in
    /// total, and coverage of the changed hunks.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Invalid`] when the review has no pages guide, or the guide or
    ///   version named is not one.
    /// * [`AssistantError::Store`] / [`AssistantError::Data`] when guide state or the
    ///   repository cannot be read.
    pub fn guide_status(
        &self,
        review: &OpenReview,
        guide_id: Option<&str>,
        version: Option<u32>,
    ) -> Result<Value, AssistantError> {
        let (guide_id, title) = if let Some(id) = guide_id {
            (id.to_owned(), None)
        } else {
            let Some((record, _)) = self.pages_guide(review)? else {
                return Err(AssistantError::Invalid(
                    "this review has no pages guide yet: pages written with page_create in the \
                     review assistant's conversation (or by its sub-agents) become one"
                        .to_owned(),
                ));
            };
            (record.guide.guide_id, Some(record.guide.title))
        };
        let record = self
            .store
            .guide_version(&GetGuideVersionRequest {
                repo_path: review.repo_root.clone(),
                guide_id: guide_id.clone(),
                version,
            })?
            .version
            .ok_or_else(|| {
                AssistantError::Invalid(format!("guide {guide_id} has no such version"))
            })?;
        let version = record.version;
        if !super::guide_pages::is_pages_version(&version) {
            return Err(AssistantError::Invalid(format!(
                "guide {guide_id} is not a pages guide; code_review.guide.get reads it"
            )));
        }
        let rows = self
            .store
            .list_guide_pages(&ListGuidePagesRequest {
                repo_path: review.repo_root.clone(),
                guide_id: guide_id.clone(),
                version: Some(version.version),
            })?
            .pages;
        let current = crate::guide::sources::with_legacy_pairs(
            Self::guide_groups(review, Some(&version.heads)).sources,
            &review.workspace.sources,
            &version.heads,
        );
        let freshness = crate::guide::sources::restore_objects(
            self.data,
            &review.repo_root,
            &review.workspace.sources,
            &version.heads,
        )
        .and_then(|()| assess_version(self.data, &review.repo_root, &version, &current))
        .ok()
        .map(|assessed| assessed.citations);
        let mut totals = LinkStats::default();
        let mut pages = Vec::new();
        let mut titles: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (index, section) in version.outline.iter().enumerate() {
            let row = rows.iter().find(|row| row.section_id == section.id);
            let page_id = row.map_or_else(|| section.id.clone(), |row| row.page_id.clone());
            let (stats, broken) = page_links(&version, section, freshness.as_ref());
            totals.add(&stats);
            titles
                .entry(section.title.clone())
                .or_default()
                .push(page_id.clone());
            let html = row.and_then(|row| row.page.html.as_deref());
            pages.push(json!({
                "position": index + 1,
                "page_id": page_id,
                "section": section.id,
                "title": section.title,
                "order": html.and_then(crate::guide::pages::page_order),
                "written_by": row.and_then(|row| row.session_id.clone()),
                "page_version": row.map(|row| row.page_version),
                "bytes": html.map_or(section.body.len(), str::len),
                "headings": headings(section),
                "links": stats,
                "broken_links": broken,
            }));
        }
        let coverage = self.pages_coverage(review, &version)?;
        let mut notes: Vec<String> = titles
            .iter()
            .filter(|(_, ids)| ids.len() > 1)
            .map(|(title, ids)| format!("pages {} share the title {title:?}", ids.join(", ")))
            .collect();
        if all_sections(&version.outline).len() != version.outline.len() {
            notes.push("some pages have nested sections".to_owned());
        }
        Ok(json!({
            "guide_id": guide_id,
            "title": title,
            "version": version.version,
            "status": version.status,
            "pages": pages,
            "links": totals,
            "coverage": coverage,
            "notes": notes,
        }))
    }
}
