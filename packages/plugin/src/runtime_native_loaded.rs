//! The plugin libraries that this process loaded.
//!
//! A library is never unloaded, and it stays bound to the runtime on which it was loaded first: it
//! takes no second host table. So a process that loads a plugin again, as the terminal does with
//! the plugin whose command opened it, goes on with the loaded library and its runtime.
//!
//! A plugin that is updated while the process runs is another library, also at the same path. The
//! system's loader would answer that path with the library that it already has, so the new file is
//! loaded from a copy at a path of its own.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use bmux_plugin::DefinitionArtifact;

use crate::{PluginLoadError, PluginManifest, SharedLifecycleDriver};

/// A library file as it was loaded; a rebuilt one is another library.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Library {
    path: PathBuf,
    /// Device and inode, where files have them. An archive can restore the time of a file.
    file: Option<(u64, u64)>,
    bytes: u64,
    modified: Option<SystemTime>,
}

impl Library {
    fn at(path: &Path) -> std::io::Result<Self> {
        let path = std::fs::canonicalize(path)?;
        let metadata = std::fs::metadata(&path)?;
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::MetadataExt as _;
            Some((metadata.dev(), metadata.ino()))
        };
        #[cfg(not(unix))]
        let file = None;
        Ok(Self {
            path,
            file,
            bytes: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

struct Loaded {
    artifact: DefinitionArtifact,
    /// Owns the runtime that the library runs on, for as long as the process lives.
    driver: Arc<dyn SharedLifecycleDriver>,
}

static LOADED: Mutex<BTreeMap<Library, Loaded>> = Mutex::new(BTreeMap::new());

/// The library at `path`, and the driver of the runtime that it runs on: `driver` when it is
/// loaded now.
pub(super) fn artifact(
    path: &Path,
    manifest: &PluginManifest,
    driver: &Arc<dyn SharedLifecycleDriver>,
) -> Result<(DefinitionArtifact, Arc<dyn SharedLifecycleDriver>), PluginLoadError> {
    let failed = |details: String| PluginLoadError::NativeLibraryLoad {
        plugin_id: manifest.id.clone(),
        path: path.to_path_buf(),
        details,
    };
    let library = Library::at(path).map_err(|error| failed(error.to_string()))?;
    // Held while loading, so that hosts that start together load a library once.
    let mut libraries = LOADED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(loaded) = libraries.get(&library) {
        return Ok((loaded.artifact.clone(), Arc::clone(&loaded.driver)));
    }
    let replaced = libraries.keys().any(|loaded| loaded.path == library.path);
    let copy = replaced
        .then(|| copy_of(&library.path))
        .transpose()
        .map_err(|error| failed(error.to_string()))?;
    let image = copy.as_ref().map_or(path, |(_, image)| image);
    // The library binds to the reactor current now. That is the activation's selected lifecycle
    // reactor, never whichever runtime the caller happens to be polled on.
    let reactor = driver.runtime_handle();
    let entered = reactor.enter();
    // SAFETY: Product native loading is explicitly trusted, as with the prior loader.
    let artifact = unsafe { bmux_plugin::NativePluginLoader::load_definition_artifact(image) }
        .map_err(|error| failed(error.to_string()));
    drop(entered);
    // A loaded library needs its file no more. Where the system keeps it in use, the directory
    // stays among the temporary files.
    drop(copy);
    let artifact = artifact?;
    libraries.insert(
        library,
        Loaded {
            artifact: artifact.clone(),
            driver: Arc::clone(driver),
        },
    );
    drop(libraries);
    Ok((artifact, Arc::clone(driver)))
}

/// A copy of the library at `path` under a path that no library was loaded from.
fn copy_of(path: &Path) -> std::io::Result<(tempfile::TempDir, PathBuf)> {
    let directory = tempfile::Builder::new().prefix("bcode-plugin-").tempdir()?;
    let image = directory.path().join(path.file_name().unwrap_or_default());
    std::fs::copy(path, &image)?;
    Ok((directory, image))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loaded(path: &Path) -> String {
        // Only for the text of an error.
        let manifest = toml::from_str(include_str!(
            "../../../examples/hello-plugin/bcode-plugin.toml"
        ))
        .expect("manifest");
        let activation = crate::shared_instance_tests::fixture_config("test.replaced")
            .shared_activation
            .expect("activation");
        let driver = activation.driver;
        let (artifact, _) = artifact(path, &manifest, &driver).expect("the library loads");
        artifact.metadata().plugin_id.clone()
    }

    fn put(artifact: &str, path: &Path) {
        let built = std::env::var_os(artifact).expect("run with nextest, which packages it");
        let new = path.with_extension("new");
        std::fs::copy(built, &new).expect("copy");
        // As an update does it: the file of the loaded library stays as it was.
        std::fs::rename(new, path).expect("replace");
    }

    /// A process that goes on while a plugin is updated gets the new one, at the same path, and
    /// the first one again when that comes back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_replaced_dynamic_library_is_loaded_anew() {
        let directory = tempfile::tempdir().expect("directory");
        let path = directory.path().join("libplugin.dylib");
        put("BCODE_QUESTION_BACKEND_ARTIFACT", &path);
        let first = loaded(&path);
        assert_eq!(loaded(&path), first);
        put("BCODE_DEFAULT_AGENTS_BACKEND_ARTIFACT", &path);
        let second = loaded(&path);
        assert_ne!(second, first);
        assert_eq!(loaded(&path), second);
        put("BCODE_QUESTION_BACKEND_ARTIFACT", &path);
        assert_eq!(loaded(&path), first);
    }
}
