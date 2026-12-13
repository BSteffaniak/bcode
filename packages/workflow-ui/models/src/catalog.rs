//! The definition catalog: what can be run, where it comes from and whether it is valid.

use serde::{Deserialize, Serialize};

use crate::workflow::{RunGraph, Schema, Workflow};

/// How serious a diagnostic is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Worth knowing; the definition runs.
    Info,
    /// Probably a mistake; the definition still runs.
    Warning,
    /// The definition cannot run.
    Error,
}

impl Severity {
    /// The severity's stable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// One problem found in a definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    /// How serious it is.
    pub severity: Severity,
    /// What is wrong.
    pub message: String,
    /// Where: a step key, a field path or a file position, as the producer words it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
}

impl Diagnostic {
    /// A diagnostic without a location.
    #[must_use]
    pub fn new(severity: Severity, message: impl Into<String>) -> Self {
        Self {
            severity,
            message: message.into(),
            location: None,
        }
    }

    /// The same diagnostic at `location`.
    #[must_use]
    pub fn at(mut self, location: impl Into<String>) -> Self {
        self.location = Some(location.into());
        self
    }
}

/// Whether a catalog entry can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Readiness {
    /// Valid, without warnings.
    Ready,
    /// Valid, with warnings.
    Warnings,
    /// Invalid: it cannot start.
    Invalid,
}

impl Readiness {
    /// The readiness implied by `diagnostics`: the worst severity decides.
    #[must_use]
    pub fn of(diagnostics: &[Diagnostic]) -> Self {
        match diagnostics.iter().map(|d| d.severity).max() {
            Some(Severity::Error) => Self::Invalid,
            Some(Severity::Warning) => Self::Warnings,
            Some(Severity::Info) | None => Self::Ready,
        }
    }

    /// Whether a run can start.
    #[must_use]
    pub const fn can_start(self) -> bool {
        !matches!(self, Self::Invalid)
    }

    /// The readiness's stable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Warnings => "warnings",
            Self::Invalid => "invalid",
        }
    }
}

/// Where a catalog entry was found.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CatalogSource {
    /// The kind of source, such as `project`, `user`, `bundled` or a package name. The UI
    /// filters by it and shows it as given.
    pub kind: String,
    /// The definition's file, when it has one. Saving an edited definition writes here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl CatalogSource {
    /// A source of `kind` with no file.
    #[must_use]
    pub fn new(kind: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            path: None,
        }
    }

    /// The same source read from `path`.
    #[must_use]
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }
}

/// One runnable definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    /// The definition's name, unique in the catalog.
    pub name: String,
    /// Its description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Where it was found.
    pub source: CatalogSource,
    /// The canonical definition, when the source parsed. Absent for an unparsable file or a
    /// script that only declares an outline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<Workflow>,
    /// A script's declared outline. When absent, the UI derives one from
    /// [`Self::definition`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outline: Option<RunGraph>,
    /// Problems found while loading or validating it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<Diagnostic>,
}

impl CatalogEntry {
    /// An entry for `definition` found at `source`, without diagnostics.
    #[must_use]
    pub fn new(definition: Workflow, source: CatalogSource) -> Self {
        Self {
            name: definition.name.clone(),
            description: definition.description.clone(),
            source,
            definition: Some(definition),
            outline: None,
            diagnostics: Vec::new(),
        }
    }

    /// Whether it can run: from its diagnostics, and invalid without a definition or outline.
    #[must_use]
    pub fn readiness(&self) -> Readiness {
        if self.definition.is_none() && self.outline.is_none() {
            return Readiness::Invalid;
        }
        Readiness::of(&self.diagnostics)
    }

    /// The schema of the run input, when the definition declares one.
    #[must_use]
    pub fn input_schema(&self) -> Option<&Schema> {
        self.definition.as_ref().and_then(|d| d.input.as_ref())
    }
}

/// The whole catalog at one moment.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CatalogSnapshot {
    /// Entries in display order.
    pub entries: Vec<CatalogEntry>,
}
