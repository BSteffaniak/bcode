//! `bcode --continue` and `bcode sessions`: go on with a session that is there already.

use crate::{
    CliError, build_info, ensure_server_running, run_selected_tui, static_bundled_plugins,
};
use bcode_client::BcodeClient;
use bcode_session_models::{SessionCatalogQuery, SessionDiscoveryScope, SessionId, SessionSummary};
use bcode_session_view::project::Project;
use bcode_tui::{SessionListStart, TerminalShell, TuiLaunchOptions};

/// How many sessions are read at a time.
const PAGE: usize = 256;
/// How many of them are looked through. The last session of a project is among the newest.
const PAGES: usize = 16;

#[derive(Debug, clap::Args)]
pub struct GoOnArgs {
    /// Go on with the last session of the project you are in.
    #[arg(short = 'c', long = "continue", conflicts_with = "new")]
    pub continue_last: bool,
}

/// Go on with the newest session of the project the user is in, or let them choose another.
pub async fn with_last(options: TuiLaunchOptions) -> Result<(), CliError> {
    ensure_server_running().await?;
    let project = Project::of(&std::env::current_dir()?);
    let client = BcodeClient::default_endpoint();
    if let Some(session) = last_of(&client, &project).await? {
        return Box::pin(run_selected_tui(Some(session), None, None, options)).await;
    }
    let start = SessionListStart {
        reason: Some("This project has no session to go on with yet.".to_owned()),
    };
    Box::pin(from_list(start, options)).await
}

/// Let the user choose a session to go on with.
pub async fn choose(options: TuiLaunchOptions) -> Result<(), CliError> {
    Box::pin(from_list(SessionListStart::default(), options)).await
}

async fn from_list(start: SessionListStart, options: TuiLaunchOptions) -> Result<(), CliError> {
    bcode_tui::initialize_build_info(build_info().clone());
    let ended;
    {
        let mut shell = TerminalShell::enter()?;
        shell.start_with_session_list(start);
        ended = Box::pin(shell.run_chat(None, &static_bundled_plugins(), options)).await;
        shell.finish()?;
    }
    Ok(ended?)
}

async fn last_of(client: &BcodeClient, project: &Project) -> Result<Option<SessionId>, CliError> {
    let mut cursor = None;
    for _ in 0..PAGES {
        let page = client
            .list_sessions_page_with_scope(
                SessionDiscoveryScope::AllWorkingDirectories,
                SessionCatalogQuery::default(),
                cursor.take(),
                PAGE,
            )
            .await?;
        // The newest come first.
        if let Some(session) = page
            .sessions
            .iter()
            .find(|session| may_be_last(session, project))
        {
            return Ok(Some(session.id));
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    Ok(None)
}

/// Whether the user would call `session` one of `project`. Sessions that others began are theirs.
fn may_be_last(session: &SessionSummary, project: &Project) -> bool {
    session.parent_id.is_none()
        && (session.location.as_ref()).is_none_or(|location| !location.ambiguous)
        && project.contains(&session.working_directory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    fn session(directory: &str) -> SessionSummary {
        SessionSummary {
            origin: None,
            id: SessionId::new(),
            parent_id: None,
            name: None,
            explicit_name: None,
            derived_title: None,
            automatic_title: None,
            automatic_title_source_sequence: None,
            title_source: bcode_session_models::SessionTitleSource::default(),
            client_count: 0,
            created_at_ms: 1,
            updated_at_ms: 1,
            working_directory: directory.into(),
            import: None,
            execution: None,
            location: None,
        }
    }

    #[test]
    fn the_last_session_is_one_of_this_project_that_the_user_began() {
        let place = tempfile::tempdir().expect("directory");
        let place = std::fs::canonicalize(place.path()).expect("canonical");
        let project = Project::of(&place);
        let here = place.to_string_lossy();
        assert!(may_be_last(&session(&here), &project));
        assert!(!may_be_last(&session("/somewhere/else"), &project));
        let child = SessionSummary {
            parent_id: Some(SessionId::new()),
            ..session(&here)
        };
        assert!(!may_be_last(&child, &project), "an agent began it");
        let twice = SessionSummary {
            location: Some(bcode_session_models::SessionLocationSummary {
                location_id: "one".to_owned(),
                profile: None,
                primary: true,
                ambiguous: true,
            }),
            ..session(&here)
        };
        assert!(!may_be_last(&twice, &project), "it cannot be opened");
    }

    #[test]
    fn going_on_and_choosing_are_told_apart_from_a_new_session() {
        let parse = |arguments: &[&str]| crate::Cli::try_parse_from(arguments);
        for arguments in [["bcode", "--continue"], ["bcode", "-c"]] {
            assert!(parse(&arguments).expect("valid").go_on.continue_last);
        }
        assert!(parse(&["bcode", "--continue", "--new"]).is_err());
        let sessions = parse(&["bcode", "sessions"]).expect("valid");
        assert!(matches!(sessions.command, Some(crate::Commands::Sessions)));
        // The way to manage single sessions stays.
        let one = parse(&["bcode", "session", "list"]).expect("valid");
        assert!(matches!(one.command, Some(crate::Commands::Session { .. })));
    }
}
