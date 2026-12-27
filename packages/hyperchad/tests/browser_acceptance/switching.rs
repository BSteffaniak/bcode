//! Sessions for the list, switching and refusals of the page of `bcode web`.
use super::{BcodeClient, Path, SessionEventKind, SessionId, TestResult, history, json, require};
use bcode_session::lease::{SessionLeaseGuard, SessionLeaseOwnerContext, acquire_session_lease};
use serde_json::Value;

/// Sessions that do not open, and what keeps them so.
pub struct Switching {
    elsewhere: SessionId,
    damaged: SessionId,
    _owner: SessionLeaseGuard,
}

impl Switching {
    pub fn fixture(&self) -> Value {
        json!({"elsewhere": self.elsewhere, "damaged": self.damaged})
    }
}

pub async fn create(client: &BcodeClient, root: &Path) -> TestResult<Switching> {
    let mut sessions = Vec::new();
    for title in ["owned elsewhere", "damaged"] {
        let session = client
            .create_session_in_working_directory(Some(title.into()), root.to_path_buf())
            .await?
            .id;
        client.release_session_ownership(session).await?;
        sessions.push(session);
    }
    let (elsewhere, damaged) = (sessions[0], sessions[1]);
    // What the daemon of another build holds while it has the session.
    let owner = acquire_session_lease(
        &root.join("state/sessions"),
        elsewhere,
        &SessionLeaseOwnerContext {
            daemon_instance_id: Some("another-build".into()),
            build_fingerprint: Some("another-build".into()),
            ..SessionLeaseOwnerContext::default()
        },
    )?;
    damage(&root.join("state"), damaged)?;
    Ok(Switching {
        elsewhere,
        damaged,
        _owner: owner,
    })
}

/// Overwrite the databases of `session` with something else.
fn damage(directory: &Path, session: SessionId) -> TestResult<()> {
    let mut directories = vec![(directory.to_path_buf(), false)];
    let mut overwritten = 0;
    while let Some((directory, inside)) = directories.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let named = entry
                .file_name()
                .to_string_lossy()
                .contains(&session.to_string());
            if entry.file_type()?.is_dir() {
                directories.push((entry.path(), inside || named));
            } else if (inside || named) && entry.path().extension().is_some_and(|name| name == "db")
            {
                std::fs::write(entry.path(), vec![b'x'; 8192])?;
                overwritten += 1;
            }
        }
    }
    require(overwritten > 0, "the damaged session has no database")
}

/// The session that the page started got its prompt once, and its turn ran to the end while
/// another session was on screen.
pub async fn canonical(client: &BcodeClient, report: &Value) -> TestResult<()> {
    let session: SessionId = serde_json::from_value(report["created"].clone())?;
    let events = history(client, session).await?;
    let count = |matches: fn(&SessionEventKind) -> bool| {
        events.iter().filter(|event| matches(&event.kind)).count()
    };
    require(
        count(|kind| matches!(kind, SessionEventKind::SubmissionAccepted { .. })) == 1,
        "the prompt of the new session was not accepted exactly once",
    )?;
    require(
        serde_json::to_string(&events)?.contains("switch finished"),
        "switching stopped the turn of the session that was left",
    )
}
