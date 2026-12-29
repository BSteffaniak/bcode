//! Which directories belong to the project that the user is in.

use std::path::{Component, Path, PathBuf};

/// The most worktrees of a repository that are looked at.
const MAX_WORKTREES: usize = 256;

/// A Git repository with all its worktrees, or one directory outside of any.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Project {
    roots: Vec<PathBuf>,
    /// Whether what is below the roots belongs to it too. A home directory is no project of
    /// everything in it.
    is_repository: bool,
}

impl Project {
    /// The project of `directory`. This only reads the few small files in which Git notes where the
    /// worktrees are, and runs no program.
    #[must_use]
    pub fn of(directory: &Path) -> Self {
        let directory = canonical(directory);
        let checkout = directory
            .ancestors()
            .find(|ancestor| ancestor.join(".git").exists());
        let Some(checkout) = checkout else {
            return Self {
                roots: vec![directory],
                is_repository: false,
            };
        };
        let mut roots = vec![checkout.to_owned()];
        if let Some(shared) = shared_git_directory(checkout) {
            // A bare repository has no checkout of its own.
            if shared.file_name().is_some_and(|name| name == ".git")
                && let Some(main) = shared.parent()
            {
                roots.push(main.to_owned());
            }
            let worktrees = std::fs::read_dir(shared.join("worktrees"));
            roots.extend(
                (worktrees.into_iter().flatten().flatten())
                    .take(MAX_WORKTREES)
                    .filter_map(|entry| std::fs::read_to_string(entry.path().join("gitdir")).ok())
                    .filter_map(|git| Some(canonical(Path::new(git.trim()).parent()?))),
            );
        }
        roots.sort();
        roots.dedup();
        Self {
            roots,
            is_repository: true,
        }
    }

    /// Whether `directory`, which need not exist any more, is in this project.
    #[must_use]
    pub fn contains(&self, directory: &Path) -> bool {
        (self.roots.iter())
            .any(|root| directory == root || (self.is_repository && directory.starts_with(root)))
    }
}

/// Where all worktrees of the repository of `checkout` keep what they share.
fn shared_git_directory(checkout: &Path) -> Option<PathBuf> {
    let git = checkout.join(".git");
    if git.is_dir() {
        return Some(git);
    }
    let text = std::fs::read_to_string(&git).ok()?;
    let own = checkout.join(text.trim().strip_prefix("gitdir:")?.trim());
    let shared = std::fs::read_to_string(own.join("commondir")).ok()?;
    Some(canonical(&own.join(shared.trim())))
}

/// `path` without links and `..`, as sessions record their directories, or without `..` alone when
/// it does not exist.
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| {
        let mut plain = PathBuf::new();
        for part in path.components() {
            match part {
                Component::ParentDir => {
                    plain.pop();
                }
                Component::CurDir => {}
                part => plain.push(part),
            }
        }
        plain
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_is_the_repository_with_its_worktrees() {
        let place = tempfile::tempdir().expect("directory");
        let place = std::fs::canonicalize(place.path()).expect("canonical");
        let (main, tree) = (place.join("web"), place.join("web-fix"));
        let notes = main.join(".git/worktrees/web-fix");
        for directory in [&main.join("src"), &tree.join("src"), &notes] {
            std::fs::create_dir_all(directory).expect("directory");
        }
        let write = |path: PathBuf, text: String| std::fs::write(path, text).expect("file");
        write(tree.join(".git"), format!("gitdir: {}\n", notes.display()));
        write(notes.join("commondir"), "../..\n".to_owned());
        write(
            notes.join("gitdir"),
            format!("{}\n", tree.join(".git").display()),
        );
        for inside in [&main, &main.join("src"), &tree, &tree.join("src")] {
            let project = Project::of(inside);
            assert!(project.contains(&main.join("other")), "{inside:?}");
            assert!(project.contains(&tree), "{inside:?}");
            assert!(!project.contains(&place), "{inside:?}");
            assert!(!project.contains(&place.join("web-other")), "{inside:?}");
        }
    }

    #[test]
    fn a_directory_outside_a_repository_is_a_project_of_its_own() {
        let place = tempfile::tempdir().expect("directory");
        let place = std::fs::canonicalize(place.path()).expect("canonical");
        let project = Project::of(&place);
        assert!(project.contains(&place));
        assert!(!project.contains(&place.join("deeper")));
        assert!(!project.contains(place.parent().expect("parent")));
        assert!(Project::of(&place.join("gone/../lost")).contains(&place.join("lost")));
    }
}
