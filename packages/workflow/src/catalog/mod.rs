//! Discovering definitions on disk and pinning them for runs.
//!
//! Discovery scans a caller-supplied list of roots in precedence order. Each scan is bounded
//! and non-recursive: one directory level per root, plus the members of package directories
//! found at that level. It finds:
//!
//! * standalone definitions, `<name>.workflow.{toml,yaml,yml,json}`;
//! * script files, `<name>.workflow.<extension>` for each registered script runtime's
//!   extensions: a static definition the module exports, or a single-step script workflow;
//! * packages: directories holding `workflow-package.{toml,yaml,json}`, whose exports become
//!   entries named `<package>/<export>`.
//!
//! Plugin-contributed templates are added after every root. Each source becomes a
//! [`CatalogEntry`]; a source that cannot be read, parsed or validated becomes a non-runnable
//! entry carrying its diagnostics. Names are resolved by precedence: the lowest tier wins, a
//! tie within the winning tier makes every tied entry ambiguous, and the rest are shadowed.
//!
//! Registering an entry pins its definition by content hash in storage, together with the
//! other members of its package, so `call` steps between members resolve.
//!
//! Discovery lives in the engine crate because it is the engine's codecs and validator applied
//! to files; it reads no bcode configuration, so hosts supply the roots.

mod resolve;
mod scan;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bcode_workflow_models::{
    Catalog, CatalogEntry, CatalogPackage, DefinitionRef, Diagnostic, DiscoveryRoot, Readiness,
    RootKind, Template, Timestamp, Workflow,
};
use thiserror::Error;

use crate::error::StorageError;
use crate::expr::ExpressionEvaluator;
use crate::hash::definition_ref;
use crate::representation::MAX_SOURCE_BYTES;
use crate::script::{ScriptLimits, ScriptRuntimes};
use crate::storage::Storage;
use crate::trigger::TriggerKinds;

/// Bounds on one discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanLimits {
    /// Directory entries examined per root; the rest are reported and skipped.
    pub max_entries_per_root: usize,
    /// Members read per package.
    pub max_package_members: usize,
    /// Largest source file read, in bytes.
    pub max_file_bytes: u64,
    /// Total time one discovery spends loading scripts. Script files and entries past it are
    /// cataloged as not loaded, with a diagnostic, so many slow scripts cannot stall
    /// discovery either.
    pub max_script_time: Duration,
}

impl Default for ScanLimits {
    fn default() -> Self {
        Self {
            max_entries_per_root: 1024,
            max_package_members: 256,
            max_file_bytes: MAX_SOURCE_BYTES as u64,
            max_script_time: Duration::from_secs(5),
        }
    }
}

/// What to discover.
#[derive(Debug, Clone)]
pub struct DiscoveryRequest {
    /// Roots, scanned in tier order; roots sharing a tier have equal precedence.
    pub roots: Vec<DiscoveryRoot>,
    /// Plugin-contributed templates, ranked after every root.
    pub templates: Vec<Template>,
    /// Scan bounds.
    pub limits: ScanLimits,
    /// Trigger kinds bindings are validated against; the built-in kinds when absent.
    pub triggers: Option<Arc<TriggerKinds>>,
    /// Script runtimes. Files named `<name>.workflow.<extension>` are discovered for each
    /// registered runtime's extensions, and `script` steps naming an entry file are inlined.
    pub scripts: ScriptRuntimes,
    /// Bounds on loading one script to read its exports: [`ScriptLimits::discovery`] by
    /// default, separate from (and tighter than) the limits runs execute under.
    pub script_limits: ScriptLimits,
}

impl Default for DiscoveryRequest {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            templates: Vec::new(),
            limits: ScanLimits::default(),
            triggers: None,
            scripts: ScriptRuntimes::default(),
            script_limits: ScriptLimits::discovery(),
        }
    }
}

/// The standard roots in precedence order:
///
/// 1. `<workspace>/.bcode/workflows`;
/// 2. `<workspace>/workflows`;
/// 3. each configured repository root, all at one tier;
/// 4. `<config_dir>/workflows`;
/// 5. `<state_dir>/workflows`.
#[must_use]
pub fn standard_roots(
    workspace: Option<&Path>,
    repositories: &[PathBuf],
    config_dir: Option<&Path>,
    state_dir: Option<&Path>,
) -> Vec<DiscoveryRoot> {
    let mut roots = Vec::new();
    let mut add = |path: PathBuf, kind: RootKind, tier: u32| {
        roots.push(DiscoveryRoot {
            path: path.to_string_lossy().into_owned(),
            kind,
            tier,
        });
    };
    if let Some(workspace) = workspace {
        add(
            workspace.join(".bcode").join("workflows"),
            RootKind::WorkspaceBcode,
            0,
        );
        add(workspace.join("workflows"), RootKind::Workspace, 1);
    }
    for repository in repositories {
        add(repository.clone(), RootKind::Repository, 2);
    }
    if let Some(config_dir) = config_dir {
        add(config_dir.join("workflows"), RootKind::Config, 3);
    }
    if let Some(state_dir) = state_dir {
        add(state_dir.join("workflows"), RootKind::State, 4);
    }
    roots
}

/// Discover definitions, packages and templates. Never fails: problems become diagnostics.
#[must_use]
pub fn discover(request: &DiscoveryRequest, expressions: &dyn ExpressionEvaluator) -> Catalog {
    let mut roots = request.roots.clone();
    roots.sort_by_key(|root| root.tier);
    let mut catalog = Catalog::default();
    let mut scanner = scan::Scanner {
        limits: request.limits,
        expressions,
        triggers: request
            .triggers
            .as_deref()
            .unwrap_or_else(|| TriggerKinds::builtins()),
        scripts: &request.scripts,
        script_limits: request.script_limits,
        script_time: std::cell::Cell::new(Duration::ZERO),
        catalog: &mut catalog,
    };
    for root in &roots {
        scanner.root(root);
    }
    let template_tier = roots
        .iter()
        .map(|root| root.tier)
        .max()
        .map_or(0, |tier| tier.saturating_add(1));
    for template in &request.templates {
        scanner.template(template, template_tier);
    }
    resolve::resolve(&mut catalog.entries);
    catalog
}

/// Why an entry could not be registered.
#[derive(Debug, Error)]
pub enum RegisterError {
    /// No entry has the name.
    #[error("no workflow named {0} was discovered")]
    NotFound(String),
    /// The entry cannot run.
    #[error("workflow {name} is {readiness:?}")]
    NotRunnable {
        /// The entry's name.
        name: String,
        /// Why it cannot run.
        readiness: Readiness,
        /// Its diagnostics.
        diagnostics: Vec<Diagnostic>,
    },
    /// The definition could not be hashed.
    #[error("cannot hash definition: {0}")]
    Hash(String),
    /// Storage failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
}

async fn pin(
    storage: &dyn Storage,
    entry_name: &str,
    workflow: &Workflow,
    at: Timestamp,
) -> Result<DefinitionRef, RegisterError> {
    let definition = definition_ref(workflow)
        .map_err(|error| RegisterError::Hash(format!("{entry_name}: {error}")))?;
    storage.pin_definition(&definition, workflow, at).await?;
    Ok(definition)
}

/// The package an entry exports from, if any.
fn package_of<'a>(catalog: &'a Catalog, entry: &CatalogEntry) -> Option<&'a CatalogPackage> {
    let export = entry.package.as_ref()?;
    let directory = std::path::Path::new(entry.path.as_deref()?).parent()?;
    catalog.packages.iter().find(|package| {
        package.name == export.package && std::path::Path::new(&package.path) == directory
    })
}

/// The entry a run of `name` starts, and its definition. Stores nothing.
///
/// # Errors
///
/// * [`RegisterError::NotFound`] when no entry has the name.
/// * [`RegisterError::NotRunnable`] when the selected entry is invalid, ambiguous or shadowed.
pub fn runnable<'a>(
    catalog: &'a Catalog,
    name: &str,
) -> Result<(&'a CatalogEntry, Workflow), RegisterError> {
    let Some(entry) = catalog
        .runnable(name)
        .or_else(|| catalog.entries.iter().find(|entry| entry.name == name))
    else {
        return Err(RegisterError::NotFound(name.to_owned()));
    };
    match (entry.workflow(), entry.readiness) {
        (Some(workflow), Readiness::Ready) => Ok((entry, workflow)),
        _ => Err(RegisterError::NotRunnable {
            name: name.to_owned(),
            readiness: entry.readiness,
            diagnostics: entry.diagnostics.clone(),
        }),
    }
}

/// Pin the runnable entry named `name`, and the valid members of its package, by content
/// hash. Returns the entry's definition identity, which a submission can reference.
///
/// # Errors
///
/// * As [`runnable`].
/// * [`RegisterError::Hash`] and [`RegisterError::Storage`].
pub async fn register(
    storage: &dyn Storage,
    catalog: &Catalog,
    name: &str,
    at: Timestamp,
) -> Result<DefinitionRef, RegisterError> {
    let (entry, workflow) = runnable(catalog, name)?;
    if let Some(package) = package_of(catalog, entry) {
        for member in &package.members {
            if let Some(definition) = member.workflow()
                && !bcode_workflow_models::has_errors(&member.diagnostics)
            {
                pin(storage, &member.path, &definition, at).await?;
            }
        }
    }
    pin(storage, name, &workflow, at).await
}

#[cfg(test)]
mod tests;
