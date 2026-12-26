//! Definition sources, packages, templates and the discovered catalog.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{
    Catalog, CatalogEntry, CatalogPackage, Format, Readiness, RootKind, TemplateSource, Workflow,
};

/// The infix that marks a standalone definition file: `<name>.workflow.<extension>`.
pub const WORKFLOW_FILE_INFIX: &str = ".workflow.";

/// The file stem of a package manifest: `workflow-package.<extension>`.
pub const PACKAGE_MANIFEST_STEM: &str = "workflow-package";

impl Format {
    /// Every format.
    pub const ALL: [Self; 3] = [Self::Toml, Self::Yaml, Self::Json];

    /// Stable lowercase name, as serialized.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Toml => "toml",
            Self::Yaml => "yaml",
            Self::Json => "json",
        }
    }

    /// The preferred file extension.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        self.as_str()
    }

    /// The format of a file extension: `toml`, `yaml`, `yml` or `json`, in any case.
    #[must_use]
    pub fn from_extension(extension: &str) -> Option<Self> {
        match extension.to_ascii_lowercase().as_str() {
            "toml" => Some(Self::Toml),
            "yaml" | "yml" => Some(Self::Yaml),
            "json" => Some(Self::Json),
            _ => None,
        }
    }

    /// The format of a standalone definition file named `<name>.workflow.<extension>`, where
    /// `<name>` is not empty.
    #[must_use]
    pub fn from_workflow_file_name(file_name: &str) -> Option<Self> {
        Self::split_workflow_file_name(file_name).map(|(_, format)| format)
    }

    fn split_workflow_file_name(file_name: &str) -> Option<(&str, Self)> {
        let (stem, extension) = file_name.rsplit_once('.')?;
        let name = stem.strip_suffix(WORKFLOW_FILE_INFIX.trim_end_matches('.'))?;
        if name.is_empty() {
            return None;
        }
        Some((name, Self::from_extension(extension)?))
    }

    /// The format of a standalone definition file at `path`.
    #[must_use]
    pub fn from_workflow_path(path: &Path) -> Option<Self> {
        Self::from_workflow_file_name(path.file_name()?.to_str()?)
    }

    /// The format of a package manifest named `workflow-package.{toml,yaml,json}`.
    #[must_use]
    pub fn from_manifest_file_name(file_name: &str) -> Option<Self> {
        let (stem, extension) = file_name.rsplit_once('.')?;
        if stem != PACKAGE_MANIFEST_STEM || extension.eq_ignore_ascii_case("yml") {
            return None;
        }
        Self::from_extension(extension)
    }

    /// The definition name a standalone file implies: its file name before `.workflow.`.
    #[must_use]
    pub fn workflow_file_stem(file_name: &str) -> Option<&str> {
        Self::split_workflow_file_name(file_name).map(|(name, _)| name)
    }
}

impl std::fmt::Display for Format {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl RootKind {
    /// Stable lowercase name, as serialized.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorkspaceBcode => "workspace_bcode",
            Self::Workspace => "workspace",
            Self::Repository => "repository",
            Self::Config => "config",
            Self::State => "state",
        }
    }
}

impl Readiness {
    /// Whether the entry can be run.
    #[must_use]
    pub const fn is_runnable(self) -> bool {
        matches!(self, Self::Ready)
    }

    /// Stable lowercase name, as serialized.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Invalid => "invalid",
            Self::Ambiguous => "ambiguous",
            Self::Shadowed => "shadowed",
        }
    }
}

/// Member content hashes of a package: member path to definition content hash.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PackageLock {
    /// Member path, relative to the package directory, to content hash.
    pub members: BTreeMap<String, String>,
}

/// A package manifest, `workflow-package.{toml,yaml,json}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageManifest {
    /// The package name.
    pub name: String,
    /// The package version label.
    pub version: String,
    /// Human-readable description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Export name to member file.
    #[serde(default)]
    pub exports: BTreeMap<String, String>,
    /// Member files: plain file names in the package directory.
    #[serde(default)]
    pub members: Vec<String>,
    /// Expected member hashes. Discovery reports listed members whose content differs; members
    /// the lock omits are not checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<PackageLock>,
}

/// A parameterized definition contributed by a plugin. Its `params` schema describes what a
/// caller supplies when instantiating it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Template {
    /// Who contributed it.
    pub source: TemplateSource,
    /// The definition.
    pub workflow: Workflow,
}

/// A definition as catalog entries, package members and run snapshots carry it: the canonical
/// model's JSON.
#[must_use]
pub fn definition_json(workflow: &Workflow) -> Option<serde_json::Value> {
    serde_json::to_value(workflow).ok()
}

impl crate::PackageMember {
    /// The member's parsed definition, when it parsed: the canonical model it carries as JSON.
    #[must_use]
    pub fn workflow(&self) -> Option<Workflow> {
        serde_json::from_value(self.definition.clone()?).ok()
    }
}

impl CatalogEntry {
    /// The definition's description, when it parsed and has one.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.definition.as_ref()?.get("description")?.as_str()
    }

    /// The JSON Schema of the run input, when the definition declares one.
    #[must_use]
    pub fn input_schema(&self) -> Option<&serde_json::Value> {
        self.definition.as_ref()?.get("input")
    }

    /// The parsed definition, when it parsed: the canonical model the entry carries as JSON.
    #[must_use]
    pub fn workflow(&self) -> Option<Workflow> {
        serde_json::from_value(self.definition.clone()?).ok()
    }
}

impl Catalog {
    /// The runnable entry named `name`.
    #[must_use]
    pub fn runnable(&self, name: &str) -> Option<&CatalogEntry> {
        self.entries
            .iter()
            .find(|entry| entry.name == name && entry.readiness.is_runnable())
    }

    /// Every entry named `name`, in precedence order.
    pub fn named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a CatalogEntry> + 'a {
        self.entries.iter().filter(move |entry| entry.name == name)
    }

    /// The first package named `name` in precedence order. Readiness is not considered:
    /// whether an export can run is told by its entry (see [`Self::runnable`]).
    #[must_use]
    pub fn package(&self, name: &str) -> Option<&CatalogPackage> {
        self.packages.iter().find(|package| package.name == name)
    }
}
