//! Reading roots, standalone files, packages and templates into catalog entries.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use bcode_workflow_models::{
    Catalog, CatalogEntry, CatalogPackage, Diagnostic, DiscoveryRoot, Format, PackageExport,
    PackageLock, PackageManifest, PackageMember, Readiness, Template, Workflow, has_errors,
};

use super::ScanLimits;
use crate::expr::ExpressionEvaluator;
use crate::projection::outline;
use crate::representation::{self, Document};
use crate::script::{self, ScriptLimits, ScriptRuntimes};
use crate::trigger::TriggerKinds;
use crate::validate;

/// A source that was read: its definition, if it parsed, and every finding.
struct Loaded {
    document: Option<Document>,
    diagnostics: Vec<Diagnostic>,
    /// The script runtime's language, for a script file.
    language: Option<String>,
}

impl Loaded {
    fn failed(diagnostic: Diagnostic) -> Self {
        Self {
            document: None,
            diagnostics: vec![diagnostic],
            language: None,
        }
    }

    fn workflow(&self) -> Option<&Workflow> {
        self.document.as_ref().map(|document| &document.workflow)
    }

    fn hash(&self) -> Option<String> {
        self.document.as_ref().map(Document::hash)
    }
}

pub struct Scanner<'a> {
    pub limits: ScanLimits,
    pub expressions: &'a dyn ExpressionEvaluator,
    pub triggers: &'a TriggerKinds,
    pub scripts: &'a ScriptRuntimes,
    pub script_limits: ScriptLimits,
    /// Time spent loading scripts so far, against [`ScanLimits::max_script_time`].
    pub script_time: Cell<Duration>,
    pub catalog: &'a mut Catalog,
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

fn entry(
    name: String,
    path: Option<PathBuf>,
    format: Option<Format>,
    tier: u32,
    loaded: Loaded,
) -> CatalogEntry {
    let readiness = if loaded.document.is_none() || has_errors(&loaded.diagnostics) {
        Readiness::Invalid
    } else {
        Readiness::Ready
    };
    let hash = loaded.hash();
    let workflow = loaded.document.map(|document| document.workflow);
    CatalogEntry {
        name,
        path: path.map(|path| path.to_string_lossy().into_owned()),
        format,
        language: loaded.language,
        tier,
        package: None,
        template: None,
        hash,
        readiness,
        diagnostics: loaded.diagnostics,
        outline: workflow.as_ref().map(outline),
        definition: workflow
            .as_ref()
            .and_then(bcode_workflow_models::definition_json),
    }
}

impl Scanner<'_> {
    /// Run `load` with script limits whose deadline fits the discovery's remaining script time,
    /// charging the time it takes. `None` once that time is spent.
    fn with_script_budget<T>(&self, load: impl FnOnce(&ScriptLimits) -> T) -> Option<T> {
        let remaining = self
            .limits
            .max_script_time
            .saturating_sub(self.script_time.get());
        if remaining.is_zero() {
            return None;
        }
        let limits = ScriptLimits {
            max_execution: self.script_limits.max_execution.min(remaining),
            ..self.script_limits
        };
        let started = Instant::now();
        let result = load(&limits);
        self.script_time
            .set(self.script_time.get().saturating_add(started.elapsed()));
        Some(result)
    }

    fn budget_spent(&self) -> Diagnostic {
        Diagnostic::error(
            "discovery_budget_exhausted",
            format!(
                "not loaded: this discovery already spent its {} ms for loading scripts",
                self.limits.max_script_time.as_millis()
            ),
        )
    }

    /// Read a source file, bounded by the size limit.
    fn read(&self, path: &Path) -> Result<String, Diagnostic> {
        let unreadable = |error: std::io::Error| {
            Diagnostic::error(
                "unreadable_source",
                format!("cannot read the file: {error}"),
            )
        };
        let file = fs::File::open(path).map_err(unreadable)?;
        let mut text = String::new();
        let read = file
            .take(self.limits.max_file_bytes.saturating_add(1))
            .read_to_string(&mut text)
            .map_err(unreadable)?;
        if read as u64 > self.limits.max_file_bytes {
            return Err(Diagnostic::error(
                "source_too_large",
                format!("the file exceeds {} bytes", self.limits.max_file_bytes),
            ));
        }
        Ok(text)
    }

    /// Read, parse and validate one definition file.
    fn load(&self, path: &Path, format: Format) -> Loaded {
        let text = match self.read(path) {
            Ok(text) => text,
            Err(diagnostic) => return Loaded::failed(diagnostic),
        };
        match representation::parse(&text, format) {
            Ok(document) => self.validated(path, document, None),
            Err(diagnostics) => Loaded {
                document: None,
                diagnostics,
                language: None,
            },
        }
    }

    /// Read a script file as a definition named `name` unless it exports its own.
    fn load_script(&self, path: &Path, name: &str, runtime: &dyn script::ScriptRuntime) -> Loaded {
        let text = match self.read(path) {
            Ok(text) => text,
            Err(diagnostic) => return Loaded::failed(diagnostic),
        };
        let language = Some(runtime.language().to_owned());
        let file_name = file_name(path);
        let loaded = self.with_script_budget(|limits| {
            script::load_script_file(runtime, name, &file_name, &text, limits)
        });
        match loaded {
            Some(Ok(file)) => self.validated(path, file.document, language),
            Some(Err(diagnostics)) => Loaded {
                document: None,
                diagnostics,
                language,
            },
            None => Loaded {
                document: None,
                diagnostics: vec![self.budget_spent()],
                language,
            },
        }
    }

    /// Inline the definition's script entries from its directory, then validate it.
    fn validated(&self, path: &Path, mut document: Document, language: Option<String>) -> Loaded {
        let directory = path.parent().unwrap_or_else(|| Path::new("."));
        let read = |entry: &str| {
            if member_path_problem(entry).is_some() {
                return Err(Diagnostic::error(
                    "invalid_entry",
                    format!("{entry} must be a file name beside the definition"),
                ));
            }
            self.read(&directory.join(entry))
        };
        let mut diagnostics = if script::has_unresolved_scripts(&document.workflow) {
            self.with_script_budget(|limits| {
                script::resolve_script_sources(&mut document.workflow, self.scripts, limits, &read)
            })
            .unwrap_or_else(|| vec![self.budget_spent()])
        } else {
            Vec::new()
        };
        diagnostics.extend(document.validate_with(self.expressions, self.triggers));
        Loaded {
            document: Some(document),
            diagnostics,
            language,
        }
    }

    pub fn root(&mut self, root: &DiscoveryRoot) {
        let listing = match fs::read_dir(&root.path) {
            Ok(listing) => listing,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                self.catalog.diagnostics.push(Diagnostic::warning(
                    "unreadable_root",
                    format!("cannot list {}: {error}", root.path),
                ));
                return;
            }
        };
        let mut paths: Vec<PathBuf> = Vec::new();
        let mut truncated = false;
        for item in listing.flatten() {
            if paths.len() == self.limits.max_entries_per_root {
                truncated = true;
                break;
            }
            paths.push(item.path());
        }
        paths.sort();
        if truncated {
            self.catalog.diagnostics.push(Diagnostic::warning(
                "scan_truncated",
                format!(
                    "{} has more than {} entries; the rest were not scanned",
                    root.path, self.limits.max_entries_per_root
                ),
            ));
        }
        for path in paths {
            let name = file_name(&path);
            if name.starts_with('.') {
                continue;
            }
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            if metadata.is_file()
                && let Some(format) = Format::from_workflow_file_name(&name)
            {
                self.standalone(&path, &name, Some(format), root.tier);
            } else if metadata.is_file() && self.scripts.for_workflow_file(&name).is_some() {
                self.standalone(&path, &name, None, root.tier);
            } else if metadata.is_dir() {
                self.directory(&path, root.tier);
            }
        }
    }

    /// A standalone definition file of `format`, or a script file when `format` is `None`.
    fn standalone(&mut self, path: &Path, name: &str, format: Option<Format>, tier: u32) {
        let (stem, mut loaded) = match format {
            Some(format) => (
                Format::workflow_file_stem(name).unwrap_or(name).to_owned(),
                self.load(path, format),
            ),
            None => match self.scripts.for_workflow_file(name) {
                Some((stem, runtime)) => {
                    let loaded = self.load_script(path, &stem, runtime.as_ref());
                    (stem, loaded)
                }
                None => return,
            },
        };
        let entry_name = loaded
            .workflow()
            .map_or_else(|| stem.clone(), |workflow| workflow.name.clone());
        if entry_name != stem {
            loaded.diagnostics.push(Diagnostic::warning(
                "name_mismatch",
                format!("the file is named {stem:?} but defines {entry_name:?}"),
            ));
        }
        self.catalog.entries.push(entry(
            entry_name,
            Some(path.to_path_buf()),
            format,
            tier,
            loaded,
        ));
    }

    /// A directory at a root's top level: a package when it holds exactly one manifest.
    fn directory(&mut self, path: &Path, tier: u32) {
        let manifests: Vec<(PathBuf, Format)> = Format::ALL
            .iter()
            .map(|format| {
                (
                    path.join(format!(
                        "{}.{}",
                        bcode_workflow_models::PACKAGE_MANIFEST_STEM,
                        format.extension()
                    )),
                    *format,
                )
            })
            .filter(|(manifest, _)| manifest.is_file())
            .collect();
        match manifests.as_slice() {
            [] => {}
            [(manifest, format)] => self.package(path, manifest, *format, tier),
            [(_, format), ..] => {
                let diagnostic = Diagnostic::error(
                    "ambiguous_manifest",
                    "the directory holds more than one workflow-package manifest",
                );
                self.broken_package(path, *format, tier, vec![diagnostic]);
            }
        }
    }

    fn broken_package(
        &mut self,
        path: &Path,
        format: Format,
        tier: u32,
        diagnostics: Vec<Diagnostic>,
    ) {
        let name = file_name(path);
        self.catalog.packages.push(CatalogPackage {
            name: name.clone(),
            version: None,
            path: path.to_string_lossy().into_owned(),
            format,
            tier,
            lock: std::collections::BTreeMap::new(),
            members: Vec::new(),
            diagnostics: diagnostics.clone(),
        });
        self.catalog.entries.push(CatalogEntry {
            name,
            path: Some(path.to_string_lossy().into_owned()),
            format: Some(format),
            language: None,
            tier,
            package: None,
            template: None,
            hash: None,
            readiness: Readiness::Invalid,
            diagnostics,
            definition: None,
            outline: None,
        });
    }

    fn package(&mut self, path: &Path, manifest_path: &Path, format: Format, tier: u32) {
        let manifest = match self
            .read(manifest_path)
            .map_err(|diagnostic| vec![diagnostic])
            .and_then(|text| representation::parse_manifest(&text, format))
        {
            Ok(manifest) => manifest,
            Err(diagnostics) => return self.broken_package(path, format, tier, diagnostics),
        };
        let mut diagnostics = manifest_problems(&manifest, self.limits.max_package_members);
        let mut members = Vec::new();
        let mut lock = PackageLock::default();
        let mut loaded_members = Vec::new();
        for member in manifest
            .members
            .iter()
            .take(self.limits.max_package_members)
        {
            let loaded = self.member(path, member);
            if let Some(hash) = loaded.hash() {
                lock.members.insert(member.clone(), hash);
            }
            members.push(PackageMember {
                path: member.clone(),
                hash: loaded.hash(),
                definition: loaded
                    .workflow()
                    .and_then(bcode_workflow_models::definition_json),
                diagnostics: loaded.diagnostics.clone(),
            });
            loaded_members.push((member.clone(), loaded));
        }
        if let Some(expected) = &manifest.lock {
            for (member, hash) in &expected.members {
                if lock.members.get(member) != Some(hash) {
                    diagnostics.push(Diagnostic::error(
                        "lock_mismatch",
                        format!("{member} does not match the content hash in the package lock"),
                    ));
                }
            }
        }
        let package_errors: Vec<Diagnostic> = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.is_error())
            .cloned()
            .collect();
        for (export, member) in &manifest.exports {
            let name = format!("{}/{export}", manifest.name);
            let member_path = path.join(member);
            let Some((_, loaded)) = loaded_members.iter().find(|(path, _)| path == member) else {
                continue;
            };
            let mut exported = entry(
                name,
                Some(member_path),
                Format::from_workflow_file_name(member),
                tier,
                Loaded {
                    document: loaded.document.clone(),
                    diagnostics: loaded
                        .diagnostics
                        .iter()
                        .chain(&package_errors)
                        .cloned()
                        .collect(),
                    language: loaded.language.clone(),
                },
            );
            exported.package = Some(PackageExport {
                package: manifest.name.clone(),
                version: manifest.version.clone(),
                export: export.clone(),
                member: member.clone(),
            });
            self.catalog.entries.push(exported);
        }
        self.catalog.packages.push(CatalogPackage {
            name: manifest.name,
            version: Some(manifest.version),
            path: path.to_string_lossy().into_owned(),
            format,
            tier,
            lock: lock.members,
            members,
            diagnostics,
        });
    }

    /// Read one package member, which must be a plain file name in the package directory.
    fn member(&self, package: &Path, member: &str) -> Loaded {
        if member_path_problem(member).is_some() {
            return Loaded::failed(Diagnostic::error(
                "invalid_member_path",
                format!("{member} must be a file name inside the package directory"),
            ));
        }
        let format = Format::from_workflow_file_name(member).or_else(|| {
            member
                .rsplit_once('.')
                .and_then(|(_, extension)| Format::from_extension(extension))
        });
        if let Some(format) = format {
            return self.load(&package.join(member), format);
        }
        if let Some(runtime) = self.scripts.for_file(member) {
            let name = member
                .split_once('.')
                .map_or(member, |(stem, _)| stem)
                .to_owned();
            return self.load_script(&package.join(member), &name, runtime.as_ref());
        }
        Loaded::failed(Diagnostic::error(
            "unknown_format",
            format!(
                "{member} is not a .toml, .yaml, .yml or .json file, or a script a registered \
                 runtime reads"
            ),
        ))
    }

    pub fn template(&mut self, template: &Template, tier: u32) {
        let mut diagnostics =
            validate::validate_workflow_with(&template.workflow, self.expressions, self.triggers);
        if template.workflow.params.is_none() {
            diagnostics.push(
                Diagnostic::error(
                    "template_without_params",
                    "a template declares the params schema callers fill in",
                )
                .on_field("params"),
            );
        }
        let document = representation::parse_value(
            serde_json::to_value(&template.workflow).unwrap_or_default(),
        )
        .ok();
        let mut templated = entry(
            template.workflow.name.clone(),
            None,
            None,
            tier,
            Loaded {
                document,
                diagnostics,
                language: None,
            },
        );
        templated.template = Some(template.source.clone());
        self.catalog.entries.push(templated);
    }
}

/// Why a member path is not a plain file name in the package directory, if it is not.
fn member_path_problem(member: &str) -> Option<&'static str> {
    let mut components = Path::new(member).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => None,
        _ => Some("not a plain file name"),
    }
}

/// Problems with a manifest's own fields.
fn manifest_problems(manifest: &PackageManifest, max_members: usize) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    if let Some(problem) = validate::name_problem(&manifest.name) {
        diagnostics.push(Diagnostic::error("invalid_name", problem).on_field("name"));
    }
    if manifest.version.trim().is_empty() {
        diagnostics.push(
            Diagnostic::error("invalid_version", "the package needs a version").on_field("version"),
        );
    }
    if manifest.members.len() > max_members {
        diagnostics.push(Diagnostic::error(
            "too_many_members",
            format!("a package may list at most {max_members} members"),
        ));
    }
    let members: BTreeSet<&str> = manifest.members.iter().map(String::as_str).collect();
    if members.len() != manifest.members.len() {
        diagnostics.push(
            Diagnostic::warning("duplicate_member", "a member is listed twice").on_field("members"),
        );
    }
    for (export, member) in &manifest.exports {
        if let Some(problem) = validate::name_problem(export) {
            diagnostics.push(
                Diagnostic::error("invalid_export", problem).on_field(format!("exports.{export}")),
            );
        }
        if !members.contains(member.as_str()) {
            diagnostics.push(
                Diagnostic::error(
                    "unknown_export_member",
                    format!("export {export} names {member}, which is not a member"),
                )
                .on_field(format!("exports.{export}")),
            );
        }
    }
    if manifest.exports.is_empty() {
        diagnostics.push(Diagnostic::warning(
            "no_exports",
            "the package exports nothing runnable",
        ));
    }
    diagnostics
}
