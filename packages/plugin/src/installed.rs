//! Discovery of plugin artifacts installed by BMUX's shared packager.
//!
//! `package-plugin.py --install-root ROOT` publishes each packaged component as an
//! immutable, content-addressed directory:
//!
//! ```text
//! ROOT/<plugin id>/<component>/<library sha256>-<declaration sha256>/
//!     artifact.json   receipt: identity, digests, library and declaration names
//!     plugin.toml     the declaration the artifact embeds, verbatim
//!     lib<crate>.<platform extension>
//! ```
//!
//! Discovery reads receipts and declarations without opening or hashing the
//! library, so listing plugins never touches native code. The receipt names the
//! platform's library file; loading reports a missing library and checks that the
//! library embeds exactly the discovered declaration. Only backend components are
//! discovered here: frontends are deployed explicitly by their artifact path.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::{PluginLoadError, RegisteredPlugin};

/// The receipt file of an installed artifact.
pub const ARTIFACT_RECEIPT_FILE: &str = "artifact.json";

/// The component directory discovery reads.
const BACKEND_COMPONENT: &str = "backend";

/// The largest receipt read; receipts are small JSON documents.
const MAX_RECEIPT_BYTES: u64 = 2 * 1024 * 1024;

#[derive(serde::Deserialize)]
struct Receipt {
    schema_version: u32,
    plugin_id: String,
    component: String,
    sha256: String,
    declaration_sha256: String,
    library: String,
    declaration: String,
}

/// Discover the backend artifacts installed under `root`, one per plugin id.
///
/// # Errors
///
/// Returns an error when the root cannot be read, a receipt or declaration is
/// malformed or disagrees with its layout or digests, or one plugin id has more
/// than one installed backend (selection is never guessed).
pub fn discover_installed_plugins(
    root: &Path,
    plugins: &mut Vec<RegisteredPlugin>,
) -> Result<(), PluginLoadError> {
    if !root.exists() {
        return Ok(());
    }
    let mut found: BTreeMap<String, Vec<RegisteredPlugin>> = BTreeMap::new();
    for plugin_dir in visible_directories(root)? {
        let component_dir = plugin_dir.join(BACKEND_COMPONENT);
        if !component_dir.is_dir() {
            continue;
        }
        for artifact_dir in visible_directories(&component_dir)? {
            let plugin = read_installed_artifact(&artifact_dir)?;
            found
                .entry(plugin.manifest.id.clone())
                .or_default()
                .push(plugin);
        }
    }
    for (plugin_id, mut artifacts) in found {
        if artifacts.len() > 1 {
            return Err(invalid(
                &root.join(&plugin_id).join(BACKEND_COMPONENT),
                format!(
                    "{} backend artifacts are installed for '{plugin_id}'; remove all but the one to load",
                    artifacts.len()
                ),
            ));
        }
        plugins.append(&mut artifacts);
    }
    Ok(())
}

/// Subdirectories of `path`, skipping hidden entries such as an installer's
/// `.pending-*` staging directory.
fn visible_directories(path: &Path) -> Result<Vec<PathBuf>, PluginLoadError> {
    let mut directories = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let hidden = entry.file_name().to_string_lossy().starts_with('.');
        // A linked plugin directory (a shared fixture root, say) counts as installed.
        if !hidden && entry.path().is_dir() {
            directories.push(entry.path());
        }
    }
    directories.sort();
    Ok(directories)
}

fn read_installed_artifact(directory: &Path) -> Result<RegisteredPlugin, PluginLoadError> {
    let receipt_path = directory.join(ARTIFACT_RECEIPT_FILE);
    if std::fs::metadata(&receipt_path)?.len() > MAX_RECEIPT_BYTES {
        return Err(invalid(&receipt_path, "oversized artifact receipt"));
    }
    let receipt: Receipt = serde_json::from_slice(&std::fs::read(&receipt_path)?)
        .map_err(|error| invalid(&receipt_path, format!("invalid artifact receipt: {error}")))?;
    if receipt.schema_version != 1 {
        return Err(invalid(
            &receipt_path,
            "unsupported artifact receipt version",
        ));
    }
    let component = directory.parent();
    let plugin_dir = component.and_then(Path::parent);
    let name_of = |path: Option<&Path>| {
        path.and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
    };
    if name_of(Some(directory)).as_deref()
        != Some(&format!(
            "{}-{}",
            receipt.sha256, receipt.declaration_sha256
        ))
        || name_of(component).as_deref() != Some(receipt.component.as_str())
        || name_of(plugin_dir).as_deref() != Some(receipt.plugin_id.as_str())
    {
        return Err(invalid(
            &receipt_path,
            "artifact identity does not match its layout",
        ));
    }
    let library = bare_file(directory, &receipt.library, &receipt_path)?;
    let declaration_path = bare_file(directory, &receipt.declaration, &receipt_path)?;
    let declaration = std::fs::read(&declaration_path)?;
    if sha256_hex(&declaration) != receipt.declaration_sha256 {
        return Err(invalid(
            &declaration_path,
            "declaration does not match its receipt digest",
        ));
    }
    let manifest: crate::PluginManifest = std::str::from_utf8(&declaration)
        .ok()
        .and_then(|text| toml::from_str(text).ok())
        .ok_or_else(|| invalid(&declaration_path, "invalid artifact declaration"))?;
    if manifest.id != receipt.plugin_id {
        return Err(invalid(
            &declaration_path,
            "declaration names another plugin",
        ));
    }
    Ok(RegisteredPlugin {
        manifest_path: declaration_path,
        manifest,
        library_path: Some(library),
    })
}

/// `name` inside `directory`, refusing anything but a bare file name.
fn bare_file(directory: &Path, name: &str, receipt: &Path) -> Result<PathBuf, PluginLoadError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || Path::new(name).file_name() != Some(name.as_ref())
    {
        return Err(invalid(
            receipt,
            "artifact receipt names a path, not a file",
        ));
    }
    Ok(directory.join(name))
}

/// Lowercase hexadecimal SHA-256 of `bytes`, as receipts record digests.
fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

fn invalid(path: &Path, message: impl Into<String>) -> PluginLoadError {
    PluginLoadError::InstalledArtifact {
        path: path.to_path_buf(),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{ARTIFACT_RECEIPT_FILE, discover_installed_plugins, sha256_hex as hex};
    use std::path::{Path, PathBuf};

    const DECLARATION: &str = "id = \"example.plugin\"\nname = \"Example\"\nversion = \"0.1.0\"\n\
        [runtime]\ntype = \"native\"\nabi_version = 5\nlibrary = \"libexample.dylib\"\n";

    /// Install `library` bytes and `declaration` as the packager lays them out.
    fn install(root: &Path, declaration: &str, library: &[u8]) -> PathBuf {
        let directory = root.join("example.plugin").join("backend").join(format!(
            "{}-{}",
            hex(library),
            hex(declaration.as_bytes())
        ));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("libexample.so"), library).unwrap();
        std::fs::write(directory.join("plugin.toml"), declaration).unwrap();
        let receipt = serde_json::json!({
            "schema_version": 1,
            "plugin_id": "example.plugin",
            "component": "backend",
            "artifact_id": "test",
            "sha256": hex(library),
            "declaration_sha256": hex(declaration.as_bytes()),
            "library": "libexample.so",
            "declaration": "plugin.toml",
            "shared_descriptor": {},
        });
        std::fs::write(directory.join(ARTIFACT_RECEIPT_FILE), receipt.to_string()).unwrap();
        directory
    }

    fn discover(root: &Path) -> Result<Vec<crate::RegisteredPlugin>, crate::PluginLoadError> {
        let mut plugins = Vec::new();
        discover_installed_plugins(root, &mut plugins).map(|()| plugins)
    }

    #[test]
    fn discovers_installed_backend_with_the_receipts_library() {
        let root = tempfile::tempdir().unwrap();
        let directory = install(root.path(), DECLARATION, b"library");
        // Staging directories and frontends are not backend candidates.
        std::fs::create_dir_all(root.path().join("example.plugin/backend/.pending-1")).unwrap();
        std::fs::create_dir_all(root.path().join("example.plugin/frontend/x")).unwrap();
        let plugins = discover(root.path()).unwrap();
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].manifest.id, "example.plugin");
        assert_eq!(plugins[0].manifest_path, directory.join("plugin.toml"));
        // The receipt, not the declaration's `runtime.library`, names the file.
        assert_eq!(
            plugins[0].library_path.as_deref(),
            Some(directory.join("libexample.so").as_path())
        );
    }

    #[test]
    fn refuses_tampered_ambiguous_and_flat_layouts() {
        let root = tempfile::tempdir().unwrap();
        let directory = install(root.path(), DECLARATION, b"library");
        std::fs::write(
            directory.join("plugin.toml"),
            DECLARATION.replace("0.1.0", "0.2.0"),
        )
        .unwrap();
        assert!(
            discover(root.path()).is_err(),
            "declaration digest is checked"
        );

        let root = tempfile::tempdir().unwrap();
        install(root.path(), DECLARATION, b"one");
        install(root.path(), DECLARATION, b"two");
        let error = discover(root.path()).unwrap_err().to_string();
        assert!(error.contains("2 backend artifacts"), "{error}");

        // A bare declaration directory is not an installed artifact.
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("flat")).unwrap();
        std::fs::write(root.path().join("flat/bcode-plugin.toml"), DECLARATION).unwrap();
        assert_eq!(discover(root.path()).unwrap().len(), 0);
    }
}
