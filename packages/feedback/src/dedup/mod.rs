//! Deterministic duplicate filter for reports.
//!
//! Every agent or detector report passes through [`decide`] before any model sees it. The
//! filter is pure: the store hands it the report's features, bounded candidate items, and what
//! earlier decisions taught it (aliases and known-distinct pairs), and it returns one of three
//! outcomes:
//!
//! * [`Outcome::Attach`]: a confident duplicate, recorded as an occurrence without a model.
//! * [`Outcome::New`]: clearly novel; filed as a new item without a model.
//! * [`Outcome::Review`]: uncertain; the intake agent decides with the shortlist.
//!
//! Precision comes first: a false merge hides a real problem, while an extra review only costs
//! tokens. Most automatic attaches come from exact fingerprints and learned aliases.

mod canonical;
mod entities;
mod score;
mod similarity;

#[cfg(test)]
pub(crate) mod calibration;
#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;

use bcode_feedback_models::{
    AgentReport, FeedbackId, FeedbackStatus, Fingerprint, MAX_ADJUDICATION_CANDIDATES, Matcher,
    ReportPolicy,
};

pub use canonical::canonical_fingerprint;
pub use entities::normalize_area;

/// Most candidate items scored against one report.
pub const MAX_CANDIDATES: usize = 500;
/// Most bytes of an item's text the filter reads.
pub const MAX_CANDIDATE_TEXT_BYTES: usize = 4 * 1024;
/// Most bytes of an [`Features::entity_signature`] before it is replaced by a hash.
pub const MAX_ENTITY_SIGNATURE_BYTES: usize = 512;

/// Things a report names: tools, plugins, paths, configuration keys and error codes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entities {
    /// Tool names, such as `page_create` or `shell.run`.
    pub tools: BTreeSet<String>,
    /// Plugin ids, such as `bcode.page`.
    pub plugins: BTreeSet<String>,
    /// Normalized file paths.
    pub paths: BTreeSet<String>,
    /// Configuration keys, such as `agent_defaults.build_tools`.
    pub config_keys: BTreeSet<String>,
    /// Error codes, such as `E0277` or `invalid_request`.
    pub error_codes: BTreeSet<String>,
}

/// What the filter compares: a canonical fingerprint, entities, error templates and text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Features {
    /// Application.
    pub app: String,
    /// Area, normalized, when given.
    pub area: Option<String>,
    /// Canonical fingerprint, when the report has or implies one.
    pub fingerprint: Option<Fingerprint>,
    /// Named things.
    pub entities: Entities,
    /// Error messages with numbers, ids, hashes, timestamps and paths replaced by placeholders.
    pub templates: BTreeSet<String>,
    /// Normalized text tokens for similarity.
    pub tokens: Vec<String>,
}

impl Features {
    /// A stable signature of the key entities, used for aliases and known-distinct pairs.
    ///
    /// The signature lists tools, plugins, paths, error codes and error templates, each class
    /// sorted, as `tools=a,b|plugins=c|...`; empty classes are left out. A signature longer
    /// than [`MAX_ENTITY_SIGNATURE_BYTES`] is replaced by `fnv1a64:<hex>` of its bytes.
    #[must_use]
    pub fn entity_signature(&self) -> String {
        let classes: [(&str, &BTreeSet<String>); 5] = [
            ("tools", &self.entities.tools),
            ("plugins", &self.entities.plugins),
            ("paths", &self.entities.paths),
            ("codes", &self.entities.error_codes),
            ("templates", &self.templates),
        ];
        let signature = classes
            .iter()
            .filter(|(_, values)| !values.is_empty())
            .map(|(name, values)| {
                format!(
                    "{name}={}",
                    values
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(",")
                )
            })
            .collect::<Vec<_>>()
            .join("|");
        if signature.len() <= MAX_ENTITY_SIGNATURE_BYTES {
            signature
        } else {
            format!("fnv1a64:{:016x}", fnv1a64(signature.as_bytes()))
        }
    }
}

/// 64-bit FNV-1a over `bytes`.
fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Features of a report.
#[must_use]
pub fn report_features(report: &AgentReport, fingerprint: Option<Fingerprint>) -> Features {
    entities::features(
        &report.app,
        report.area.as_deref(),
        fingerprint,
        &report.item_text(),
    )
}

/// Features of an existing item from its stored text, title and summary.
///
/// Items carry no area here; a store that keeps one sets [`Features::area`] with
/// [`normalize_area`].
#[must_use]
pub fn item_features(
    app: &str,
    text: &str,
    title: Option<&str>,
    summary: Option<&str>,
    fingerprint: Option<Fingerprint>,
) -> Features {
    let mut combined = String::new();
    if let Some(title) = title.map(str::trim).filter(|title| !title.is_empty())
        && !text.trim_start().starts_with(title)
    {
        combined.push_str(title);
        combined.push_str("\n\n");
    }
    combined.push_str(text);
    if let Some(summary) = summary.map(str::trim).filter(|summary| !summary.is_empty()) {
        combined.push_str("\n\n");
        combined.push_str(summary);
    }
    entities::features(app, None, fingerprint, &combined)
}

/// An existing item the report may duplicate.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// The item.
    pub id: FeedbackId,
    /// Its status.
    pub status: FeedbackStatus,
    /// When it was last updated or reported, in Unix milliseconds.
    pub last_active_ms: u64,
    /// Its features.
    pub features: Features,
}

/// What earlier decisions taught the filter about this report.
#[derive(Debug, Clone, Default)]
pub struct Learned {
    /// Items whose alias equals the report's fingerprint and entity signature.
    pub aliases: BTreeSet<FeedbackId>,
    /// Items known to be distinct from reports with this fingerprint and entity signature.
    pub distinct: BTreeSet<FeedbackId>,
}

/// One scored candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scored {
    /// The item.
    pub id: FeedbackId,
    /// Score in thousandths.
    pub score_permille: u16,
    /// How it matched.
    pub matcher: Matcher,
    /// Signals for and against, such as `entities.tools=page_create` or `-kind_mismatch`.
    pub signals: Vec<String>,
}

/// The filter's decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Attach to the best match without a model.
    Attach(Scored),
    /// File as new without a model; carries the best score, if any candidate scored.
    New(Option<Scored>),
    /// Let the intake agent decide among the shortlist, best first.
    Review(Vec<Scored>),
}

/// Score `report` against `candidates` and decide.
///
/// Only the first [`MAX_CANDIDATES`] candidates are read. Candidates of another app, items
/// that are merged, dismissed or of an unrecognized status, and items known to be distinct
/// are never matched. A learned alias, then an equal fingerprint of an exact kind, attaches
/// outright with score 1000. Otherwise the composite score decides:
///
/// * at or above the attach threshold, with supporting entity or template evidence, a second
///   independent piece of evidence and no evidence against, the best candidate is attached;
/// * below the review threshold the report is new;
/// * otherwise up to [`MAX_ADJUDICATION_CANDIDATES`] candidates at or above the review
///   threshold go to review, best first.
///
/// Equal composite scores break by lower item id. Several exact or alias matches prefer open,
/// then agent-resolved, then verified items, and then the most recently active.
#[must_use]
pub fn decide(
    report: &Features,
    candidates: &[Candidate],
    learned: &Learned,
    policy: &ReportPolicy,
    now_ms: u64,
) -> Outcome {
    let eligible: Vec<&Candidate> = candidates
        .iter()
        .take(MAX_CANDIDATES)
        .filter(|candidate| score::eligible(report, candidate, learned))
        .collect();

    if let Some(scored) = score::exact_match(report, &eligible, learned) {
        return Outcome::Attach(scored);
    }

    let documents: Vec<&[String]> = eligible
        .iter()
        .map(|candidate| candidate.features.tokens.as_slice())
        .collect();
    let cosines = similarity::cosines(&report.tokens, &documents);
    let mut scored: Vec<(Scored, bool)> = eligible
        .iter()
        .zip(cosines)
        .map(|(candidate, cosine)| score::composite(report, candidate, cosine, policy, now_ms))
        .collect();
    scored.sort_by(|(a, _), (b, _)| {
        b.score_permille
            .cmp(&a.score_permille)
            .then_with(|| a.id.cmp(&b.id))
    });

    let Some((best, attachable)) = scored.first() else {
        return Outcome::New(None);
    };
    if *attachable && best.score_permille >= policy.attach_threshold {
        return Outcome::Attach(best.clone());
    }
    if best.score_permille < policy.review_threshold {
        return Outcome::New(Some(best.clone()));
    }
    Outcome::Review(
        scored
            .into_iter()
            .map(|(scored, _)| scored)
            .take_while(|scored| scored.score_permille >= policy.review_threshold)
            .take(MAX_ADJUDICATION_CANDIDATES)
            .collect(),
    )
}
