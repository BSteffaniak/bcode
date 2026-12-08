//! Calibration of [`decide`] over the labelled fixture pairs.
//!
//! Each pair's existing report becomes an open candidate among a few unrelated background
//! items, and the later report is decided against them. Store tests can call [`run`] with
//! their own policy.

use std::fmt;

use bcode_feedback_models::{AgentReport, FeedbackId, FeedbackStatus, ReportPolicy};

use super::fixtures::{FixtureReport, Label, PAIRS, Pair};
use super::{
    Candidate, Features, Learned, Outcome, canonical_fingerprint, decide, item_features,
    normalize_area, report_features,
};

/// When the fixtures are decided.
pub const NOW_MS: u64 = 1_800_000_000_000;
/// The pair's own candidate.
const PAIR_ITEM: FeedbackId = FeedbackId(1);

/// Unrelated items every pair is decided among, for realistic word frequencies.
const BACKGROUND: &[(&str, &str)] = &[
    (
        "Transcript scrolls to top on resize",
        "Resizing the terminal while a reply streams makes the transcript jump to the top.",
    ),
    (
        "Session list slow with many sessions",
        "Opening the session picker takes several seconds once there are hundreds of sessions.",
    ),
    (
        "Model picker hides custom providers",
        "Custom providers configured in providers.toml do not appear in the model picker.",
    ),
    (
        "Selection copies trailing spaces",
        "Copying a selection from the transcript includes trailing spaces on every line.",
    ),
    (
        "Compaction loses the task list",
        "After the context was compacted the agent forgot the remaining items of its task list.",
    ),
    (
        "Status bar shows stale token count",
        "The token counter in the status bar does not update until the next turn starts.",
    ),
];

/// Outcome of one pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Attached to the pair's own item.
    Attach,
    /// The pair's item was on the review shortlist.
    Review,
    /// Filed as new, or the pair's item was not considered.
    New,
    /// Attached to an unrelated background item.
    AttachElsewhere,
}

/// Counts per label and verdict, with the names of pairs that went wrong.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Split {
    /// Duplicates: attach, review, new.
    pub duplicates: [usize; 3],
    /// Distincts: attach, review, new.
    pub distincts: [usize; 3],
    /// Distinct pairs that attached, and any attach to a background item.
    pub false_attaches: Vec<&'static str>,
    /// Duplicate pairs with equal exact fingerprints that did not attach.
    pub missed_exact: Vec<&'static str>,
    /// Every pair's name, label, verdict and best score.
    pub rows: Vec<String>,
}

impl fmt::Display for Split {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for row in &self.rows {
            writeln!(f, "{row}")?;
        }
        let [da, dr, dn] = self.duplicates;
        let [xa, xr, xn] = self.distincts;
        writeln!(f, "duplicates: attach={da} review={dr} new={dn}")?;
        writeln!(f, "distincts:  attach={xa} review={xr} new={xn}")?;
        writeln!(f, "false attaches: {:?}", self.false_attaches)?;
        write!(f, "missed exact: {:?}", self.missed_exact)
    }
}

/// The report an agent would file.
#[must_use]
pub fn agent_report(app: &str, fixture: &FixtureReport) -> AgentReport {
    AgentReport {
        app: app.to_owned(),
        title: fixture.title.to_owned(),
        what_happened: fixture.what.to_owned(),
        expected: None,
        impact: None,
        evidence: fixture.evidence.map(str::to_owned),
        area: fixture.area.map(str::to_owned),
        fingerprint: fixture.hint.map(str::to_owned),
    }
}

/// The features of an incoming report.
#[must_use]
pub fn incoming_features(app: &str, fixture: &FixtureReport) -> Features {
    let report = agent_report(app, fixture);
    let fingerprint = canonical_fingerprint(report.fingerprint.as_deref(), &report);
    report_features(&report, fingerprint)
}

/// An item filed from `fixture`, as the store would read it back.
#[must_use]
pub fn existing_candidate(id: FeedbackId, app: &str, fixture: &FixtureReport) -> Candidate {
    let report = agent_report(app, fixture);
    let fingerprint = canonical_fingerprint(report.fingerprint.as_deref(), &report);
    let mut features = item_features(
        app,
        &report.item_text(),
        Some(&report.title),
        None,
        fingerprint,
    );
    features.area = report.area.as_deref().map(normalize_area);
    Candidate {
        id,
        status: FeedbackStatus::Open,
        last_active_ms: NOW_MS,
        features,
    }
}

fn background() -> Vec<Candidate> {
    (1000_u64..)
        .zip(BACKGROUND)
        .map(|(id, (title, what))| {
            existing_candidate(
                FeedbackId(id),
                "bcode",
                &FixtureReport {
                    title,
                    what,
                    evidence: None,
                    area: None,
                    hint: None,
                },
            )
        })
        .collect()
}

/// Decide one pair.
#[must_use]
pub fn verdict(pair: &Pair, policy: &ReportPolicy) -> (Verdict, Outcome) {
    let mut candidates = vec![existing_candidate(PAIR_ITEM, "bcode", &pair.existing)];
    candidates.extend(background());
    let report = incoming_features(pair.app, &pair.incoming);
    let outcome = decide(&report, &candidates, &Learned::default(), policy, NOW_MS);
    let verdict = match &outcome {
        Outcome::Attach(scored) if scored.id == PAIR_ITEM => Verdict::Attach,
        Outcome::Attach(_) => Verdict::AttachElsewhere,
        Outcome::Review(list) if list.iter().any(|scored| scored.id == PAIR_ITEM) => {
            Verdict::Review
        }
        Outcome::Review(_) | Outcome::New(_) => Verdict::New,
    };
    (verdict, outcome)
}

/// Decide every fixture pair under `policy`.
#[must_use]
pub fn run(policy: &ReportPolicy) -> Split {
    let mut split = Split::default();
    for pair in PAIRS {
        let (verdict, outcome) = verdict(pair, policy);
        let counts = match pair.label {
            Label::Duplicate => &mut split.duplicates,
            Label::Distinct => &mut split.distincts,
        };
        match verdict {
            Verdict::Attach => counts[0] += 1,
            Verdict::Review => counts[1] += 1,
            Verdict::New | Verdict::AttachElsewhere => counts[2] += 1,
        }
        if verdict == Verdict::AttachElsewhere
            || (pair.label == Label::Distinct && verdict == Verdict::Attach)
        {
            split.false_attaches.push(pair.name);
        }
        let existing = incoming_features("bcode", &pair.existing).fingerprint;
        let incoming = incoming_features(pair.app, &pair.incoming).fingerprint;
        if pair.label == Label::Duplicate
            && existing.is_some()
            && existing == incoming
            && existing.as_ref().is_some_and(|fp| fp.kind.is_exact())
            && verdict != Verdict::Attach
        {
            split.missed_exact.push(pair.name);
        }
        let best = match &outcome {
            Outcome::Attach(scored) => Some(scored),
            Outcome::Review(list) => list.first(),
            Outcome::New(scored) => scored.as_ref(),
        };
        split.rows.push(format!(
            "{:<9} {:<16} {:>4} {:<55} {}",
            format!("{:?}", pair.label),
            format!("{verdict:?}"),
            best.map_or(0, |scored| scored.score_permille),
            pair.name,
            best.map(|scored| scored.signals.join(" "))
                .unwrap_or_default(),
        ));
    }
    split
}
