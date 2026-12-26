//! An item's timeline, the fields a person set themselves, answers to triage questions, and the
//! requests that change an item after it was recorded.
//!
//! Every change after recording is kept as a [`FeedbackEvent`]: an edited text keeps its previous
//! wording, and the item shows the latest. Replaced triage keeps only its title.
//! Fields a person sets ([`TriageOverrides`]) take precedence over triage; an agent triaging the
//! item again cannot change them.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
    Actor, Facet, FeedbackId, FeedbackStatus, FeedbackValidationError, LinkKind, MAX_FACETS,
    MAX_TAGS, MAX_TEXT_BYTES, MAX_TITLE_BYTES, Matcher, ReportId, ReporterKind, Severity, Triage,
    validate_facets, validate_label, validate_note,
};

/// History size at which edits, notes, answers, field or facet updates and attachment removals
/// are refused. Other changes are still recorded, so a history can grow past it.
pub const MAX_EVENTS: usize = 1_000;

/// One change to an item, with who made it and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackEvent {
    /// When, in Unix milliseconds.
    pub at_ms: u64,
    /// Who made it.
    pub by: Actor,
    /// What changed.
    #[serde(flatten)]
    pub change: FeedbackChange,
}

/// What one [`FeedbackEvent`] changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum FeedbackChange {
    /// The text was replaced; `previous` is the wording before.
    Edited {
        /// Text before the edit.
        previous: String,
        /// Text after the edit.
        text: String,
    },
    /// A note was added.
    Note {
        /// The note.
        text: String,
    },
    /// A triage question was answered.
    Answered {
        /// The question, as triage asked it.
        question: String,
        /// The answer.
        answer: String,
    },
    /// A person set fields; later triage cannot change them.
    FieldsSet {
        /// The fields and their new values.
        fields: TriageOverrides,
    },
    /// A person handed fields back to triage.
    FieldsCleared {
        /// The fields.
        fields: BTreeSet<TriageField>,
    },
    /// A facet was added or changed.
    FacetSet {
        /// The facet as set.
        facet: Facet,
    },
    /// A facet was removed.
    FacetRemoved {
        /// Its key.
        key: String,
    },
    /// A file or directory was attached.
    Attached {
        /// Its number on the item.
        ordinal: u32,
        /// Its name.
        name: String,
    },
    /// An attachment was removed and its stored copy deleted.
    Detached {
        /// Its number on the item.
        ordinal: u32,
        /// Its name.
        name: String,
    },
    /// The status changed.
    StatusChanged {
        /// Status before.
        from: FeedbackStatus,
        /// Status after.
        to: FeedbackStatus,
        /// Why.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// The item was linked to another.
    Linked {
        /// Relationship from this item.
        kind: LinkKind,
        /// The other item.
        target: FeedbackId,
    },
    /// An agent recorded triage.
    Triaged {
        /// The title triage gave it.
        title: String,
    },
    /// Triage was asked for again.
    RetriageRequested {
        /// Why.
        reason: String,
    },
    /// The item was filed from a report.
    Filed {
        /// The report.
        report: ReportId,
        /// Who filed it.
        reporter: ReporterKind,
    },
    /// A report became an occurrence, or repeated one.
    ///
    /// The report that filed the item is its first occurrence ([`Matcher::Origin`]), not a
    /// recurrence.
    Occurred {
        /// The occurrence.
        occurrence: u64,
        /// The report.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        report: Option<ReportId>,
        /// How it matched.
        matcher: Matcher,
        /// Match score in thousandths.
        score_permille: u16,
        /// Why it matched.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        signals: Vec<String>,
        /// A repeat within a session that already reported it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        repeat: bool,
    },
    /// An occurrence was detached and its report sent back to the intake agent.
    OccurrenceDetached {
        /// The occurrence.
        occurrence: u64,
        /// Its report.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        report: Option<ReportId>,
        /// Why.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The intake agent decided what a report is.
    Decided {
        /// The report.
        report: ReportId,
        /// `attach`, `new` or `related`; for a spot-check, `audit_agree` or `audit_disagree`.
        decision: String,
        /// The agent's reasoning.
        reasoning: String,
    },
    /// This item was merged into another.
    MergedInto {
        /// The surviving item.
        survivor: FeedbackId,
        /// The merge.
        merge: u64,
        /// Why.
        reasoning: String,
    },
    /// Another item was merged into this one.
    Absorbed {
        /// The merged item.
        loser: FeedbackId,
        /// The merge.
        merge: u64,
        /// Occurrences that moved here.
        occurrences: u32,
        /// Notes that moved here.
        notes: u32,
    },
    /// A merge was undone.
    MergeUndone {
        /// The merge.
        merge: u64,
        /// The other item of the merge.
        other: FeedbackId,
    },
    /// The item was verified fixed, then reported again.
    RegressionSuspected {
        /// The report.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        report: Option<ReportId>,
    },
    /// A person cleared a suspected regression.
    RegressionCleared,
    /// A change a newer build recorded; shown as unknown and never written by this build.
    #[serde(other)]
    Unrecognized,
}

impl FeedbackChange {
    /// Stable name of the kind, as stored for filtering.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Edited { .. } => "edited",
            Self::Note { .. } => "note",
            Self::Answered { .. } => "answered",
            Self::FieldsSet { .. } => "fields_set",
            Self::FieldsCleared { .. } => "fields_cleared",
            Self::FacetSet { .. } => "facet_set",
            Self::FacetRemoved { .. } => "facet_removed",
            Self::Attached { .. } => "attached",
            Self::Detached { .. } => "detached",
            Self::StatusChanged { .. } => "status_changed",
            Self::Linked { .. } => "linked",
            Self::Triaged { .. } => "triaged",
            Self::RetriageRequested { .. } => "retriage_requested",
            Self::Filed { .. } => "filed",
            Self::Occurred { .. } => "occurred",
            Self::OccurrenceDetached { .. } => "occurrence_detached",
            Self::Decided { .. } => "decided",
            Self::MergedInto { .. } => "merged_into",
            Self::Absorbed { .. } => "absorbed",
            Self::MergeUndone { .. } => "merge_undone",
            Self::RegressionSuspected { .. } => "regression_suspected",
            Self::RegressionCleared => "regression_cleared",
            Self::Unrecognized => "unrecognized",
        }
    }
}

/// A triage field a person can set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriageField {
    /// The one-line title.
    Title,
    /// The broad kind.
    Category,
    /// How much it matters.
    Severity,
    /// The labels.
    Tags,
}

/// Triage fields a person set. Each set field wins over triage until the person clears it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageOverrides {
    /// Title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Severity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<Severity>,
    /// The whole tag set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<BTreeSet<String>>,
}

impl TriageOverrides {
    /// Whether no field is set.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.category.is_none()
            && self.severity.is_none()
            && self.tags.is_none()
    }

    /// The fields that are set.
    #[must_use]
    pub fn fields(&self) -> BTreeSet<TriageField> {
        [
            (self.title.is_some(), TriageField::Title),
            (self.category.is_some(), TriageField::Category),
            (self.severity.is_some(), TriageField::Severity),
            (self.tags.is_some(), TriageField::Tags),
        ]
        .into_iter()
        .filter_map(|(set, field)| set.then_some(field))
        .collect()
    }

    /// Set every field `other` sets.
    pub fn merge(&mut self, other: &Self) {
        if let Some(title) = &other.title {
            self.title = Some(title.clone());
        }
        if let Some(category) = &other.category {
            self.category = Some(category.clone());
        }
        if let Some(severity) = other.severity {
            self.severity = Some(severity);
        }
        if let Some(tags) = &other.tags {
            self.tags = Some(tags.clone());
        }
    }

    /// Unset `fields`.
    pub fn clear(&mut self, fields: &BTreeSet<TriageField>) {
        for field in fields {
            match field {
                TriageField::Title => self.title = None,
                TriageField::Category => self.category = None,
                TriageField::Severity => self.severity = None,
                TriageField::Tags => self.tags = None,
            }
        }
    }

    /// The triage a person sees: `triage` with every set field replaced. Without triage, the
    /// set fields alone, with an empty title if none is set; `None` when no field is set either.
    #[must_use]
    pub fn apply(&self, triage: Option<&Triage>) -> Option<Triage> {
        let mut effective = match (triage, &self.title) {
            (Some(triage), _) => triage.clone(),
            (None, Some(title)) => Triage {
                title: title.clone(),
                ..Triage::default()
            },
            (None, None) if self.is_empty() => return None,
            (None, None) => Triage::default(),
        };
        if let Some(title) = &self.title {
            effective.title.clone_from(title);
        }
        if let Some(category) = &self.category {
            effective.category = Some(category.clone());
        }
        if let Some(severity) = self.severity {
            effective.severity = Some(severity);
        }
        if let Some(tags) = &self.tags {
            effective.tags.clone_from(tags);
        }
        Some(effective)
    }

    /// Check every set field.
    ///
    /// # Errors
    /// A title, label or tag-count error for out-of-bounds values.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        if let Some(title) = &self.title {
            validate_title(title)?;
        }
        if let Some(category) = &self.category {
            validate_label(category)?;
        }
        if let Some(tags) = &self.tags {
            if tags.len() > MAX_TAGS {
                return Err(FeedbackValidationError::TooManyTags);
            }
            tags.iter().try_for_each(|tag| validate_label(tag))?;
        }
        Ok(())
    }
}

/// An answer to one triage question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackAnswer {
    /// The question, as triage asked it.
    pub question: String,
    /// The answer.
    pub answer: String,
    /// When, in Unix milliseconds.
    pub at_ms: u64,
}

/// Replace an item's text, keeping the previous wording in its history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditFeedbackRequest {
    /// The item.
    pub id: FeedbackId,
    /// The new text. When unchanged, nothing happens unless [`Self::retriage`] is `Some(true)`,
    /// which triages again.
    pub text: String,
    /// Triage again: `None` re-triages an item that was triaged, or whose triage was asked for
    /// and not skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retriage: Option<bool>,
}

impl EditFeedbackRequest {
    /// Check every bound.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidText`] for empty or oversized text.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        validate_text(&self.text)
    }
}

/// Add a note to an item's history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteFeedbackRequest {
    /// The item.
    pub id: FeedbackId,
    /// Who writes it. The `note` and `agent-note` service operations ignore this and use
    /// [`Actor::User`] and [`Actor::Agent`].
    pub actor: Actor,
    /// The note.
    pub text: String,
    /// Triage again with the note.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retriage: bool,
}

impl NoteFeedbackRequest {
    /// Check every bound.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidNote`] for an empty or oversized note.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        validate_note(&self.text)
    }
}

/// Answer one of the item's open triage questions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerFeedbackRequest {
    /// The item.
    pub id: FeedbackId,
    /// Which unanswered question, from 1; `None` when the item has exactly one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<u32>,
    /// The answer.
    pub answer: String,
    /// Triage again with the answer: `None` re-triages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retriage: Option<bool>,
}

impl AnswerFeedbackRequest {
    /// Check every bound.
    ///
    /// # Errors
    /// [`FeedbackValidationError::InvalidNote`] for an empty or oversized answer.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        validate_note(&self.answer)
    }
}

/// Set fields and facets of an item, as the person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateFeedbackRequest {
    /// The item.
    pub id: FeedbackId,
    /// Fields to set; each then wins over triage.
    #[serde(default, skip_serializing_if = "TriageOverrides::is_empty")]
    pub set: TriageOverrides,
    /// Tags to add to the item's current tags; the resulting set wins over triage.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub add_tags: BTreeSet<String>,
    /// Tags to remove from the item's current tags; the resulting set wins over triage.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub remove_tags: BTreeSet<String>,
    /// Fields to hand back to triage.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub clear: BTreeSet<TriageField>,
    /// Facets to add or replace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub set_facets: Vec<Facet>,
    /// Facet keys to remove.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub remove_facets: BTreeSet<String>,
    /// Triage again after the change.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retriage: bool,
}

impl UpdateFeedbackRequest {
    /// A request that changes nothing yet.
    #[must_use]
    pub fn new(id: FeedbackId) -> Self {
        Self {
            id,
            set: TriageOverrides::default(),
            add_tags: BTreeSet::new(),
            remove_tags: BTreeSet::new(),
            clear: BTreeSet::new(),
            set_facets: Vec::new(),
            remove_facets: BTreeSet::new(),
            retriage: false,
        }
    }

    /// Whether the request changes no field, tag or facet; [`Self::retriage`] is not considered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
            && self.add_tags.is_empty()
            && self.remove_tags.is_empty()
            && self.clear.is_empty()
            && self.set_facets.is_empty()
            && self.remove_facets.is_empty()
    }

    /// Check every bound.
    ///
    /// # Errors
    /// A title, label, tag-count or facet error for out-of-bounds values.
    pub fn validate(&self) -> Result<(), FeedbackValidationError> {
        self.set.validate()?;
        if self.add_tags.len() > MAX_TAGS || self.remove_tags.len() > MAX_TAGS {
            return Err(FeedbackValidationError::TooManyTags);
        }
        self.add_tags
            .iter()
            .chain(&self.remove_tags)
            .try_for_each(|tag| validate_label(tag))?;
        validate_facets(&self.set_facets)?;
        if self.remove_facets.len() > MAX_FACETS {
            return Err(FeedbackValidationError::TooManyFacets);
        }
        for key in &self.remove_facets {
            if !crate::is_identifier(key, crate::MAX_FACET_KEY_BYTES) {
                return Err(FeedbackValidationError::InvalidFacetKey(key.clone()));
            }
        }
        Ok(())
    }
}

/// Remove an attachment and delete its stored copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachFeedbackRequest {
    /// The item.
    pub id: FeedbackId,
    /// The attachment's [`ordinal`](crate::FeedbackAttachment::ordinal), not its list position.
    pub ordinal: u32,
    /// Who removes it; only a person may. The `detach` service operation ignores this and uses
    /// [`Actor::User`].
    pub actor: Actor,
}

pub fn validate_title(title: &str) -> Result<(), FeedbackValidationError> {
    if title.trim().is_empty() || title.len() > MAX_TITLE_BYTES || title.contains(['\n', '\r']) {
        return Err(FeedbackValidationError::InvalidTitle);
    }
    Ok(())
}

pub fn validate_text(text: &str) -> Result<(), FeedbackValidationError> {
    if text.trim().is_empty() || text.len() > MAX_TEXT_BYTES {
        return Err(FeedbackValidationError::InvalidText);
    }
    Ok(())
}

/// The questions of `triage` that `answers` do not answer yet, in triage's order.
#[must_use]
pub fn unanswered<'a>(triage: Option<&'a Triage>, answers: &[FeedbackAnswer]) -> Vec<&'a str> {
    triage
        .iter()
        .flat_map(|triage| &triage.open_questions)
        .filter(|question| !answers.iter().any(|answer| &answer.question == *question))
        .map(String::as_str)
        .collect()
}
