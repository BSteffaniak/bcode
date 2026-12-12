//! Read-only preference discovery. Never invoke Git or interpret repository config.

use std::io::{self, Read};
use std::path::{Path, PathBuf};

use bcode_confined_fs::{OpenOptions, open_file_path};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The project boundary to which a preference applies.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectScope {
    /// This directory and its descendants.
    Directory,
    /// All checkouts sharing a Git common directory.
    Repository,
    /// Only this Git checkout.
    Worktree,
}

impl ProjectScope {
    /// Return the durable preference key without storing the project path.
    ///
    /// # Errors
    ///
    /// * The working directory cannot be resolved.
    /// * A requested Git boundary is missing or cannot be verified.
    pub fn key(self, cwd: &Path) -> Result<String, String> {
        let cwd = directory(cwd)?;
        if self == Self::Directory {
            return Ok(self.encode(&cwd));
        }
        let (root, common) = checkout(&cwd)?.ok_or("No Git worktree found")?;
        Ok(self.encode(if self == Self::Worktree {
            root
        } else {
            &common
        }))
    }

    fn encode(self, path: &Path) -> String {
        let kind = match self {
            Self::Directory => "directory",
            Self::Repository => "repository",
            Self::Worktree => "worktree",
        };
        // v1 hashes canonical native paths without a lossy Unicode conversion.
        let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
        format!("{kind}:v1:{}", hex::encode(digest))
    }
}

#[must_use]
pub(super) fn valid_key(key: &str) -> bool {
    let Some((kind, digest)) = key.split_once(":v1:") else {
        return false;
    };
    matches!(kind, "directory" | "repository" | "worktree")
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn matching_keys(cwd: &Path) -> Result<Vec<String>, String> {
    let cwd = directory(cwd)?;
    let git = checkout(&cwd)?;
    let mut keys = Vec::new();
    for ancestor in cwd.ancestors() {
        keys.push(ProjectScope::Directory.encode(ancestor));
        // Local directories win; broader directories outside the checkout lose.
        if let Some((root, common)) = &git
            && ancestor == *root
        {
            keys.push(ProjectScope::Worktree.encode(root));
            keys.push(ProjectScope::Repository.encode(common));
        }
    }
    Ok(keys)
}

fn directory(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize()
        .ok()
        .filter(|p| p.is_dir())
        .ok_or_else(|| "Cannot resolve project directory".to_owned())
}

fn checkout(cwd: &Path) -> Result<Option<(&Path, PathBuf)>, String> {
    for root in cwd.ancestors() {
        let marker = root.join(".git");
        match marker.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Ok(meta) if meta.is_dir() => return Ok(Some((root, marker))),
            Ok(meta) if meta.is_file() => {
                let common = linked_common(root, &marker)
                    .map_err(|_| "Cannot verify linked Git worktree")?;
                return Ok(Some((root, common)));
            }
            _ => return Err("Cannot verify Git project boundary".to_owned()),
        }
    }
    Ok(None)
}

// Do not accept a project's unilateral claim to another repository's preferences.
// Git registers each linked checkout under <common>/worktrees/<id> with a backlink.
fn linked_common(root: &Path, marker: &Path) -> io::Result<PathBuf> {
    let admin = pointer(root, ".git", "gitdir: ")?;
    let registry = admin.parent().ok_or(io::ErrorKind::InvalidData)?;
    let common = registry.parent().ok_or(io::ErrorKind::InvalidData)?;
    if !registry.ends_with("worktrees")
        || pointer(&admin, "gitdir", "")? != marker
        || pointer(&admin, "commondir", "")? != common
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(common.to_owned())
}

fn pointer(base: &Path, name: &str, prefix: &str) -> io::Result<PathBuf> {
    const LIMIT: usize = 16 * 1024;
    let file = open_file_path(&base.join(name), OpenOptions::new().read(true))?;
    let mut text = String::new();
    file.take(LIMIT as u64 + 1).read_to_string(&mut text)?;
    let line = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(&text);
    let target = line
        .strip_prefix(prefix)
        .ok_or(io::ErrorKind::InvalidData)?;
    if text.len() > LIMIT || target.is_empty() || target.contains(['\r', '\n', '\0']) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    base.join(target).canonicalize()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ProjectScope::{Directory, Repository, Worktree};
    use std::fs;

    #[test]
    fn canonical_directory_keys_are_strict_and_nearest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let child = tmp.path().join("child");
        fs::create_dir(&child).unwrap();
        let parent = Directory.key(tmp.path()).unwrap();
        assert_eq!(parent, Directory.key(&child.join("..")).unwrap());
        let keys = matching_keys(&child).unwrap();
        assert_eq!(keys[..2], [Directory.key(&child).unwrap(), parent.clone()]);
        assert!(keys.iter().all(|key| valid_key(key)));
        assert!(!valid_key(&parent.replace("directory", "unknown")));
        assert!(!valid_key(&parent.replace(":v1:", ":v2:")));
        assert!(!valid_key(&parent[..parent.len() - 1]));
        assert!(!valid_key(&format!("repository:v1:{}", "G".repeat(64))));
        assert!(Directory.key(&child.join("missing")).is_err());
    }

    #[test]
    fn only_registered_worktrees_share_repository_preferences() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("main");
        let linked = tmp.path().join("linked");
        let admin = main.join(".git/worktrees/linked");
        let child = linked.join("src");
        fs::create_dir_all(&admin).unwrap();
        fs::create_dir_all(&child).unwrap();
        fs::write(
            linked.join(".git"),
            "gitdir: ../main/.git/worktrees/linked\n",
        )
        .unwrap();
        fs::write(admin.join("commondir"), "../..\n").unwrap();
        assert!(Repository.key(&child).is_err());
        fs::write(admin.join("gitdir"), "../../../../linked/.git\n").unwrap();
        let repo = Repository.key(&main).unwrap();
        let tree = Worktree.key(&linked).unwrap();
        assert_ne!(tree, Worktree.key(&main).unwrap());
        assert_eq!(repo, Repository.key(&child).unwrap());
        let keys = matching_keys(&child).unwrap();
        assert_eq!(
            keys[..5],
            [
                Directory.key(&child).unwrap(),
                Directory.key(&linked).unwrap(),
                tree,
                repo,
                Directory.key(tmp.path()).unwrap()
            ]
        );
        assert!(keys.iter().all(|key| valid_key(key)));
        fs::write(admin.join("commondir"), "../../../..\n").unwrap();
        assert!(matching_keys(&linked).is_err());
    }
}
