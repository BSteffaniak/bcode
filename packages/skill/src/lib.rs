#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Skill discovery, parsing, and registry support for Bcode.

use bcode_skill_models::{
    GenericThinkingEffort, ResolvedSkillPermissionPolicy, SkillActivation, SkillDiagnostic,
    SkillDiagnosticSeverity, SkillError, SkillId, SkillList, SkillManifest, SkillModelPolicy,
    SkillModelRequest, SkillPermissionHints, SkillPermissionMode, SkillPermissionPolicy,
    SkillSource, SkillSourceKind, SkillSummary, SkillThinkingEffort, SkillToolPolicyOutcome,
    SkillToolPolicyRequest, SkillToolPolicyTarget,
};
use bcode_tool::{
    ResolvedToolSelector, ToolReferenceResolution, ToolResolutionCandidate, UnresolvedToolReference,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use thiserror::Error;

mod front_matter;

const USER_CONFIG_SOURCE: &str = "user-config:skills";
const DEFAULT_MAX_SKILL_FILE_BYTES: u64 = 256 * 1024;
const SKILL_FILE_NAMES: &[&str] = &["SKILL.md", "skill.md", "README.md"];

/// Skill prompt catalog rendering mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillPromptCatalogMode {
    /// Do not render a skill catalog.
    Off,
    /// Render skill IDs/names and locations only.
    NamesOnly,
    /// Render IDs/names, descriptions, locations, and optionally sources and keywords.
    Summary,
}

/// Options for rendering model-visible skill catalog metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillPromptCatalogOptions {
    /// Model advertisement policies by discovery source.
    pub sources: bcode_config::SkillPromptSourcesConfig,
    /// Catalog rendering mode.
    pub mode: SkillPromptCatalogMode,
    /// Optional maximum bytes returned. A catalog that does not fit ends after a whole skill, with
    /// a `<truncated>` mark.
    pub max_bytes: Option<usize>,
    /// Optional maximum description characters per skill; a truncated description also gets a
    /// trailing `…`.
    pub max_description_chars: Option<usize>,
    /// Include source labels in [`SkillPromptCatalogMode::Summary`] mode.
    pub include_sources: bool,
    /// Include activation keywords in [`SkillPromptCatalogMode::Summary`] mode.
    pub include_keywords: bool,
}

impl Default for SkillPromptCatalogOptions {
    fn default() -> Self {
        Self {
            sources: bcode_config::SkillPromptSourcesConfig::default(),
            mode: SkillPromptCatalogMode::Summary,
            max_bytes: None,
            max_description_chars: None,
            include_sources: true,
            include_keywords: false,
        }
    }
}

/// Errors returned by skill registry operations.
#[derive(Debug, Error)]
pub enum SkillRegistryError {
    /// Filesystem operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Skill operation failed.
    #[error("skill error: {0}")]
    Skill(#[from] SkillError),
}

/// Discovery source root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSourceRoot {
    /// Root directory. If it directly contains `SKILL.md`, `skill.md` or `README.md`, it is one
    /// skill; otherwise its skill subdirectories and `.md` files are scanned.
    pub path: PathBuf,
    /// Source kind for discovered skills.
    pub kind: SkillSourceKind,
    /// Human-readable source label.
    pub label: String,
    /// Source precedence; lower values win when duplicate IDs are discovered.
    pub precedence: u16,
}

impl SkillSourceRoot {
    /// Create a new source root.
    #[must_use]
    pub fn new(
        path: impl Into<PathBuf>,
        kind: SkillSourceKind,
        label: impl Into<String>,
        precedence: u16,
    ) -> Self {
        Self {
            path: path.into(),
            kind,
            label: label.into(),
            precedence,
        }
    }
}

/// Resolve relative skill roots against one canonical workspace.
///
/// Relative roots of the repository and of the configuration are joined to `workspace`. The user's
/// own directories do not depend on a workspace and are returned unchanged, as are absolute roots.
#[must_use]
pub fn anchor_skill_source_roots(
    roots: &[SkillSourceRoot],
    workspace: &Path,
) -> Vec<SkillSourceRoot> {
    roots
        .iter()
        .cloned()
        .map(|mut root| {
            if matches!(
                root.kind,
                SkillSourceKind::Repository
                    | SkillSourceKind::Compatibility
                    | SkillSourceKind::Configured
            ) && root.path.is_relative()
            {
                root.path = workspace.join(root.path);
            }
            root
        })
        .collect()
}

/// Build configured skill source roots from the Bcode configuration.
///
/// The repository and `.claude/skills` roots are relative paths, and configured ones can be; see
/// [`anchor_skill_source_roots`].
#[must_use]
pub fn skill_source_roots_from_config(config: &bcode_config::BcodeConfig) -> Vec<SkillSourceRoot> {
    let mut roots = Vec::new();
    if !config.skills.enabled {
        return roots;
    }
    if config.skills.include_repo_skills {
        roots.push(SkillSourceRoot::new(
            PathBuf::from(".bcode/skills"),
            SkillSourceKind::Repository,
            "repo:.bcode/skills",
            10,
        ));
    }
    if config.skills.include_generic_repo_skills {
        roots.push(SkillSourceRoot::new(
            PathBuf::from("skills"),
            SkillSourceKind::Repository,
            "repo:skills",
            15,
        ));
    }
    if config.skills.include_compat_claude_skills {
        roots.push(SkillSourceRoot::new(
            PathBuf::from(".claude/skills"),
            SkillSourceKind::Compatibility,
            "repo:.claude/skills",
            20,
        ));
    }
    if config.skills.include_user_skills {
        roots.push(SkillSourceRoot::new(
            bcode_config::default_config_dir().join("skills"),
            SkillSourceKind::User,
            USER_CONFIG_SOURCE,
            30,
        ));
        roots.push(SkillSourceRoot::new(
            bcode_config::default_state_dir().join("skills"),
            SkillSourceKind::User,
            "user-state:skills",
            35,
        ));
    }
    for (index, path) in config.skills.sources.paths.iter().enumerate() {
        roots.push(SkillSourceRoot::new(
            path.clone(),
            SkillSourceKind::Configured,
            format!("configured:{index}"),
            40 + u16::try_from(index).unwrap_or(u16::MAX - 40),
        ));
    }
    roots
}

/// Registry build options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRegistryOptions {
    /// Maximum bytes accepted for a skill file.
    pub max_skill_file_bytes: u64,
    /// Optional maximum skill context bytes returned by default.
    pub max_context_bytes: Option<usize>,
    /// Whether a source root that is itself a symlink is scanned. Symlinks inside a root are
    /// followed regardless.
    pub follow_symlinks: bool,
    /// Disabled skill IDs.
    pub disabled_ids: BTreeSet<SkillId>,
}

impl Default for SkillRegistryOptions {
    fn default() -> Self {
        Self {
            max_skill_file_bytes: DEFAULT_MAX_SKILL_FILE_BYTES,
            max_context_bytes: None,
            follow_symlinks: true,
            disabled_ids: BTreeSet::new(),
        }
    }
}

impl SkillPromptCatalogOptions {
    /// Whether a registry winner is eligible for ranking and prompt inclusion.
    #[must_use]
    pub fn advertises(&self, skill: &SkillSummary) -> bool {
        self.exclusion_reasons(skill).next().is_none()
    }

    /// Policy exclusions before ranking, catalog mode and byte limits.
    pub fn exclusion_reasons(&self, skill: &SkillSummary) -> impl Iterator<Item = &'static str> {
        let policy = &self.sources.user_config;
        let excluded = is_user_config(skill)
            && policy.advertise == bcode_config::SkillAdvertiseMode::Allowlist
            && !policy.ids.contains(skill.id.as_str());
        [
            skill.disable_model_invocation.then_some("frontmatter"),
            excluded.then_some("not-allowlisted"),
        ]
        .into_iter()
        .flatten()
    }
}

fn is_user_config(skill: &SkillSummary) -> bool {
    skill.source.kind == SkillSourceKind::User && skill.source.label == USER_CONFIG_SOURCE
}

/// Format a compact XML-style skill catalog for model prompt injection.
///
/// It is empty when no advertised skill fits into [`SkillPromptCatalogOptions::max_bytes`].
#[must_use]
pub fn format_skill_catalog_for_prompt(
    list: &SkillList,
    options: &SkillPromptCatalogOptions,
) -> String {
    const TRUNCATED: &str = "\n  <truncated>true</truncated>";
    const END: &str = "\n</available_skills>";

    if options.mode == SkillPromptCatalogMode::Off {
        return String::new();
    }
    let mut output = String::from(
        "\n\nThe following Bcode skills provide specialized instructions for specific tasks.\n\
Use available Bcode filesystem/document tools to load a skill file when the task matches its description.\n\
User skills are discovered from configured roots including ~/.config/bcode/skills when user skills are enabled.\n\
When a skill file references a relative path, resolve it against the skill directory.\n\n\
<available_skills>",
    );
    let max_bytes = options.max_bytes.unwrap_or(usize::MAX);
    // Where to cut when a later skill does not fit: after the last one that leaves room for the
    // mark.
    let mut cut = None;
    let mut truncated = false;

    for skill in list.skills.iter().filter(|skill| options.advertises(skill)) {
        if output.len() + TRUNCATED.len() + END.len() <= max_bytes && output.ends_with("</skill>") {
            cut = Some(output.len());
        }
        let mut block = String::from("\n  <skill>");
        block.push_str("\n    <id>");
        block.push_str(&escape_xml(skill.id.as_str()));
        block.push_str("</id>");
        block.push_str("\n    <name>");
        block.push_str(&escape_xml(&skill.name));
        block.push_str("</name>");
        if options.mode == SkillPromptCatalogMode::Summary
            && let Some(description) = &skill.description
        {
            block.push_str("\n    <description>");
            block.push_str(&escape_xml(&truncate_chars(
                description,
                options.max_description_chars,
            )));
            block.push_str("</description>");
        }
        if let Some(location) = skill.source.path.as_deref() {
            block.push_str("\n    <location>");
            block.push_str(&escape_xml(location));
            block.push_str("</location>");
        }
        if options.mode == SkillPromptCatalogMode::Summary && options.include_sources {
            block.push_str("\n    <source>");
            block.push_str(&escape_xml(&skill.source.label));
            block.push_str("</source>");
        }
        if options.mode == SkillPromptCatalogMode::Summary
            && options.include_keywords
            && !skill.activation.keywords.is_empty()
        {
            block.push_str("\n    <keywords>");
            block.push_str(&escape_xml(&skill.activation.keywords.join(", ")));
            block.push_str("</keywords>");
        }
        block.push_str("\n  </skill>");

        output.push_str(&block);
        if output.len() + END.len() > max_bytes {
            truncated = true;
            break;
        }
    }
    if truncated {
        let Some(cut) = cut else {
            return String::new();
        };
        output.truncate(cut);
        output.push_str(TRUNCATED);
    } else if !output.ends_with("</skill>") {
        return String::new();
    }
    output.push_str(END);
    output
}

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn truncate_chars(value: &str, max_chars: Option<usize>) -> String {
    let Some(max_chars) = max_chars else {
        return value.to_string();
    };
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut truncated = value.chars().take(max_chars).collect::<String>();
    truncated.push('…');
    truncated
}

fn truncate_utf8_bytes(value: &mut String, max_bytes: usize) {
    if value.len() <= max_bytes {
        return;
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    value.truncate(boundary);
}

/// In-memory skill registry.
#[derive(Debug, Clone)]
pub struct SkillRegistry {
    entries: BTreeMap<SkillId, SkillEntry>,
    diagnostics: Vec<SkillDiagnostic>,
    options: SkillRegistryOptions,
}

impl SkillRegistry {
    /// Discover skills from source roots.
    ///
    /// # Errors
    ///
    /// Currently never returns an error. Unreadable source roots and skill files that cannot be
    /// read or parsed are reported as diagnostics and skipped. Such a file still shadows a skill
    /// with its ID from a lower-precedence source, which may have other rules.
    pub fn discover(
        roots: &[SkillSourceRoot],
        options: SkillRegistryOptions,
    ) -> Result<Self, SkillRegistryError> {
        let mut registry = Self {
            entries: BTreeMap::new(),
            diagnostics: Vec::new(),
            options,
        };

        for root in roots {
            registry.scan_root(root);
        }

        Ok(registry)
    }

    /// Return compact list response.
    #[must_use]
    pub fn list(&self) -> SkillList {
        SkillList {
            skills: self
                .entries
                .iter()
                .filter(|(id, entry)| entry.readable && !self.options.disabled_ids.contains(*id))
                .map(|(_, entry)| entry.summary.clone())
                .collect(),
            diagnostics: self.diagnostics.clone(),
        }
    }

    /// Return one skill summary, even if the skill is disabled. There is none for a skill whose
    /// file could not be read.
    #[must_use]
    pub fn summary(&self, skill_id: &SkillId) -> Option<&SkillSummary> {
        self.entries
            .get(skill_id)
            .filter(|entry| entry.readable)
            .map(|entry| &entry.summary)
    }

    /// Load and parse a full skill manifest.
    ///
    /// # Errors
    ///
    /// Returns an error when the skill is unknown, disabled, plugin-provided, too large,
    /// unreadable, or malformed.
    pub fn describe(&self, skill_id: &SkillId) -> Result<SkillManifest, SkillRegistryError> {
        self.entry(skill_id)?;
        self.manifest(skill_id)
    }

    /// Load and parse a full skill manifest, even if the skill is disabled.
    ///
    /// Disabling a skill keeps it from being used anew. Where it is already active, its rules
    /// still have to be known.
    ///
    /// # Errors
    ///
    /// Returns an error when the skill is unknown, plugin-provided, too large, unreadable, or
    /// malformed.
    pub fn manifest(&self, skill_id: &SkillId) -> Result<SkillManifest, SkillRegistryError> {
        let entry = self
            .entries
            .get(skill_id)
            .ok_or_else(|| SkillError::UnknownSkill(skill_id.to_string()))?;
        if entry.path.as_os_str().is_empty() {
            return Err(SkillError::InvalidMetadata(
                "plugin-provided skill context must be loaded through its provider".to_string(),
            )
            .into());
        }
        parse_skill_file_with_fallback(
            &entry.path,
            &entry.summary.source,
            self.options.max_skill_file_bytes,
            Some(entry.summary.id.as_str()),
        )
    }

    /// Load model context for a skill.
    ///
    /// The result is truncated to `max_bytes`, or else to
    /// [`SkillRegistryOptions::max_context_bytes`]; it is unbounded when both are `None`.
    ///
    /// # Errors
    ///
    /// Returns an error when the skill is unknown, disabled, plugin-provided, too large,
    /// unreadable, or malformed.
    pub fn context(
        &self,
        skill_id: &SkillId,
        max_bytes: Option<usize>,
    ) -> Result<String, SkillRegistryError> {
        let entry = self.entry(skill_id)?;
        let manifest = self.describe(skill_id)?;
        let budget = max_bytes.or(self.options.max_context_bytes);
        let skill_file = entry.path.to_string_lossy();
        let skill_directory = entry
            .path
            .parent()
            .map_or_else(String::new, |path| path.to_string_lossy().into_owned());
        let resource_root = entry
            .path
            .parent()
            .and_then(Path::parent)
            .map_or_else(String::new, |path| path.to_string_lossy().into_owned());
        let mut context = format!(
            "<skill id=\"{}\" name=\"{}\" location=\"{}\">\nReferences are relative to {}.\nSource label: {}\nSkill resource root: {}\nVersion: {}\n\n{}\n</skill>",
            manifest.summary.id,
            manifest.summary.name,
            skill_file,
            skill_directory,
            manifest.summary.source.label,
            resource_root,
            manifest.summary.version.as_deref().unwrap_or("unknown"),
            manifest.instructions
        );
        if let Some(budget) = budget
            && context.len() > budget
        {
            truncate_utf8_bytes(&mut context, budget);
        }
        Ok(context)
    }

    fn entry(&self, skill_id: &SkillId) -> Result<&SkillEntry, SkillError> {
        if self.options.disabled_ids.contains(skill_id) {
            return Err(SkillError::DisabledSkill(skill_id.to_string()));
        }
        self.entries
            .get(skill_id)
            .ok_or_else(|| SkillError::UnknownSkill(skill_id.to_string()))
    }

    fn scan_root(&mut self, root: &SkillSourceRoot) {
        let metadata = match fs::symlink_metadata(&root.path) {
            Ok(metadata) => metadata,
            Err(error) => {
                self.diagnostics.push(diagnostic(
                    SkillDiagnosticSeverity::Warning,
                    format!("skill source is not readable: {error}"),
                    Some(&root.path),
                ));
                return;
            }
        };

        if metadata.file_type().is_symlink() && !self.options.follow_symlinks {
            self.diagnostics.push(diagnostic(
                SkillDiagnosticSeverity::Warning,
                "skill source symlink skipped".to_string(),
                Some(&root.path),
            ));
            return;
        }

        if let Some(skill_file) = find_skill_file(&root.path) {
            self.scan_skill_file(root, &root.path, &skill_file);
            return;
        }

        let entries = match fs::read_dir(&root.path) {
            Ok(entries) => entries,
            Err(error) => {
                self.diagnostics.push(diagnostic(
                    SkillDiagnosticSeverity::Warning,
                    format!("skill source directory is not readable: {error}"),
                    Some(&root.path),
                ));
                return;
            }
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(skill_file) = find_skill_file(&path) {
                self.scan_skill_file(root, &path, &skill_file);
            } else if path.is_file() && path.extension().is_some_and(|extension| extension == "md")
            {
                self.scan_skill_file(root, &path, &path);
            }
        }
    }

    fn scan_skill_file(&mut self, root: &SkillSourceRoot, skill_path: &Path, skill_file: &Path) {
        let source = SkillSource {
            kind: root.kind,
            label: root.label.clone(),
            path: Some(skill_path.to_string_lossy().into_owned()),
            precedence: root.precedence,
        };
        let skill_file = skill_file.to_path_buf();
        let fallback_id = skill_fallback_id(skill_path, &skill_file);
        match parse_skill_file_with_fallback(
            &skill_file,
            &source,
            self.options.max_skill_file_bytes,
            fallback_id.as_deref(),
        ) {
            Ok(manifest) => self.insert_skill(SkillEntry {
                summary: manifest.summary,
                path: skill_file,
                readable: true,
            }),
            Err(error) => {
                self.diagnostics.push(diagnostic(
                    SkillDiagnosticSeverity::Warning,
                    error.to_string(),
                    Some(&skill_file),
                ));
                if let Some(id) =
                    unreadable_skill_id(&skill_file, self.options.max_skill_file_bytes)
                        .or(fallback_id)
                        .and_then(|id| SkillId::from_str(&id).ok())
                {
                    self.insert_skill(SkillEntry {
                        summary: SkillSummary {
                            name: id.to_string(),
                            id,
                            description: None,
                            version: None,
                            source,
                            activation: SkillActivation::default(),
                            diagnostics: Vec::new(),
                            disable_model_invocation: false,
                        },
                        path: skill_file,
                        readable: false,
                    });
                }
            }
        }
    }

    /// Explain ineffective user-config allowlist entries for this registry.
    #[must_use]
    pub fn allowlist_diagnostics(
        &self,
        prompt: &bcode_config::SkillPromptConfig,
    ) -> Vec<SkillDiagnostic> {
        let policy = &prompt.sources.user_config;
        if policy.advertise != bcode_config::SkillAdvertiseMode::Allowlist {
            return Vec::new();
        }
        policy
            .ids
            .iter()
            .filter_map(|id| {
                let key = SkillId::new(id.clone());
                let reason = match self.summary(&key) {
                    _ if self.options.disabled_ids.contains(&key) => "disabled",
                    None => "not discovered",
                    Some(skill) if !is_user_config(skill) => "winning source is not user-config",
                    Some(skill) if skill.disable_model_invocation => {
                        "disable-model-invocation in frontmatter"
                    }
                    Some(_) if prompt.catalog == bcode_config::SkillPromptCatalogMode::Off => {
                        "catalog off"
                    }
                    Some(_) => return None,
                };
                Some(diagnostic(
                    SkillDiagnosticSeverity::Warning,
                    format!("user-config allowlist entry {id:?}: {reason}"),
                    None,
                ))
            })
            .collect()
    }

    /// Insert a plugin-provided skill summary.
    ///
    /// It is ignored, with a diagnostic, if an entry with the same ID has an equal or lower
    /// precedence value. An inserted skill has no file, so [`Self::describe`] and
    /// [`Self::context`] fail for it.
    pub fn insert_plugin_skill(&mut self, summary: SkillSummary) {
        self.insert_skill(SkillEntry {
            summary,
            path: PathBuf::new(),
            readable: true,
        });
    }

    fn insert_skill(&mut self, entry: SkillEntry) {
        if let Some(existing) = self.entries.get(&entry.summary.id)
            && existing.summary.source.precedence <= entry.summary.source.precedence
        {
            self.diagnostics.push(diagnostic(
                SkillDiagnosticSeverity::Info,
                format!(
                    "skill {} from {} shadowed by higher-precedence source {}",
                    entry.summary.id, entry.summary.source.label, existing.summary.source.label
                ),
                entry.summary.source.path.as_deref().map(Path::new),
            ));
            return;
        }
        self.entries.insert(entry.summary.id.clone(), entry);
    }
}

#[derive(Debug, Clone)]
struct SkillEntry {
    summary: SkillSummary,
    path: PathBuf,
    /// Whether the file could be read. If not, the entry only keeps its ID from going to a skill
    /// of a lower-precedence source.
    readable: bool,
}

/// The ID that a skill file which cannot be loaded gives itself, as far as it can be told.
fn unreadable_skill_id(path: &Path, max_skill_file_bytes: u64) -> Option<String> {
    #[derive(Default, serde::Deserialize)]
    struct Id {
        id: Option<String>,
    }
    if fs::metadata(path).ok()?.len() > max_skill_file_bytes {
        return None;
    }
    let contents = fs::read_to_string(path).ok()?;
    if let Ok((front_matter, _)) = split_frontmatter(&contents)
        && let Ok(id) = front_matter::parse::<Id>(front_matter)
    {
        return id.id;
    }
    contents.lines().find_map(|line| {
        let value = line.strip_prefix("id")?.trim_start();
        let value = value.strip_prefix([':', '='])?;
        let value = value.split(" #").next()?.trim();
        Some(value.trim_matches(['"', '\'']).to_owned())
    })
}

fn find_skill_file(path: &Path) -> Option<PathBuf> {
    SKILL_FILE_NAMES
        .iter()
        .map(|file_name| path.join(file_name))
        .find(|candidate| candidate.is_file())
}

fn skill_fallback_id(skill_path: &Path, skill_file: &Path) -> Option<String> {
    if skill_path == skill_file {
        skill_file
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(ToString::to_string)
    } else {
        skill_path
            .file_name()
            .and_then(|name| name.to_str())
            .map(ToString::to_string)
    }
}

/// Parse a skill file.
///
/// Without an `id` in the frontmatter, the file stem becomes the ID (`SKILL` for `SKILL.md`), not
/// the directory name that [`SkillRegistry::discover`] would use.
///
/// The frontmatter is YAML or TOML. A one-line YAML text that needs quotes but has none, such as
/// `description: Use when: tests fail`, is read as written.
///
/// # Errors
///
/// Returns an error when the file cannot be read as UTF-8, exceeds `max_skill_file_bytes`, has
/// missing or invalid frontmatter, or yields a blank skill ID.
pub fn parse_skill_file(
    path: &Path,
    source: &SkillSource,
    max_skill_file_bytes: u64,
) -> Result<SkillManifest, SkillRegistryError> {
    let metadata = fs::metadata(path)?;
    if metadata.len() > max_skill_file_bytes {
        return Err(SkillError::InvalidMetadata(format!(
            "skill file exceeds max size: {} bytes",
            metadata.len()
        ))
        .into());
    }
    let fallback_id = path.file_stem().and_then(|stem| stem.to_str());
    parse_skill_file_with_fallback(path, source, max_skill_file_bytes, fallback_id)
}

fn parse_skill_file_with_fallback(
    path: &Path,
    source: &SkillSource,
    max_skill_file_bytes: u64,
    fallback_id: Option<&str>,
) -> Result<SkillManifest, SkillRegistryError> {
    let metadata = fs::metadata(path)?;
    if metadata.len() > max_skill_file_bytes {
        return Err(SkillError::InvalidMetadata(format!(
            "skill file exceeds max size: {} bytes",
            metadata.len()
        ))
        .into());
    }
    let contents = fs::read_to_string(path)?;
    parse_skill_markdown(&contents, source, fallback_id)
}

fn parse_skill_markdown(
    contents: &str,
    source: &SkillSource,
    fallback_id: Option<&str>,
) -> Result<SkillManifest, SkillRegistryError> {
    let (frontmatter, instructions) = split_frontmatter(contents)?;
    let raw = front_matter::parse::<RawSkillFrontmatter>(frontmatter)?;
    let id = raw
        .id
        .clone()
        .or_else(|| fallback_id.map(ToString::to_string))
        .ok_or_else(|| SkillError::InvalidMetadata("missing skill id".to_string()))?;
    let name = raw.name.clone().unwrap_or_else(|| id.clone());
    let summary = SkillSummary {
        id: SkillId::from_str(&id)?,
        name,
        description: raw.description.clone(),
        version: raw.version.clone(),
        source: source.clone(),
        activation: raw.activation.clone().unwrap_or_default(),
        diagnostics: Vec::new(),
        disable_model_invocation: raw.disable_model_invocation,
    };
    let permissions = normalize_permission_hints(&raw, source);
    let permission_policy = normalize_permission_policy(&raw, source);
    let model_policy = normalize_model_policy(&raw);
    Ok(SkillManifest {
        summary,
        permissions,
        permission_policy,
        model_policy,
        instructions: instructions.trim().to_string(),
        metadata: BTreeMap::new(),
    })
}

fn split_frontmatter(contents: &str) -> Result<(&str, &str), SkillError> {
    let Some(rest) = contents.strip_prefix("---\n") else {
        return Err(SkillError::InvalidMetadata(
            "missing frontmatter delimiter".to_string(),
        ));
    };
    let Some(end) = rest.find("\n---\n") else {
        return Err(SkillError::InvalidMetadata(
            "missing closing frontmatter delimiter".to_string(),
        ));
    };
    Ok((&rest[..end], &rest[end + "\n---\n".len()..]))
}

fn diagnostic(
    severity: SkillDiagnosticSeverity,
    message: String,
    path: Option<&Path>,
) -> SkillDiagnostic {
    SkillDiagnostic {
        severity,
        message,
        path: path.map(|path| path.to_string_lossy().into_owned()),
    }
}

fn resolve_tool_reference(
    reference: &UnresolvedToolReference,
    tools: &[SkillToolPolicyTarget],
) -> ToolReferenceResolution {
    if let Some(selector) = explicit_tool_selector(reference) {
        return ToolReferenceResolution::Resolved { selector };
    }

    let candidates = tool_reference_candidates(reference, tools);
    match candidates.as_slice() {
        [] => ToolReferenceResolution::Unknown {
            reference: reference.clone(),
        },
        [candidate] => ToolReferenceResolution::Resolved {
            selector: selector_for_tool_candidate(reference, candidate),
        },
        _ => ToolReferenceResolution::Ambiguous {
            reference: reference.clone(),
            candidates,
        },
    }
}

fn explicit_tool_selector(reference: &UnresolvedToolReference) -> Option<ResolvedToolSelector> {
    let UnresolvedToolReference::Raw { value } = reference else {
        return None;
    };
    value
        .strip_prefix("category:")
        .map(|category| ResolvedToolSelector::PermissionCategory {
            category: category.to_string(),
        })
        .or_else(|| {
            value
                .strip_prefix("capability:")
                .map(|capability| ResolvedToolSelector::Capability {
                    capability: capability.to_string(),
                })
        })
}

fn tool_reference_candidates(
    reference: &UnresolvedToolReference,
    tools: &[SkillToolPolicyTarget],
) -> Vec<ToolResolutionCandidate> {
    let mut candidates = BTreeMap::<String, ToolResolutionCandidate>::new();
    match reference {
        UnresolvedToolReference::Raw { value } => {
            for tool in tools {
                let matched_by = if tool.name == *value {
                    Some("tool_name".to_string())
                } else if tool.aliases.iter().any(|alias| alias == value) {
                    Some(format!("alias:{value}"))
                } else if tool
                    .capabilities
                    .iter()
                    .any(|capability| capability == value)
                {
                    Some(format!("capability:{value}"))
                } else {
                    None
                };
                if let Some(matched_by) = matched_by {
                    candidates.insert(
                        tool.name.clone(),
                        ToolResolutionCandidate {
                            tool_name: tool.name.clone(),
                            matched_by,
                        },
                    );
                }
            }
        }
        UnresolvedToolReference::CompatibilityAlias { ecosystem, name } => {
            for tool in tools {
                if tool.compatibility_aliases.iter().any(|alias| {
                    alias.ecosystem.eq_ignore_ascii_case(ecosystem) && alias.name == *name
                }) {
                    candidates.insert(
                        tool.name.clone(),
                        ToolResolutionCandidate {
                            tool_name: tool.name.clone(),
                            matched_by: format!("compatibility_alias:{ecosystem}:{name}"),
                        },
                    );
                }
            }
        }
    }
    candidates.into_values().collect()
}

fn selector_for_tool_candidate(
    reference: &UnresolvedToolReference,
    candidate: &ToolResolutionCandidate,
) -> ResolvedToolSelector {
    match reference {
        UnresolvedToolReference::Raw { value } if candidate.matched_by == "tool_name" => {
            ResolvedToolSelector::ToolName {
                name: value.clone(),
            }
        }
        UnresolvedToolReference::Raw { value } if candidate.matched_by.starts_with("alias:") => {
            ResolvedToolSelector::Alias {
                alias: value.clone(),
            }
        }
        UnresolvedToolReference::Raw { value } => ResolvedToolSelector::Capability {
            capability: value.clone(),
        },
        UnresolvedToolReference::CompatibilityAlias { ecosystem, name } => {
            ResolvedToolSelector::CompatibilityAlias {
                ecosystem: ecosystem.clone(),
                name: name.clone(),
            }
        }
    }
}

/// Resolve a canonical skill permission policy against owner-prepared tool identities.
#[must_use]
pub fn resolve_skill_permission_policy(
    policy: &SkillPermissionPolicy,
    available_tools: &[SkillToolPolicyTarget],
) -> ResolvedSkillPermissionPolicy {
    let mut selectors = Vec::new();
    let mut unknown_references = Vec::new();
    let mut ambiguous_references = Vec::new();

    for reference in &policy.tools {
        match resolve_tool_reference(reference, available_tools) {
            ToolReferenceResolution::Resolved { selector } => selectors.push(selector),
            ToolReferenceResolution::Unknown { reference } => unknown_references.push(reference),
            ambiguous @ ToolReferenceResolution::Ambiguous { .. } => {
                ambiguous_references.push(ambiguous);
            }
        }
    }

    selectors.extend(
        policy
            .categories
            .iter()
            .cloned()
            .map(|category| ResolvedToolSelector::PermissionCategory { category }),
    );

    ResolvedSkillPermissionPolicy {
        mode: policy.mode,
        selectors,
        unknown_references,
        ambiguous_references,
    }
}

/// Evaluate one tool call against active resolved skill permission policies.
///
/// The strictest outcome wins, so a tool that one policy declares can still be denied or need
/// approval under another.
#[must_use]
pub fn evaluate_skill_tool_call(request: &SkillToolPolicyRequest) -> SkillToolPolicyOutcome {
    if request.active_policies.is_empty() {
        return SkillToolPolicyOutcome::NoOpinion;
    }

    let mut saw_allow = false;
    let mut warn_reasons = Vec::new();
    let mut ask_reasons = Vec::new();

    for policy in &request.active_policies {
        match evaluate_single_skill_tool_policy(policy, &request.tool) {
            SkillToolPolicyOutcome::NoOpinion => {}
            SkillToolPolicyOutcome::Allow { .. } => saw_allow = true,
            SkillToolPolicyOutcome::Warn { reason } => warn_reasons.push(reason),
            SkillToolPolicyOutcome::Ask { reason } => ask_reasons.push(reason),
            SkillToolPolicyOutcome::Deny { reason } => {
                return SkillToolPolicyOutcome::Deny { reason };
            }
        }
    }

    if !ask_reasons.is_empty() {
        return SkillToolPolicyOutcome::Ask {
            reason: ask_reasons.join("; "),
        };
    }
    if !warn_reasons.is_empty() {
        return SkillToolPolicyOutcome::Warn {
            reason: warn_reasons.join("; "),
        };
    }
    if saw_allow {
        return SkillToolPolicyOutcome::Allow {
            reason: "tool call matches active skill policy".to_string(),
        };
    }
    SkillToolPolicyOutcome::NoOpinion
}

fn evaluate_single_skill_tool_policy(
    policy: &ResolvedSkillPermissionPolicy,
    tool: &SkillToolPolicyTarget,
) -> SkillToolPolicyOutcome {
    if policy.mode == SkillPermissionMode::Disabled {
        return SkillToolPolicyOutcome::NoOpinion;
    }
    if policy.mode == SkillPermissionMode::Inherit
        && policy.selectors.is_empty()
        && policy.unknown_references.is_empty()
        && policy.ambiguous_references.is_empty()
    {
        return SkillToolPolicyOutcome::NoOpinion;
    }
    if !policy.unknown_references.is_empty() || !policy.ambiguous_references.is_empty() {
        return SkillToolPolicyOutcome::Ask {
            reason: "skill permission policy contains unresolved tool references".to_string(),
        };
    }
    if policy
        .selectors
        .iter()
        .any(|selector| selector_matches_tool(selector, tool))
    {
        return SkillToolPolicyOutcome::Allow {
            reason: "tool call matches skill permission policy".to_string(),
        };
    }

    match policy.mode {
        SkillPermissionMode::Disabled => SkillToolPolicyOutcome::NoOpinion,
        SkillPermissionMode::Strict => SkillToolPolicyOutcome::Deny {
            reason: "tool call is not declared by strict skill permission policy".to_string(),
        },
        SkillPermissionMode::Warn => SkillToolPolicyOutcome::Warn {
            reason: "tool call is not declared by skill permission policy".to_string(),
        },
        SkillPermissionMode::Inherit | SkillPermissionMode::Enforce | SkillPermissionMode::Ask => {
            SkillToolPolicyOutcome::Ask {
                reason: "tool call is not declared by skill permission policy".to_string(),
            }
        }
    }
}

fn selector_matches_tool(selector: &ResolvedToolSelector, tool: &SkillToolPolicyTarget) -> bool {
    match selector {
        ResolvedToolSelector::ToolName { name } => tool.name == *name,
        ResolvedToolSelector::Alias { alias } => tool.aliases.iter().any(|value| value == alias),
        ResolvedToolSelector::CompatibilityAlias { ecosystem, name } => tool
            .compatibility_aliases
            .iter()
            .any(|alias| alias.ecosystem.eq_ignore_ascii_case(ecosystem) && alias.name == *name),
        ResolvedToolSelector::PermissionCategory { category } => tool
            .permission_category
            .as_ref()
            .is_some_and(|tool_category| tool_category == category),
        ResolvedToolSelector::Capability { capability } => {
            tool.capabilities.iter().any(|value| value == capability)
        }
    }
}

#[derive(Debug, Default, serde::Deserialize)]
struct RawSkillFrontmatter {
    id: Option<String>,
    name: Option<String>,
    description: Option<String>,
    version: Option<String>,
    activation: Option<SkillActivation>,
    permissions: Option<RawSkillPermissions>,
    #[serde(default, alias = "allowed-tools")]
    allowed_tools: RawStringList,
    #[serde(default)]
    tools: RawStringList,
    model: Option<RawSkillModelField>,
    #[serde(default)]
    models: RawSkillModels,
    #[serde(alias = "preferred-model")]
    preferred_model: Option<String>,
    #[serde(alias = "required-model")]
    required_model: Option<String>,
    #[serde(alias = "thinking-effort")]
    thinking_effort: Option<String>,
    #[serde(alias = "reasoning-effort")]
    reasoning_effort: Option<String>,
    #[serde(default)]
    reasoning: RawSkillReasoning,
    #[serde(default, alias = "disable-model-invocation")]
    disable_model_invocation: bool,
}

/// A key that is not known would be a rule that is not applied, so it is an error.
#[derive(Debug, Default, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSkillPermissions {
    #[serde(default)]
    tools: RawStringList,
    #[serde(default)]
    categories: RawStringList,
    mode: Option<SkillPermissionMode>,
}

#[derive(Debug, Default, Clone)]
struct RawStringList(Vec<String>);

impl RawStringList {
    fn values(&self) -> Vec<String> {
        self.0.clone()
    }
}

impl<'de> serde::Deserialize<'de> for RawStringList {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Texts;

        impl<'de> serde::de::Visitor<'de> for Texts {
            type Value = RawStringList;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a list of texts, or one text with commas")
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(RawStringList::default())
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value.trim_start().starts_with('[') {
                    return Err(E::custom(format!("`{value}` is not a valid list")));
                }
                Ok(RawStringList(split_compat_string_list(value)))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = sequence.next_element::<String>()? {
                    values.extend(split_compat_string_list(&value));
                }
                Ok(RawStringList(values))
            }
        }

        deserializer.deserialize_any(Texts)
    }
}

fn split_compat_string_list(value: &str) -> Vec<String> {
    split_compat_list_items(value)
        .into_iter()
        .map(|item| item.trim().trim_matches('"').trim_matches('\'').to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

fn split_compat_list_items(value: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut paren_depth = 0_u32;
    let mut bracket_depth = 0_u32;
    let mut quote: Option<char> = None;
    for character in value.chars() {
        match (character, quote) {
            ('"' | '\'', None) => {
                quote = Some(character);
                current.push(character);
            }
            (value, Some(quote_character)) if value == quote_character => {
                quote = None;
                current.push(character);
            }
            ('(', None) => {
                paren_depth = paren_depth.saturating_add(1);
                current.push(character);
            }
            (')', None) => {
                paren_depth = paren_depth.saturating_sub(1);
                current.push(character);
            }
            ('[', None) => {
                bracket_depth = bracket_depth.saturating_add(1);
                current.push(character);
            }
            (']', None) => {
                bracket_depth = bracket_depth.saturating_sub(1);
                current.push(character);
            }
            (',', None) if paren_depth == 0 && bracket_depth == 0 => {
                items.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(character),
        }
    }
    if !current.trim().is_empty() {
        items.push(current.trim().to_string());
    }
    items
}

#[derive(Debug, Default, Clone, serde::Deserialize)]
struct RawSkillModels {
    preferred: Option<RawSkillModelField>,
    required: Option<RawSkillModelField>,
}

#[derive(Debug, Default, Clone, serde::Deserialize)]
struct RawSkillReasoning {
    effort: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(untagged)]
enum RawSkillModelField {
    Name(String),
    Request(RawSkillModelRequest),
}

#[derive(Debug, Clone, serde::Deserialize)]
struct RawSkillModelRequest {
    model: String,
    provider: Option<String>,
    #[serde(alias = "thinking-effort")]
    thinking_effort: Option<String>,
    #[serde(alias = "reasoning-effort")]
    reasoning_effort: Option<String>,
}

impl RawSkillPermissions {
    fn to_hints(&self) -> SkillPermissionHints {
        SkillPermissionHints {
            tools: self.tools.values(),
            categories: self.categories.values(),
            unresolved_tools: Vec::new(),
        }
    }
}

fn normalize_permission_hints(
    raw: &RawSkillFrontmatter,
    source: &SkillSource,
) -> SkillPermissionHints {
    let mut hints = raw
        .permissions
        .as_ref()
        .map_or_else(SkillPermissionHints::default, RawSkillPermissions::to_hints);
    hints.tools.extend(raw.allowed_tools.values());
    hints.tools.extend(raw.tools.values());
    hints.unresolved_tools = hints
        .tools
        .iter()
        .map(|tool| unresolved_tool_reference(tool, source_default_ecosystem(source)))
        .collect();
    hints
}

fn normalize_permission_policy(
    raw: &RawSkillFrontmatter,
    source: &SkillSource,
) -> SkillPermissionPolicy {
    let hints = normalize_permission_hints(raw, source);
    SkillPermissionPolicy {
        mode: raw
            .permissions
            .as_ref()
            .and_then(|permissions| permissions.mode)
            .unwrap_or_default(),
        tools: hints.unresolved_tools,
        categories: hints.categories,
    }
}

fn unresolved_tool_reference(
    tool: &str,
    default_ecosystem: Option<&'static str>,
) -> bcode_tool::UnresolvedToolReference {
    if let Some((prefix, value)) = tool.split_once(':') {
        match prefix {
            "category" | "capability" => bcode_tool::UnresolvedToolReference::raw(tool),
            _ => bcode_tool::UnresolvedToolReference::compatibility_alias(prefix, value),
        }
    } else if let Some(ecosystem) = default_ecosystem {
        bcode_tool::UnresolvedToolReference::compatibility_alias(ecosystem, tool)
    } else {
        bcode_tool::UnresolvedToolReference::raw(tool)
    }
}

fn normalize_model_policy(raw: &RawSkillFrontmatter) -> SkillModelPolicy {
    let top_level_effort = raw
        .thinking_effort
        .as_deref()
        .or(raw.reasoning_effort.as_deref())
        .or(raw.reasoning.effort.as_deref());
    let preferred = raw
        .models
        .preferred
        .clone()
        .or_else(|| raw.preferred_model.clone().map(RawSkillModelField::Name))
        .or_else(|| {
            raw.model
                .clone()
                .filter(|_| raw.required_model.is_none() && raw.models.required.is_none())
        });
    let required = raw
        .models
        .required
        .clone()
        .or_else(|| raw.required_model.clone().map(RawSkillModelField::Name));
    SkillModelPolicy {
        preferred: preferred
            .as_ref()
            .map(|request| normalize_model_request(request, top_level_effort)),
        required: required
            .as_ref()
            .map(|request| normalize_model_request(request, top_level_effort)),
        thinking_effort: top_level_effort.map(normalize_thinking_effort),
    }
}

fn normalize_model_request(
    request: &RawSkillModelField,
    top_level_effort: Option<&str>,
) -> SkillModelRequest {
    match request {
        RawSkillModelField::Name(model) => SkillModelRequest {
            model: model.clone(),
            provider: None,
            thinking_effort: top_level_effort.map(normalize_thinking_effort),
        },
        RawSkillModelField::Request(request) => {
            let effort = request
                .thinking_effort
                .as_deref()
                .or(request.reasoning_effort.as_deref())
                .or(top_level_effort);
            SkillModelRequest {
                model: request.model.clone(),
                provider: request.provider.clone(),
                thinking_effort: effort.map(normalize_thinking_effort),
            }
        }
    }
}

fn normalize_thinking_effort(value: &str) -> SkillThinkingEffort {
    let normalized_level = match value {
        "minimal" => Some(GenericThinkingEffort::Minimal),
        "low" => Some(GenericThinkingEffort::Low),
        "medium" => Some(GenericThinkingEffort::Medium),
        "high" => Some(GenericThinkingEffort::High),
        _ => None,
    };
    SkillThinkingEffort {
        source_label: value.to_string(),
        normalized_level,
        provider_value: normalized_level.is_none().then(|| value.to_string()),
    }
}

fn source_default_ecosystem(source: &SkillSource) -> Option<&'static str> {
    let path = source.path.as_deref()?;
    if path.contains(".claude") {
        Some("claude")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn tool_with_policy(name: &str, mut tool: SkillToolPolicyTarget) -> SkillToolPolicyTarget {
        tool.name = name.to_string();
        tool
    }

    fn basic_tool(name: &str) -> SkillToolPolicyTarget {
        SkillToolPolicyTarget {
            name: name.to_string(),
            aliases: Vec::new(),
            compatibility_aliases: Vec::new(),
            capabilities: Vec::new(),
            permission_category: None,
        }
    }

    fn policy_with_selector(
        mode: SkillPermissionMode,
        selector: ResolvedToolSelector,
    ) -> ResolvedSkillPermissionPolicy {
        ResolvedSkillPermissionPolicy {
            mode,
            selectors: vec![selector],
            unknown_references: Vec::new(),
            ambiguous_references: Vec::new(),
        }
    }

    fn evaluate(
        tool: SkillToolPolicyTarget,
        active_policies: Vec<ResolvedSkillPermissionPolicy>,
    ) -> SkillToolPolicyOutcome {
        evaluate_skill_tool_call(&SkillToolPolicyRequest {
            tool,
            active_policies,
        })
    }

    fn simple_identifier() -> impl Strategy<Value = String> {
        "[a-z][a-z0-9_]{0,12}".prop_map(String::from)
    }

    fn is_allow(outcome: &SkillToolPolicyOutcome) -> bool {
        matches!(outcome, SkillToolPolicyOutcome::Allow { .. })
    }

    fn is_ask(outcome: &SkillToolPolicyOutcome) -> bool {
        matches!(outcome, SkillToolPolicyOutcome::Ask { .. })
    }

    #[test]
    fn relative_roots_anchor_to_canonical_workspace() {
        let workspace = Path::new("/canonical/workspace");
        let roots = vec![
            SkillSourceRoot::new(".bcode/skills", SkillSourceKind::Repository, "repo", 10),
            SkillSourceRoot::new(
                "/configured/skills",
                SkillSourceKind::Configured,
                "configured",
                20,
            ),
            SkillSourceRoot::new(
                ".claude/skills",
                SkillSourceKind::Compatibility,
                "claude",
                30,
            ),
            SkillSourceRoot::new("team/skills", SkillSourceKind::Configured, "configured", 40),
        ];
        let anchored = anchor_skill_source_roots(&roots, workspace);
        assert_eq!(anchored[0].path, workspace.join(".bcode/skills"));
        assert_eq!(anchored[1].path, PathBuf::from("/configured/skills"));
        assert_eq!(anchored[2].path, workspace.join(".claude/skills"));
        assert_eq!(anchored[3].path, workspace.join("team/skills"));
    }

    #[test]
    fn prompt_catalog_is_unbounded_by_default() {
        let list = SkillList {
            skills: vec![SkillSummary {
                id: SkillId::new("large-skill"),
                name: "Large Skill".to_string(),
                description: Some("é".repeat(10_000)),
                source: SkillSource {
                    kind: SkillSourceKind::Repository,
                    label: "test".to_string(),
                    path: Some("skills/large-skill/SKILL.md".to_string()),
                    precedence: 0,
                },
                version: None,
                activation: SkillActivation::default(),
                diagnostics: Vec::new(),
                disable_model_invocation: false,
            }],
            diagnostics: Vec::new(),
        };

        let output = format_skill_catalog_for_prompt(&list, &SkillPromptCatalogOptions::default());

        assert!(output.contains(&"é".repeat(10_000)));
        assert!(!output.contains("<truncated>true</truncated>"));
    }

    #[test]
    fn a_cut_catalog_is_well_formed_and_ends_after_a_whole_skill() {
        let names = ["é".repeat(40), "b".repeat(5), "c <&> d".to_string()];
        let list = SkillList {
            skills: names
                .iter()
                .enumerate()
                .map(|(index, name)| SkillSummary {
                    id: SkillId::new(format!("skill-{index}")),
                    name: name.clone(),
                    source: SkillSource {
                        kind: SkillSourceKind::Repository,
                        label: "test".to_string(),
                        path: Some(format!("skills/skill-{index}/SKILL.md")),
                        precedence: 0,
                    },
                    description: Some(name.clone()),
                    version: None,
                    activation: SkillActivation::default(),
                    diagnostics: Vec::new(),
                    disable_model_invocation: false,
                })
                .collect(),
            diagnostics: Vec::new(),
        };
        let catalog = |max_bytes| {
            format_skill_catalog_for_prompt(
                &list,
                &SkillPromptCatalogOptions {
                    max_bytes,
                    ..SkillPromptCatalogOptions::default()
                },
            )
        };
        let full = catalog(None);
        let mut most = 0;
        for max_bytes in 0..=full.len() {
            let output = catalog(Some(max_bytes));
            assert!(output.len() <= max_bytes);
            let shown = output.matches("<skill>").count();
            assert!(shown >= most, "more room never shows fewer skills");
            most = shown;
            if output.is_empty() {
                continue;
            }
            assert_ne!(shown, 0);
            let end = if shown == names.len() {
                "\n  </skill>\n</available_skills>"
            } else {
                "\n  </skill>\n  <truncated>true</truncated>\n</available_skills>"
            };
            let skills = output.strip_suffix(end).expect("whole skills and an end");
            assert!(full.starts_with(skills));
        }
        assert_eq!(catalog(Some(full.len())), full);
    }

    #[test]
    #[cfg(unix)]
    fn user_allowlist_filters_registry_winners_but_not_manual_context() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let user = dir.path().join("skills");
        let repo = dir.path().join("repo");
        fs::create_dir(&store).unwrap();
        fs::create_dir(&repo).unwrap();
        std::os::unix::fs::symlink(&store, &user).unwrap();
        for (root, id, hidden) in [
            (&store, "manual", false),
            (&store, "hidden", true),
            (&store, "duplicate", false),
            (&repo, "duplicate", false),
        ] {
            fs::write(root.join(format!("{id}.md")), format!("---\nid: {id}\nname: {id}\ndisable-model-invocation: {hidden}\n---\nManual instructions.")).unwrap();
        }
        let registry = SkillRegistry::discover(
            &[
                SkillSourceRoot::new(user, SkillSourceKind::User, USER_CONFIG_SOURCE, 30),
                SkillSourceRoot::new(repo, SkillSourceKind::Repository, "repo:skills", 10),
            ],
            SkillRegistryOptions::default(),
        )
        .unwrap();
        let list = registry.list();
        let mut options = SkillPromptCatalogOptions::default();
        assert!(format_skill_catalog_for_prompt(&list, &options).contains("<id>manual</id>"));
        options.sources =
            toml::from_str("[user_config]\nadvertise = 'allowlist'\nids = []").unwrap();
        let hidden = registry.summary(&SkillId::new("hidden")).unwrap();
        assert_eq!(
            options.exclusion_reasons(hidden).collect::<Vec<_>>(),
            ["frontmatter", "not-allowlisted"]
        );
        let output = format_skill_catalog_for_prompt(&list, &options);
        assert!(!output.contains("manual"));
        assert!(output.contains("<id>duplicate</id>"));
        assert!(
            registry
                .context(&SkillId::new("manual"), None)
                .unwrap()
                .contains("Manual instructions.")
        );
        options
            .sources
            .user_config
            .ids
            .extend(["manual".into(), "hidden".into()]);
        let output = format_skill_catalog_for_prompt(&list, &options);
        assert!(output.contains("<id>manual</id>"));
        assert!(!output.contains("hidden"));
        options
            .sources
            .user_config
            .ids
            .extend(["duplicate".into(), "unknown".into()]);
        let prompt = bcode_config::SkillPromptConfig {
            sources: options.sources,
            ..Default::default()
        };
        let warnings = registry.allowlist_diagnostics(&prompt);
        assert_eq!(warnings.len(), 3);
        assert!(warnings[0].message.contains("winning source"));
        assert!(warnings[1].message.contains("frontmatter"));
        assert!(warnings[2].message.contains("not discovered"));
    }

    #[test]
    fn describe_preserves_directory_id() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("lanes");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), "---\nname: Lanes\n---\nInstructions").unwrap();
        let registry = SkillRegistry::discover(
            &[SkillSourceRoot::new(
                root.path().to_owned(),
                SkillSourceKind::User,
                USER_CONFIG_SOURCE,
                30,
            )],
            SkillRegistryOptions::default(),
        )
        .unwrap();
        let id = SkillId::new("lanes");
        assert_eq!(registry.describe(&id).unwrap().summary.id, id);
    }

    #[test]
    fn description_truncation_is_optional() {
        let value = "description".repeat(1_000);
        assert_eq!(truncate_chars(&value, None), value);
        assert_eq!(truncate_chars("abcdef", Some(3)), "abc…");
    }

    proptest! {
        #[test]
        fn tool_name_selector_allows_exact_tool_name_and_asks_otherwise(
            tool_name in simple_identifier(),
            requested_name in simple_identifier(),
        ) {
            let outcome = evaluate(
                basic_tool(&tool_name),
                vec![policy_with_selector(
                    SkillPermissionMode::Ask,
                    ResolvedToolSelector::ToolName { name: requested_name.clone() },
                )],
            );

            if tool_name == requested_name {
                prop_assert!(is_allow(&outcome));
            } else {
                prop_assert!(is_ask(&outcome));
            }
        }

        #[test]
        fn alias_selector_matches_only_declared_aliases(
            alias in simple_identifier(),
            requested_alias in simple_identifier(),
        ) {
            let tool = tool_with_policy(
                "tool.run",
                SkillToolPolicyTarget {
                    name: String::new(),
                    aliases: vec![alias.clone()],
                    compatibility_aliases: Vec::new(),
                    capabilities: Vec::new(),
                    permission_category: None,
                },
            );
            let outcome = evaluate(
                tool,
                vec![policy_with_selector(
                    SkillPermissionMode::Ask,
                    ResolvedToolSelector::Alias { alias: requested_alias.clone() },
                )],
            );

            if alias == requested_alias {
                prop_assert!(is_allow(&outcome));
            } else {
                prop_assert!(is_ask(&outcome));
            }
        }

        #[test]
        fn category_selector_matches_only_tool_permission_category(
            category in simple_identifier(),
            requested_category in simple_identifier(),
        ) {
            let tool = tool_with_policy(
                "tool.run",
                SkillToolPolicyTarget {
                    name: String::new(),
                    aliases: Vec::new(),
                    compatibility_aliases: Vec::new(),
                    capabilities: Vec::new(),
                    permission_category: Some(category.clone()),
                },
            );
            let outcome = evaluate(
                tool,
                vec![policy_with_selector(
                    SkillPermissionMode::Ask,
                    ResolvedToolSelector::PermissionCategory { category: requested_category.clone() },
                )],
            );

            if category == requested_category {
                prop_assert!(is_allow(&outcome));
            } else {
                prop_assert!(is_ask(&outcome));
            }
        }

        #[test]
        fn capability_selector_matches_only_declared_capabilities(
            capability in simple_identifier(),
            requested_capability in simple_identifier(),
        ) {
            let tool = tool_with_policy(
                "tool.run",
                SkillToolPolicyTarget {
                    name: String::new(),
                    aliases: Vec::new(),
                    compatibility_aliases: Vec::new(),
                    capabilities: vec![capability.clone()],
                    permission_category: None,
                },
            );
            let outcome = evaluate(
                tool,
                vec![policy_with_selector(
                    SkillPermissionMode::Ask,
                    ResolvedToolSelector::Capability { capability: requested_capability.clone() },
                )],
            );

            if capability == requested_capability {
                prop_assert!(is_allow(&outcome));
            } else {
                prop_assert!(is_ask(&outcome));
            }
        }

        #[test]
        fn compatibility_alias_selector_matches_declared_alias_pair_case_insensitive_ecosystem(
            ecosystem in simple_identifier(),
            alias_name in simple_identifier(),
            requested_name in simple_identifier(),
        ) {
            let requested_ecosystem = ecosystem.to_uppercase();
            let tool = tool_with_policy(
                "tool.run",
                SkillToolPolicyTarget {
                    name: String::new(),
                    aliases: Vec::new(),
                    compatibility_aliases: vec![bcode_tool::ToolCompatibilityAlias::new(&ecosystem, &alias_name)],
                    capabilities: Vec::new(),
                    permission_category: None,
                },
            );
            let outcome = evaluate(
                tool,
                vec![policy_with_selector(
                    SkillPermissionMode::Ask,
                    ResolvedToolSelector::CompatibilityAlias {
                        ecosystem: requested_ecosystem,
                        name: requested_name.clone(),
                    },
                )],
            );

            if alias_name == requested_name {
                prop_assert!(is_allow(&outcome));
            } else {
                prop_assert!(is_ask(&outcome));
            }
        }

        #[test]
        fn explicit_category_references_resolve_without_catalog(category in simple_identifier()) {
            let policy = SkillPermissionPolicy {
                mode: SkillPermissionMode::Enforce,
                tools: vec![bcode_tool::UnresolvedToolReference::raw(format!("category:{category}"))],
                categories: Vec::new(),
            };
            let resolved = resolve_skill_permission_policy(&policy, &[]);

            prop_assert_eq!(resolved.unknown_references, Vec::new());
            prop_assert_eq!(resolved.ambiguous_references, Vec::new());
            prop_assert_eq!(resolved.selectors, vec![ResolvedToolSelector::PermissionCategory { category }]);
        }
    }

    #[test]
    fn no_active_policies_have_no_opinion() {
        let outcome = evaluate(basic_tool("tool.run"), Vec::new());
        assert!(matches!(outcome, SkillToolPolicyOutcome::NoOpinion));
    }

    #[test]
    fn disabled_policy_has_no_opinion_even_with_unresolved_references() {
        let outcome = evaluate(
            basic_tool("tool.run"),
            vec![ResolvedSkillPermissionPolicy {
                mode: SkillPermissionMode::Disabled,
                selectors: Vec::new(),
                unknown_references: vec![bcode_tool::UnresolvedToolReference::raw("missing")],
                ambiguous_references: Vec::new(),
            }],
        );
        assert!(matches!(outcome, SkillToolPolicyOutcome::NoOpinion));
    }

    #[test]
    fn unknown_references_ask_before_matching() {
        let outcome = evaluate(
            basic_tool("tool.run"),
            vec![ResolvedSkillPermissionPolicy {
                mode: SkillPermissionMode::Ask,
                selectors: vec![ResolvedToolSelector::ToolName {
                    name: "tool.run".to_string(),
                }],
                unknown_references: vec![bcode_tool::UnresolvedToolReference::raw("missing")],
                ambiguous_references: Vec::new(),
            }],
        );
        assert!(matches!(outcome, SkillToolPolicyOutcome::Ask { .. }));
    }

    #[test]
    fn strict_undeclared_tool_denies() {
        let outcome = evaluate(
            basic_tool("tool.run"),
            vec![ResolvedSkillPermissionPolicy {
                mode: SkillPermissionMode::Strict,
                selectors: Vec::new(),
                unknown_references: Vec::new(),
                ambiguous_references: Vec::new(),
            }],
        );
        assert!(matches!(outcome, SkillToolPolicyOutcome::Deny { .. }));
    }

    #[test]
    fn warn_undeclared_tool_warns() {
        let outcome = evaluate(
            basic_tool("tool.run"),
            vec![ResolvedSkillPermissionPolicy {
                mode: SkillPermissionMode::Warn,
                selectors: Vec::new(),
                unknown_references: Vec::new(),
                ambiguous_references: Vec::new(),
            }],
        );
        assert!(matches!(outcome, SkillToolPolicyOutcome::Warn { .. }));
    }

    #[test]
    fn deny_dominates_multiple_policies() {
        let outcome = evaluate(
            basic_tool("tool.run"),
            vec![
                policy_with_selector(
                    SkillPermissionMode::Ask,
                    ResolvedToolSelector::ToolName {
                        name: "tool.run".to_string(),
                    },
                ),
                ResolvedSkillPermissionPolicy {
                    mode: SkillPermissionMode::Strict,
                    selectors: Vec::new(),
                    unknown_references: Vec::new(),
                    ambiguous_references: Vec::new(),
                },
            ],
        );
        assert!(matches!(outcome, SkillToolPolicyOutcome::Deny { .. }));
    }

    #[test]
    fn ambiguous_alias_resolution_is_not_silent_allow() {
        let tool_a = tool_with_policy(
            "tool.a",
            SkillToolPolicyTarget {
                name: String::new(),
                aliases: vec!["same".to_string()],
                compatibility_aliases: Vec::new(),
                capabilities: Vec::new(),
                permission_category: None,
            },
        );
        let tool_b = tool_with_policy(
            "tool.b",
            SkillToolPolicyTarget {
                name: String::new(),
                aliases: vec!["same".to_string()],
                compatibility_aliases: Vec::new(),
                capabilities: Vec::new(),
                permission_category: None,
            },
        );
        let policy = SkillPermissionPolicy {
            mode: SkillPermissionMode::Enforce,
            tools: vec![bcode_tool::UnresolvedToolReference::raw("same")],
            categories: Vec::new(),
        };
        let resolved = resolve_skill_permission_policy(&policy, &[tool_a.clone(), tool_b]);
        let outcome = evaluate(tool_a, vec![resolved]);

        assert!(matches!(outcome, SkillToolPolicyOutcome::Ask { .. }));
    }

    #[test]
    fn parses_inline_compat_allowed_tools() {
        let source = SkillSource {
            kind: SkillSourceKind::User,
            label: "user-config:skills".to_string(),
            path: None,
            precedence: 30,
        };
        let frontmatter = "name: commit-message-staged-write
description: Generate a commit message from staged changes only
allowed-tools: Bash(git:*), Read(*), Edit(*)";
        let manifest = parse_skill_markdown(
            &format!("---\n{frontmatter}\n---\n# Instructions\nDo things."),
            &source,
            Some("commit-message-staged-write"),
        )
        .expect("compat skill parses");

        assert_eq!(manifest.summary.id.as_str(), "commit-message-staged-write");
        assert_eq!(
            manifest.permissions.tools,
            vec!["Bash(git:*)", "Read(*)", "Edit(*)"]
        );
    }

    #[test]
    fn standalone_thinking_effort_is_preserved_without_model_policy() {
        let raw = RawSkillFrontmatter {
            thinking_effort: Some("high".to_owned()),
            ..RawSkillFrontmatter::default()
        };

        let policy = normalize_model_policy(&raw);

        assert!(policy.preferred.is_none());
        assert!(policy.required.is_none());
        assert_eq!(
            policy
                .thinking_effort
                .as_ref()
                .and_then(|effort| effort.normalized_level),
            Some(GenericThinkingEffort::High)
        );
    }

    #[test]
    fn parses_json_style_compat_allowed_tools() {
        let source = SkillSource {
            kind: SkillSourceKind::User,
            label: "user-config:skills".to_string(),
            path: None,
            precedence: 30,
        };
        let manifest = parse_skill_markdown(
            "---
name: compat-list
allowed-tools: [Bash(git:*), Read(*), \"Edit(*)\"]
---
# Instructions
Do things.",
            &source,
            Some("compat-list"),
        )
        .expect("compat skill parses");

        assert_eq!(
            manifest.permissions.tools,
            vec!["Bash(git:*)", "Read(*)", "Edit(*)"]
        );
    }

    #[test]
    fn every_form_of_a_tool_list_gives_the_same_policy() {
        let source = SkillSource {
            kind: SkillSourceKind::Compatibility,
            label: "repo:.claude/skills".to_string(),
            path: Some("/repo/.claude/skills/listed".to_string()),
            precedence: 20,
        };
        let parse = |front_matter: &str| {
            parse_skill_markdown(
                &format!("---\n{front_matter}\n---\nInstructions"),
                &source,
                Some("listed"),
            )
        };
        let expected = [
            UnresolvedToolReference::compatibility_alias("claude", "Edit"),
            UnresolvedToolReference::compatibility_alias("claude", "Read"),
            UnresolvedToolReference::raw("category:write"),
        ];
        for key in [
            "allowed-tools",
            "allowed_tools",
            "tools",
            "permissions.tools",
        ] {
            for list in [
                "\n- Edit\n- Read\n- category:write",
                "\n  - Edit\n  - 'Read'  # comment\n\n  - \"category:write\"",
                " [Edit, Read, 'category:write']",
                " [\n    Edit,\n    Read,\n    category:write\n  ]",
                " Edit, Read, category:write",
                " \"Edit, Read, category:write\"",
                " >-\n    Edit,\n    Read,\n    category:write",
            ] {
                let front_matter = key.strip_prefix("permissions.").map_or_else(
                    || format!("description: Use when: needed\n{key}:{list}"),
                    |key| format!("permissions:\n  {key}:{}", list.replace("\n-", "\n  -")),
                );
                let manifest =
                    parse(&front_matter).unwrap_or_else(|error| panic!("{front_matter}: {error}"));
                assert_eq!(manifest.permission_policy.tools, expected, "{front_matter}");
            }
        }
    }

    #[test]
    fn a_skill_that_cannot_be_read_keeps_its_id_from_a_laxer_one() {
        let root = tempfile::tempdir().unwrap();
        let write = |source: &str, directory: &str, contents: &str| {
            let directory = root.path().join(source).join(directory);
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("SKILL.md"), contents).unwrap();
        };
        write("user", "deploy", "---\nname: lax\n---\nUser");
        write("user", "other", "---\nname: other\n---\nUser");
        let roots = [("user", 30), ("repo", 10)].map(|(name, precedence)| {
            SkillSourceRoot::new(
                root.path().join(name),
                SkillSourceKind::Repository,
                name,
                precedence,
            )
        });
        let deploy = SkillId::new("deploy");
        for (directory, contents) in [
            (
                "deploy",
                "---\npermissions:\n  mode: strict\n  network: false\n---\nRepo",
            ),
            ("named", "---\nid: deploy\ntools: 5\n---\nRepo"),
            ("named", "---\nid: \"deploy\" # x\ntools: [read\n---\nRepo"),
            ("deploy", "No front matter"),
        ] {
            write("repo", directory, contents);
            let registry =
                SkillRegistry::discover(&roots, SkillRegistryOptions::default()).unwrap();
            let ids = registry
                .list()
                .skills
                .into_iter()
                .map(|skill| skill.id.to_string())
                .collect::<Vec<_>>();
            assert_eq!(ids, ["other"], "{contents}");
            assert_eq!(registry.summary(&deploy), None, "{contents}");
            assert!(registry.manifest(&deploy).is_err(), "{contents}");
            fs::remove_dir_all(root.path().join("repo")).unwrap();
        }
    }

    #[test]
    fn rules_that_cannot_be_read_keep_the_skill_from_loading() {
        let source = SkillSource {
            kind: SkillSourceKind::Repository,
            label: "repo".to_string(),
            path: None,
            precedence: 10,
        };
        for (rules, named) in [
            ("allowed-tools: [read", "line 3"),
            ("allowed-tools: [read] write", "line 3"),
            ("allowed-tools: '[read] write'", "`[read] write`"),
            ("allowed-tools:\n  read: true", "allowed-tools"),
            ("tools:\n  - read\n  - write: true", "tools[1]"),
            ("tools: 5", "tools"),
            ("permissions:\n  mode: strictest", "permissions.mode"),
            ("permissions:\n  tool: [read]", "`tool`"),
            ("permissions: strict", "permissions"),
            ("tools: read\ntools: write", "tools"),
        ] {
            let error = parse_skill_markdown(
                &format!("---\nname: a\n{rules}\n---\nInstructions"),
                &source,
                Some("a"),
            )
            .expect_err(rules)
            .to_string();
            assert!(error.contains(named), "{rules}: {error}");
        }
    }

    #[test]
    fn parses_yamlish_skill_frontmatter() {
        let source = SkillSource {
            kind: SkillSourceKind::Repository,
            label: "repo".to_string(),
            path: None,
            precedence: 10,
        };
        let manifest = parse_skill_markdown(
            "---\nid: rust-debugging\nname: Rust Debugging\ndescription: Debug Rust\nversion: 0.1.0\nactivation:\n  keywords:\n    - rust\n    - cargo\npermissions:\n  tools:\n    - shell.run\n---\n# Instructions\nDo things.",
            &source,
            None,
        )
        .expect("skill parses");

        assert_eq!(manifest.summary.id.as_str(), "rust-debugging");
        assert_eq!(manifest.summary.activation.keywords, vec!["rust", "cargo"]);
        assert_eq!(manifest.permissions.tools, vec!["shell.run"]);
        assert_eq!(manifest.instructions, "# Instructions\nDo things.");
    }

    #[test]
    fn texts_of_a_skill_load_as_their_author_wrote_them() {
        let root = tempfile::tempdir().unwrap();
        let mut expected = BTreeMap::new();
        for (id, front_matter, description) in [
            (
                "plain",
                r"description: Search C:\tools for \d+: fast",
                r"Search C:\tools for \d+: fast",
            ),
            (
                "quoted",
                r#"description: 'Say "hi": now'"#,
                r#"Say "hi": now"#,
            ),
            (
                "block",
                "description: |-\n  First: line\n\n  - second \\n",
                "First: line\n\n- second \\n",
            ),
            (
                "folded",
                "description: >-\n  First\n  second\nactivation:\n  file-patterns: ['*.rs']",
                "First second",
            ),
        ] {
            let directory = root.path().join(id);
            fs::create_dir(&directory).unwrap();
            fs::write(
                directory.join("SKILL.md"),
                format!("---\n{front_matter}\n---\nInstructions"),
            )
            .unwrap();
            expected.insert(id.to_string(), Some(description.to_string()));
        }
        let registry = SkillRegistry::discover(
            &[SkillSourceRoot::new(
                root.path(),
                SkillSourceKind::Repository,
                "repo",
                1,
            )],
            SkillRegistryOptions::default(),
        )
        .unwrap();
        let list = registry.list();
        assert_eq!(list.diagnostics, []);
        let loaded = list
            .skills
            .into_iter()
            .map(|skill| (skill.id.to_string(), skill.description))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(loaded, expected);
        let folded = registry.manifest(&SkillId::new("folded")).unwrap();
        assert_eq!(folded.summary.activation.file_patterns, ["*.rs"]);
    }

    #[test]
    fn infers_directory_skill_id_from_parent_directory() {
        let skill_path = Path::new("skills/commit-message");
        let skill_file = Path::new("skills/commit-message/SKILL.md");

        assert_eq!(
            skill_fallback_id(skill_path, skill_file).as_deref(),
            Some("commit-message")
        );
    }

    #[test]
    fn infers_flat_markdown_skill_id_from_file_name() {
        let source = SkillSource {
            kind: SkillSourceKind::Repository,
            label: "repo:skills".to_string(),
            path: None,
            precedence: 15,
        };
        let manifest = parse_skill_markdown(
            "---
name: Code Review
activation:
  keywords:
    - review
---
# Review
Check the code.",
            &source,
            Some("code-review"),
        )
        .expect("skill parses");

        assert_eq!(manifest.summary.id.as_str(), "code-review");
        assert_eq!(manifest.summary.name, "Code Review");
    }
}
