//! Transport-neutral application operations for worktree behavior.

use std::path::Path;

/// Refuse relative paths, which the daemon could only resolve against its own directory.
///
/// # Errors
/// Fails when one of `paths` is relative. The message names no path.
pub fn require_absolute<'a>(
    paths: impl IntoIterator<Item = &'a Path>,
) -> Result<(), bcode_worktree_models::application::WorktreeApplicationFailure> {
    if paths.into_iter().all(Path::is_absolute) {
        return Ok(());
    }
    Err(
        bcode_worktree_models::application::WorktreeApplicationFailure {
            code: "worktree_path_must_be_absolute".into(),
            message: "worktree paths must be absolute; resolve them in the calling process".into(),
        },
    )
}

/// Return worktrees for one repository context.
pub fn list(
    cwd: &Path,
) -> Result<bcode_worktree_models::WorktreeListResponse, bcode_worktree::WorktreeError> {
    bcode_worktree::list_worktrees(cwd)
}

/// Normalize domain failures without publishing Git stderr, paths, or setup output.
#[must_use]
pub fn normalize_error(
    error: &bcode_worktree::WorktreeError,
) -> bcode_worktree_models::application::WorktreeApplicationFailure {
    let (code, message) = match error {
        bcode_worktree::WorktreeError::Git(_) => {
            ("worktree_git_failed", "Git worktree operation failed")
        }
        bcode_worktree::WorktreeError::InvalidRequest(_) => {
            ("worktree_invalid_request", "worktree request is invalid")
        }
        // A refusal is one of a fixed set of texts, which name no path.
        bcode_worktree::WorktreeError::RemoveRefused(refusal) => {
            return bcode_worktree_models::application::WorktreeApplicationFailure {
                code: "worktree_remove_refused".into(),
                message: refusal.to_string(),
            };
        }
        bcode_worktree::WorktreeError::Setup(_) => {
            ("worktree_setup_failed", "worktree setup failed")
        }
        bcode_worktree::WorktreeError::Io(_) => {
            ("worktree_io_failed", "worktree filesystem operation failed")
        }
    };
    bcode_worktree_models::application::WorktreeApplicationFailure {
        code: code.into(),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn normalization_does_not_expose_domain_diagnostics() {
        let cases = [
            (
                bcode_worktree::WorktreeError::InvalidRequest("secret-path".into()),
                "worktree_invalid_request",
            ),
            (
                bcode_worktree::WorktreeError::Setup("credential-output".into()),
                "worktree_setup_failed",
            ),
            (
                bcode_worktree::WorktreeError::Io(std::io::Error::other("secret-path")),
                "worktree_io_failed",
            ),
        ];
        for (error, code) in cases {
            let public = super::normalize_error(&error);
            assert_eq!(public.code, code);
            assert!(!public.message.contains("secret-path"));
            assert!(!public.message.contains("credential-output"));
        }
    }

    #[test]
    fn a_refused_removal_says_why() {
        let refusal = bcode_worktree::RemoveRefusal::UncommittedWork;
        let public = super::normalize_error(&refusal.into());
        assert_eq!(public.code, "worktree_remove_refused");
        assert!(public.message.contains("uncommitted"), "{public:?}");
    }
}
