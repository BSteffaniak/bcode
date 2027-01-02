//! Secret-free references to verified, bounded declarative configuration replay.
//!
//! Callers supply provenance retained when loading, never reconstructed from the
//! current process environment. References contain paths and a digest, not TOML,
//! environment values, provider request settings, or materialized credentials.

use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use thiserror::Error;

pub use crate::invocation_selection::Invocation as InvocationSelection;
use crate::{BcodeConfig, ConfigLoadOverrides};

/// Compatibility boundary of configuration recovery references.
pub const CONFIG_RECOVERY_VERSION: u32 = 1;
const MAX_LAYERS: usize = 64;
const MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Presentation and transport sections excluded from the execution fingerprint. Inline
/// overrides confined to them cannot change what replay must reproduce.
const EXECUTION_NEUTRAL_TABLES: [&str; 6] = [
    "tui",
    "client",
    "daemon",
    "onboarding",
    "observability",
    "metrics",
];

/// Complete load-time source provenance, supplied by the initiating client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigRecoverySources {
    /// Original absolute working directory, including relative-path interpretation.
    pub cwd: PathBuf,
    /// Discovered layers in application order, including absent optional layers.
    pub discovered_paths: Vec<PathBuf>,
    /// Exclusive file; when present all other file layers are bypassed.
    pub exclusive_config_path: Option<PathBuf>,
    /// Explicit layer below discovered files.
    pub base_config_path: Option<PathBuf>,
    /// Explicit environment file overlay (path only, never environment contents).
    pub env_config_path: Option<PathBuf>,
    /// Explicit command-line file overlay.
    pub cli_config_path: Option<PathBuf>,
    /// Selected active context, if explicitly applied at load time.
    pub active_context: Option<String>,
    /// Selected named model profile, if explicitly applied at load time.
    pub model_profile: Option<String>,
    /// Any other inline, request-only, or dynamic configuration was applied.
    pub inline_overrides: bool,
    /// Remembered startup state that supplied the model fallback at load time, retained by
    /// value. This is state, not configuration: it is never a read source, grants no file
    /// authority, and applies during replay only where declarative layers select no model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_selection: Option<crate::startup::StartupSelection>,
    /// What the command line chose for this launch alone: model, account, a single turn without
    /// retries. A running daemon verifies it; it is not kept for recovery, which reports it as
    /// unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation: Option<InvocationSelection>,
}

impl ConfigRecoverySources {
    /// The names the launch selected by value.
    fn selected_names(&self) -> impl Iterator<Item = &String> {
        let invocation = self.invocation.iter();
        [&self.active_context, &self.model_profile]
            .into_iter()
            .flatten()
            .chain(invocation.flat_map(|chosen| {
                [&chosen.model_id, &chosen.auth_profile]
                    .into_iter()
                    .flatten()
            }))
    }

    /// The file and selector provenance that read authority pins, without remembered state.
    fn read_provenance(&self) -> Self {
        Self {
            startup_selection: None,
            ..self.clone()
        }
    }
}

/// Retained authority for the daemon's exact startup loader sources.
///
/// Capture from host-owned load provenance before setup edits, never from a client's
/// working directory or a refresh request. Failure disables changed-config replay only;
/// it must not replace or invalidate existing recovery references. This value is neither
/// serializable nor a permission grant, and contains no configuration contents.
#[derive(Debug, Clone)]
pub struct ConfigSourceAuthority {
    sources: ConfigRecoverySources,
    cwd: PathBuf,
    targets: Vec<PathBuf>,
    roots: Vec<PathBuf>,
    read_only: bool,
    pool_targets: std::collections::BTreeMap<PathBuf, PathBuf>,
    explicit_root: Option<PathBuf>,
}

/// Position of a file layer in the loader's application order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayerRole {
    Exclusive,
    Base,
    Discovered(usize),
    Environment,
    Cli,
}

/// Roles of `authority_paths(sources)`, in the same order.
fn layer_roles(sources: &ConfigRecoverySources) -> Vec<LayerRole> {
    if sources.exclusive_config_path.is_some() {
        return vec![LayerRole::Exclusive];
    }
    sources
        .base_config_path
        .iter()
        .map(|_| LayerRole::Base)
        .chain((0..sources.discovered_paths.len()).map(LayerRole::Discovered))
        .chain(
            sources
                .env_config_path
                .iter()
                .map(|_| LayerRole::Environment),
        )
        .chain(sources.cli_config_path.iter().map(|_| LayerRole::Cli))
        .collect()
}

impl ConfigSourceAuthority {
    /// Retain exact startup provenance and canonical parent/exact filename boundaries.
    /// Missing optional layers retain their target under the nearest existing ancestor;
    /// no directories or files are created. File contents and inode identity are not pinned.
    ///
    /// # Errors
    /// Rejects inline/unavailable provenance, excessive source bounds, traversal,
    /// missing required layers, invalid parents, and symlinked file targets.
    pub fn capture(sources: &ConfigRecoverySources) -> Result<Self, ConfigRecoveryError> {
        Self::capture_kind(sources, false)
    }

    /// Retain exact loader-selected read sources, including immutable symlink targets.
    /// This conveys no permission to edit those sources or replay arbitrary persisted paths.
    /// # Errors
    /// Rejects invalid, excessive or unavailable launch provenance.
    pub fn capture_read_only(sources: &ConfigRecoverySources) -> Result<Self, ConfigRecoveryError> {
        Self::capture_kind(sources, true)
    }

    fn capture_kind(
        sources: &ConfigRecoverySources,
        read_only: bool,
    ) -> Result<Self, ConfigRecoveryError> {
        if sources.inline_overrides || !sources.cwd.is_absolute() {
            return Err(ConfigRecoveryError::Unavailable);
        }
        let paths = authority_paths(sources)?;
        let cwd = sources
            .cwd
            .canonicalize()
            .map_err(|_| ConfigRecoveryError::InvalidSource)?;
        if !cwd.is_dir() {
            return Err(ConfigRecoveryError::InvalidSource);
        }
        let mut targets = Vec::with_capacity(paths.len());
        let mut roots = Vec::with_capacity(paths.len());
        for (path, required) in paths {
            let (target, root) = authority_target_kind(path, &sources.cwd, required, read_only)?;
            targets.push(target);
            roots.push(root);
        }
        let mut pool_targets = std::collections::BTreeMap::new();
        let mut remaining = MAX_BYTES;
        for ((path, required), target) in authority_paths(sources)?.into_iter().zip(&targets) {
            let logical = if path.is_absolute() {
                path.clone()
            } else {
                sources.cwd.join(path)
            };
            let raw = match read_bounded_source(target, &mut remaining) {
                Ok(raw) => raw,
                Err(_) if !required && !target.exists() => continue,
                Err(error) => return Err(error),
            };
            let mut layer = toml::from_str(&raw).map_err(|_| ConfigRecoveryError::InvalidSource)?;
            crate::shared_pools::expand_with_reader(&mut layer, &logical, |pool| {
                let (target, _) =
                    pool_target(pool, &sources.cwd, read_only).map_err(pool_source_error)?;
                let raw =
                    read_bounded_source(&target, &mut remaining).map_err(pool_source_error)?;
                pool_targets.insert(pool.to_owned(), target);
                Ok(raw)
            })
            .map_err(|_| ConfigRecoveryError::InvalidSource)?;
        }
        Ok(Self {
            sources: sources.clone(),
            cwd,
            targets,
            roots,
            read_only,
            pool_targets,
            explicit_root: None,
        })
    }

    /// Accept explicit file layers and shared pools a client selected inside `root`.
    ///
    /// One daemon serves clients launched with different explicit files (for example
    /// different `BCODE_CONFIG` selections). The root is host authority, normally the
    /// daemon's own user configuration directory, never a client-supplied path. A client
    /// file is accepted when its parent directory canonicalizes inside the root; the file
    /// itself may be a symlink, read like the daemon's own selected sources. The daemon
    /// still reads every source itself and requires the supplied configuration to match.
    /// The root may itself be a link, so it is resolved at each check. While it cannot be
    /// canonicalized it grants nothing, nor does any root on an authority from
    /// [`Self::capture`].
    #[must_use]
    pub fn with_explicit_source_root(mut self, root: &Path) -> Self {
        self.explicit_root = (self.read_only && root.is_absolute()).then(|| root.to_owned());
        self
    }

    /// The explicit source root as it is now.
    fn current_root(&self) -> Option<PathBuf> {
        let root = self.explicit_root.as_ref()?.canonicalize().ok()?;
        root.is_dir().then_some(root)
    }

    /// Verify retained provenance and current path confinement, then use existing replay.
    /// Exact-target atomic replacement and changed contents are allowed, but the supplied
    /// effective config must match replay. Selection, order, cwd, context and profile cannot
    /// be substituted. The source root always comes from captured host startup provenance.
    ///
    /// # Errors
    /// Returns `Changed` for substituted sources or a replay/config mismatch; otherwise
    /// returns the existing recovery error for unavailable, invalid or unconfined sources.
    pub fn verify(
        &self,
        config: &BcodeConfig,
        sources: &ConfigRecoverySources,
    ) -> Result<ConfigRecoveryReference, ConfigRecoveryError> {
        // A client's remembered startup choice may differ from the daemon's (re-run
        // onboarding). It is only as strong as writing the user's own state file, so it is
        // replayed by value rather than pinned.
        if sources.read_provenance() != self.sources.read_provenance() {
            return Err(ConfigRecoveryError::Changed);
        }
        if sources
            .cwd
            .canonicalize()
            .map_err(|_| ConfigRecoveryError::InvalidSource)?
            != self.cwd
        {
            return Err(ConfigRecoveryError::SourceBounds);
        }
        let targets = layer_roles(sources)
            .into_iter()
            .zip(authority_paths(sources)?)
            .zip(&self.targets)
            .map(|((role, layer), retained)| self.current_target(role, layer, retained))
            .collect::<Result<Vec<_>, _>>()?;
        self.verify_targets(config, sources, &targets)
    }

    /// Where a layer of startup is read now. Generated files in the explicit source root are
    /// links that every new generation points elsewhere, so there the link counts. For files of
    /// a project and everywhere else the target of startup does.
    fn current_target(
        &self,
        role: LayerRole,
        (path, required): (&PathBuf, bool),
        retained: &Path,
    ) -> Result<PathBuf, ConfigRecoveryError> {
        let follows = path.is_absolute()
            && self.current_root().is_some_and(|root| match role {
                // The user's own file is right there. One further down belongs to a project.
                LayerRole::Discovered(_) => (path.parent())
                    .and_then(|parent| parent.canonicalize().ok())
                    .is_some_and(|parent| parent == root),
                _ => inside_root(path, &root),
            });
        if !follows {
            return Ok(retained.to_owned());
        }
        authority_target_kind(path, &self.sources.cwd, required, self.read_only)
            .map(|(target, _)| target)
    }

    fn verify_targets(
        &self,
        config: &BcodeConfig,
        sources: &ConfigRecoverySources,
        targets: &[PathBuf],
    ) -> Result<ConfigRecoveryReference, ConfigRecoveryError> {
        for ((path, required), expected) in authority_paths(sources)?.into_iter().zip(targets) {
            let (target, _) =
                authority_target_kind(path, &self.sources.cwd, required, self.read_only)?;
            if &target != expected {
                return Err(ConfigRecoveryError::SourceBounds);
            }
        }
        if self.read_only {
            // The exact targets decide what is read. Directories of startup may be gone by now.
            let (replayed, source_presence) = replay_inner(
                sources,
                &RecoveryRoots::Within(Vec::new()),
                Some(targets),
                Some(&PinnedPools {
                    targets: &self.pool_targets,
                    root: self.current_root().as_deref(),
                }),
            )?;
            let execution_digest = execution_fingerprint(config)?;
            if execution_digest != execution_fingerprint(&replayed)? {
                return Err(ConfigRecoveryError::Changed);
            }
            Ok(ConfigRecoveryReference {
                schema_version: CONFIG_RECOVERY_VERSION,
                sources: sources.clone(),
                execution_digest,
                source_presence,
            })
        } else {
            capture_with_sources(config, sources, &self.roots)
        }
    }

    /// Verify a client's sources, which may come from another workspace or name other
    /// explicit files, against this retained authority.
    ///
    /// Each client layer gets a host-derived read target. A layer identical to startup keeps
    /// its retained target, or follows its link when it is inside the explicit source root.
    /// A substituted workspace-discovery layer is derived from the client's working directory
    /// with the standard discovery rules and read only when its target stays inside that
    /// canonical workspace root. A substituted explicit file layer (exclusive, base,
    /// environment or command-line) is read only inside the explicit source root (see
    /// [`Self::with_explicit_source_root`]). Supplied paths never select files outside those
    /// rules. User layers stay pinned, and the supplied configuration must match what the host
    /// replays.
    ///
    /// The context, model profile, model and account that the client selected may differ from
    /// startup. They only name an entry of these files or a model, and the host applies them
    /// itself while it replays the files, so they add no source and no other setting.
    ///
    /// # Errors
    /// Rejects substituted user layers, layers outside their authorized roots, changed
    /// targets, and contents inconsistent with the supplied configuration.
    pub fn verify_workspace(
        &self,
        config: &BcodeConfig,
        sources: &ConfigRecoverySources,
    ) -> Result<(), ConfigRecoveryError> {
        if sources.read_provenance() == self.sources.read_provenance() {
            return self.verify(config, sources).map(|_| ());
        }
        if !self.read_only || !sources.cwd.is_absolute() || !sources.cwd.is_dir() {
            return Err(ConfigRecoveryError::SourceBounds);
        }
        authority_paths(sources)?;
        let targets = self.client_targets(sources)?;
        let mut normalized = sources.clone();
        normalized.cwd.clone_from(&self.sources.cwd);
        // Exclusive-file loads do not consume discovered paths at all.
        if sources.exclusive_config_path.is_some() {
            normalized
                .discovered_paths
                .clone_from(&self.sources.discovered_paths);
        }
        self.verify_targets(config, &normalized, &targets)
            .map(|_| ())
    }

    /// Host-derived read target for each layer of `sources`, in application order.
    fn client_targets(
        &self,
        sources: &ConfigRecoverySources,
    ) -> Result<Vec<PathBuf>, ConfigRecoveryError> {
        let startup = layer_roles(&self.sources)
            .into_iter()
            .zip(authority_paths(&self.sources)?)
            .zip(&self.targets)
            .map(|((role, (path, _)), target)| (role, path, target))
            .collect::<Vec<_>>();
        let mut workspace = None;
        layer_roles(sources)
            .into_iter()
            .zip(authority_paths(sources)?)
            .map(|(role, (path, required))| {
                if let Some((_, _, target)) =
                    startup.iter().find(|(startup_role, startup_path, _)| {
                        *startup_role == role && *startup_path == path
                    })
                {
                    return self.current_target(role, (path, required), target);
                }
                match role {
                    LayerRole::Discovered(_) => {
                        if sources.discovered_paths.len() != self.sources.discovered_paths.len() {
                            return Err(ConfigRecoveryError::Changed);
                        }
                        if workspace.is_none() {
                            workspace = Some(client_workspace(&sources.cwd)?);
                        }
                        let (paths, root) = workspace
                            .as_ref()
                            .ok_or(ConfigRecoveryError::SourceBounds)?;
                        self.workspace_target(path, paths, root)
                    }
                    _ => self.explicit_target(path),
                }
            })
            .collect()
    }

    /// Confined target of a substituted standard discovery layer of the client workspace.
    fn workspace_target(
        &self,
        path: &Path,
        workspace: &[PathBuf],
        root: &Path,
    ) -> Result<PathBuf, ConfigRecoveryError> {
        if !workspace.iter().any(|candidate| candidate == path) {
            return Err(ConfigRecoveryError::Changed);
        }
        let (target, _) = authority_target_kind(path, &self.sources.cwd, false, true)?;
        if !target.starts_with(root) {
            return Err(ConfigRecoveryError::SourceBounds);
        }
        Ok(target)
    }

    /// Target of a substituted explicit file layer inside the explicit source root.
    fn explicit_target(&self, path: &Path) -> Result<PathBuf, ConfigRecoveryError> {
        let root = self
            .current_root()
            .ok_or(ConfigRecoveryError::SourceBounds)?;
        if !path.is_absolute() || !inside_root(path, &root) {
            return Err(ConfigRecoveryError::SourceBounds);
        }
        let (target, _) = authority_target_kind(path, &self.sources.cwd, true, true)?;
        Ok(target)
    }
}

/// Standard discovery layers of a client workspace and their canonical root, derived by
/// the host from the client's working directory rather than taken from the client.
fn client_workspace(cwd: &Path) -> Result<(Vec<PathBuf>, PathBuf), ConfigRecoveryError> {
    let environment =
        crate::ConfigEnvironmentSnapshot::new(std::collections::BTreeMap::new(), cwd.to_owned());
    let paths = crate::default_config_paths_from_with_environment(cwd, &environment);
    let root = bcode_config_layers::discover_config_root(cwd)
        .unwrap_or_else(|| cwd.to_owned())
        .canonicalize()
        .map_err(|_| ConfigRecoveryError::SourceBounds)?;
    Ok((paths, root))
}

/// Whether `path`'s parent directory canonicalizes inside `root`. The file itself may be a
/// symlink; traversal and directory symlinks leaving the root are rejected.
fn inside_root(path: &Path, root: &Path) -> bool {
    path.parent()
        .and_then(|parent| parent.canonicalize().ok())
        .is_some_and(|parent| parent.starts_with(root))
}

/// Shared-pool targets retained at startup, plus the explicit source root that confines
/// pools first referenced by a client's substituted layers.
struct PinnedPools<'a> {
    targets: &'a std::collections::BTreeMap<PathBuf, PathBuf>,
    root: Option<&'a Path>,
}

// References come from a captured declaring document, not client-supplied paths.
// Canonicalize the native file-relative reference (including ../) at capture; verification
// still requires the exact same resolved target before any contents are read.
fn pool_target(
    path: &Path,
    cwd: &Path,
    read_only: bool,
) -> Result<(PathBuf, PathBuf), ConfigRecoveryError> {
    if read_only {
        let target = path
            .canonicalize()
            .map_err(|_| ConfigRecoveryError::InvalidSource)?;
        authority_target_kind(&target, cwd, true, true)
    } else {
        authority_target_kind(path, cwd, true, false)
    }
}

fn pool_source_error(_: ConfigRecoveryError) -> crate::ConfigError {
    crate::ConfigError::Composition {
        message: "Shared pool source is unavailable or changed".into(),
    }
}

fn read_bounded_source(path: &Path, remaining: &mut u64) -> Result<String, ConfigRecoveryError> {
    let file = File::open(path).map_err(|_| ConfigRecoveryError::InvalidSource)?;
    let metadata = file
        .metadata()
        .map_err(|_| ConfigRecoveryError::InvalidSource)?;
    if !metadata.is_file() || metadata.len() > *remaining {
        return Err(ConfigRecoveryError::SourceBounds);
    }
    let mut raw = String::new();
    file.take(*remaining + 1)
        .read_to_string(&mut raw)
        .map_err(|_| ConfigRecoveryError::InvalidSource)?;
    *remaining = remaining
        .checked_sub(u64::try_from(raw.len()).map_err(|_| ConfigRecoveryError::SourceBounds)?)
        .ok_or(ConfigRecoveryError::SourceBounds)?;
    Ok(raw)
}

fn authority_paths(
    sources: &ConfigRecoverySources,
) -> Result<Vec<(&PathBuf, bool)>, ConfigRecoveryError> {
    // Bound before allocating, including bypassed provenance retained for exact equality.
    if sources.discovered_paths.len() > MAX_LAYERS
        || sources.cwd.as_os_str().len() > 4096
        || sources
            .discovered_paths
            .iter()
            .chain(sources.exclusive_config_path.iter())
            .chain(sources.base_config_path.iter())
            .chain(sources.env_config_path.iter())
            .chain(sources.cli_config_path.iter())
            .any(|path| path.as_os_str().len() > 4096)
        || sources
            .selected_names()
            .any(|selected| selected.len() > 256)
    {
        return Err(ConfigRecoveryError::SourceBounds);
    }
    let paths = sources.exclusive_config_path.as_ref().map_or_else(
        || {
            sources
                .base_config_path
                .iter()
                .map(|path| (path, true))
                .chain(sources.discovered_paths.iter().map(|path| (path, false)))
                .chain(sources.env_config_path.iter().map(|path| (path, true)))
                .chain(sources.cli_config_path.iter().map(|path| (path, true)))
                .collect::<Vec<_>>()
        },
        |exclusive| vec![(exclusive, true)],
    );
    if paths.is_empty() {
        return Err(ConfigRecoveryError::Unavailable);
    }
    if paths.len() > MAX_LAYERS {
        return Err(ConfigRecoveryError::SourceBounds);
    }
    Ok(paths)
}

fn authority_target_kind(
    path: &Path,
    cwd: &Path,
    required: bool,
    read_only: bool,
) -> Result<(PathBuf, PathBuf), ConfigRecoveryError> {
    let selected = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    if read_only && selected.exists() {
        if selected
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(ConfigRecoveryError::SourceBounds);
        }
        let target = selected
            .canonicalize()
            .map_err(|_| ConfigRecoveryError::InvalidSource)?;
        if !target.is_file() {
            return Err(ConfigRecoveryError::InvalidSource);
        }
        let parent = target
            .parent()
            .ok_or(ConfigRecoveryError::SourceBounds)?
            .to_path_buf();
        Ok((target, parent))
    } else {
        authority_target(path, cwd, required)
    }
}

fn authority_target(
    path: &Path,
    cwd: &Path,
    required: bool,
) -> Result<(PathBuf, PathBuf), ConfigRecoveryError> {
    let path = if path.is_absolute() {
        path.to_owned()
    } else {
        cwd.join(path)
    };
    if path
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(ConfigRecoveryError::SourceBounds);
    }
    let name = path.file_name().ok_or(ConfigRecoveryError::SourceBounds)?;
    let parent = path.parent().ok_or(ConfigRecoveryError::SourceBounds)?;
    let mut ancestor = parent;
    loop {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ancestor = ancestor.parent().ok_or(ConfigRecoveryError::SourceBounds)?;
            }
            Err(_) => return Err(ConfigRecoveryError::InvalidSource),
        }
    }
    let root = ancestor
        .canonicalize()
        .map_err(|_| ConfigRecoveryError::InvalidSource)?;
    if !root.is_dir() {
        return Err(ConfigRecoveryError::InvalidSource);
    }
    let suffix = parent
        .strip_prefix(ancestor)
        .map_err(|_| ConfigRecoveryError::SourceBounds)?;
    let target = root.join(suffix).join(name);
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(ConfigRecoveryError::SourceBounds);
        }
        Ok(metadata) if !metadata.is_file() => return Err(ConfigRecoveryError::InvalidSource),
        Ok(_) => {
            if path
                .canonicalize()
                .map_err(|_| ConfigRecoveryError::InvalidSource)?
                != target
            {
                return Err(ConfigRecoveryError::SourceBounds);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !required => {}
        Err(_) => return Err(ConfigRecoveryError::InvalidSource),
    }
    Ok((target, root))
}

/// Durable secret-free configuration reference. Session models should own their
/// portable representation and convert these fields at the application boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigRecoveryReference {
    /// Supported format version; future versions are rejected before file access.
    pub schema_version: u32,
    /// Exact load-time provenance, not daemon startup defaults.
    pub sources: ConfigRecoverySources,
    /// SHA-256 of execution-affecting typed configuration.
    pub execution_digest: String,
    /// Presence of each applied file layer, retaining optional-layer absence.
    pub source_presence: Vec<bool>,
}

/// Public failures deliberately omit parser excerpts, paths and secret values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ConfigRecoveryError {
    /// Unknown compatibility boundary.
    #[error("unsupported configuration recovery version")]
    UnsupportedVersion,
    /// No faithful durable source exists.
    #[error(
        "configuration recovery unavailable: inline or dynamic configuration has no durable source"
    )]
    Unavailable,
    /// Path is not inside an explicitly authorized root or work exceeds bounds.
    #[error("configuration recovery source is outside authorized bounds")]
    SourceBounds,
    /// Previously present file is absent, unreadable, or invalid.
    #[error("configuration recovery source is missing, unreadable, or invalid")]
    InvalidSource,
    /// Supplied sources do not reproduce effective config or have changed.
    #[error("configuration recovery source does not match the captured effective configuration")]
    Changed,
}

/// Fingerprint normalized execution policy, excluding presentation and transport.
///
/// Only values that differ from [`BcodeConfig::default`] are hashed, so the digest of an
/// unchanged configuration survives schema evolution: adding a defaulted field, removing one
/// the configuration never set, or changing the default of a field it never set does not
/// invalidate persisted bindings. Two configurations of the same build still hash equal only
/// if they are equal.
///
/// Provider/plugin settings may
/// themselves contain sensitive values: only this opaque verification digest is
/// retained, never the serialized input. It is not a general redaction API.
/// Materialized/refreshed credentials are outside `BcodeConfig`.
///
/// # Errors
/// Returns `InvalidSource` if the configuration cannot be serialized.
pub fn execution_fingerprint(config: &BcodeConfig) -> Result<String, ConfigRecoveryError> {
    let (mut value, mut defaults) = execution_values(config)?;
    // The defaults lose the same sections as the value, or the top level would never hold
    // every default key and nothing below it would be pruned.
    strip_execution_neutral(&mut defaults)?;
    prune_defaults(&mut value, &defaults);
    digest(&value)
}

/// Whether `expected`, a digest persisted by this or an earlier build, verifies `config`.
///
/// Builds before the digest pruned defaults correctly hashed every serialized field. Such a
/// digest still verifies a configuration this build serializes identically, so bindings and
/// recovery references written by the immediately preceding build keep working; a newer
/// digest is always the [`execution_fingerprint`] form.
///
/// # Errors
/// Returns `InvalidSource` if the configuration cannot be serialized.
pub fn execution_fingerprint_matches(
    config: &BcodeConfig,
    expected: &str,
) -> Result<bool, ConfigRecoveryError> {
    if execution_fingerprint(config)? == expected {
        return Ok(true);
    }
    let (mut value, defaults) = execution_values(config)?;
    prune_defaults(&mut value, &defaults);
    Ok(digest(&value)? == expected)
}

/// The configuration's execution value, without neutral sections, and the default value.
fn execution_values(
    config: &BcodeConfig,
) -> Result<(serde_json::Value, serde_json::Value), ConfigRecoveryError> {
    let mut value = serde_json::to_value(config).map_err(|_| ConfigRecoveryError::InvalidSource)?;
    strip_execution_neutral(&mut value)?;
    let defaults = serde_json::to_value(BcodeConfig::default())
        .map_err(|_| ConfigRecoveryError::InvalidSource)?;
    Ok((value, defaults))
}

fn strip_execution_neutral(value: &mut serde_json::Value) -> Result<(), ConfigRecoveryError> {
    let table = value
        .as_object_mut()
        .ok_or(ConfigRecoveryError::InvalidSource)?;
    for field in EXECUTION_NEUTRAL_TABLES {
        table.remove(field);
    }
    Ok(())
}

fn digest(value: &serde_json::Value) -> Result<String, ConfigRecoveryError> {
    let bytes = serde_json::to_vec(value).map_err(|_| ConfigRecoveryError::InvalidSource)?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

/// Remove object members equal to the default at the same path, recursively.
///
/// An object is only pruned when it contains every key of its default counterpart. Struct
/// sections always do; a map missing a default entry is kept whole, so dropping a default
/// entry stays distinguishable from keeping it. Returns whether `value` became empty.
fn prune_defaults(value: &mut serde_json::Value, default: &serde_json::Value) -> bool {
    let (serde_json::Value::Object(object), serde_json::Value::Object(default)) = (value, default)
    else {
        return false;
    };
    if !default.keys().all(|key| object.contains_key(key)) {
        return false;
    }
    object.retain(|key, member| {
        default.get(key).is_none_or(|default_member| {
            member != default_member && !prune_defaults(member, default_member)
        })
    });
    object.is_empty()
}

/// Capture only after exact source replay matches the actual effective config.
/// `allowed_roots` is caller authority, not supplied by a persisted reference.
///
/// # Errors
/// Rejects unsupported dynamic inputs, unconfined/oversized sources, invalid
/// files, or source provenance that does not reproduce the supplied config.
pub fn capture_with_sources(
    effective: &BcodeConfig,
    sources: &ConfigRecoverySources,
    allowed_roots: &[PathBuf],
) -> Result<ConfigRecoveryReference, ConfigRecoveryError> {
    capture_within(
        effective,
        sources,
        &RecoveryRoots::Within(allowed_roots.to_vec()),
    )
}

/// [`capture_with_sources`] reading only what `roots` allows.
///
/// # Errors
/// As [`capture_with_sources`].
pub fn capture_within(
    effective: &BcodeConfig,
    sources: &ConfigRecoverySources,
    roots: &RecoveryRoots,
) -> Result<ConfigRecoveryReference, ConfigRecoveryError> {
    let (replayed, source_presence) = replay(sources, roots)?;
    let execution_digest = execution_fingerprint(effective)?;
    if execution_digest != execution_fingerprint(&replayed)? {
        return Err(ConfigRecoveryError::Changed);
    }
    Ok(ConfigRecoveryReference {
        schema_version: CONFIG_RECOVERY_VERSION,
        sources: sources.clone(),
        execution_digest,
        source_presence,
    })
}

/// Load the current user and project files for a session without a launch reference.
/// Uses the daemon's recovery limits and does not replay client overrides or startup state.
///
/// # Errors
/// Rejects an unavailable working directory or an unreadable, invalid or disallowed layer.
pub fn load_session_files(
    cwd: &Path,
    policy: &crate::ConfigRecoveryConfig,
) -> Result<BcodeConfig, ConfigRecoveryError> {
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err(ConfigRecoveryError::InvalidSource);
    }
    let roots = RecoveryRoots::for_policy(policy, cwd)?;
    let mut paths = crate::default_config_paths_from(cwd);
    // An absent user config directory grants no recovery authority. Do not ask
    // replay to authorize an absent layer against its parent directory.
    let user_dir = crate::default_config_dir();
    if !user_dir
        .try_exists()
        .map_err(|_| ConfigRecoveryError::InvalidSource)?
    {
        paths.retain(|path| path.parent() != Some(user_dir.as_path()));
    }
    // A broken symlink is not an absent optional file. Reject special files
    // before opening them, since a FIFO can block a policy decision indefinitely.
    for path in &paths {
        match path.symlink_metadata() {
            Ok(_) if path.is_file() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(ConfigRecoveryError::InvalidSource),
        }
    }
    let sources = sources_from_overrides(cwd, &paths, &ConfigLoadOverrides::default());
    replay(&sources, &roots).map(|(config, _)| config)
}

/// Replay only captured sources, verifying file presence and effective digest.
/// Never discovers new default paths, reads ambient env, or loads startup state.
///
/// # Errors
/// Rejects future versions, unavailable or invalid sources, confinement/budget
/// failures, changed layer presence, and changed execution configuration.
pub fn resolve_with_roots(
    reference: &ConfigRecoveryReference,
    allowed_roots: &[PathBuf],
) -> Result<BcodeConfig, ConfigRecoveryError> {
    resolve_within(reference, &RecoveryRoots::Within(allowed_roots.to_vec()))
}

/// [`resolve_with_roots`] reading only what `roots` allows.
///
/// # Errors
/// As [`resolve_with_roots`].
pub fn resolve_within(
    reference: &ConfigRecoveryReference,
    roots: &RecoveryRoots,
) -> Result<BcodeConfig, ConfigRecoveryError> {
    if reference.schema_version != CONFIG_RECOVERY_VERSION {
        return Err(ConfigRecoveryError::UnsupportedVersion);
    }
    let (config, presence) = replay(&reference.sources, roots)?;
    if presence != reference.source_presence
        || !execution_fingerprint_matches(&config, &reference.execution_digest)?
    {
        return Err(ConfigRecoveryError::Changed);
    }
    Ok(config)
}

fn confined(
    path: &Path,
    cwd: &Path,
    roots: &RecoveryRoots,
) -> Result<PathBuf, ConfigRecoveryError> {
    let path = if path.is_absolute() {
        path.to_owned()
    } else {
        cwd.join(path)
    };
    // `..` is resolved lexically, as the loader read the path; what it names is then
    // confined like any other path. For absent optional layers, canonicalize the nearest
    // existing ancestor. Confined roots also reject symlink escapes, including missing tails.
    let path = lexically_normal(&path)?;
    let mut ancestor = path.as_path();
    while !ancestor.exists() {
        ancestor = ancestor.parent().ok_or(ConfigRecoveryError::SourceBounds)?;
    }
    let canonical = ancestor
        .canonicalize()
        .map_err(|_| ConfigRecoveryError::InvalidSource)?;
    if let RecoveryRoots::Within(roots) = roots
        && !roots.iter().any(|root| canonical.starts_with(root))
    {
        return Err(ConfigRecoveryError::SourceBounds);
    }
    if ancestor == path {
        Ok(canonical)
    } else {
        Ok(path)
    }
}

fn replay(
    sources: &ConfigRecoverySources,
    roots: &RecoveryRoots,
) -> Result<(BcodeConfig, Vec<bool>), ConfigRecoveryError> {
    if sources.invocation.is_some() {
        return Err(ConfigRecoveryError::Unavailable);
    }
    replay_inner(sources, roots, None, None)
}

fn replay_inner(
    sources: &ConfigRecoverySources,
    roots: &RecoveryRoots,
    exact_targets: Option<&[PathBuf]>,
    pool_targets: Option<&PinnedPools<'_>>,
) -> Result<(BcodeConfig, Vec<bool>), ConfigRecoveryError> {
    if sources.inline_overrides || !sources.cwd.is_absolute() {
        return Err(ConfigRecoveryError::Unavailable);
    }
    if sources.discovered_paths.len() > MAX_LAYERS {
        return Err(ConfigRecoveryError::SourceBounds);
    }
    let roots = roots.canonical()?;
    let paths = sources.exclusive_config_path.as_ref().map_or_else(
        || {
            sources
                .base_config_path
                .iter()
                .map(|path| (path, true))
                .chain(sources.discovered_paths.iter().map(|path| (path, false)))
                .chain(sources.env_config_path.iter().map(|path| (path, true)))
                .chain(sources.cli_config_path.iter().map(|path| (path, true)))
                .collect::<Vec<_>>()
        },
        |exclusive| vec![(exclusive, true)],
    );
    if paths.is_empty() || paths.len() > MAX_LAYERS {
        return Err(ConfigRecoveryError::Unavailable);
    }
    if sources.cwd.as_os_str().len() > 4096
        || paths.iter().any(|(path, _)| path.as_os_str().len() > 4096)
        || sources
            .selected_names()
            .any(|selected| selected.len() > 256)
    {
        return Err(ConfigRecoveryError::SourceBounds);
    }
    let mut merged = toml::Value::Table(toml::Table::new());
    let mut presence = Vec::with_capacity(paths.len());
    let mut remaining = MAX_BYTES;
    for (index, (path, required)) in paths.into_iter().enumerate() {
        let path = if let Some(targets) = exact_targets {
            let (target, _) = authority_target_kind(path, &sources.cwd, required, true)?;
            if targets.get(index) != Some(&target) {
                return Err(ConfigRecoveryError::Changed);
            }
            target
        } else {
            confined(path, &sources.cwd, &roots)?
        };
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !required => {
                presence.push(false);
                continue;
            }
            Err(_) => return Err(ConfigRecoveryError::InvalidSource),
        };
        let metadata = file
            .metadata()
            .map_err(|_| ConfigRecoveryError::InvalidSource)?;
        if !metadata.is_file() || metadata.len() > remaining {
            return Err(ConfigRecoveryError::SourceBounds);
        }
        let mut raw = String::new();
        (&mut file)
            .take(remaining + 1)
            .read_to_string(&mut raw)
            .map_err(|_| ConfigRecoveryError::InvalidSource)?;
        let length = u64::try_from(raw.len()).map_err(|_| ConfigRecoveryError::SourceBounds)?;
        remaining = remaining
            .checked_sub(length)
            .ok_or(ConfigRecoveryError::SourceBounds)?;
        let logical = authority_paths(sources)?[index].0;
        let layer = replay_layer(&raw, logical, sources, &roots, pool_targets, &mut remaining)?;
        crate::merge_toml_value(&mut merged, layer);
        presence.push(true);
    }
    // With every optional layer absent the durable source is the built-in defaults; any
    // non-file input that changed the effective configuration still fails the fingerprint.
    let config = resolve_replayed_config(merged, sources)?;
    Ok((config, presence))
}

fn replay_layer(
    raw: &str,
    logical: &Path,
    sources: &ConfigRecoverySources,
    roots: &RecoveryRoots,
    pool_targets: Option<&PinnedPools<'_>>,
    remaining: &mut u64,
) -> Result<toml::Value, ConfigRecoveryError> {
    let mut layer = toml::from_str(raw).map_err(|_| ConfigRecoveryError::InvalidSource)?;
    // The reader can only report configuration errors; this is why it stopped, if it did.
    let mut refused = ConfigRecoveryError::InvalidSource;
    let logical = if logical.is_absolute() {
        logical.to_owned()
    } else {
        sources.cwd.join(logical)
    };
    let mut read_pool = |pool: &Path| {
        let target = if let Some(pinned) = pool_targets {
            let (target, _) = pool_target(pool, &sources.cwd, true)?;
            let retained = pinned.targets.get(pool) == Some(&target);
            if !retained && !pinned.root.is_some_and(|root| inside_root(pool, root)) {
                return Err(ConfigRecoveryError::SourceBounds);
            }
            target
        } else {
            confined(pool, &sources.cwd, roots)?
        };
        read_bounded_source(&target, remaining)
    };
    let expanded = crate::shared_pools::expand_with_reader(&mut layer, &logical, |pool| {
        read_pool(pool).map_err(|error| {
            refused = error;
            pool_source_error(error)
        })
    });
    expanded.map_err(|_| refused)?;
    // As when the sources were loaded, or the replay would not match.
    let in_cwd = |path: &PathBuf| sources.cwd.join(path);
    let discovered: Vec<PathBuf> = sources.discovered_paths.iter().map(in_cwd).collect();
    let chosen: Vec<PathBuf> = [
        &sources.exclusive_config_path,
        &sources.base_config_path,
        &sources.env_config_path,
        &sources.cli_config_path,
    ]
    .into_iter()
    .flatten()
    .map(in_cwd)
    .collect();
    crate::repository_files::restrict(&mut layer, &logical, &discovered, &chosen);
    Ok(layer)
}

fn resolve_replayed_config(
    mut merged: toml::Value,
    sources: &ConfigRecoverySources,
) -> Result<BcodeConfig, ConfigRecoveryError> {
    let mut patch = toml::Table::new();
    if let Some(context) = &sources.active_context {
        patch.insert(
            "contexts".to_owned(),
            toml::Value::Table(toml::Table::from_iter([(
                "active".to_owned(),
                toml::Value::String(context.clone()),
            )])),
        );
    }
    if let Some(profile) = &sources.model_profile {
        patch.insert(
            "model".to_owned(),
            toml::Value::Table(toml::Table::from_iter([(
                "profile".to_owned(),
                toml::Value::String(profile.clone()),
            )])),
        );
    }
    if let Some(invocation) = &sources.invocation {
        patch.insert(
            "invocation_selection".to_owned(),
            toml::Value::try_from(invocation).map_err(|_| ConfigRecoveryError::InvalidSource)?,
        );
    }
    let overrides = ConfigLoadOverrides {
        cli_config_toml: Some(
            toml::to_string(&patch).map_err(|_| ConfigRecoveryError::InvalidSource)?,
        ),
        ..Default::default()
    };
    crate::merge_toml_value(&mut merged, toml::Value::Table(patch));
    let (mut resolved, _) = crate::resolve_composed_config_value(&merged)
        .map_err(|_| ConfigRecoveryError::InvalidSource)?;
    crate::contexts::apply_profile_override(&mut resolved, &overrides)
        .map_err(|_| ConfigRecoveryError::InvalidSource)?;
    let invocation = crate::invocation_selection::apply(&mut resolved, &overrides)
        .map_err(|_| ConfigRecoveryError::InvalidSource)?;
    let mut config = crate::validate_config_value(resolved, "recovery")
        .map_err(|_| ConfigRecoveryError::InvalidSource)?;
    let environment = crate::ConfigEnvironmentSnapshot::new(
        std::collections::BTreeMap::new(),
        sources.cwd.clone(),
    );
    if let Some(invocation) = invocation {
        // The checks of the loader hold here too: whoever sent the sources may not have made them.
        invocation
            .validate_target(&config, &environment)
            .map_err(|_| ConfigRecoveryError::InvalidSource)?;
    }
    if let Some(selection) = &sources.startup_selection {
        // Recorded only when no environment override declined the fallback, so replay needs
        // no ambient environment or state-directory read. Declarative layers still win.
        let _ = crate::startup::apply_fallback(&mut config, selection, &environment);
        // Like transported configuration, replay carries no request-local provenance that
        // would make provider authentication consult the current, possibly changed, state.
        config.startup_selection_applied = false;
    }
    Ok(config)
}

/// Load current configuration and retain provenance in the same operation.
///
/// Uses the same effective process overrides as `crate::load_config`, including
/// scoped exclusive configuration and typed context/profile selections.
///
/// # Errors
/// Returns ordinary configuration load errors for invalid source layers.
pub fn load_current_config_with_recovery_context()
-> Result<(BcodeConfig, crate::ConfigLaunchContext), crate::ConfigError> {
    load_current_config_with_environment(&crate::ProcessConfigEnvironment)
}

fn load_current_config_with_environment(
    environment: &impl crate::ConfigEnvironment,
) -> Result<(BcodeConfig, crate::ConfigLaunchContext), crate::ConfigError> {
    let overrides = crate::effective_config_overrides(environment);
    load_config_with_recovery_context(environment, &overrides)
}

/// Load with source provenance retained from the same environment and overrides.
///
/// This is the preferred initiating-client capture boundary;
/// callers must not infer recovery sources from ambient environment afterward.
/// Capture still replays and verifies against the actual resulting config.
///
/// # Errors
/// Returns ordinary configuration load errors if a layer cannot be loaded.
pub fn load_config_with_recovery_context(
    environment: &impl crate::ConfigEnvironment,
    overrides: &ConfigLoadOverrides,
) -> Result<(BcodeConfig, crate::ConfigLaunchContext), crate::ConfigError> {
    let cwd = environment.current_dir();
    let paths = crate::default_config_paths_with_environment(environment);
    let mut sources = sources_from_overrides(&cwd, &paths, overrides);
    let chosen_by_name = sources.selected_names().next().is_some() || sources.invocation.is_some();
    let (config, startup_selection) =
        crate::load_config_reporting_startup_fallback(&paths, overrides, environment)?;
    if matches!(
        config.startup_source,
        crate::preferences::StartupSource::Fixed
            | crate::preferences::StartupSource::Last
            | crate::preferences::StartupSource::Project(_)
    ) && startup_selection.is_none()
    {
        // A partial preference resolved to a single declared model profile. Pin that
        // selector like a client profile override; replay never re-reads preferences.
        sources.model_profile.clone_from(&config.model.profile);
        // It applies only where no layer chose an account, so one here is the user's pinned
        // one. The profile alone would give its pool back.
        if let Some(account) = &config.model.auth_profile {
            sources.invocation = Some(InvocationSelection {
                auth_profile: Some(account.clone()),
                ..Default::default()
            });
        }
    }
    sources.startup_selection = startup_selection;
    let launch = crate::ConfigLaunchContext {
        config_files: sources
            .exclusive_config_path
            .iter()
            .chain(sources.base_config_path.iter())
            .chain(sources.env_config_path.iter())
            .chain(sources.cli_config_path.iter())
            .cloned()
            .collect(),
        inline_overrides: sources.inline_overrides || chosen_by_name,
        provider_config_directory: crate::default_config_dir().join("providers"),
        recovery_sources: Some(sources),
    };
    Ok((config, launch))
}

/// Retain load-time sources and recognize only typed context, profile, model and account patches.
///
/// Other inline keys, except execution-neutral tables, mark inline overrides as present
/// and therefore unavailable; their values are discarded.
#[must_use]
pub fn sources_from_overrides(
    cwd: &Path,
    discovered_paths: &[PathBuf],
    overrides: &ConfigLoadOverrides,
) -> ConfigRecoverySources {
    let absolute = |path: &PathBuf| {
        if path.is_absolute() {
            path.clone()
        } else {
            cwd.join(path)
        }
    };
    let mut sources = ConfigRecoverySources {
        cwd: cwd.to_owned(),
        discovered_paths: discovered_paths.iter().map(absolute).collect(),
        exclusive_config_path: overrides.exclusive_config_path.as_ref().map(absolute),
        base_config_path: overrides.base_config_path.as_ref().map(absolute),
        env_config_path: overrides.env_config_path.as_ref().map(absolute),
        cli_config_path: overrides.cli_config_path.as_ref().map(absolute),
        ..Default::default()
    };
    let environment = overrides
        .exclusive_config_path
        .is_none()
        .then_some(overrides.env_config_toml.as_deref())
        .flatten();
    for (raw, from_command_line) in [
        (environment, false),
        (overrides.cli_config_toml.as_deref(), true),
    ] {
        let Some(raw) = raw else { continue };
        let Ok(toml::Value::Table(table)) = toml::from_str(raw) else {
            sources.inline_overrides = true;
            continue;
        };
        for (key, value) in table {
            // Only the command line can choose these; the loader ignores them elsewhere.
            if from_command_line
                && key == "invocation_selection"
                && let Ok(invocation) = value.clone().try_into()
            {
                sources.invocation = Some(invocation);
                continue;
            }
            let target = match key.as_str() {
                "contexts" => Some(("active", &mut sources.active_context)),
                "model" => Some(("profile", &mut sources.model_profile)),
                _ => None,
            };
            if let Some((field, target)) = target
                && let Some(table) = value.as_table()
                && table.len() == 1
                && let Some(selected) = table.get(field).and_then(toml::Value::as_str)
            {
                *target = Some(selected.to_owned());
            } else if !(EXECUTION_NEUTRAL_TABLES.contains(&key.as_str()) && value.is_table()) {
                sources.inline_overrides = true;
            }
        }
    }
    sources
}

/// Which files replaying a launch's configuration may read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryRoots {
    /// Any file the launch loaded, wherever it lives or a symlink to it points.
    Any,
    /// Only files that resolve inside these absolute directories.
    Within(Vec<PathBuf>),
}

impl RecoveryRoots {
    /// The roots `config`'s `[config_recovery]` policy allows, for a launch in `cwd`.
    ///
    /// # Errors
    /// Only when reads are confined: rejects a relative or unresolvable `cwd`. Configured
    /// `allowed_roots` are not checked here.
    pub fn for_config(config: &BcodeConfig, cwd: &Path) -> Result<Self, ConfigRecoveryError> {
        Self::for_policy(&config.config_recovery, cwd)
    }

    /// The roots `policy` allows, for a launch in `cwd`.
    ///
    /// # Errors
    /// As [`RecoveryRoots::for_config`].
    pub fn for_policy(
        policy: &crate::ConfigRecoveryConfig,
        cwd: &Path,
    ) -> Result<Self, ConfigRecoveryError> {
        match policy.reads {
            crate::ConfigRecoveryReads::Any => Ok(Self::Any),
            crate::ConfigRecoveryReads::Confined => {
                let mut roots = default_allowed_recovery_roots(cwd)?;
                roots.extend(policy.allowed_roots.iter().cloned());
                Ok(Self::Within(roots))
            }
        }
    }

    fn canonical(&self) -> Result<Self, ConfigRecoveryError> {
        let Self::Within(roots) = self else {
            return Ok(Self::Any);
        };
        if roots.len() > MAX_LAYERS {
            return Err(ConfigRecoveryError::SourceBounds);
        }
        roots
            .iter()
            .map(|root| {
                if !root.is_absolute() {
                    return Err(ConfigRecoveryError::SourceBounds);
                }
                root.canonicalize()
                    .map_err(|_| ConfigRecoveryError::SourceBounds)
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Self::Within)
    }
}

/// `path` with `.` and `..` components resolved lexically; `..` above the root is rejected.
fn lexically_normal(path: &Path) -> Result<PathBuf, ConfigRecoveryError> {
    let mut normal = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normal.pop() || normal.as_os_str().is_empty() {
                    return Err(ConfigRecoveryError::SourceBounds);
                }
            }
            other => normal.push(other),
        }
    }
    Ok(normal)
}

/// Default independently authorized recovery roots: session working directory
/// and this process's user configuration directory, never recipe-provided roots.
///
/// # Errors
/// Rejects relative, missing, or unresolvable working directories. A nonexistent
/// user configuration directory contributes no authority.
pub fn default_allowed_recovery_roots(cwd: &Path) -> Result<Vec<PathBuf>, ConfigRecoveryError> {
    if !cwd.is_absolute() {
        return Err(ConfigRecoveryError::SourceBounds);
    }
    let mut roots = vec![
        cwd.canonicalize()
            .map_err(|_| ConfigRecoveryError::SourceBounds)?,
    ];
    let config_dir = crate::default_config_dir();
    if config_dir.exists() {
        roots.push(
            config_dir
                .canonicalize()
                .map_err(|_| ConfigRecoveryError::SourceBounds)?,
        );
    }
    Ok(roots)
}

/// Capture a launch reference only if complete provenance reproduces config.
///
/// # Errors
/// Returns `Unavailable` for legacy launch contexts or unrepeatable overrides;
/// other errors report bounded source verification failures without excerpts.
pub fn capture(
    effective: &BcodeConfig,
    launch: Option<&crate::ConfigLaunchContext>,
) -> Result<ConfigRecoveryReference, ConfigRecoveryError> {
    let sources = launch
        .and_then(|launch| launch.recovery_sources.as_ref())
        .ok_or(ConfigRecoveryError::Unavailable)?;
    capture_within(
        effective,
        sources,
        &RecoveryRoots::for_config(effective, &sources.cwd)?,
    )
}

/// Resolve using the current process working directory as independent authority.
///
/// Servers must instead use [`resolve_within`] with [`RecoveryRoots::for_policy`] for the
/// session directory obtained from canonical session state, never `reference.sources.cwd`.
///
/// # Errors
/// Returns a secret-safe version, source, bounds, or fingerprint failure.
pub fn resolve(reference: &ConfigRecoveryReference) -> Result<BcodeConfig, ConfigRecoveryError> {
    if reference.schema_version != CONFIG_RECOVERY_VERSION {
        return Err(ConfigRecoveryError::UnsupportedVersion);
    }
    let cwd = std::env::current_dir().map_err(|_| ConfigRecoveryError::SourceBounds)?;
    resolve_with_roots(reference, &default_allowed_recovery_roots(&cwd)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::{capture_with_sources as capture, resolve_with_roots as resolve};

    fn sources(directory: &Path, names: &[&str]) -> ConfigRecoverySources {
        ConfigRecoverySources {
            cwd: directory.to_owned(),
            discovered_paths: names.iter().map(|name| directory.join(name)).collect(),
            ..Default::default()
        }
    }

    #[cfg(unix)]
    #[test]
    fn shared_pool_replay_pins_logical_reference_and_nix_targets() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("providers")).unwrap();
        let config = dir.path().join("providers/sol.toml");
        let pool = dir.path().join("pools.toml");
        let target = store.path().join("preset.toml");
        let pool_target = store.path().join("pool.toml");
        std::fs::write(&target, "auth_pool_config='../pools.toml'\n").unwrap();
        std::fs::write(
            &pool_target,
            "schema_version=1\n[auth.pools.accounts]\nprofiles=['one']\n",
        )
        .unwrap();
        symlink(&target, &config).unwrap();
        symlink(&pool_target, &pool).unwrap();
        let source = sources(dir.path(), &["providers/sol.toml"]);
        let effective = crate::load_config_from_paths_with_overrides_and_environment(
            &source.discovered_paths,
            &ConfigLoadOverrides::default(),
            &crate::ConfigEnvironmentSnapshot::new(
                std::collections::BTreeMap::new(),
                dir.path().to_owned(),
            ),
        )
        .unwrap();
        let authority = ConfigSourceAuthority::capture_read_only(&source).unwrap();
        assert!(authority.verify(&effective, &source).is_ok());
        std::fs::write(
            &pool_target,
            "schema_version=1\n[auth.pools.accounts]\nprofiles=['two']\n",
        )
        .unwrap();
        assert!(authority.verify(&effective, &source).is_err());
        std::fs::remove_file(&pool).unwrap();
        let replacement = store.path().join("replacement.toml");
        std::fs::write(
            &replacement,
            "schema_version=1\n[auth.pools.accounts]\nprofiles=['one']\n",
        )
        .unwrap();
        symlink(&replacement, &pool).unwrap();
        assert!(authority.verify(&effective, &source).is_err());
        // Durable maintenance replay does not gain the read-only Nix target authority.
        assert!(replay(&source, &RecoveryRoots::Within(vec![dir.path().to_owned()])).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn default_reads_follow_symlinks_and_parent_components_that_confined_reads_refuse() {
        use std::os::unix::fs::symlink;
        // A Home Manager layout: every file is a symlink into an immutable store, and a
        // provider preset names its pool file relative to itself with `..`.
        let dir = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("providers")).unwrap();
        std::fs::write(
            store.path().join("astra.toml"),
            "auth_pool_config='../pools.toml'\n",
        )
        .unwrap();
        std::fs::write(
            store.path().join("pools.toml"),
            "schema_version=1\n[auth.pools.accounts]\nprofiles=['one']\n",
        )
        .unwrap();
        symlink(
            store.path().join("astra.toml"),
            dir.path().join("providers/astra.toml"),
        )
        .unwrap();
        symlink(
            store.path().join("pools.toml"),
            dir.path().join("pools.toml"),
        )
        .unwrap();
        let source = ConfigRecoverySources {
            cwd: dir.path().to_owned(),
            exclusive_config_path: Some(dir.path().join("providers/astra.toml")),
            ..Default::default()
        };
        let default =
            RecoveryRoots::for_policy(&crate::ConfigRecoveryConfig::default(), dir.path()).unwrap();
        assert_eq!(default, RecoveryRoots::Any);
        let effective = replay(&source, &default).unwrap().0;
        assert_eq!(effective.auth.pools["accounts"].profiles, vec!["one"]);
        let confined = |allowed_roots: Vec<PathBuf>| {
            RecoveryRoots::for_policy(
                &crate::ConfigRecoveryConfig {
                    reads: crate::ConfigRecoveryReads::Confined,
                    allowed_roots,
                },
                dir.path(),
            )
            .unwrap()
        };
        assert_eq!(
            replay(&source, &confined(Vec::new())).unwrap_err(),
            ConfigRecoveryError::SourceBounds,
            "confined reads refuse symlinks out of their roots"
        );
        let with_store = confined(vec![store.path().to_owned()]);
        assert_eq!(replay(&source, &with_store).unwrap().0, effective);
        // `..` is resolved before confinement, so it cannot climb out of the roots either.
        let climbing = ConfigRecoverySources {
            cwd: dir.path().join("providers"),
            exclusive_config_path: Some(dir.path().join("providers/../providers/astra.toml")),
            ..Default::default()
        };
        assert_eq!(replay(&climbing, &with_store).unwrap().0, effective);
        let outside = dir.path().parent().unwrap().join(format!(
            "{}-outside",
            dir.path().file_name().unwrap().to_string_lossy()
        ));
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("other.toml"), "").unwrap();
        let escaping = ConfigRecoverySources {
            cwd: dir.path().to_owned(),
            exclusive_config_path: Some(
                dir.path()
                    .join("..")
                    .join(outside.file_name().unwrap())
                    .join("other.toml"),
            ),
            ..Default::default()
        };
        let refused = replay(&escaping, &with_store).unwrap_err();
        assert!(replay(&escaping, &RecoveryRoots::Any).is_ok());
        std::fs::remove_dir_all(&outside).unwrap();
        assert_eq!(refused, ConfigRecoveryError::SourceBounds);
    }

    #[test]
    fn shared_pool_recovery_is_bounded_and_preserves_composition() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("sol.toml"),
            "auth_pool_config='pools.toml'\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("pools.toml"),
            "schema_version=1\n[auth.pools.accounts]\nprofiles=['one']\n",
        )
        .unwrap();
        let source = sources(dir.path(), &["sol.toml"]);
        let effective = replay(&source, &RecoveryRoots::Within(vec![dir.path().to_owned()]))
            .unwrap()
            .0;
        assert_eq!(effective.auth.pools["accounts"].profiles, vec!["one"]);
        let authority = ConfigSourceAuthority::capture_read_only(&source).unwrap();
        assert!(authority.verify(&effective, &source).is_ok());
        std::fs::write(
            dir.path().join("pools.toml"),
            "x".repeat(usize::try_from(MAX_BYTES).unwrap() + 1),
        )
        .unwrap();
        assert!(authority.verify(&effective, &source).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn selected_read_only_symlink_is_verified_without_edit_authority() {
        let dir = tempfile::tempdir().unwrap();
        let immutable = tempfile::tempdir().unwrap();
        let first = immutable.path().join("first.toml");
        let second = immutable.path().join("second.toml");
        std::fs::write(&first, "[model]\nprofile='native'\n").unwrap();
        std::fs::write(&second, "[model]\nprofile='native'\n").unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&first, &link).unwrap();
        let sources = sources(dir.path(), &["config.toml"]);
        let effective = replay(
            &sources,
            &RecoveryRoots::Within(vec![immutable.path().to_path_buf()]),
        )
        .unwrap()
        .0;
        let authority = ConfigSourceAuthority::capture_read_only(&sources).unwrap();
        assert!(authority.verify(&effective, &sources).is_ok());
        assert!(ConfigSourceAuthority::capture(&sources).is_err());
        assert!(capture(&effective, &sources, &[dir.path().to_path_buf()]).is_err());
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&second, &link).unwrap();
        assert!(authority.verify(&effective, &sources).is_err());
    }

    #[test]
    fn retained_authority_accepts_only_exact_target_replacement_and_matching_config() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("config.toml");
        std::fs::write(&target, "[model]\nprofile='before'\n").unwrap();
        let sources = sources(dir.path(), &["config.toml"]);
        let roots = vec![dir.path().to_owned()];
        let before = replay(&sources, &RecoveryRoots::Within(roots.clone()))
            .unwrap()
            .0;
        let authority = ConfigSourceAuthority::capture(&sources).unwrap();
        let original = authority.verify(&before, &sources).unwrap();
        let replacement = dir.path().join("replacement.toml");
        std::fs::write(&replacement, "[model]\nprofile='after'\n").unwrap();
        std::fs::rename(&replacement, &target).unwrap();
        let after = replay(&sources, &RecoveryRoots::Within(roots.clone()))
            .unwrap()
            .0;
        assert_eq!(
            authority.verify(&before, &sources),
            Err(ConfigRecoveryError::Changed)
        );
        let reference = authority.verify(&after, &sources).unwrap();
        assert_ne!(reference.execution_digest, original.execution_digest);
        assert_eq!(resolve(&reference, &roots).unwrap(), after);
        assert_eq!(
            resolve(&original, &roots),
            Err(ConfigRecoveryError::Changed)
        );
    }

    #[test]
    fn retained_authority_rejects_provenance_substitution() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["first.toml", "second.toml", "other.toml"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let original = sources(dir.path(), &["first.toml", "second.toml"]);
        let authority = ConfigSourceAuthority::capture(&original).unwrap();
        let effective = replay(
            &original,
            &RecoveryRoots::Within(vec![dir.path().to_owned()]),
        )
        .unwrap()
        .0;
        for index in 0..10 {
            let mut changed = original.clone();
            match index {
                0 => changed.discovered_paths[0] = dir.path().join("other.toml"),
                1 => changed.discovered_paths.reverse(),
                2 => changed.active_context = Some("other".to_owned()),
                3 => changed.model_profile = Some("other".to_owned()),
                4 => changed.cwd = dir.path().join("other"),
                5 => changed.exclusive_config_path = Some(original.discovered_paths[0].clone()),
                6 => changed.base_config_path = Some(original.discovered_paths[0].clone()),
                7 => changed.env_config_path = Some(original.discovered_paths[0].clone()),
                8 => changed.cli_config_path = Some(original.discovered_paths[0].clone()),
                _ => changed.inline_overrides = true,
            }
            assert_eq!(
                authority.verify(&effective, &changed),
                Err(ConfigRecoveryError::Changed)
            );
        }
    }

    fn remembered(model_id: &str) -> crate::startup::StartupSelection {
        crate::startup::StartupSelection {
            provider_plugin_id: "example.provider".into(),
            model_id: model_id.into(),
            base_url: None,
            dialect: None,
            auth_mode: None,
            catalog_provider_id: None,
            auth_profile: None,
            external_auth_binding: None,
            environment_variable: None,
            environment_auth_provider: None,
            environment_method: None,
            environment_credential: None,
            context: None,
            settings: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn remembered_startup_state_replays_by_value_and_declarative_config_wins() {
        let dir = tempfile::tempdir().unwrap();
        let environment = crate::ConfigEnvironmentSnapshot::isolated(dir.path());
        let state = crate::startup::path_with_environment(&environment);
        let overrides = ConfigLoadOverrides::default();
        let load = || load_config_with_recovery_context(&environment, &overrides).unwrap();
        let declared = crate::default_config_paths_with_environment(&environment)[0].clone();
        std::fs::create_dir_all(declared.parent().unwrap()).unwrap();
        std::fs::write(&declared, "").unwrap();
        crate::startup::save_to(&state, &remembered("first")).unwrap();

        let (config, launch) = load();
        let sources = launch.recovery_sources.unwrap();
        assert_eq!(config.model.model_id.as_deref(), Some("first"));
        assert_eq!(sources.startup_selection, Some(remembered("first")));
        let authority = ConfigSourceAuthority::capture_read_only(&sources).unwrap();
        let roots = [dir.path().to_owned()];
        let reference = capture(&config, &sources, &roots).unwrap();

        // Re-running onboarding changes state for new clients, never existing references,
        // and replay does not read the state directory.
        crate::startup::save_to(&state, &remembered("second")).unwrap();
        let (rechosen, relaunch) = load();
        let resources = relaunch.recovery_sources.unwrap();
        assert!(authority.verify_workspace(&rechosen, &resources).is_ok());
        assert!(authority.verify(&config, &resources).is_err());
        std::fs::remove_file(&state).unwrap();
        assert!(authority.verify(&config, &sources).is_ok());
        let recovered = resolve(&reference, &roots).unwrap();
        assert_eq!(recovered.model.model_id.as_deref(), Some("first"));
        assert!(!recovered.startup_selection_applied);

        // A declarative model, such as a rebuilt read-only Nix layer, wins over state.
        std::fs::write(
            &declared,
            "[model]\nprovider_plugin_id = 'declared.provider'\nmodel_id = 'declared'\n",
        )
        .unwrap();
        let (declarative, _) = load();
        assert_eq!(declarative.model.model_id.as_deref(), Some("declared"));
        assert!(authority.verify(&declarative, &sources).is_ok());
    }

    #[test]
    fn startup_state_declined_by_environment_is_not_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let mut environment = crate::ConfigEnvironmentSnapshot::isolated(dir.path());
        let state = crate::startup::path_with_environment(&environment);
        crate::startup::save_to(&state, &remembered("first")).unwrap();
        environment.set_var("BCODE_PROVIDER", "other.provider");
        let (config, launch) =
            load_config_with_recovery_context(&environment, &ConfigLoadOverrides::default())
                .unwrap();
        assert!(!config.startup_selection_applied);
        assert_eq!(launch.recovery_sources.unwrap().startup_selection, None);
    }

    #[test]
    fn read_authority_allows_workspace_change_without_new_source_authority() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "").unwrap();
        let source = ConfigRecoverySources {
            cwd: first.clone(),
            discovered_paths: vec![first.join("bcode.toml"), first.join(".bcode/bcode.toml")],
            env_config_path: Some(config_path.clone()),
            ..Default::default()
        };
        let authority = ConfigSourceAuthority::capture_read_only(&source).unwrap();
        let effective = replay(&source, &RecoveryRoots::Within(vec![dir.path().to_owned()]))
            .unwrap()
            .0;
        let mut changed = source.clone();
        changed.cwd = second.clone();
        changed.discovered_paths =
            vec![second.join("bcode.toml"), second.join(".bcode/bcode.toml")];
        assert!(authority.verify_workspace(&effective, &changed).is_ok());
        assert!(authority.verify(&effective, &changed).is_err());
        changed
            .discovered_paths
            .clone_from(&source.discovered_paths);
        changed.env_config_path = Some(second.join("other.toml"));
        assert!(authority.verify_workspace(&effective, &changed).is_err());
        changed.env_config_path = Some(config_path);
        changed.model_profile = Some("substituted".into());
        assert!(authority.verify_workspace(&effective, &changed).is_err());
        let edit_authority = ConfigSourceAuthority::capture(&source).unwrap();
        changed.model_profile = None;
        assert!(
            edit_authority
                .verify_workspace(&effective, &changed)
                .is_err()
        );
    }

    #[test]
    fn read_authority_applies_what_a_client_selected_from_verified_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        let declare = |fast: &str| {
            let model = "provider_plugin_id = 'example.provider'\nmodel_id =";
            let text = format!(
                "[agent.build.tools]\nshell = false\n\
                 [model]\n{model} 'plain'\n[model.profiles.fast]\n{model} '{fast}'\n\
                 [contexts.entries.work.model]\n{model} 'work'\n\
                 [contexts.entries.work.auth.profiles.ours]\nbackend = 'sshenv'\n\
                 owner_plugin_id = 'example.provider'\n\
                 [auth.profiles.mine]\nbackend = 'sshenv'\nowner_plugin_id = 'example.provider'\n\
                 [auth.profiles.foreign]\nbackend = 'sshenv'\nowner_plugin_id = 'other.provider'\n"
            );
            std::fs::write(&file, text).unwrap();
        };
        declare("fast");
        let environment = crate::ConfigEnvironmentSnapshot::isolated(dir.path());
        let launch = |inline: &str| {
            let overrides = ConfigLoadOverrides {
                exclusive_config_path: Some(file.clone()),
                cli_config_toml: Some(inline.to_owned()),
                ..Default::default()
            };
            let (config, launch) =
                load_config_with_recovery_context(&environment, &overrides).unwrap();
            (config, launch.recovery_sources.unwrap())
        };
        let (plain, startup) = launch("");
        let authority = ConfigSourceAuthority::capture_read_only(&startup).unwrap();
        let mut selected = Vec::new();
        for (inline, model) in [
            ("[model]\nprofile = 'fast'", "fast"),
            ("[contexts]\nactive = 'work'", "work"),
            ("[invocation_selection]\nmodel_id = 'other'", "other"),
            ("[invocation_selection]\none_shot = true", "plain"),
            (
                "[contexts]\nactive = 'work'\n[invocation_selection]\nauth_profile = 'ours'",
                "work",
            ),
            (
                "[model]\nprofile = 'fast'\n[invocation_selection]\n\
                 model_id = 'other'\nauth_profile = 'mine'",
                "other",
            ),
        ] {
            let (config, sources) = launch(inline);
            assert_eq!(
                config.resolved_model_selection().model_id.as_deref(),
                Some(model)
            );
            assert_eq!(
                authority.verify_workspace(&config, &sources),
                Ok(()),
                "{inline}"
            );
            // The other way round too: a daemon with a selection serves clients without one.
            let other = ConfigSourceAuthority::capture_read_only(&sources).unwrap();
            assert_eq!(other.verify_workspace(&plain, &startup), Ok(()));
            // A selection vouches for nothing else, such as wider rules for tools.
            let mut wider = config.clone();
            wider.agent.clone_from(&BcodeConfig::default().agent);
            assert_ne!(wider, config);
            assert_eq!(
                authority.verify_workspace(&wider, &sources),
                Err(ConfigRecoveryError::Changed)
            );
            assert_eq!(
                authority.verify_workspace(&config, &startup),
                Err(ConfigRecoveryError::Changed)
            );
            selected.push((config, sources));
        }
        // The loader refuses an account of another provider; a client that says otherwise is not
        // believed.
        let (mut config, mut sources) = launch("[invocation_selection]\nauth_profile = 'mine'");
        config.model.auth_profile = Some("foreign".to_owned());
        sources.invocation.as_mut().unwrap().auth_profile = Some("foreign".to_owned());
        assert_eq!(
            authority.verify_workspace(&config, &sources),
            Err(ConfigRecoveryError::InvalidSource)
        );
        // The host reads what the files declare now, not what a client read earlier.
        declare("faster");
        let (config, sources) = &selected[0];
        assert_eq!(
            authority.verify_workspace(config, sources),
            Err(ConfigRecoveryError::Changed)
        );
        // Settings beyond a selection still have no source.
        let (config, sources) = launch("[agent.build.tools]\nshell = true");
        assert_eq!(
            authority.verify_workspace(&config, &sources),
            Err(ConfigRecoveryError::Unavailable)
        );
    }

    #[test]
    fn a_model_chosen_for_one_launch_is_not_kept_for_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(
            &file,
            "[model]\nprovider_plugin_id = 'example.provider'\nmodel_id = 'plain'\n",
        )
        .unwrap();
        let choice = "[invocation_selection]\nmodel_id = 'other'\n".to_owned();
        let environment = crate::ConfigEnvironmentSnapshot::isolated(dir.path());
        for chosen in [&choice, "[invocation_selection]\none_shot = true\n"] {
            let from_command_line = ConfigLoadOverrides {
                env_config_path: Some(file.clone()),
                cli_config_toml: Some(chosen.to_owned()),
                ..Default::default()
            };
            let (config, launch) =
                load_config_with_recovery_context(&environment, &from_command_line).unwrap();
            assert!(launch.inline_overrides);
            assert_eq!(
                super::capture(&config, Some(&launch)),
                Err(ConfigRecoveryError::Unavailable),
                "{chosen}"
            );
        }
        // Only the command line can choose it.
        let from_environment = ConfigLoadOverrides {
            env_config_toml: Some(choice),
            ..Default::default()
        };
        let sources = sources_from_overrides(dir.path(), &[], &from_environment);
        assert_eq!(sources.invocation, None);
        assert!(sources.inline_overrides);
    }

    #[test]
    fn read_authority_serves_a_chosen_account_whose_model_comes_from_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        let text = "[model]\nprovider_plugin_id = 'bcode.openai-compatible'\n\
                    [auth.profiles.mine]\nbackend = 'sshenv'\n\
                    owner_plugin_id = 'bcode.openai-compatible'\n\
                    [auth.profiles.foreign]\nbackend = 'sshenv'\nowner_plugin_id = 'other'\n";
        std::fs::write(&file, text).unwrap();
        let mut environment = crate::ConfigEnvironmentSnapshot::isolated(dir.path());
        let overrides = |inline: &str| ConfigLoadOverrides {
            exclusive_config_path: Some(file.clone()),
            cli_config_toml: Some(inline.to_owned()),
            ..Default::default()
        };
        let choice = overrides("[invocation_selection]\nauth_profile = 'mine'");
        // Without any model the launch itself is refused.
        assert!(load_config_with_recovery_context(&environment, &choice).is_err());
        environment.set_var("OPENAI_MODEL", "from-environment");
        let (mut config, launch) =
            load_config_with_recovery_context(&environment, &choice).unwrap();
        let mut sources = launch.recovery_sources.unwrap();
        let (_, daemon) = load_config_with_recovery_context(&environment, &overrides("")).unwrap();
        let authority =
            ConfigSourceAuthority::capture_read_only(&daemon.recovery_sources.unwrap()).unwrap();
        assert_eq!(authority.verify_workspace(&config, &sources), Ok(()));
        config.model.auth_profile = Some("foreign".to_owned());
        sources.invocation.as_mut().unwrap().auth_profile = Some("foreign".to_owned());
        assert_eq!(
            authority.verify_workspace(&config, &sources),
            Err(ConfigRecoveryError::InvalidSource)
        );
    }

    #[test]
    fn a_launch_with_a_choice_beside_its_file_is_not_reproduced_by_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        let model = "provider_plugin_id = 'example.provider'\nmodel_id = 'plain'\n";
        let text = format!("[model.profiles.fast]\n{model}[contexts.entries.work.model]\n{model}");
        std::fs::write(&file, text).unwrap();
        let environment = crate::ConfigEnvironmentSnapshot::isolated(dir.path());
        for (inline, chosen) in [
            ("", false),
            ("[client]\nrequest_timeout_secs = 60", false),
            ("[model]\nprofile = 'fast'", true),
            ("[contexts]\nactive = 'work'", true),
            ("[invocation_selection]\none_shot = true", true),
        ] {
            let overrides = ConfigLoadOverrides {
                exclusive_config_path: Some(file.clone()),
                cli_config_toml: Some(inline.to_owned()),
                ..Default::default()
            };
            let (_, launch) = load_config_with_recovery_context(&environment, &overrides).unwrap();
            assert_eq!(launch.inline_overrides, chosen, "{inline}");
        }
    }

    #[test]
    fn read_authority_reads_present_layers_of_another_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir_all(second.join(".bcode")).unwrap();
        let source = ConfigRecoverySources {
            cwd: first.clone(),
            discovered_paths: vec![first.join("bcode.toml"), first.join(".bcode/bcode.toml")],
            ..Default::default()
        };
        std::fs::write(&source.discovered_paths[0], "").unwrap();
        let authority = ConfigSourceAuthority::capture_read_only(&source).unwrap();
        let daemon_effective = replay(&source, &RecoveryRoots::Within(vec![dir.path().to_owned()]))
            .unwrap()
            .0;
        let client = ConfigRecoverySources {
            cwd: second.clone(),
            discovered_paths: vec![second.join("bcode.toml"), second.join(".bcode/bcode.toml")],
            ..Default::default()
        };
        std::fs::write(
            &client.discovered_paths[1],
            "[worktree]\nroot = \"../client-worktrees\"\n",
        )
        .unwrap();
        let client_effective = replay(&client, &RecoveryRoots::Within(vec![dir.path().to_owned()]))
            .unwrap()
            .0;
        assert_ne!(
            execution_fingerprint(&client_effective).unwrap(),
            execution_fingerprint(&daemon_effective).unwrap()
        );
        assert_eq!(
            authority.verify_workspace(&client_effective, &client),
            Ok(())
        );
        // Contents are re-read by the host; a config the workspace does not reproduce fails.
        assert_eq!(
            authority.verify_workspace(&daemon_effective, &client),
            Err(ConfigRecoveryError::Changed)
        );
        // Only the standard discovery locations of the client workspace may be substituted.
        let mut arbitrary = client;
        arbitrary.discovered_paths[1] = second.join("other.toml");
        std::fs::write(&arbitrary.discovered_paths[1], "").unwrap();
        assert_eq!(
            authority.verify_workspace(&daemon_effective, &arbitrary),
            Err(ConfigRecoveryError::Changed)
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_authority_rejects_workspace_layers_escaping_their_root() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("bcode.toml"), "").unwrap();
        let source = ConfigRecoverySources {
            cwd: first.clone(),
            discovered_paths: vec![first.join("bcode.toml"), first.join(".bcode/bcode.toml")],
            ..Default::default()
        };
        std::fs::write(&source.discovered_paths[0], "").unwrap();
        let authority = ConfigSourceAuthority::capture_read_only(&source).unwrap();
        let effective = replay(&source, &RecoveryRoots::Within(vec![dir.path().to_owned()]))
            .unwrap()
            .0;
        let client = ConfigRecoverySources {
            cwd: second.clone(),
            discovered_paths: vec![second.join("bcode.toml"), second.join(".bcode/bcode.toml")],
            ..Default::default()
        };
        std::os::unix::fs::symlink(&outside, second.join(".bcode")).unwrap();
        assert_eq!(
            authority.verify_workspace(&effective, &client),
            Err(ConfigRecoveryError::SourceBounds)
        );
        std::fs::remove_file(second.join(".bcode")).unwrap();
        std::os::unix::fs::symlink(outside.join("bcode.toml"), second.join("bcode.toml")).unwrap();
        assert_eq!(
            authority.verify_workspace(&effective, &client),
            Err(ConfigRecoveryError::SourceBounds)
        );
    }

    #[test]
    fn read_authority_keeps_explicit_sources_pinned_across_workspaces() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let base = dir.path().join("base.toml");
        std::fs::write(&base, "").unwrap();
        let source = ConfigRecoverySources {
            cwd: first.clone(),
            discovered_paths: vec![first.join("bcode.toml"), first.join(".bcode/bcode.toml")],
            base_config_path: Some(base.clone()),
            ..Default::default()
        };
        let authority = ConfigSourceAuthority::capture_read_only(&source).unwrap();
        let mut client = ConfigRecoverySources {
            cwd: second.clone(),
            discovered_paths: vec![second.join("bcode.toml"), second.join(".bcode/bcode.toml")],
            base_config_path: Some(base),
            ..Default::default()
        };
        std::fs::write(&client.discovered_paths[0], "").unwrap();
        let effective = replay(&client, &RecoveryRoots::Within(vec![dir.path().to_owned()]))
            .unwrap()
            .0;
        assert_eq!(authority.verify_workspace(&effective, &client), Ok(()));
        let substituted = second.join("base.toml");
        std::fs::write(&substituted, "").unwrap();
        client.base_config_path = Some(substituted);
        assert_eq!(
            authority.verify_workspace(&effective, &client),
            Err(ConfigRecoveryError::SourceBounds)
        );
        client.base_config_path = None;
        client.model_profile = Some("substituted".into());
        assert_eq!(
            authority.verify_workspace(&effective, &client),
            Err(ConfigRecoveryError::Changed)
        );
    }

    /// Daemon started in one workspace with one symlinked explicit file; a client in another
    /// workspace (with a project file) selecting another symlinked explicit file.
    #[cfg(unix)]
    struct ExplicitRootFixture {
        dir: tempfile::TempDir,
        pinned: ConfigSourceAuthority,
        client: ConfigRecoverySources,
        client_effective: BcodeConfig,
        daemon_effective: BcodeConfig,
    }

    #[cfg(unix)]
    fn explicit_root_fixture() -> ExplicitRootFixture {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let providers = config.join("providers");
        let store = dir.path().join("store");
        let daemon_workspace = dir.path().join("daemon");
        let client_workspace = dir.path().join("client");
        for directory in [&providers, &store, &daemon_workspace, &client_workspace] {
            std::fs::create_dir_all(directory).unwrap();
        }
        std::fs::create_dir(client_workspace.join(".git")).unwrap();
        std::fs::write(
            client_workspace.join("bcode.toml"),
            "[worktree]\nroot = \"../worktrees\"\n",
        )
        .unwrap();
        // Generated user files are symlinks into a read-only store.
        let link = |name: &str, contents: &str| {
            std::fs::write(store.join(name), contents).unwrap();
            symlink(store.join(name), providers.join(name)).unwrap();
            providers.join(name)
        };
        let daemon_file = link("daemon.toml", "[worktree]\nbranch_prefix = \"daemon/\"\n");
        let client_file = link("client.toml", "[worktree]\nbranch_prefix = \"client/\"\n");
        let user = config.join("bcode.toml");
        std::fs::write(&user, "").unwrap();
        let startup = ConfigRecoverySources {
            cwd: daemon_workspace.clone(),
            discovered_paths: vec![
                user.clone(),
                daemon_workspace.join("bcode.toml"),
                daemon_workspace.join(".bcode/bcode.toml"),
            ],
            env_config_path: Some(daemon_file),
            ..Default::default()
        };
        let pinned = ConfigSourceAuthority::capture_read_only(&startup).unwrap();
        let daemon_effective = replay(
            &startup,
            &RecoveryRoots::Within(vec![dir.path().to_owned()]),
        )
        .unwrap()
        .0;
        let client = ConfigRecoverySources {
            cwd: client_workspace.clone(),
            discovered_paths: vec![
                user,
                client_workspace.join("bcode.toml"),
                client_workspace.join(".bcode/bcode.toml"),
            ],
            env_config_path: Some(client_file),
            ..Default::default()
        };
        let client_effective = replay(&client, &RecoveryRoots::Within(vec![dir.path().to_owned()]))
            .unwrap()
            .0;
        ExplicitRootFixture {
            dir,
            pinned,
            client,
            client_effective,
            daemon_effective,
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_authority_reads_explicit_files_selected_inside_its_config_root() {
        let ExplicitRootFixture {
            dir,
            pinned,
            client,
            client_effective,
            daemon_effective,
        } = explicit_root_fixture();
        let authority = pinned
            .clone()
            .with_explicit_source_root(&dir.path().join("config"));
        assert_eq!(
            authority.verify_workspace(&client_effective, &client),
            Ok(())
        );
        // Without the root, explicit files stay pinned to startup.
        assert_eq!(
            pinned.verify_workspace(&client_effective, &client),
            Err(ConfigRecoveryError::SourceBounds)
        );
        // The host still reads the selected file; a configuration it does not produce fails.
        assert_eq!(
            authority.verify_workspace(&daemon_effective, &client),
            Err(ConfigRecoveryError::Changed)
        );
        // An explicit layer the daemon started without is admitted on the same terms.
        let mut added = client.clone();
        added.cli_config_path.clone_from(&client.env_config_path);
        assert_eq!(
            authority.verify_workspace(&client_effective, &added),
            Ok(())
        );
    }

    /// Nix and Home Manager point the user's file to another one with each generation.
    #[cfg(unix)]
    #[test]
    fn read_authority_follows_a_user_file_that_was_generated_anew() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("config");
        let [store, other] = ["store", "other"].map(|name| dir.path().join(name));
        for directory in [&root, &store, &other] {
            std::fs::create_dir(directory).unwrap();
        }
        let link = root.join("bcode.toml");
        let points_to = |name: &str, prefix: &str| {
            let target = store.join(name);
            std::fs::write(
                &target,
                format!("[worktree]\nbranch_prefix = \"{prefix}/\"\n"),
            )
            .unwrap();
            let _ = std::fs::remove_file(&link);
            symlink(target, &link).unwrap();
        };
        let sources_in = |cwd: &Path| ConfigRecoverySources {
            cwd: cwd.to_owned(),
            discovered_paths: vec![
                link.clone(),
                cwd.join("bcode.toml"),
                cwd.join(".bcode/bcode.toml"),
            ],
            ..Default::default()
        };
        let startup = sources_in(dir.path());
        let effective = |sources: &ConfigRecoverySources| {
            let within = RecoveryRoots::Within(vec![dir.path().to_owned()]);
            replay(sources, &within).unwrap().0
        };
        points_to("first.toml", "first");
        let pinned = ConfigSourceAuthority::capture_read_only(&startup).unwrap();
        let authority = pinned.clone().with_explicit_source_root(&root);
        let before = effective(&startup);
        points_to("second.toml", "second");
        for client in [startup, sources_in(&other)] {
            let now = effective(&client);
            assert_eq!(authority.verify_workspace(&now, &client), Ok(()));
            // The host reads the new file itself, so what the old one said is not taken for it.
            assert_eq!(
                authority.verify_workspace(&before, &client),
                Err(ConfigRecoveryError::Changed)
            );
            // Without the root, the target of startup counts.
            assert_eq!(
                pinned.verify_workspace(&now, &client),
                Err(ConfigRecoveryError::SourceBounds)
            );
        }
    }

    /// The whole directory may be a link too, and the store drops what no generation needs.
    #[cfg(unix)]
    #[test]
    fn read_authority_follows_a_config_directory_that_was_generated_anew() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("config");
        let started_in = dir.path().join("started-in");
        let other = dir.path().join("other");
        for directory in [&started_in, &other] {
            std::fs::create_dir(directory).unwrap();
        }
        let generate = |name: &str| {
            let store = dir.path().join(name);
            std::fs::create_dir(&store).unwrap();
            let text = format!("[worktree]\nbranch_prefix = \"{name}/\"\n");
            std::fs::write(store.join("bcode.toml"), text).unwrap();
            let _ = std::fs::remove_file(&root);
            symlink(&store, &root).unwrap();
            store
        };
        let sources_in = |cwd: &Path| ConfigRecoverySources {
            cwd: cwd.to_owned(),
            discovered_paths: vec![
                root.join("bcode.toml"),
                cwd.join("bcode.toml"),
                cwd.join(".bcode/bcode.toml"),
            ],
            ..Default::default()
        };
        let first = generate("first");
        let authority = ConfigSourceAuthority::capture_read_only(&sources_in(&started_in))
            .unwrap()
            .with_explicit_source_root(&root);
        generate("second");
        std::fs::remove_dir_all(first).unwrap();
        // Such as a worktree that is no longer needed.
        std::fs::remove_dir(&started_in).unwrap();
        let client = sources_in(&other);
        let now = replay(&client, &RecoveryRoots::Within(vec![dir.path().to_owned()]))
            .unwrap()
            .0;
        assert_eq!(authority.verify_workspace(&now, &client), Ok(()));
    }

    #[cfg(unix)]
    #[test]
    fn read_authority_keeps_the_target_of_project_files_inside_its_config_root() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("config");
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let link = project.join("bcode.toml");
        let [first, second] = ["first.toml", "second.toml"].map(|name| dir.path().join(name));
        for file in [&first, &second] {
            std::fs::write(file, "").unwrap();
        }
        symlink(&first, &link).unwrap();
        let sources = ConfigRecoverySources {
            cwd: project.clone(),
            discovered_paths: vec![link.clone(), project.join(".bcode/bcode.toml")],
            ..Default::default()
        };
        let authority = ConfigSourceAuthority::capture_read_only(&sources)
            .unwrap()
            .with_explicit_source_root(&root);
        let within = RecoveryRoots::Within(vec![dir.path().to_owned()]);
        let effective = replay(&sources, &within).unwrap().0;
        assert_eq!(authority.verify_workspace(&effective, &sources), Ok(()));
        std::fs::remove_file(&link).unwrap();
        symlink(&second, &link).unwrap();
        assert_eq!(
            authority.verify_workspace(&effective, &sources),
            Err(ConfigRecoveryError::SourceBounds)
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_authority_rejects_explicit_files_outside_its_config_root() {
        use std::os::unix::fs::symlink;
        let ExplicitRootFixture {
            dir,
            pinned,
            client,
            client_effective,
            ..
        } = explicit_root_fixture();
        let config = dir.path().join("config");
        let providers = config.join("providers");
        let store = dir.path().join("store");
        let authority = pinned.with_explicit_source_root(&config);
        // Files outside the root, including through a directory symlink, are not read.
        let outside = |path: PathBuf| ConfigRecoverySources {
            env_config_path: Some(path),
            ..client.clone()
        };
        assert_eq!(
            authority.verify_workspace(&client_effective, &outside(store.join("client.toml"))),
            Err(ConfigRecoveryError::SourceBounds)
        );
        symlink(&store, config.join("escape")).unwrap();
        assert_eq!(
            authority.verify_workspace(
                &client_effective,
                &outside(config.join("escape/client.toml"))
            ),
            Err(ConfigRecoveryError::SourceBounds)
        );
        assert_eq!(
            authority.verify_workspace(
                &client_effective,
                &outside(providers.join("../../store/client.toml"))
            ),
            Err(ConfigRecoveryError::SourceBounds)
        );
        // User layers stay pinned, and a selection must be what the client's settings have.
        let mut substituted = client.clone();
        substituted.discovered_paths[0] = providers.join("client.toml");
        assert_eq!(
            authority.verify_workspace(&client_effective, &substituted),
            Err(ConfigRecoveryError::Changed)
        );
        let mut profile = client;
        profile.model_profile = Some("substituted".into());
        assert_eq!(
            authority.verify_workspace(&client_effective, &profile),
            Err(ConfigRecoveryError::Changed)
        );
    }

    #[test]
    fn read_authority_reads_shared_pools_of_explicit_files_inside_its_config_root() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let providers = config.join("providers");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&providers).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let pool = "schema_version=1\n[auth.pools.accounts]\nprofiles=['one']\n";
        std::fs::write(config.join("pools.toml"), pool).unwrap();
        std::fs::write(outside.join("pools.toml"), pool).unwrap();
        std::fs::write(providers.join("daemon.toml"), "").unwrap();
        std::fs::write(
            providers.join("client.toml"),
            "auth_pool_config = \"../pools.toml\"\n",
        )
        .unwrap();
        std::fs::write(
            providers.join("escaping.toml"),
            "auth_pool_config = \"../../outside/pools.toml\"\n",
        )
        .unwrap();
        let startup = ConfigRecoverySources {
            cwd: dir.path().to_owned(),
            env_config_path: Some(providers.join("daemon.toml")),
            ..Default::default()
        };
        let authority = ConfigSourceAuthority::capture_read_only(&startup)
            .unwrap()
            .with_explicit_source_root(&config);
        let selecting = |name: &str| ConfigRecoverySources {
            env_config_path: Some(providers.join(name)),
            ..startup.clone()
        };
        let load = |name: &str| {
            crate::load_config_from_paths_with_overrides_and_environment(
                &[],
                &ConfigLoadOverrides {
                    env_config_path: Some(providers.join(name)),
                    ..Default::default()
                },
                &crate::ConfigEnvironmentSnapshot::new(
                    std::collections::BTreeMap::new(),
                    dir.path().to_owned(),
                ),
            )
            .unwrap()
        };
        let client = selecting("client.toml");
        assert_eq!(
            authority.verify_workspace(&load("client.toml"), &client),
            Ok(())
        );
        let escaping = selecting("escaping.toml");
        assert_eq!(
            authority.verify_workspace(&load("escaping.toml"), &escaping),
            Err(ConfigRecoveryError::SourceBounds)
        );
        std::fs::write(config.join("pools.toml"), "not TOML").unwrap();
        assert_eq!(
            authority.verify_workspace(&BcodeConfig::default(), &client),
            Err(ConfigRecoveryError::InvalidSource)
        );
    }

    #[test]
    fn retained_authority_resolves_relative_sources_against_host_launch_cwd() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "").unwrap();
        let source = ConfigRecoverySources {
            cwd: dir.path().to_owned(),
            discovered_paths: vec![PathBuf::from("config.toml")],
            ..Default::default()
        };
        let authority = ConfigSourceAuthority::capture(&source).unwrap();
        let effective = replay(&source, &RecoveryRoots::Within(vec![dir.path().to_owned()]))
            .unwrap()
            .0;
        assert!(authority.verify(&effective, &source).is_ok());
        let mut substituted = source;
        substituted.discovered_paths[0] = dir.path().join("config.toml");
        assert_eq!(
            authority.verify(&effective, &substituted),
            Err(ConfigRecoveryError::Changed)
        );
    }

    #[test]
    fn retained_authority_bounds_optional_layers_and_unavailable_provenance() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "").unwrap();
        let mut sources = sources(dir.path(), &["config.toml", "missing/nested/optional.toml"]);
        let authority = ConfigSourceAuthority::capture(&sources).unwrap();
        let roots = vec![dir.path().to_owned()];
        let effective = replay(&sources, &RecoveryRoots::Within(roots)).unwrap().0;
        assert_eq!(
            authority
                .verify(&effective, &sources)
                .unwrap()
                .source_presence,
            vec![true, false]
        );
        std::fs::create_dir_all(dir.path().join("missing/nested")).unwrap();
        std::fs::write(dir.path().join("missing/nested/optional.toml"), "").unwrap();
        assert_eq!(
            authority
                .verify(&effective, &sources)
                .unwrap()
                .source_presence,
            vec![true, true]
        );
        sources.inline_overrides = true;
        assert!(matches!(
            ConfigSourceAuthority::capture(&sources),
            Err(ConfigRecoveryError::Unavailable)
        ));
        sources.inline_overrides = false;
        sources.discovered_paths = vec![dir.path().join("optional.toml"); MAX_LAYERS + 1];
        assert!(matches!(
            ConfigSourceAuthority::capture(&sources),
            Err(ConfigRecoveryError::SourceBounds)
        ));
        sources.discovered_paths.clear();
        sources.exclusive_config_path = Some(dir.path().join("absent.toml"));
        assert!(matches!(
            ConfigSourceAuthority::capture(&sources),
            Err(ConfigRecoveryError::InvalidSource)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn retained_authority_rejects_file_and_parent_symlink_escapes() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("config.toml"), "").unwrap();
        let parent = dir.path().join("selected");
        std::fs::create_dir(&parent).unwrap();
        let target = parent.join("config.toml");
        std::fs::write(&target, "").unwrap();
        let sources = sources(
            dir.path(),
            &["selected/config.toml", "optional/config.toml"],
        );
        let authority = ConfigSourceAuthority::capture(&sources).unwrap();
        let effective = replay(
            &sources,
            &RecoveryRoots::Within(vec![dir.path().to_owned()]),
        )
        .unwrap()
        .0;
        std::fs::remove_file(&target).unwrap();
        symlink(outside.path().join("config.toml"), &target).unwrap();
        assert_eq!(
            authority.verify(&effective, &sources),
            Err(ConfigRecoveryError::SourceBounds)
        );
        assert!(matches!(
            ConfigSourceAuthority::capture(&sources),
            Err(ConfigRecoveryError::SourceBounds)
        ));
        std::fs::remove_file(&target).unwrap();
        std::fs::write(&target, "").unwrap();
        symlink(outside.path(), dir.path().join("optional")).unwrap();
        assert_eq!(
            authority.verify(&effective, &sources),
            Err(ConfigRecoveryError::SourceBounds)
        );
        std::fs::remove_file(dir.path().join("optional")).unwrap();
        std::fs::rename(&parent, dir.path().join("original")).unwrap();
        symlink(outside.path(), &parent).unwrap();
        assert_eq!(
            authority.verify(&effective, &sources),
            Err(ConfigRecoveryError::SourceBounds)
        );
    }

    #[test]
    fn layer_order_changes_missing_and_future_are_verified() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("base.toml"), "[model]\nprofile='first'\n").unwrap();
        std::fs::write(dir.path().join("last.toml"), "[model]\nprofile='last'\n").unwrap();
        let sources = sources(dir.path(), &["base.toml", "last.toml", "optional.toml"]);
        let roots = vec![dir.path().to_owned()];
        let effective = replay(&sources, &RecoveryRoots::Within(roots.clone()))
            .unwrap()
            .0;
        let reference = capture(&effective, &sources, &roots).unwrap();
        assert_eq!(resolve(&reference, &roots).unwrap(), effective);
        let mut future = reference.clone();
        future.schema_version += 1;
        assert_eq!(
            resolve(&future, &[]),
            Err(ConfigRecoveryError::UnsupportedVersion)
        );
        std::fs::write(dir.path().join("optional.toml"), "").unwrap();
        assert_eq!(
            resolve(&reference, &roots),
            Err(ConfigRecoveryError::Changed)
        );
        std::fs::write(dir.path().join("last.toml"), "[model]\nprofile='changed'\n").unwrap();
        assert_eq!(
            resolve(&reference, &roots),
            Err(ConfigRecoveryError::Changed)
        );
        std::fs::remove_file(dir.path().join("last.toml")).unwrap();
        assert_eq!(
            resolve(&reference, &roots),
            Err(ConfigRecoveryError::Changed)
        );
    }

    #[test]
    fn exclusive_inline_no_files_and_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("only.toml");
        std::fs::write(&path, "[model]\nprofile='only'\n").unwrap();
        let mut source = sources(dir.path(), &["ignored.toml"]);
        source.exclusive_config_path = Some(path.clone());
        let roots = vec![dir.path().to_owned()];
        let effective = replay(&source, &RecoveryRoots::Within(roots.clone()))
            .unwrap()
            .0;
        let reference = capture(&effective, &source, &roots).unwrap();
        std::fs::write(dir.path().join("ignored.toml"), "not TOML secret-marker").unwrap();
        assert_eq!(resolve(&reference, &roots).unwrap(), effective);
        source.inline_overrides = true;
        assert_eq!(
            capture(&effective, &source, &roots),
            Err(ConfigRecoveryError::Unavailable)
        );
        assert_eq!(
            replay(
                &sources(dir.path(), &[]),
                &RecoveryRoots::Within(roots.clone())
            ),
            Err(ConfigRecoveryError::Unavailable)
        );
        std::fs::write(&path, "secret-marker not TOML").unwrap();
        let error = resolve(&reference, &roots).unwrap_err();
        assert!(!format!("{error:?} {error}").contains("secret-marker"));
        assert!(
            !serde_json::to_string(&reference)
                .unwrap()
                .contains("secret-marker")
        );
    }

    #[test]
    fn required_layers_and_escaping_paths_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "").unwrap();
        let roots = vec![dir.path().to_owned()];
        for field in ["base", "env", "cli"] {
            let mut source = sources(dir.path(), &["config.toml"]);
            let missing = Some(dir.path().join("missing.toml"));
            match field {
                "base" => source.base_config_path = missing,
                "env" => source.env_config_path = missing,
                _ => source.cli_config_path = missing,
            }
            assert_eq!(
                replay(&source, &RecoveryRoots::Within(roots.clone())),
                Err(ConfigRecoveryError::InvalidSource)
            );
        }
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut source = sources(dir.path(), &["../outside.toml"]);
        assert_eq!(
            replay(&source, &RecoveryRoots::Within(roots.clone())),
            Err(ConfigRecoveryError::SourceBounds)
        );
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            let target = outside.path().join("outside.toml");
            std::fs::write(&target, "").unwrap();
            std::os::unix::fs::symlink(target, dir.path().join("link.toml")).unwrap();
            source.discovered_paths = vec![dir.path().join("link.toml")];
            assert_eq!(
                replay(&source, &RecoveryRoots::Within(roots.clone())),
                Err(ConfigRecoveryError::SourceBounds)
            );
            std::os::unix::fs::symlink(
                dir.path().join("config.toml"),
                dir.path().join("inside.toml"),
            )
            .unwrap();
            source.discovered_paths = vec![dir.path().join("inside.toml")];
            assert!(replay(&source, &RecoveryRoots::Within(roots)).is_ok());
        }
    }

    #[test]
    fn execution_policy_not_presentation_changes_digest() {
        let mut config = BcodeConfig::default();
        let digest = execution_fingerprint(&config).unwrap();
        config.tui.theme.name = "changed".to_owned();
        assert_eq!(execution_fingerprint(&config).unwrap(), digest);
        config
            .model
            .settings
            .insert("private_setting".to_owned(), "secret-marker".to_owned());
        assert_ne!(execution_fingerprint(&config).unwrap(), digest);
        assert!(
            !execution_fingerprint(&config)
                .unwrap()
                .contains("secret-marker")
        );
    }

    #[test]
    fn digest_ignores_defaulted_fields_across_schema_changes() {
        let config = BcodeConfig::default();
        let mut value = serde_json::to_value(&config).unwrap();
        let digest = execution_fingerprint(&config).unwrap();
        let defaults = serde_json::to_value(BcodeConfig::default()).unwrap();
        // A newer or older build serializing a defaulted section it no longer (or newly)
        // knows prunes to the same value as this build's equal configuration.
        let mut removed = value.clone();
        removed.as_object_mut().unwrap().remove("permissions");
        let mut with_removed_default = defaults.clone();
        with_removed_default
            .as_object_mut()
            .unwrap()
            .remove("permissions");
        prune_defaults(&mut removed, &with_removed_default);
        prune_defaults(&mut value, &defaults);
        assert_eq!(removed, value);
        assert_eq!(value, serde_json::json!({}));
        assert_eq!(
            execution_fingerprint(&BcodeConfig::default()).unwrap(),
            digest
        );
    }

    /// The digest another build computes for `config`, given how that build's serialization
    /// and defaults differ from this one's.
    fn other_build_digest(
        config: &BcodeConfig,
        evolve: impl Fn(&mut serde_json::Value, &mut serde_json::Value),
    ) -> String {
        let (mut value, mut defaults) = execution_values(config).unwrap();
        strip_execution_neutral(&mut defaults).unwrap();
        evolve(&mut value, &mut defaults);
        prune_defaults(&mut value, &defaults);
        digest(&value).unwrap()
    }

    fn configured() -> BcodeConfig {
        let mut config = BcodeConfig::default();
        config.model.profile = Some("astra".to_owned());
        config.tools.shell.background.max_jobs = 3;
        config
    }

    #[test]
    fn digest_of_an_unchanged_config_survives_build_schema_changes() {
        let config = configured();
        let digest = execution_fingerprint(&config).unwrap();
        // A build without a defaulted top-level section the configuration never set.
        let without_section = other_build_digest(&config, |value, defaults| {
            value.as_object_mut().unwrap().remove("config_recovery");
            defaults.as_object_mut().unwrap().remove("config_recovery");
        });
        assert_eq!(without_section, digest);
        // A build with a different default for a field the configuration never set.
        let changed_default = other_build_digest(&config, |value, defaults| {
            for side in [value, defaults] {
                side["tools"]["shell"]["background"]["max_log_bytes"] = serde_json::json!(1);
            }
        });
        assert_eq!(changed_default, digest);
        // Presentation and transport sections never take part.
        let mut presentation = config.clone();
        presentation.tui.theme.name = "changed".to_owned();
        assert_eq!(execution_fingerprint(&presentation).unwrap(), digest);
        // A value the configuration set still does.
        let mut changed = config;
        changed.tools.shell.background.max_jobs = 4;
        assert_ne!(execution_fingerprint(&changed).unwrap(), digest);
    }

    #[test]
    fn digests_written_before_defaults_were_pruned_still_verify_the_same_config() {
        let config = configured();
        // Earlier builds hashed every serialized field.
        let (mut value, defaults) = execution_values(&config).unwrap();
        prune_defaults(&mut value, &defaults);
        let legacy = digest(&value).unwrap();
        assert_ne!(legacy, execution_fingerprint(&config).unwrap());
        assert!(execution_fingerprint_matches(&config, &legacy).unwrap());
        assert!(
            execution_fingerprint_matches(&config, &execution_fingerprint(&config).unwrap())
                .unwrap()
        );
        let mut changed = config;
        changed.model.profile = Some("other".to_owned());
        assert!(!execution_fingerprint_matches(&changed, &legacy).unwrap());
    }

    #[test]
    fn digest_distinguishes_values_equal_to_and_differing_from_defaults() {
        let base = BcodeConfig::default();
        let mut set = base.clone();
        set.model.profile = Some("astra".to_owned());
        let mut other = base.clone();
        other.model.profile = Some("other".to_owned());
        let digests = [&base, &set, &other].map(|config| execution_fingerprint(config).unwrap());
        assert_ne!(digests[0], digests[1]);
        assert_ne!(digests[1], digests[2]);
        assert_ne!(digests[0], digests[2]);
        assert_eq!(digests[0].len(), 64);
    }

    #[test]
    fn map_missing_a_default_entry_is_not_pruned_to_default() {
        let default = serde_json::json!({"map": {"a": 1, "b": 2}, "n": 0});
        let mut dropped = serde_json::json!({"map": {"a": 1}, "n": 0});
        assert!(!prune_defaults(&mut dropped, &default));
        assert_eq!(dropped, serde_json::json!({"map": {"a": 1}}));
        let mut equal = default.clone();
        assert!(prune_defaults(&mut equal, &default));
    }

    #[test]
    fn what_a_repository_cannot_set_is_left_out_of_loading_and_replay_alike() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("bcode.toml"),
            "[auth.pools.work]\nprofiles=['one']\nquota={weekly_cooldown='9d'}\n",
        )
        .unwrap();
        let source = sources(dir.path(), &["bcode.toml", ".bcode/bcode.toml"]);
        let replayed = replay(&source, &RecoveryRoots::Within(vec![dir.path().to_owned()]))
            .unwrap()
            .0;
        assert_eq!(replayed.auth.pools["work"].profiles, vec!["one"]);
        assert_eq!(
            replayed.auth.pools["work"].quota,
            crate::AuthPoolQuotaConfig::default()
        );
        let loaded = crate::load_config_from_paths_with_overrides_and_environment(
            &source.discovered_paths,
            &ConfigLoadOverrides::default(),
            &crate::ConfigEnvironmentSnapshot::new(
                std::collections::BTreeMap::new(),
                dir.path().to_owned(),
            ),
        )
        .unwrap();
        assert_eq!(
            execution_fingerprint(&replayed).unwrap(),
            execution_fingerprint(&loaded).unwrap()
        );
    }

    #[test]
    fn typed_profile_and_context_patches_replay_without_environment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[contexts.entries.work.model.profiles.fast]\nprovider_plugin_id='owned.provider'\nmodel_id='fast-model'\n").unwrap();
        let overrides = ConfigLoadOverrides {
            cli_config_toml: Some(
                "[contexts]\nactive='work'\n[model]\nprofile='fast'\n".to_owned(),
            ),
            ..Default::default()
        };
        let source = sources_from_overrides(dir.path(), &[path], &overrides);
        assert!(!source.inline_overrides);
        let config = replay(&source, &RecoveryRoots::Within(vec![dir.path().to_owned()]))
            .unwrap()
            .0;
        assert_eq!(config.active_context.as_deref(), Some("work"));
        assert_eq!(config.model.profile.as_deref(), Some("fast"));
        let expected = crate::load_config_from_paths_with_overrides_and_environment(
            &source.discovered_paths,
            &overrides,
            &crate::ConfigEnvironmentSnapshot::new(
                std::collections::BTreeMap::new(),
                dir.path().to_owned(),
            ),
        )
        .unwrap();
        assert_eq!(
            execution_fingerprint(&config).unwrap(),
            execution_fingerprint(&expected).unwrap()
        );
    }

    #[test]
    fn execution_neutral_inline_overrides_remain_verifiable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        let with_cli = |raw: &str| ConfigLoadOverrides {
            cli_config_toml: Some(raw.to_owned()),
            ..Default::default()
        };
        let overrides = with_cli("[client]\nrequest_timeout_secs = 600\n");
        let source = sources_from_overrides(dir.path(), std::slice::from_ref(&path), &overrides);
        assert!(!source.inline_overrides);
        let loaded = crate::load_config_from_paths_with_overrides_and_environment(
            &source.discovered_paths,
            &overrides,
            &crate::ConfigEnvironmentSnapshot::new(
                std::collections::BTreeMap::new(),
                dir.path().to_owned(),
            ),
        )
        .unwrap();
        assert_eq!(loaded.client.request_timeout_secs, 600);
        let replayed = replay(&source, &RecoveryRoots::Within(vec![dir.path().to_owned()]))
            .unwrap()
            .0;
        assert_eq!(
            execution_fingerprint(&replayed).unwrap(),
            execution_fingerprint(&loaded).unwrap()
        );
        for raw in [
            "[model.retry]\nenabled = false\n",
            "[client]\nrequest_timeout_secs = 600\n[model.retry]\nenabled = false\n",
            "client = 1\n",
        ] {
            let source =
                sources_from_overrides(dir.path(), std::slice::from_ref(&path), &with_cli(raw));
            assert!(source.inline_overrides, "{raw}");
        }
    }

    #[test]
    fn explicit_layers_and_capture_wrapper_retain_load_time_sources() {
        let dir = tempfile::tempdir().unwrap();
        for (name, profile) in [
            ("base", "base"),
            ("discovered", "discovered"),
            ("env", "env"),
            ("cli", "cli"),
        ] {
            std::fs::write(
                dir.path().join(format!("{name}.toml")),
                format!("[model]\nprofile='{profile}'\n"),
            )
            .unwrap();
        }
        let overrides = ConfigLoadOverrides {
            base_config_path: Some(dir.path().join("base.toml")),
            env_config_path: Some(dir.path().join("env.toml")),
            cli_config_path: Some(dir.path().join("cli.toml")),
            ..Default::default()
        };
        let source = sources_from_overrides(
            dir.path(),
            &[dir.path().join("discovered.toml")],
            &overrides,
        );
        let roots = vec![dir.path().to_owned()];
        let actual = crate::load_config_from_paths_with_overrides_and_environment(
            &source.discovered_paths,
            &overrides,
            &crate::ConfigEnvironmentSnapshot::new(
                std::collections::BTreeMap::new(),
                dir.path().to_owned(),
            ),
        )
        .unwrap();
        assert_eq!(actual.model.profile.as_deref(), Some("cli"));
        let launch = crate::ConfigLaunchContext {
            recovery_sources: Some(source.clone()),
            ..Default::default()
        };
        let reference = super::capture(&actual, Some(&launch)).unwrap();
        assert_eq!(
            actual.startup_source,
            crate::preferences::StartupSource::Configured
        );
        // Recovery restores the layers without rerunning request-local startup policy.
        let expected = BcodeConfig {
            startup_source: crate::preferences::StartupSource::Unset,
            ..actual.clone()
        };
        assert_eq!(resolve(&reference, &roots).unwrap(), expected);
        assert_eq!(reference.source_presence, vec![true; 4]);
        assert_eq!(
            super::capture(&actual, None),
            Err(ConfigRecoveryError::Unavailable)
        );
        assert_eq!(
            super::capture(&actual, Some(&crate::ConfigLaunchContext::default())),
            Err(ConfigRecoveryError::Unavailable)
        );
        let mut transient = overrides;
        transient.cli_config_toml = Some("[model.settings]\nprivate='secret-marker'\n".to_owned());
        let unavailable = sources_from_overrides(dir.path(), &source.discovered_paths, &transient);
        assert!(unavailable.inline_overrides);
        assert!(!format!("{unavailable:?}").contains("secret-marker"));
    }

    #[test]
    fn file_budget_and_auth_policy_changes_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[auth.pools.allowed]\nprofiles=['one']\n").unwrap();
        let source = sources(dir.path(), &["config.toml"]);
        let roots = vec![dir.path().to_owned()];
        let config = replay(&source, &RecoveryRoots::Within(roots.clone()))
            .unwrap()
            .0;
        let reference = capture(&config, &source, &roots).unwrap();
        std::fs::write(&path, "[auth.pools.allowed]\nprofiles=['one','two']\n").unwrap();
        assert_eq!(
            resolve(&reference, &roots),
            Err(ConfigRecoveryError::Changed)
        );
        File::create(path).unwrap().set_len(MAX_BYTES + 1).unwrap();
        assert_eq!(
            resolve(&reference, &roots),
            Err(ConfigRecoveryError::SourceBounds)
        );
    }

    #[test]
    fn fidelity_and_confinement_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "[model]\nprofile='named'\n").unwrap();
        let source = sources(dir.path(), &["config.toml"]);
        let roots = vec![dir.path().to_owned()];
        let effective = replay(&source, &RecoveryRoots::Within(roots.clone()))
            .unwrap()
            .0;
        assert_eq!(
            capture(&BcodeConfig::default(), &source, &roots),
            Err(ConfigRecoveryError::Changed)
        );
        assert_eq!(
            capture(&effective, &source, &[]),
            Err(ConfigRecoveryError::SourceBounds)
        );
        let mut changed = source;
        changed.model_profile = Some("different".to_owned());
        assert_eq!(
            capture(&effective, &changed, &roots),
            Err(ConfigRecoveryError::Changed)
        );
    }
}
