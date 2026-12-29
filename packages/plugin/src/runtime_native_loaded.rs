//! The plugin libraries that this process loaded.
//!
//! A library is never unloaded, and it stays bound to the runtime on which it was loaded first: it
//! takes no second host table. So a process that loads a plugin again, as the terminal does with
//! the plugin whose command opened it, goes on with the loaded library and its runtime.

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
    bytes: u64,
    modified: Option<SystemTime>,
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
    let library = std::fs::canonicalize(path)
        .and_then(|path| {
            let file = std::fs::metadata(&path)?;
            Ok(Library {
                path,
                bytes: file.len(),
                modified: file.modified().ok(),
            })
        })
        .map_err(|error| failed(error.to_string()))?;
    // Held while loading, so that hosts that start together load a library once.
    let mut libraries = LOADED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(loaded) = libraries.get(&library) {
        return Ok((loaded.artifact.clone(), Arc::clone(&loaded.driver)));
    }
    // The library binds to the reactor current now. That is the activation's selected lifecycle
    // reactor, never whichever runtime the caller happens to be polled on.
    let reactor = driver.runtime_handle();
    let entered = reactor.enter();
    // SAFETY: Product native loading is explicitly trusted, as with the prior loader.
    let artifact = unsafe { bmux_plugin::NativePluginLoader::load_definition_artifact(path) }
        .map_err(|error| failed(error.to_string()));
    drop(entered);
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
