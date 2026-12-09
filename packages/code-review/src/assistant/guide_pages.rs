//! Attaching agent-authored pages to a review's pages guide (see
//! `docs/agent-authored-guides.md`).
//!
//! [`ReviewTools::attach_page`] records a page a session bound to the review wrote: in the
//! review's pages guide (created with its first page), in the version that session is writing,
//! or in a new version pinned to the review's heads now that carries the previous version's
//! pages. The version's outline is then rebuilt from its pages with [`crate::guide::pages`].
//! [`ReviewTools::complete_pages`] completes the version once the writing turn ended.

use super::{AssistantError, OpenReview, ReviewTools};
use crate::guide::cite::ReviewDataReader;
use crate::guide::export::forge_repositories;
use crate::guide::links::LinkContext;
use crate::guide::pages::{PageInput, PagesDocument, build};
use bcode_code_review_models::{
    CreateReviewGuideRequest, ForkGuideVersionRequest, GUIDE_PAGES_TEMPLATE,
    GetGuideVersionRequest, GuideHead, GuideOrigin, GuidePage, GuideRecord, GuideScope,
    GuideStatus, GuideVersion, GuideVersionRecord, ListGuidePagesRequest, ListReviewGuidesRequest,
    MAX_GUIDE_TITLE_BYTES, REVIEW_GUIDE_SCHEMA_VERSION, ReviewGuide, SaveGuidePageRequest,
};
use bcode_page_models::PageRef;
use std::collections::{BTreeMap, BTreeSet};

/// A page to attach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachPage {
    /// The session that wrote it.
    pub session_id: String,
    /// The page as its tool result carried it.
    pub page: PageRef,
    /// The model the session wrote it with, when known.
    pub model: Option<String>,
    /// The reasoning effort the session wrote it with, when known.
    pub effort: Option<String>,
}

/// What attaching a page did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachOutcome {
    /// The page was attached to `version` of `guide_id` as `section_id`.
    Attached {
        /// The pages guide.
        guide_id: String,
        /// Its version.
        version: u32,
        /// The page's section.
        section_id: String,
        /// Whether the version was started by this page.
        started: bool,
    },
    /// This version of the page was attached before.
    AlreadyAttached {
        /// The pages guide.
        guide_id: String,
    },
}

/// Whether `version` is a pages guide's.
#[must_use]
pub fn is_pages_version(version: &GuideVersion) -> bool {
    version.origin.template.as_deref() == Some(GUIDE_PAGES_TEMPLATE)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// The `owner/name` of a GitHub remote URL (`https://github.com/o/r.git`,
/// `git@github.com:o/r.git`, `ssh://git@github.com/o/r`).
#[must_use]
pub fn github_repository_of_url(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.split_once("github.com/").map(|(_, rest)| rest))?;
    let rest = rest.trim_end_matches('/').trim_end_matches(".git");
    let mut parts = rest.split('/');
    let owner = parts.next().filter(|part| !part.is_empty())?;
    let name = parts.next().filter(|part| !part.is_empty())?;
    Some(format!("{owner}/{name}"))
}

/// The GitHub repository of the `origin` remote of `repo_root`, when it has one.
fn origin_repository(repo_root: &std::path::Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    github_repository_of_url(&String::from_utf8_lossy(&output.stdout))
}

impl ReviewTools<'_> {
    /// The review's pages guide and its current version, when it has one (the most recently
    /// changed unarchived guide whose current version is a pages version).
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Store`] when the guides cannot be read.
    pub fn pages_guide(
        &self,
        review: &OpenReview,
    ) -> Result<Option<(GuideRecord, GuideVersionRecord)>, AssistantError> {
        let (target, scope) = review.scope();
        let guides = self
            .store
            .list_guides(&ListReviewGuidesRequest {
                repo_path: review.repo_root.clone(),
                target,
                scope: Some(scope),
                include_archived: false,
            })?
            .guides;
        for record in guides {
            if record.guide.scope != GuideScope::Review {
                continue;
            }
            let Ok(response) = self.store.guide_version(&GetGuideVersionRequest {
                repo_path: review.repo_root.clone(),
                guide_id: record.guide.guide_id.clone(),
                version: None,
            }) else {
                continue;
            };
            if let Some(version) = response.version
                && is_pages_version(&version.version)
            {
                return Ok(Some((record, version)));
            }
        }
        Ok(None)
    }

    /// What links of the review's pages may name besides its sources.
    fn link_context(review: &OpenReview) -> LinkContext {
        let mut repositories: BTreeSet<String> = forge_repositories(&review.workspace.sources)
            .into_values()
            .filter_map(|url| github_repository_of_url(&url))
            .collect();
        repositories.extend(origin_repository(&review.repo_root));
        LinkContext {
            repositories,
            pages: BTreeSet::new(),
        }
    }

    /// Build the document of `version` of `guide_id` from its pages, at `heads`.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Store`] / [`AssistantError::Data`] when the pages or the
    ///   repository cannot be read.
    pub fn pages_document(
        &self,
        review: &OpenReview,
        guide_id: &str,
        version: u32,
        heads: &BTreeMap<String, GuideHead>,
    ) -> Result<PagesDocument, AssistantError> {
        let pages = self
            .store
            .list_guide_pages(&ListGuidePagesRequest {
                repo_path: review.repo_root.clone(),
                guide_id: guide_id.to_owned(),
                version: Some(version),
            })?
            .pages;
        let inputs: Vec<PageInput> = pages
            .iter()
            .map(|page| PageInput {
                page_id: page.page_id.clone(),
                section_id: page.section_id.clone(),
                title: page.page.title.clone(),
                html: page.page.html.clone().unwrap_or_else(|| {
                    format!(
                        "<p>{}</p>",
                        page.page
                            .fallback_text
                            .replace('&', "&amp;")
                            .replace('<', "&lt;")
                    )
                }),
            })
            .collect();
        crate::guide::sources::restore_objects(
            self.data,
            &review.repo_root,
            &review.workspace.sources,
            heads,
        )?;
        let groups = Self::guide_groups(review, Some(heads));
        let reader = ReviewDataReader::grouped(self.data, review.repo_root.clone(), &groups);
        Ok(build(
            &reader,
            &Self::link_context(review),
            &inputs,
            now_ms(),
        ))
    }

    /// Attach `attach` to the review's pages guide.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Store`] / [`AssistantError::Data`] when guide state or the
    ///   repository cannot be read or written.
    pub fn attach_page(
        &self,
        review: &OpenReview,
        attach: &AttachPage,
    ) -> Result<AttachOutcome, AssistantError> {
        let now = now_ms();
        let page_id = attach.page.page_id.as_str().to_owned();
        let page_version = attach.page.version.map_or(1, |version| version.0);
        let existing = self.pages_guide(review)?;
        if let Some((guide, _)) = &existing {
            let attached = self
                .store
                .list_guide_pages(&ListGuidePagesRequest {
                    repo_path: review.repo_root.clone(),
                    guide_id: guide.guide.guide_id.clone(),
                    version: None,
                })?
                .pages;
            if attached.iter().any(|known| {
                known.page_id == page_id
                    && known.page_version >= page_version
                    && known.session_id.as_deref() == Some(attach.session_id.as_str())
            }) {
                return Ok(AttachOutcome::AlreadyAttached {
                    guide_id: guide.guide.guide_id.clone(),
                });
            }
        }
        let origin = GuideOrigin {
            session_id: Some(attach.session_id.clone()),
            model: attach.model.clone(),
            effort: attach.effort.clone(),
            template: Some(GUIDE_PAGES_TEMPLATE.to_owned()),
            ..GuideOrigin::default()
        };
        let (guide_id, version, started) = match existing {
            Some((guide, current))
                if current.version.status == GuideStatus::Generating
                    && current.version.origin.session_id.as_deref()
                        == Some(attach.session_id.as_str()) =>
            {
                (guide.guide.guide_id, current.version, false)
            }
            Some((guide, current)) => {
                let forked = self.fork_pages(review, &guide, &current.version, origin, now)?;
                (guide.guide.guide_id, forked, true)
            }
            None => {
                let created = self.create_pages_guide(review, &attach.page, origin, now)?;
                (created.guide_id.clone(), created, true)
            }
        };
        let rows = self
            .store
            .list_guide_pages(&ListGuidePagesRequest {
                repo_path: review.repo_root.clone(),
                guide_id: guide_id.clone(),
                version: Some(version.version),
            })?
            .pages;
        let section_id = rows
            .iter()
            .find(|row| row.page_id == page_id)
            .map_or_else(|| next_section_id(&rows), |row| row.section_id.clone());
        let mut page = attach.page.clone();
        // The attached rendering is self-contained; the session's library artifact stays
        // reachable through the daemon while its session exists.
        page.title = page.title.filter(|title| !title.trim().is_empty());
        self.store.save_guide_page(SaveGuidePageRequest {
            repo_path: review.repo_root.clone(),
            page: GuidePage {
                guide_id: guide_id.clone(),
                version: version.version,
                page_id,
                page_version,
                review_key: String::new(),
                session_id: Some(attach.session_id.clone()),
                section_id: section_id.clone(),
                page,
                heads: version.heads.clone(),
                created_at_ms: now,
                updated_at_ms: now,
            },
        })?;
        self.rebuild_pages(review, &guide_id, version.version, &version.heads)?;
        Ok(AttachOutcome::Attached {
            guide_id,
            version: version.version,
            section_id,
            started,
        })
    }

    /// Rebuild `version` of `guide_id` from its pages and store it.
    fn rebuild_pages(
        &self,
        review: &OpenReview,
        guide_id: &str,
        version: u32,
        heads: &BTreeMap<String, GuideHead>,
    ) -> Result<(), AssistantError> {
        let document = self.pages_document(review, guide_id, version, heads)?;
        let updated = self.store.update_guide_version(
            &review.repo_root,
            guide_id.to_owned(),
            Some(version),
            None,
            move |stored: &mut GuideVersion| -> Result<(), String> {
                document.clone().apply_to(stored);
                stored.updated_at_ms = now_ms();
                Ok(())
            },
        )?;
        updated.map(|_| ()).map_err(AssistantError::Invalid)
    }

    fn create_pages_guide(
        &self,
        review: &OpenReview,
        page: &PageRef,
        origin: GuideOrigin,
        now: u64,
    ) -> Result<GuideVersion, AssistantError> {
        let guide_id = super::guide::new_guide_id(review, origin.session_id.as_deref(), now);
        let title = page
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map_or_else(|| review.workspace.title.clone(), str::to_owned);
        let (target, scope) = review.scope();
        let created = self.store.create_guide(CreateReviewGuideRequest {
            repo_path: review.repo_root.clone(),
            target,
            scope: Some(scope),
            guide: ReviewGuide {
                guide_id: guide_id.clone(),
                review_key: String::new(),
                scope: GuideScope::Review,
                parent_guide_id: None,
                title: crate::guide::config::cut(&title, MAX_GUIDE_TITLE_BYTES),
                current_version: 1,
                created_at_ms: now,
                updated_at_ms: now,
                archived_at_ms: None,
            },
            version: pages_version(&guide_id, Self::heads(review), origin, now),
        })?;
        Ok(created.version.version)
    }

    /// Fork the next version of a pages guide, pinned to the review's heads now, carrying the
    /// pages of `previous`.
    fn fork_pages(
        &self,
        review: &OpenReview,
        guide: &GuideRecord,
        previous: &GuideVersion,
        origin: GuideOrigin,
        now: u64,
    ) -> Result<GuideVersion, AssistantError> {
        let mut draft = pages_version(&guide.guide.guide_id, Self::heads(review), origin, now);
        draft.based_on = Some(previous.version);
        let forked = self.store.fork_guide_version(ForkGuideVersionRequest {
            repo_path: review.repo_root.clone(),
            version: draft,
            make_current: true,
        })?;
        let version = forked.version.version;
        let carried = self
            .store
            .list_guide_pages(&ListGuidePagesRequest {
                repo_path: review.repo_root.clone(),
                guide_id: guide.guide.guide_id.clone(),
                version: Some(previous.version),
            })?
            .pages;
        for mut page in carried {
            page.version = version.version;
            page.heads.clone_from(&version.heads);
            self.store.save_guide_page(SaveGuidePageRequest {
                repo_path: review.repo_root.clone(),
                page,
            })?;
        }
        Ok(version)
    }

    /// Complete the review's pages guide version `session_id` is writing, if any. Returns the
    /// version completed.
    ///
    /// # Errors
    ///
    /// * [`AssistantError::Store`] when guide state cannot be read or written.
    pub fn complete_pages(
        &self,
        review: &OpenReview,
        session_id: &str,
    ) -> Result<Option<u32>, AssistantError> {
        let Some((guide, current)) = self.pages_guide(review)? else {
            return Ok(None);
        };
        if current.version.status != GuideStatus::Generating
            || current.version.origin.session_id.as_deref() != Some(session_id)
        {
            return Ok(None);
        }
        let session = session_id.to_owned();
        let updated = self.store.update_guide_version(
            &review.repo_root,
            guide.guide.guide_id,
            Some(current.version.version),
            None,
            move |version: &mut GuideVersion| -> Result<bool, String> {
                let writing = version.status == GuideStatus::Generating
                    && version.origin.session_id.as_deref() == Some(session.as_str());
                if writing {
                    version.status = GuideStatus::Complete;
                    version.updated_at_ms = now_ms();
                }
                Ok(writing)
            },
        )?;
        Ok(match updated {
            Ok((record, true)) => Some(record.version.version),
            _ => None,
        })
    }
}

/// The next unused page section id (`s<n>`) after `rows`.
fn next_section_id(rows: &[GuidePage]) -> String {
    let next = rows
        .iter()
        .filter_map(|row| row.section_id.strip_prefix('s')?.parse::<u32>().ok())
        .max()
        .unwrap_or(0)
        + 1;
    format!("s{next}")
}

fn pages_version(
    guide_id: &str,
    heads: BTreeMap<String, GuideHead>,
    origin: GuideOrigin,
    now: u64,
) -> GuideVersion {
    GuideVersion {
        guide_id: guide_id.to_owned(),
        version: 1,
        schema_version: REVIEW_GUIDE_SCHEMA_VERSION,
        heads,
        based_on: None,
        origin,
        status: GuideStatus::Generating,
        generation: None,
        outline: Vec::new(),
        citations: BTreeMap::new(),
        retired_sections: Vec::new(),
        created_at_ms: now,
        updated_at_ms: now,
    }
}

#[cfg(test)]
mod tests;
