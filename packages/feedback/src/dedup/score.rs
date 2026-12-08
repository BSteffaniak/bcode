//! Exact matching and the composite similarity score.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use bcode_feedback_models::{
    FeedbackStatus, Fingerprint, MAX_SIGNAL_BYTES, MAX_SIGNALS, Matcher, ReportPolicy, clip,
};

use super::{Candidate, Features, Learned, Scored};

/// Score of an exact or alias match.
const EXACT_SCORE: u16 = 1000;
/// Weight of full text similarity.
const TEXT_WEIGHT: f64 = 400.0;
/// Weights of full overlap per entity class.
const TOOLS_WEIGHT: f64 = 350.0;
const PLUGINS_WEIGHT: f64 = 250.0;
const PATHS_WEIGHT: f64 = 250.0;
const CODES_WEIGHT: f64 = 200.0;
const CONFIG_WEIGHT: f64 = 200.0;
/// Most the entity classes add together.
const MAX_ENTITY_POINTS: i32 = 450;
/// A shared error template.
const TEMPLATE_POINTS: i32 = 250;
/// Equal fingerprints of a kind that needs more evidence.
const FINGERPRINT_POINTS: i32 = 300;
/// Fingerprints of the same kind with different subjects.
const KIND_POINTS: i32 = 80;
/// The same area.
const AREA_POINTS: i32 = 50;
/// Both name tools, none in common.
const TOOLS_DISJOINT_PENALTY: i32 = 500;
/// Both name plugins, none in common.
const PLUGINS_DISJOINT_PENALTY: i32 = 300;
/// Both name paths, none in common.
const PATHS_DISJOINT_PENALTY: i32 = 200;
/// Both name error codes, none in common.
const CODES_DISJOINT_PENALTY: i32 = 150;
/// Both have fingerprints of different kinds.
const KIND_MISMATCH_PENALTY: i32 = 250;
/// Both have fingerprints of the same exact kind about different things.
const SUBJECT_MISMATCH_PENALTY: i32 = 400;
/// The candidate was resolved long ago.
const STALE_CLOSED_PENALTY: i32 = 150;
/// How long after its last activity a resolved item counts as closed long ago.
const STALE_CLOSED_MS: u64 = 90 * 24 * 60 * 60 * 1000;
/// Overlap of an entity class that counts as supporting evidence.
const EVIDENCE_JACCARD: f64 = 0.5;
/// Text similarity that counts as corroboration.
const CORROBORATING_TEXT: f64 = 0.5;

/// Whether `candidate` may match `report` at all.
pub(super) fn eligible(report: &Features, candidate: &Candidate, learned: &Learned) -> bool {
    !learned.distinct.contains(&candidate.id)
        && candidate.features.app == report.app
        && !matches!(
            candidate.status,
            FeedbackStatus::Merged | FeedbackStatus::Dismissed | FeedbackStatus::Unrecognized
        )
}

/// Preference among several exact matches: open, then agent-resolved, then verified, then
/// most recently active, then lower id.
fn exact_preference(a: &Candidate, b: &Candidate) -> Ordering {
    const fn rank(status: FeedbackStatus) -> u8 {
        match status {
            FeedbackStatus::Open => 0,
            FeedbackStatus::AgentResolved => 1,
            FeedbackStatus::Verified => 2,
            _ => 3,
        }
    }
    rank(a.status)
        .cmp(&rank(b.status))
        .then_with(|| b.last_active_ms.cmp(&a.last_active_ms))
        .then_with(|| a.id.cmp(&b.id))
}

/// An alias hit, then an equal fingerprint of an exact kind.
pub(super) fn exact_match(
    report: &Features,
    eligible: &[&Candidate],
    learned: &Learned,
) -> Option<Scored> {
    let fingerprint_signal = report
        .fingerprint
        .as_ref()
        .map(|fingerprint| signal(&format!("fingerprint={fingerprint}")));
    if let Some(candidate) = eligible
        .iter()
        .filter(|candidate| learned.aliases.contains(&candidate.id))
        .min_by(|a, b| exact_preference(a, b))
    {
        return Some(Scored {
            id: candidate.id,
            score_permille: EXACT_SCORE,
            matcher: Matcher::Alias,
            signals: std::iter::once("alias".to_owned())
                .chain(fingerprint_signal)
                .collect(),
        });
    }
    let fingerprint = report
        .fingerprint
        .as_ref()
        .filter(|fingerprint| fingerprint.kind.is_exact())?;
    let candidate = eligible
        .iter()
        .filter(|candidate| candidate.features.fingerprint.as_ref() == Some(fingerprint))
        .min_by(|a, b| exact_preference(a, b))?;
    Some(Scored {
        id: candidate.id,
        score_permille: EXACT_SCORE,
        matcher: Matcher::Fingerprint,
        signals: fingerprint_signal.into_iter().collect(),
    })
}

/// Jaccard overlap of two sets; `None` when either is empty.
fn jaccard<'a>(a: &'a BTreeSet<String>, b: &'a BTreeSet<String>) -> Option<(f64, Vec<&'a str>)> {
    if a.is_empty() || b.is_empty() {
        return None;
    }
    let shared: Vec<&str> = a.intersection(b).map(String::as_str).collect();
    let union = a.union(b).count();
    Some((ratio(shared.len(), union), shared))
}

/// `part / whole` for small counts.
fn ratio(part: usize, whole: usize) -> f64 {
    let part = u32::try_from(part).unwrap_or(u32::MAX);
    let whole = u32::try_from(whole).unwrap_or(u32::MAX).max(1);
    f64::from(part) / f64::from(whole)
}

/// `value` rounded to whole points; `value` is within a few thousand.
#[allow(clippy::cast_possible_truncation)]
const fn points(value: f64) -> i32 {
    value.round().clamp(-10_000.0, 10_000.0) as i32
}

/// A signal cut to [`MAX_SIGNAL_BYTES`] on one line.
fn signal(text: &str) -> String {
    clip(&text.replace('\n', " "), MAX_SIGNAL_BYTES)
}

/// Independent kinds of positive evidence.
#[derive(Default)]
struct Evidence {
    entity: bool,
    template: bool,
    fingerprint: bool,
}

/// Positive and negative evidence gathered for one candidate.
#[derive(Default)]
struct Tally {
    points: i32,
    signals: Vec<String>,
    negatives: bool,
    evidence: Evidence,
}

impl Tally {
    fn add(&mut self, points: i32, text: &str) {
        self.points += points;
        self.signals.push(signal(text));
    }

    fn subtract(&mut self, points: i32, text: &str) {
        self.points -= points;
        self.negatives = true;
        self.signals.push(signal(&format!("-{text}")));
    }
}

/// The composite score of `candidate`, and whether it may attach without a model.
///
/// A candidate may attach only with supporting entity or template evidence, a second
/// independent piece of evidence, and no evidence against; otherwise its score is held just
/// below the attach threshold so it goes to review.
pub(super) fn composite(
    report: &Features,
    candidate: &Candidate,
    cosine: f64,
    policy: &ReportPolicy,
    now_ms: u64,
) -> (Scored, bool) {
    let other = &candidate.features;
    let mut tally = Tally::default();

    fingerprints(
        report.fingerprint.as_ref(),
        other.fingerprint.as_ref(),
        &mut tally,
    );
    entities(report, other, &mut tally);

    let shared_templates: Vec<&String> = report.templates.intersection(&other.templates).collect();
    if let Some(template) = shared_templates.first() {
        tally.evidence.template = true;
        tally.add(TEMPLATE_POINTS, &format!("template={template}"));
    }

    tally.add(points(cosine * TEXT_WEIGHT), &format!("text={cosine:.2}"));

    if report.area.is_some() && report.area == other.area {
        tally.add(AREA_POINTS, "area");
    }

    if matches!(
        candidate.status,
        FeedbackStatus::AgentResolved | FeedbackStatus::Verified
    ) && now_ms.saturating_sub(candidate.last_active_ms) > STALE_CLOSED_MS
    {
        tally.subtract(STALE_CLOSED_PENALTY, "stale_closed");
    }

    let corroborations = [
        tally.evidence.entity,
        tally.evidence.template,
        tally.evidence.fingerprint,
        cosine >= CORROBORATING_TEXT,
    ]
    .into_iter()
    .filter(|present| *present)
    .count();
    let attachable = (tally.evidence.entity || tally.evidence.template)
        && corroborations >= 2
        && !tally.negatives;

    let raw = u16::try_from(tally.points.clamp(0, 1000)).unwrap_or(0);
    let ceiling = policy.attach_threshold.saturating_sub(1);
    let mut signals = tally.signals;
    let score_permille = if !attachable && raw > ceiling {
        signals.push("cap=review".to_owned());
        ceiling
    } else {
        raw
    };
    if signals.len() > MAX_SIGNALS {
        let cap = signals.pop();
        signals.truncate(MAX_SIGNALS - 1);
        signals.extend(cap);
    }
    (
        Scored {
            id: candidate.id,
            score_permille,
            matcher: Matcher::Similarity,
            signals,
        },
        attachable,
    )
}

fn fingerprints(report: Option<&Fingerprint>, other: Option<&Fingerprint>, tally: &mut Tally) {
    let (Some(report), Some(other)) = (report, other) else {
        return;
    };
    if report == other {
        tally.evidence.fingerprint = true;
        tally.add(FINGERPRINT_POINTS, &format!("fingerprint={report}"));
    } else if report.kind != other.kind {
        tally.subtract(KIND_MISMATCH_PENALTY, "kind_mismatch");
    } else if report.kind.is_exact() {
        tally.subtract(SUBJECT_MISMATCH_PENALTY, "subject_mismatch");
    } else {
        tally.add(KIND_POINTS, &format!("kind={}", report.kind.as_str()));
    }
}

fn entities(report: &Features, other: &Features, tally: &mut Tally) {
    let classes = [
        (
            "tools",
            &report.entities.tools,
            &other.entities.tools,
            TOOLS_WEIGHT,
            TOOLS_DISJOINT_PENALTY,
        ),
        (
            "plugins",
            &report.entities.plugins,
            &other.entities.plugins,
            PLUGINS_WEIGHT,
            PLUGINS_DISJOINT_PENALTY,
        ),
        (
            "paths",
            &report.entities.paths,
            &other.entities.paths,
            PATHS_WEIGHT,
            PATHS_DISJOINT_PENALTY,
        ),
        (
            "codes",
            &report.entities.error_codes,
            &other.entities.error_codes,
            CODES_WEIGHT,
            CODES_DISJOINT_PENALTY,
        ),
        (
            "config",
            &report.entities.config_keys,
            &other.entities.config_keys,
            CONFIG_WEIGHT,
            0,
        ),
    ];
    let mut gained = 0;
    for (name, ours, theirs, weight, penalty) in classes {
        let Some((overlap, shared)) = jaccard(ours, theirs) else {
            continue;
        };
        if shared.is_empty() {
            if penalty > 0 {
                tally.subtract(penalty, &format!("{name}_disjoint"));
            }
            continue;
        }
        if overlap >= EVIDENCE_JACCARD {
            tally.evidence.entity = true;
        }
        let earned = points(overlap * weight).min(MAX_ENTITY_POINTS - gained);
        gained += earned;
        tally.add(earned, &format!("entities.{name}={}", shared.join(",")));
    }
}
