//! The user's standing preferences for guided reviews.
//!
//! Two kinds, both given to the review assistant with every message in pages mode (see
//! `docs/agent-authored-guides.md`, "Preferences"):
//!
//! * **Configured**: `guide.instructions` in `bcode.toml` (user level, or a repository's own
//!   configuration layered over it).
//! * **Saved**: preferences the assistant saved with `code_review.guide_preferences` when the
//!   user stated one as lasting (`guide.learn_preferences`, on by default). They are kept in
//!   `guide-preferences.json` beside the review store's database, for every repository
//!   (`user`) or for one (`repositories`), instead of rewriting declarative configuration.
//!
//! An explicit request in the conversation overrides both.

use crate::store::ReviewStore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// File the saved preferences live in, beside the review store's database.
pub const PREFERENCES_FILE_NAME: &str = "guide-preferences.json";
/// Lock file whose turn a change takes.
const PREFERENCES_LOCK_FILE_NAME: &str = "guide-preferences.lock";
/// Saved preferences per scope at most.
pub const MAX_PREFERENCES: usize = 40;
/// Bytes of one saved preference at most.
pub const MAX_PREFERENCE_BYTES: usize = 500;
/// Bytes of the preferences block given to the assistant at most.
pub const MAX_BLOCK_BYTES: usize = 8 * 1024;

/// Where a saved preference applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreferenceScope {
    /// Every repository.
    #[default]
    User,
    /// One repository.
    Repository,
}

/// The saved preferences.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPreferences {
    /// Preferences for every repository, oldest first.
    #[serde(default)]
    pub user: Vec<String>,
    /// Preferences for one repository, by its root path, oldest first.
    #[serde(default)]
    pub repositories: BTreeMap<String, Vec<String>>,
}

impl SavedPreferences {
    /// The preferences of `scope` for the repository `repo`.
    #[must_use]
    pub fn of(&self, scope: PreferenceScope, repo: &str) -> &[String] {
        match scope {
            PreferenceScope::User => &self.user,
            PreferenceScope::Repository => self.repositories.get(repo).map_or(&[], Vec::as_slice),
        }
    }

    fn of_mut(&mut self, scope: PreferenceScope, repo: &str) -> &mut Vec<String> {
        match scope {
            PreferenceScope::User => &mut self.user,
            PreferenceScope::Repository => self.repositories.entry(repo.to_owned()).or_default(),
        }
    }
}

/// Why a change could not be made.
#[derive(Debug, thiserror::Error)]
pub enum PreferenceError {
    /// The request cannot be honored.
    #[error("{0}")]
    Invalid(String),
    /// The file could not be read or written.
    #[error("guide preferences: {0}")]
    Io(#[from] std::io::Error),
}

/// The repository key of `repo` (its worktree root when it is in one).
#[must_use]
pub fn repository_key(repo: &Path) -> String {
    crate::store::resolve_repo_root(repo)
        .unwrap_or_else(|_| repo.to_path_buf())
        .display()
        .to_string()
}

/// The saved preferences file of the store `store` uses for `repo`.
#[must_use]
pub fn preferences_path(store: &ReviewStore, repo: &Path) -> PathBuf {
    let root = crate::store::resolve_repo_root(repo).unwrap_or_else(|_| repo.to_path_buf());
    crate::store::state_paths(&root, store.config())
        .state_root
        .join(PREFERENCES_FILE_NAME)
}

/// The preferences saved in `path` (none when it is missing or unreadable; the next change
/// then replaces an unparsable file).
#[must_use]
pub fn load(path: &Path) -> SavedPreferences {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Apply `change` to the preferences in `path` under its lock, writing them back atomically
/// when `change` returns `Ok`.
fn update<T>(
    path: &Path,
    change: impl FnOnce(&mut SavedPreferences) -> Result<T, PreferenceError>,
) -> Result<T, PreferenceError> {
    let directory = path
        .parent()
        .ok_or_else(|| PreferenceError::Invalid("no state directory".to_owned()))?;
    std::fs::create_dir_all(directory)?;
    let _turn = crate::access::AccessTurn::take(
        &directory.join(PREFERENCES_LOCK_FILE_NAME),
        std::time::Duration::from_secs(10),
    )?
    .ok_or_else(|| PreferenceError::Invalid("the preferences file is busy".to_owned()))?;
    let mut saved = load(path);
    let result = change(&mut saved)?;
    let temporary = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(&saved)
        .map_err(|error| PreferenceError::Invalid(error.to_string()))?;
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, path)?;
    Ok(result)
}

/// One preference as saved: trimmed, on one line, bounded.
fn normalized(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    super::config::cut(&text, MAX_PREFERENCE_BYTES)
}

/// Save `text` for `scope` (of `repo`). Returns whether it was new, ignoring ASCII case.
///
/// The text is put on one line and cut to [`MAX_PREFERENCE_BYTES`].
///
/// # Errors
///
/// * [`PreferenceError::Invalid`] for an empty text, a full scope, or a file that another
///   change keeps busy.
/// * [`PreferenceError::Io`] when the file cannot be written.
pub fn add(
    path: &Path,
    scope: PreferenceScope,
    repo: &str,
    text: &str,
) -> Result<bool, PreferenceError> {
    let text = normalized(text);
    if text.is_empty() {
        return Err(PreferenceError::Invalid(
            "a preference needs text".to_owned(),
        ));
    }
    update(path, |saved| {
        let list = saved.of_mut(scope, repo);
        if list.iter().any(|known| known.eq_ignore_ascii_case(&text)) {
            return Ok(false);
        }
        if list.len() >= MAX_PREFERENCES {
            return Err(PreferenceError::Invalid(format!(
                "at most {MAX_PREFERENCES} preferences are saved per scope; remove one first"
            )));
        }
        list.push(text);
        Ok(true)
    })
}

/// Forget the preference of `scope` (of `repo`) that `which` names: its number (from 1) or
/// its text. Returns the preference removed.
///
/// # Errors
///
/// * [`PreferenceError::Invalid`] when `which` names none, or another change keeps the file
///   busy.
/// * [`PreferenceError::Io`] when the file cannot be written.
pub fn remove(
    path: &Path,
    scope: PreferenceScope,
    repo: &str,
    which: &str,
) -> Result<String, PreferenceError> {
    let which = normalized(which);
    update(path, |saved| {
        let list = saved.of_mut(scope, repo);
        let index = which
            .parse::<usize>()
            .ok()
            .and_then(|number| number.checked_sub(1))
            .filter(|index| *index < list.len())
            .or_else(|| {
                list.iter()
                    .position(|known| known.eq_ignore_ascii_case(&which))
            })
            .ok_or_else(|| {
                PreferenceError::Invalid(format!("no saved preference matches {which:?}"))
            })?;
        let removed = list.remove(index);
        saved
            .repositories
            .retain(|_, preferences| !preferences.is_empty());
        Ok(removed)
    })
}

/// The block of standing preferences given to the assistant, when there are any: the
/// configured `instructions`, then the saved preferences for every repository and for `repo`.
#[must_use]
pub fn standing_block(
    instructions: Option<&str>,
    saved: &SavedPreferences,
    repo: &str,
) -> Option<String> {
    let user = saved.of(PreferenceScope::User, repo);
    let repository = saved.of(PreferenceScope::Repository, repo);
    let instructions = instructions.map(str::trim).filter(|text| !text.is_empty());
    if instructions.is_none() && user.is_empty() && repository.is_empty() {
        return None;
    }
    let mut block = String::from(
        "The user's standing preferences for guided reviews (follow them unless the user asks \
         otherwise in this conversation):\n",
    );
    if let Some(instructions) = instructions {
        block.push_str("Configured (guide.instructions):\n");
        block.push_str(instructions);
        block.push('\n');
    }
    for (label, list) in [
        ("Saved for every repository:", user),
        ("Saved for this repository:", repository),
    ] {
        if list.is_empty() {
            continue;
        }
        block.push_str(label);
        block.push('\n');
        for preference in list {
            block.push_str("* ");
            block.push_str(preference);
            block.push('\n');
        }
    }
    Some(super::config::cut(block.trim_end(), MAX_BLOCK_BYTES))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_are_saved_per_scope_once_and_removed_by_number_or_text() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join(PREFERENCES_FILE_NAME);
        assert!(
            add(
                &path,
                PreferenceScope::User,
                "/a",
                "For stacks,  a page per PR"
            )
            .unwrap()
        );
        assert!(
            !add(
                &path,
                PreferenceScope::User,
                "/b",
                "for stacks, a page per pr"
            )
            .unwrap()
        );
        assert!(
            add(
                &path,
                PreferenceScope::Repository,
                "/a",
                "Start with a worked example"
            )
            .unwrap()
        );
        assert!(add(&path, PreferenceScope::User, "/a", "Short pages").unwrap());
        let saved = load(&path);
        assert_eq!(saved.user, ["For stacks, a page per PR", "Short pages"]);
        assert_eq!(
            saved.of(PreferenceScope::Repository, "/a"),
            ["Start with a worked example"]
        );
        assert_eq!(
            saved.of(PreferenceScope::Repository, "/b"),
            [] as [String; 0]
        );

        let block = standing_block(Some("Prefer diagrams."), &saved, "/a").expect("block");
        assert!(block.contains("Prefer diagrams."), "{block}");
        assert!(block.contains("* Short pages"), "{block}");
        assert!(block.contains("* Start with a worked example"), "{block}");
        let other = standing_block(None, &saved, "/b").expect("block");
        assert!(!other.contains("worked example"), "{other}");

        assert_eq!(
            remove(&path, PreferenceScope::User, "/a", "2").unwrap(),
            "Short pages"
        );
        assert_eq!(
            remove(
                &path,
                PreferenceScope::Repository,
                "/a",
                "start with a worked example"
            )
            .unwrap(),
            "Start with a worked example"
        );
        assert!(remove(&path, PreferenceScope::User, "/a", "nothing").is_err());
        let saved = load(&path);
        assert_eq!(saved.user, ["For stacks, a page per PR"]);
        assert!(saved.repositories.is_empty());
        assert_eq!(
            standing_block(None, &SavedPreferences::default(), "/a"),
            None
        );
    }
}
