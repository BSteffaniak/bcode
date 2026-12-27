//! The `AGENTS.md` files of the repository a session works in.
//!
//! A file that cannot be used (too large, a link, not UTF-8) is left out and the others still
//! apply. The daemon logs a warning and the session shows a presentation-only note that names the
//! file and the reason, once per distinct failure, as for the user's own file
//! ([`crate::user_instructions`]).

use std::path::Path;

use bcode_project_instructions::{
    DEFAULT_MAX_INSTRUCTION_BYTES, ProjectInstructionSet, discover_project_instructions,
};

use crate::session_notices::NoticeKind;
use crate::user_instructions::{failure_reason, printable};

/// The note about repository instruction files that were left out.
pub const NOTICE: NoticeKind = NoticeKind {
    source_id: "bcode.repository-instructions",
    note_id: "repository-instructions-load",
};

/// The instructions that apply in `cwd`, and what to tell the user when some were left out.
pub fn load(root: &Path, cwd: &Path) -> (Option<ProjectInstructionSet>, Option<String>) {
    // Discovery resolves the root, so a working directory reached through a link is resolved too.
    let target = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    match discover_project_instructions(root, &[target], DEFAULT_MAX_INSTRUCTION_BYTES) {
        Ok(found) => {
            let notice = found
                .skipped
                .iter()
                .map(|file| {
                    tracing::warn!(path = %file.path, error = %file.error,
                        "repository instruction file was not loaded");
                    format!(
                        "Repository instructions in {} were not loaded: {}.",
                        printable(&file.path),
                        failure_reason(&file.error)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            let notice = (!notice.is_empty()).then_some(notice);
            (Some(found.instructions), notice)
        }
        Err(error) => {
            tracing::warn!(%error, "repository instructions were not loaded");
            let notice = format!("The repository's instructions were not loaded: {error}.");
            (None, Some(printable(&notice)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_session_models::SessionEventKind;
    use std::fs;

    #[tokio::test]
    async fn a_bad_file_is_left_out_and_named_to_the_session_once() {
        let repository = tempfile::tempdir().unwrap();
        let cwd = repository.path().join("package");
        fs::create_dir(&cwd).unwrap();
        fs::write(repository.path().join("AGENTS.md"), "root rules").unwrap();
        fs::write(cwd.join("AGENTS.md"), [0xff]).unwrap();
        let sessions = crate::SessionManager::default();
        let session = sessions.create_session(None, cwd.clone()).await.unwrap();
        let state = crate::tests::test_server_state(sessions);
        let config = bcode_config::SystemPromptConfig::default();

        for _ in 0..2 {
            let (stable, _, notice) = crate::build_coding_system_prompt_parts(
                &cwd,
                Some(repository.path()),
                &config,
                false,
                None,
                None,
                None,
                None,
            );
            assert!(stable.contains("root rules"));
            crate::session_notices::show(&state, session.id, NOTICE, notice).await;
        }

        let history = state.sessions.session_history(session.id).await.unwrap();
        drop(state);
        let notes = history
            .iter()
            .filter_map(|event| match &event.kind {
                SessionEventKind::PluginStatusNote { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            notes,
            [
                "Repository instructions in package/AGENTS.md were not loaded: it is not valid UTF-8."
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_working_directory_reached_through_a_link_has_its_instructions() {
        let temp = tempfile::tempdir().unwrap();
        let repository = temp.path().join("repository");
        fs::create_dir(&repository).unwrap();
        fs::write(repository.join("AGENTS.md"), "rules").unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&repository, &link).unwrap();
        let (instructions, notice) = load(&link, &link);
        assert_eq!(instructions.unwrap().content(), "rules");
        assert_eq!(notice, None);
    }

    #[test]
    fn a_disabled_section_reports_nothing() {
        let repository = tempfile::tempdir().unwrap();
        fs::write(repository.path().join("AGENTS.md"), [0xff]).unwrap();
        let mut config = bcode_config::SystemPromptConfig::default();
        config.sections.repository_context = false;
        let (_, _, notice) = crate::build_coding_system_prompt_parts(
            repository.path(),
            None,
            &config,
            false,
            None,
            None,
            None,
            None,
        );
        assert_eq!(notice, None);
    }
}
