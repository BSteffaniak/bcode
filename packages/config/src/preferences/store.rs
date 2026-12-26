//! Versioned user state, separate from declarative configuration.
//!
//! Writers lock a stable sibling, not the inode replaced by publication. Readers need no lock.

use std::ffi::OsStr;
use std::fs::{File, TryLockError};
use std::hash::{BuildHasher, RandomState};
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use bcode_confined_fs::{Creation, Dir, OpenOptions, RenameMode};
use serde::{Deserialize, Serialize};

use super::SelectionPreferences;

const VERSION: u32 = 1;
/// Written only when a choice holds provider settings, which readers of version 1 do not know.
const SETTINGS_VERSION: u32 = 2;
const MAX_BYTES: usize = 1024 * 1024;
const INVALID: &str = "Invalid selection preferences; restore a valid preferences file";
const PRIVATE: &str =
    "Selection preferences require a user-only directory and private files without hard links";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u32,
    preferences: SelectionPreferences,
}

fn storage_error(error: &io::Error) -> String {
    format!("Cannot access selection preferences: {}", error.kind())
}

// Walk missing components from the nearest existing ancestor, keeping each
// creation and its directory sync relative to the same pinned handle.
fn directory(parent: &Path, create: bool) -> io::Result<Dir> {
    let absolute = std::path::absolute(if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    })?;
    let mut missing = Vec::new();
    for ancestor in absolute.ancestors() {
        match Dir::open_strict(ancestor) {
            Ok(mut dir) => {
                for name in missing.into_iter().rev() {
                    match dir.create_private_dir(name) {
                        Ok(()) => (),
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                        Err(e) => return Err(e),
                    }
                    dir.sync()?;
                    dir = dir.open_dir(name)?;
                }
                return Ok(dir);
            }
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                missing.push(ancestor.file_name().ok_or(e)?);
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::InvalidInput.into())
}

fn check_file(file: &File, snapshot: bool) -> Result<(), String> {
    // A concurrent rename may already have unlinked a reader's open snapshot.
    let links = bcode_confined_fs::file_metadata(file)
        .map_err(|e| storage_error(&e))?
        .link_count();
    if (links != 1 && !(snapshot && links == 0))
        || !bcode_confined_fs::is_private(file).map_err(|e| storage_error(&e))?
    {
        return Err(PRIVATE.into());
    }
    Ok(())
}

fn load(dir: &Dir, name: &OsStr) -> Result<SelectionPreferences, String> {
    let file = match dir.open_file(name, OpenOptions::new().read(true)) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(SelectionPreferences::default()),
        Err(e) => return Err(storage_error(&e)),
    };
    if !dir.is_private().map_err(|e| storage_error(&e))? {
        return Err(PRIVATE.into());
    }
    check_file(&file, true)?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| storage_error(&e))?;
    if bytes.len() > MAX_BYTES {
        return Err("Selection preferences exceed the size limit".into());
    }
    let state: Envelope = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    if ![VERSION, SETTINGS_VERSION].contains(&state.version) {
        return Err(
            "Unsupported selection preferences version; use a compatible Bcode release".into(),
        );
    }
    check_preset_keys(&bytes)?;
    state.preferences.validate().map_err(|_| INVALID)?;
    Ok(state.preferences)
}

// Derived structs reject duplicate fields, but BTreeMap silently keeps the last
// value. Check the dynamic keys before an edit could discard an ambiguous preset.
fn check_preset_keys(bytes: &[u8]) -> Result<(), String> {
    use serde::de::{IgnoredAny, MapAccess, Visitor};

    #[derive(Deserialize)]
    struct Document {
        #[serde(rename = "preferences")]
        _preferences: Keys,
    }
    #[derive(Deserialize)]
    struct Keys {
        #[serde(default, rename = "presets", deserialize_with = "unique")]
        _presets: (),
        #[serde(default, rename = "projects", deserialize_with = "unique")]
        _projects: (),
    }
    fn unique<'de, D: serde::Deserializer<'de>>(de: D) -> Result<(), D::Error> {
        struct Unique;
        impl<'de> Visitor<'de> for Unique {
            type Value = ();
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("unique preset names")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                let mut names = std::collections::BTreeSet::new();
                while let Some(name) = map.next_key::<String>()? {
                    if !names.insert(name) {
                        return Err(serde::de::Error::custom("duplicate preset"));
                    }
                    map.next_value::<IgnoredAny>()?;
                }
                Ok(())
            }
        }
        de.deserialize_map(Unique)
    }
    serde_json::from_slice::<Document>(bytes).map_err(|_| INVALID)?;
    Ok(())
}

fn lock(dir: &Dir, name: &OsStr) -> Result<File, String> {
    let mut sibling = name.to_owned();
    sibling.push(".lock");
    let file = dir
        .open_file(
            &sibling,
            OpenOptions::new()
                .read(true)
                .write(true)
                .private(true)
                .creation(Creation::IfMissing),
        )
        .map_err(|e| storage_error(&e))?;
    check_file(&file, false)?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if start.elapsed() < Duration::from_secs(2) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(TryLockError::WouldBlock) => {
                return Err("Selection preferences are busy; retry the change".into());
            }
            Err(TryLockError::Error(e)) => return Err(storage_error(&e)),
        }
    }
}

fn publish(dir: &Dir, name: &OsStr, state: &Envelope) -> Result<(), String> {
    // Cap serialization too, before touching the destination.
    let mut bytes = vec![0; MAX_BYTES];
    let mut remaining = bytes.as_mut_slice();
    serde_json::to_writer(&mut remaining, state)
        .map_err(|_| "Cannot encode selection preferences within the size limit")?;
    let len = MAX_BYTES - remaining.len();
    let mut temp_name = name.to_owned();
    // Exclusive creation protects the target even on a collision. A stale stage
    // from a crash must not block future writes, including after PID reuse.
    temp_name.push(format!(".{:016x}.tmp", RandomState::new().hash_one(name)));
    let mut file = dir
        .open_file(
            &temp_name,
            OpenOptions::new()
                .write(true)
                .private(true)
                .creation(Creation::New),
        )
        .map_err(|e| storage_error(&e))?;
    let result = (|| {
        check_file(&file, false)?;
        file.write_all(&bytes[..len])
            .map_err(|e| storage_error(&e))?;
        file.sync_all().map_err(|e| storage_error(&e))?;
        drop(file);
        dir.rename(&temp_name, dir, name, RenameMode::Replace)
            .map_err(|e| storage_error(&e))
    })();
    if let Err(error) = result {
        let _ = dir.remove_file(&temp_name);
        return Err(error);
    }
    dir.sync().map_err(|_| {
        "Selection preferences replaced but durability is uncertain; reload before retrying".into()
    })
}

fn split(path: &Path) -> Result<(&Path, &OsStr), String> {
    path.parent()
        .zip(path.file_name())
        .ok_or_else(|| "Invalid selection preferences path".into())
}

/// Read one complete snapshot without creating state. Only absence means defaults.
///
/// # Errors
/// Returns an error for inaccessible, unsafe, oversized, invalid or unsupported state.
pub(super) fn read(path: &Path) -> Result<SelectionPreferences, String> {
    let (parent, name) = split(path)?;
    match directory(parent, false) {
        Ok(dir) => load(&dir, name),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(SelectionPreferences::default()),
        Err(e) => Err(storage_error(&e)),
    }
}

/// Validate and atomically replace the latest state under a bounded writer lock.
///
/// # Errors
/// Returns read, lock, edit, validation or publication failures. A directory sync
/// failure after replacement means the edit is visible but might not survive a crash.
pub(super) fn update(
    path: &Path,
    edit: impl FnOnce(&mut SelectionPreferences) -> Result<(), String>,
) -> Result<(), String> {
    let (parent, name) = split(path)?;
    let dir = directory(parent, true).map_err(|e| storage_error(&e))?;
    if !dir.is_private().map_err(|e| storage_error(&e))? {
        return Err(PRIVATE.into());
    }
    let _lock = lock(&dir, name)?;
    let mut preferences = load(&dir, name)?;
    edit(&mut preferences)?;
    preferences.validate()?;
    publish(
        &dir,
        name,
        &Envelope {
            version: if preferences.has_settings() {
                SETTINGS_VERSION
            } else {
                VERSION
            },
            preferences,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn location() -> (tempfile::TempDir, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let path = root
            .path()
            .canonicalize()
            .unwrap()
            .join("state/selection/preferences.json");
        (root, path)
    }

    fn selection(model: &str) -> crate::startup::StartupSelection {
        serde_json::from_value(serde_json::json!({
            "provider_plugin_id": "example.provider", "model_id": model
        }))
        .unwrap()
    }

    #[test]
    fn missing_read_is_pure_and_updates_round_trip() {
        let (_root, path) = location();
        assert_eq!(read(&path).unwrap(), SelectionPreferences::default());
        assert!(!path.parent().unwrap().exists());
        update(&path, |prefs| {
            prefs.favorites.push(selection("one"));
            Ok(())
        })
        .unwrap();
        assert_eq!(read(&path).unwrap().favorites, [selection("one")]);
        let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(json["version"], 1);
        assert_eq!(json["preferences"]["favorites"][0]["model_id"], "one");
        for file in [&path, &path.with_extension("json.lock")] {
            assert!(bcode_confined_fs::is_private(&File::open(file).unwrap()).unwrap());
        }
    }

    #[test]
    fn only_choices_with_settings_need_the_newer_version() {
        let (_root, path) = location();
        let version = || {
            let json: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            json["version"].clone()
        };
        let choice = crate::startup::StartupSelection {
            settings: [("region".to_owned(), "eu-west-1".to_owned())].into(),
            ..selection("one")
        };
        let edits: [fn(&mut SelectionPreferences, crate::startup::StartupSelection); 5] = [
            |prefs, choice| prefs.fixed = Some(choice.into()),
            |prefs, choice| prefs.last = Some(choice.into()),
            |prefs, choice| {
                let key = format!("directory:v1:{}", "a".repeat(64));
                prefs.projects.insert(key, choice.into());
            },
            |prefs, choice| prefs.favorites.push(choice),
            |prefs, choice| drop(prefs.presets.insert("work".into(), choice)),
        ];
        for edit in edits {
            update(&path, |prefs| {
                edit(prefs, choice.clone());
                Ok(())
            })
            .unwrap();
            assert_eq!(version(), 2);
            read(&path).unwrap();
            update(&path, |prefs| {
                *prefs = SelectionPreferences::default();
                Ok(())
            })
            .unwrap();
            assert_eq!(version(), 1);
        }
    }

    #[test]
    fn concurrent_edits_merge_against_latest_snapshot() {
        let (_root, path) = location();
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for model in ["a", "b", "c", "d"] {
                let (path, barrier) = (&path, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    update(path, |prefs| {
                        prefs.presets.insert(model.into(), selection(model));
                        Ok(())
                    })
                    .unwrap();
                });
            }
        });
        let saved = read(&path).unwrap();
        for model in ["a", "b", "c", "d"] {
            assert_eq!(saved.presets[model], selection(model));
        }
    }

    #[test]
    fn failed_and_invalid_edits_preserve_previous_bytes() {
        let (_root, path) = location();
        update(&path, |_| Ok(())).unwrap();
        let before = fs::read(&path).unwrap();
        assert!(
            update(&path, |prefs| {
                prefs.favorites.push(selection("one"));
                Err("aborted".into())
            })
            .is_err()
        );
        assert!(
            update(&path, |prefs| {
                prefs.favorites.push(selection(""));
                Ok(())
            })
            .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn incompatible_and_damaged_files_are_never_overwritten() {
        let (_root, path) = location();
        update(&path, |prefs| {
            prefs.presets.insert("work".into(), selection("one"));
            Ok(())
        })
        .unwrap();
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let duplicate = json.to_string().replace(
            r#""work":"#,
            r#""work":{"provider_plugin_id":"example.provider","model_id":"two"},"work":"#,
        );
        json["version"] = 3.into();
        let future = json.to_string();
        json["version"] = 1.into();
        json["unexpected"] = "sensitive-marker".into();
        for bad in [
            future,
            duplicate,
            json.to_string(),
            "{".into(),
            " ".repeat(MAX_BYTES + 1),
        ] {
            fs::write(&path, &bad).unwrap();
            let Err(error) = read(&path) else {
                panic!("must reject damaged state")
            };
            assert!(!error.contains("sensitive-marker"));
            assert!(update(&path, |_| panic!("must not edit")).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_public_files_links_and_redirected_locks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (root, path) = location();
        update(&path, |_| Ok(())).unwrap();
        let other = root.path().join("other");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read(&path).is_err());
        assert!(update(&path, |_| Ok(())).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&path, &other).unwrap();
        assert!(read(&path).is_err());
        fs::remove_file(&path).unwrap();
        symlink(&other, &path).unwrap();
        assert!(read(&path).is_err());
        assert!(update(&path, |_| Ok(())).is_err());
        fs::remove_file(&path).unwrap();
        let lock = path.with_extension("json.lock");
        fs::remove_file(&lock).unwrap();
        symlink(&other, lock).unwrap();
        assert!(update(&path, |_| Ok(())).is_err());
        assert!(!path.exists());
    }
}
