//! The user-scoped instructions file in the stable system prompt.
//!
//! `AGENTS.md` in the Bcode configuration directory holds facts about the user's own environment
//! that apply in every repository, such as intentionally configured global Git hooks. It is
//! loaded with the same confinement and fail-closed rules as repository instructions, labeled as
//! user instructions, and appended to the stable part of the system prompt so provider prompt
//! caches stay valid while the file is unchanged.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use bcode_project_instructions::{DEFAULT_MAX_INSTRUCTION_BYTES, load_user_instructions};

/// Heading and framing for the user instructions block.
const USER_INSTRUCTIONS_PREAMBLE: &str = "User instructions:\n\nThe following instructions come from the user's own Bcode instructions file (AGENTS.md in the Bcode configuration directory). They describe the user's personal environment and preferences and apply in every repository. Behavior they describe is intended by the user. Follow them alongside repository instructions.";

/// The Bcode configuration directory holding the user instructions file.
///
/// Tests never read the developer's real configuration directory.
pub fn config_dir() -> Option<PathBuf> {
    if cfg!(test) {
        None
    } else {
        Some(bcode_config::default_config_dir())
    }
}

/// Append the user instructions block to the stable system prompt when enabled and present.
pub fn append(
    mut stable: String,
    config: &bcode_config::SystemPromptConfig,
    config_dir: Option<&Path>,
) -> String {
    if let Some(section) = section(config, config_dir) {
        if !stable.is_empty() {
            stable.push_str("\n\n");
        }
        stable.push_str(&section);
    }
    stable
}

/// The formatted user instructions block, or `None` when disabled, absent, or unreadable.
fn section(config: &bcode_config::SystemPromptConfig, config_dir: Option<&Path>) -> Option<String> {
    if !config.sections.user_instructions {
        return None;
    }
    let file = match load_user_instructions(config_dir?, DEFAULT_MAX_INSTRUCTION_BYTES) {
        Ok(file) => file?,
        Err(error) => {
            tracing::warn!(%error, "user instructions file was not loaded");
            return None;
        }
    };
    let content = file.content.trim();
    let content = config
        .user_instructions_max_chars
        .map_or_else(|| content.to_owned(), |max| truncate(content, max.get()));
    Some(format!("{USER_INSTRUCTIONS_PREAMBLE}\n\n{content}"))
}

fn truncate(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    let mut truncated = text.chars().take(max_chars).collect::<String>();
    let _ = write!(
        truncated,
        "\n[User instructions truncated: omitted {} characters]",
        total - max_chars
    );
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_project_instructions::USER_INSTRUCTIONS_FILE_NAME;
    use std::fs;

    fn config() -> bcode_config::SystemPromptConfig {
        bcode_config::SystemPromptConfig::default()
    }

    #[test]
    fn present_instructions_are_labeled_and_appended_to_the_stable_prompt() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(USER_INSTRUCTIONS_FILE_NAME),
            "My post-commit hook re-dates commits on purpose.\n",
        )
        .unwrap();
        let stable = append("Base".to_owned(), &config(), Some(dir.path()));
        assert_eq!(
            stable,
            format!(
                "Base\n\n{USER_INSTRUCTIONS_PREAMBLE}\n\nMy post-commit hook re-dates commits on purpose."
            )
        );
        // Unchanged content yields an identical stable prompt.
        assert_eq!(
            stable,
            append("Base".to_owned(), &config(), Some(dir.path()))
        );
    }

    #[test]
    fn absent_disabled_or_unconfigured_instructions_leave_the_prompt_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            append("Base".to_owned(), &config(), Some(dir.path())),
            "Base"
        );
        assert_eq!(append("Base".to_owned(), &config(), None), "Base");
        fs::write(dir.path().join(USER_INSTRUCTIONS_FILE_NAME), "facts").unwrap();
        let mut disabled = config();
        disabled.sections.user_instructions = false;
        assert_eq!(
            append("Base".to_owned(), &disabled, Some(dir.path())),
            "Base"
        );
    }

    #[test]
    fn configured_limit_truncates_with_a_visible_marker() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(USER_INSTRUCTIONS_FILE_NAME),
            "日本語のテキスト",
        )
        .unwrap();
        let mut limited = config();
        limited.user_instructions_max_chars = std::num::NonZeroUsize::new(3);
        let stable = append(String::new(), &limited, Some(dir.path()));
        assert!(
            stable.ends_with("\n\n日本語\n[User instructions truncated: omitted 5 characters]"),
            "{stable}"
        );
    }

    #[test]
    fn oversized_or_invalid_files_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let oversized = usize::try_from(DEFAULT_MAX_INSTRUCTION_BYTES).unwrap() + 1;
        fs::write(
            dir.path().join(USER_INSTRUCTIONS_FILE_NAME),
            "x".repeat(oversized),
        )
        .unwrap();
        assert_eq!(
            append("Base".to_owned(), &config(), Some(dir.path())),
            "Base"
        );
        fs::write(dir.path().join(USER_INSTRUCTIONS_FILE_NAME), [0xff, 0xfe]).unwrap();
        assert_eq!(
            append("Base".to_owned(), &config(), Some(dir.path())),
            "Base"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_escaping_the_config_directory_are_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        fs::write(outside.path(), "outside").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join(USER_INSTRUCTIONS_FILE_NAME))
            .unwrap();
        assert_eq!(
            append("Base".to_owned(), &config(), Some(dir.path())),
            "Base"
        );
    }
}
