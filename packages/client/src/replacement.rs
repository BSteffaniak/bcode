//! Replacing a daemon that runs with other plugins than the settings name now.
//!
//! A daemon loads its plugins once, and refuses clients whose settings select others, or that have
//! other plugins of a repository since the user approved or refused them. It is
//! replaced the way every daemon goes that nobody needs any more: it is asked to stop if it is
//! idle, which it decides itself without cutting off work, and the client starts one as usual.

use crate::{BcodeClient, ClientConnection, ClientError};
use bcode_daemon_lifecycle::application::{RuntimeExecutionAuthority, runtime_execution_authority};
use bcode_ipc::{Request, ResponsePayload, RuntimeInstanceIdentity, ServerStatus, ServerStopMode};
use bcode_session_models::SessionId;
use std::fmt::Write as _;
use std::time::Duration;
use tokio::time::Instant;

/// The code with which a daemon refuses settings that select other plugins than it loaded.
const REFUSED: &str = "incompatible_config";
/// The code of a daemon that could not be replaced in time because it still answers a request. The
/// message was not sent, and the same may work later.
pub const DAEMON_ANSWERS_REQUEST: &str = "daemon_answers_request";
/// Pause between two looks at a daemon that is stopping or just finished its work.
const PAUSE: Duration = Duration::from_millis(100);
/// Most sessions named in one message.
const MAX_NAMED_SESSIONS: usize = 3;

/// Whether a daemon refused a client because its settings select other plugins.
pub fn is_refusal(error: &ClientError) -> bool {
    has_code(error, REFUSED)
}

fn has_code(error: &ClientError, expected: &str) -> bool {
    matches!(error, ClientError::Server { code, .. } if code == expected)
}

fn refusal(message: String) -> ClientError {
    ClientError::Server {
        code: REFUSED.to_owned(),
        message,
    }
}

/// Whether the daemon ends, or ended, while it was spoken to.
fn is_leaving(error: &ClientError) -> bool {
    error.is_daemon_stopped() || error.is_daemon_unavailable() || has_code(error, "daemon_stopping")
}

impl BcodeClient {
    /// Have the daemon that refused this client's settings make room for one that takes them.
    ///
    /// Returns once it is gone, or once a daemon runs that accepts them.
    ///
    /// # Errors
    ///
    /// Returns a refusal that says why the daemon stays: it has work, or a new one would refuse
    /// this client as well. Returns other errors when the daemon does not answer.
    pub(crate) async fn replace_outdated_daemon(&self) -> Result<(), ClientError> {
        if !self.new_daemon_would_accept() {
            return Err(refusal(
                "this program has other plugins than the Bcode daemon loads, now or after a \
                 restart. If the settings, or the plugins of this repository, were changed while \
                 this program ran, start it again."
                    .to_owned(),
            ));
        }
        let deadline = Instant::now() + self.replacement_timeout();
        let control = Self::new(self.endpoint.clone()).with_connect_timeout(self.connect_timeout);
        loop {
            let mut answers_others = false;
            let mut connection = match control
                .connect_with_deadline("bcode-daemon-replacement")
                .await
            {
                Ok(connection) => connection,
                Err(error) if error.is_daemon_unavailable() => return Ok(()),
                Err(error) => return Err(error),
            };
            match self.replace_connected(&mut connection).await {
                Ok(Outcome::Accepted) => return Ok(()),
                Ok(Outcome::Stopping(instance)) => {
                    drop(connection);
                    return self.wait_until_gone(&instance, deadline).await;
                }
                Ok(Outcome::Busy(message)) => return Err(refusal(message)),
                Ok(Outcome::NoWork) => answers_others = true,
                Err(error) if is_leaving(&error) => {}
                Err(error) => return Err(error),
            }
            if Instant::now() >= deadline {
                return Err(self.gave_up(answers_others));
            }
            tokio::time::sleep(PAUSE).await;
        }
    }

    /// Why the daemon could not be replaced in time. `answers_others` tells that it has no work
    /// and still refuses to stop, which it does while it answers a request.
    fn gave_up(&self, answers_others: bool) -> ClientError {
        if answers_others {
            return ClientError::Server {
                code: DAEMON_ANSWERS_REQUEST.to_owned(),
                message: "this program has other plugins than the running Bcode daemon has loaded, \
                          by the settings or your answer about those of this repository, and it cannot be replaced yet: it is still answering another \
                          request. Try again when that is done"
                    .to_owned(),
            };
        }
        ClientError::DaemonStartupTimeout {
            timeout: self.replacement_timeout(),
        }
    }

    /// Whether a daemon that this process starts now loads the plugins this client's settings
    /// select. It does not when they come from options of this process alone, or changed since
    /// this client read them; stopping a daemon would then help nobody.
    fn new_daemon_would_accept(&self) -> bool {
        if bcode_daemon_lifecycle::hosts_daemon_in_process() {
            return false;
        }
        let Some(own) = self
            .runtime_context
            .as_ref()
            .and_then(|context| context.effective_config_toml.as_deref())
            .and_then(|contents| bcode_config::decode_effective_config(contents).ok())
        else {
            return false;
        };
        // The bundled plugins are added to both alike.
        let selection = |config: &bcode_config::BcodeConfig| {
            bcode_config::plugin_selection_with_default_plugin_ids(
                config,
                std::iter::empty::<&str>(),
            )
        };
        let repository_plugins = self
            .runtime_context
            .as_ref()
            .and_then(|context| context.repository_plugins.as_ref());
        bcode_daemon_lifecycle::launched_daemon_config().is_ok_and(|new| {
            new.plugins.default == own.plugins.default
                && selection(&new) == selection(&own)
                && repository_plugins.is_none_or(|own| {
                    *own == bcode_repository_plugins::standing_now().identity(&new)
                })
        })
    }

    async fn replace_connected(
        &self,
        connection: &mut ClientConnection,
    ) -> Result<Outcome, ClientError> {
        // Another client may have replaced the daemon meanwhile.
        match connection
            .update_runtime_context(self.runtime_context.clone())
            .await
        {
            Ok(()) => return Ok(Outcome::Accepted),
            Err(error) if is_refusal(&error) => {}
            Err(error) => return Err(error),
        }
        let instance = connection
            .verified_daemon
            .as_ref()
            .and_then(|daemon| crate::lifecycle::instance_identity(daemon).ok())
            .ok_or(ClientError::UnexpectedResponse)?;
        match connection
            .send_request(Request::ServerStop {
                mode: ServerStopMode::IfIdle,
            })
            .await
        {
            Ok(ResponsePayload::ServerStopping) => return Ok(Outcome::Stopping(instance)),
            Ok(_) => return Err(ClientError::UnexpectedResponse),
            Err(error) if has_code(&error, "daemon_busy") => {}
            Err(error) => return Err(error),
        }
        Ok(connection
            .idle_stop_obstacle()
            .await?
            .map_or(Outcome::NoWork, |obstacle| {
                Outcome::Busy(format!(
                    "this program has other plugins than the running Bcode daemon has loaded, by \
                     the settings or your answer about those of this repository, and it cannot be replaced yet: {obstacle}. This work may also belong to a \
                     project whose own settings select those plugins. Try again when it is done, or \
                     end all of it with `bcode server stop`"
                ))
            }))
    }

    /// Wait until the daemon gave up what the next one needs.
    async fn wait_until_gone(
        &self,
        instance: &RuntimeInstanceIdentity,
        deadline: Instant,
    ) -> Result<(), ClientError> {
        let root = bcode_config::default_state_dir();
        while runtime_execution_authority(&root, instance) == RuntimeExecutionAuthority::Live {
            if Instant::now() >= deadline {
                return Err(ClientError::DaemonStartupTimeout {
                    timeout: self.replacement_timeout(),
                });
            }
            tokio::time::sleep(PAUSE).await;
        }
        Ok(())
    }

    /// What work keeps the daemon from an idle-only stop, for people, naming the sessions that
    /// have it. `None` when nothing does.
    ///
    /// # Errors
    ///
    /// Returns an error when the daemon cannot be reached or rejects the request.
    pub async fn idle_stop_obstacle(&self) -> Result<Option<String>, ClientError> {
        self.connect("bcode-cli").await?.idle_stop_obstacle().await
    }
}

/// What came of asking a daemon to make room.
enum Outcome {
    /// It takes the settings after all.
    Accepted,
    /// It stops.
    Stopping(RuntimeInstanceIdentity),
    /// It has work, as the message says.
    Busy(String),
    /// It refused to stop, but has no work: that ended just now, or it answers a request.
    NoWork,
}

impl ClientConnection {
    async fn idle_stop_obstacle(&mut self) -> Result<Option<String>, ClientError> {
        let ResponsePayload::ServerStatus { status } = self
            .send_request(Request::ServerStatus {
                working_directory: None,
            })
            .await?
        else {
            return Err(ClientError::UnexpectedResponse);
        };
        let mut names = Vec::new();
        for session_id in status
            .idle_shutdown_blocking_sessions
            .iter()
            .take(MAX_NAMED_SESSIONS)
        {
            // A session without a name, or whose name cannot be read, has its ID.
            let name = match self
                .send_request(Request::SessionSummary {
                    session_id: *session_id,
                })
                .await
            {
                Ok(ResponsePayload::SessionSummary { session }) => session.name,
                _ => None,
            };
            names.push((*session_id, name));
        }
        Ok(describe_obstacle(&status, &names))
    }
}

fn describe_obstacle(
    status: &ServerStatus,
    names: &[(SessionId, Option<String>)],
) -> Option<String> {
    let blocker = status.idle_shutdown_blocker.as_deref()?;
    if names.is_empty() {
        let reason = blocker.split(';').next().unwrap_or(blocker);
        return Some(reason.to_owned());
    }
    let mut text = if status.idle_shutdown_blocking_sessions.len() == 1 {
        "work goes on in session ".to_owned()
    } else {
        "work goes on in sessions ".to_owned()
    };
    for (index, (session_id, name)) in names.iter().enumerate() {
        let separator = if index == 0 { "" } else { ", " };
        let _ = write!(text, "{separator}{session_id}");
        if let Some(name) = name {
            let _ = write!(text, " ({name})");
        }
    }
    let more = status.idle_shutdown_blocking_sessions.len() - names.len();
    if more > 0 {
        let _ = write!(text, " and {more} more");
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obstacle(blocker: Option<&str>, names: &[Option<&str>], more: usize) -> Option<String> {
        let shown = names
            .iter()
            .enumerate()
            .map(|(index, name)| (session(index), name.map(ToOwned::to_owned)))
            .collect::<Vec<_>>();
        let status = serde_json::from_value(serde_json::json!({
            "connected_client_count": 1,
            "sessions": [],
            "idle_shutdown_blocker": blocker,
            "idle_shutdown_blocking_sessions":
                (0..names.len() + more).map(session).collect::<Vec<_>>(),
        }))
        .expect("status");
        describe_obstacle(&status, &shown)
    }

    fn session(index: usize) -> SessionId {
        format!("00000000-0000-4000-8000-{index:012}")
            .parse()
            .expect("session ID")
    }

    #[test]
    fn the_work_in_the_way_is_described_by_its_sessions() {
        let blocker = Some("daemon has 1 active turn; refusing idle-only stop");
        assert_eq!(obstacle(None, &[Some("web")], 0), None);
        // Work that belongs to no session is described as the daemon does, without its refusal.
        assert_eq!(
            obstacle(blocker, &[], 0).as_deref(),
            Some("daemon has 1 active turn")
        );
        assert_eq!(
            obstacle(blocker, &[None], 0),
            Some(format!("work goes on in session {}", session(0)))
        );
        let (first, second, third) = (session(0), session(1), session(2));
        assert_eq!(
            obstacle(blocker, &[Some("web"), None], 0),
            Some(format!("work goes on in sessions {first} (web), {second}"))
        );
        assert_eq!(
            obstacle(blocker, &[None, Some("api"), None], 2),
            Some(format!(
                "work goes on in sessions {first}, {second} (api), {third} and 2 more"
            ))
        );
    }

    #[test]
    fn a_daemon_that_answers_a_long_request_is_not_called_slow_to_start() {
        let client = BcodeClient::default_endpoint();
        let busy = client.gave_up(true);
        assert!(has_code(&busy, DAEMON_ANSWERS_REQUEST), "{busy}");
        assert!(busy.to_string().contains("another request"), "{busy}");
        assert!(matches!(
            client.gave_up(false),
            ClientError::DaemonStartupTimeout { timeout } if timeout == Duration::from_secs(30)
        ));
        let custom = Duration::from_secs(45);
        assert!(matches!(
            client.with_startup_timeout(custom).gave_up(false),
            ClientError::DaemonStartupTimeout { timeout } if timeout == custom
        ));
    }
}
