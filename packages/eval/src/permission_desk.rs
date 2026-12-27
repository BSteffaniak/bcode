//! The permission prompts an eval may answer: those of the sessions it started.

use std::collections::BTreeMap;

use bcode_client::BcodeClient;
use bcode_session_models::{PermissionSummary, SessionId};

use crate::EvalError;

/// How far below the eval's session a session may be to count as its own.
const MAX_DEPTH: usize = 32;

/// Where permission prompts wait.
pub trait PermissionDesk: Sync {
    /// Every waiting prompt that this client can see, of all sessions.
    fn waiting(&self) -> impl Future<Output = Result<Vec<PermissionSummary>, EvalError>> + Send;
    /// The session that started `session`, if one did.
    fn parent(
        &self,
        session: SessionId,
    ) -> impl Future<Output = Result<Option<SessionId>, EvalError>> + Send;
    /// Answer one prompt.
    fn resolve(
        &self,
        permission_id: String,
        approve: bool,
    ) -> impl Future<Output = Result<(), EvalError>> + Send;
}

fn client_error(error: impl std::fmt::Display) -> EvalError {
    EvalError::Client(error.to_string())
}

impl PermissionDesk for BcodeClient {
    async fn waiting(&self) -> Result<Vec<PermissionSummary>, EvalError> {
        self.list_permissions().await.map_err(client_error)
    }

    async fn parent(&self, session: SessionId) -> Result<Option<SessionId>, EvalError> {
        self.session_summary(session)
            .await
            .map(|summary| summary.parent_id)
            .map_err(client_error)
    }

    async fn resolve(&self, permission_id: String, approve: bool) -> Result<(), EvalError> {
        self.resolve_permission(permission_id, approve)
            .await
            .map(|_| ())
            .map_err(client_error)
    }
}

/// The waiting prompts of `root` and of the sessions below it. A session whose parents cannot be
/// read does not count.
pub async fn own_permissions(
    desk: &impl PermissionDesk,
    root: SessionId,
) -> Result<Vec<PermissionSummary>, EvalError> {
    let mut known = BTreeMap::from([(root, true)]);
    let mut own = Vec::new();
    for permission in desk.waiting().await? {
        let session = permission.session_id;
        let is_own = match known.get(&session) {
            Some(is_own) => *is_own,
            None => is_below(desk, session, root).await,
        };
        known.insert(session, is_own);
        if is_own {
            own.push(permission);
        }
    }
    Ok(own)
}

async fn is_below(desk: &impl PermissionDesk, session: SessionId, root: SessionId) -> bool {
    let mut current = session;
    for _ in 0..MAX_DEPTH {
        match desk.parent(current).await {
            Ok(Some(parent)) if parent == root => return true,
            Ok(Some(parent)) => current = parent,
            Ok(None) | Err(_) => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EvalVariant, handle_eval_permissions};
    use std::sync::Mutex;

    /// A daemon with some sessions, each of which waits for one permission.
    struct Daemon {
        parents: BTreeMap<SessionId, Option<SessionId>>,
        answers: Mutex<BTreeMap<String, bool>>,
    }

    impl PermissionDesk for Daemon {
        fn waiting(
            &self,
        ) -> impl Future<Output = Result<Vec<PermissionSummary>, EvalError>> + Send {
            let prompts = self.parents.keys().map(|session| {
                let prompt = serde_json::json!({
                    "permission_id": session.to_string(), "session_id": session,
                    "tool_call_id": "call", "tool_name": "shell.run",
                    "arguments_json": "{}", "agent_id": "build",
                });
                Ok(serde_json::from_value(prompt)?)
            });
            std::future::ready(prompts.collect())
        }

        fn parent(
            &self,
            session: SessionId,
        ) -> impl Future<Output = Result<Option<SessionId>, EvalError>> + Send {
            std::future::ready(Ok(self.parents[&session]))
        }

        fn resolve(
            &self,
            permission_id: String,
            approve: bool,
        ) -> impl Future<Output = Result<(), EvalError>> + Send {
            self.answers
                .lock()
                .expect("answers")
                .insert(permission_id, approve);
            std::future::ready(Ok(()))
        }
    }

    fn variant(mode: &str) -> EvalVariant {
        serde_json::from_value(serde_json::json!({
            "id": "variant", "metadata": {"permission_mode": mode}
        }))
        .expect("variant")
    }

    #[tokio::test]
    async fn an_eval_answers_only_the_sessions_that_it_started() {
        let [root, child, grandchild, user, users_child] = [(); 5].map(|()| SessionId::new());
        let daemon = || Daemon {
            parents: BTreeMap::from([
                (root, None),
                (child, Some(root)),
                (grandchild, Some(child)),
                (user, None),
                (users_child, Some(user)),
            ]),
            answers: Mutex::default(),
        };
        let dir = tempfile::tempdir().expect("directory");
        for (mode, approve) in [("approve", true), ("deny", false)] {
            let daemon = daemon();
            handle_eval_permissions(&daemon, root, &variant(mode), dir.path())
                .await
                .expect("answered");
            let own = [root, child, grandchild].map(|session| (session.to_string(), approve));
            assert_eq!(
                *daemon.answers.lock().expect("answers"),
                BTreeMap::from(own),
                "{mode}"
            );
        }
        // Someone else's prompts do not fail a run either.
        let mut others = daemon();
        others
            .parents
            .retain(|session, _| [user, users_child].contains(session));
        for mode in ["fail", "approve"] {
            handle_eval_permissions(&others, root, &variant(mode), dir.path())
                .await
                .expect("nothing of its own waits");
        }
        assert_eq!(*others.answers.lock().expect("answers"), BTreeMap::new());
        let failed = handle_eval_permissions(&daemon(), root, &variant("fail"), dir.path()).await;
        assert!(failed.is_err());
    }
}
