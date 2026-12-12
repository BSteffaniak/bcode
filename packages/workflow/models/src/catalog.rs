//! Definition sources, packages, templates and the discovered catalog.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Diagnostic, RunGraph, Schema, Workflow};

/// The infix that marks a standalone definition file: `<name>.workflow.<extension>`.
pub const WORKFLOW_FILE_INFIX: &str = ".workflow.";

/// The file stem of a package manifest: `workflow-package.<extension>`.
pub const PACKAGE_MANIFEST_STEM: &str = "workflow-package";

/// A text representation of a definition or package manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// TOML.
    Toml,
    /// YAML.
    Yaml,
    /// JSON.
    Json,
}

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

/// Where a discovery root sits in the precedence order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootKind {
    /// `<workspace>/.bcode/workflows`.
    WorkspaceBcode,
    /// `<workspace>/workflows`.
    Workspace,
    /// A configured repository root.
    Repository,
    /// `<config_dir>/workflows`.
    Config,
    /// `<state_dir>/workflows`.
    State,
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

/// A directory scanned for definitions. Lower tiers take precedence; roots sharing a tier have
/// equal precedence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryRoot {
    /// The directory.
    pub path: PathBuf,
    /// What the root is.
    pub kind: RootKind,
    /// Its precedence; lower wins.
    pub tier: u32,
}

/// Whether a catalog entry can be run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Readiness {
    /// Valid and selected for its name.
    Ready,
    /// The source has errors; see the entry's diagnostics.
    Invalid,
    /// Another source of equal precedence has the same name.
    Ambiguous,
    /// A source of higher precedence has the same name.
    Shadowed,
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
    /// Member files, relative to the package directory.
    #[serde(default)]
    pub members: Vec<String>,
    /// Expected member hashes. Discovery reports members whose content differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<PackageLock>,
}

/// Which package export a catalog entry is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageExport {
    /// The package name.
    pub package: String,
    /// The package version label.
    pub version: String,
    /// The export name.
    pub export: String,
    /// The member file the export names.
    pub member: String,
}

/// One member of a discovered package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageMember {
    /// The member file, relative to the package directory.
    pub path: String,
    /// The definition's content hash, when it parsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// The definition, when it parsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<Workflow>,
    /// Findings about the member.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<Diagnostic>,
}

/// A discovered package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogPackage {
    /// The package name; the directory name when the manifest is unreadable.
    pub name: String,
    /// The version label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The package directory.
    pub path: PathBuf,
    /// The manifest's format.
    pub format: Format,
    /// The root's precedence tier.
    pub tier: u32,
    /// The members' content hashes.
    pub lock: PackageLock,
    /// The members.
    pub members: Vec<PackageMember>,
    /// Findings about the manifest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<Diagnostic>,
}

/// Which plugin contributed a template.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TemplateSource {
    /// The contributing plugin.
    pub plugin: String,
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

/// One discovered definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    /// The name the entry is run by: the definition name, or `<package>/<export>` for a
    /// package export.
    pub name: String,
    /// The source file; absent for templates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// The source file's format, for a definition file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<Format>,
    /// The script runtime's language, for a script file such as `review.workflow.js`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// The root's precedence tier; templates rank after every root.
    pub tier: u32,
    /// The package export this entry is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<PackageExport>,
    /// The plugin that contributed this template.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<TemplateSource>,
    /// The definition's content hash, when it parsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    /// Whether it can be run.
    pub readiness: Readiness,
    /// Findings about it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<Diagnostic>,
    /// The definition, when it parsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<Workflow>,
    /// The static outline of its steps, for previews.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outline: Option<RunGraph>,
}

impl CatalogEntry {
    /// The definition's description, when it parsed and has one.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.definition.as_ref()?.description.as_deref()
    }

    /// The schema of the run input, when the definition declares one.
    #[must_use]
    pub fn input_schema(&self) -> Option<&Schema> {
        self.definition.as_ref()?.input.as_ref()
    }
}

/// Every discovered definition, package and template.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Catalog {
    /// Entries in precedence order, then by name and path.
    pub entries: Vec<CatalogEntry>,
    /// Discovered packages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<CatalogPackage>,
    /// Findings not about one entry, such as an unreadable root or a truncated scan.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<Diagnostic>,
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

    /// The package named `name` that is selected for runs: the first in precedence order.
    #[must_use]
    pub fn package(&self, name: &str) -> Option<&CatalogPackage> {
        self.packages.iter().find(|package| package.name == name)
    }
}
