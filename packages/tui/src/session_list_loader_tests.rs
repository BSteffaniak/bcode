//! What a list that is open learns of its sessions, from a daemon that the tests play.

use super::*;
use bcode_session_models::{SessionActivityState, SessionCatalogStatus};
use std::future::ready;
use std::sync::Mutex;

/// What each session does, and every question about it.
#[derive(Default)]
struct Daemon {
    states: Mutex<BTreeMap<SessionId, SessionActivityState>>,
    watched: Mutex<Vec<Vec<SessionId>>>,
    asked: Mutex<Vec<Vec<SessionId>>>,
    /// Watches are refused until this many were asked for.
    refused: usize,
    /// How many deliveries a watch has before it ends.
    deliveries: usize,
}

impl Daemon {
    fn set(&self, id: SessionId, state: SessionActivityState) {
        self.states.lock().unwrap().insert(id, state);
    }

    fn entries(&self, ids: &[SessionId]) -> Vec<SessionGlanceEntry> {
        let states = self.states.lock().unwrap();
        (ids.iter())
            .map(|id| entry(*id, states.get(id).copied()))
            .collect()
    }
}

fn entry(id: SessionId, state: Option<SessionActivityState>) -> SessionGlanceEntry {
    let glance = serde_json::json!({
        "session_id": id,
        "parent_id": null,
        "title": null,
        "updated_at_ms": 0,
        "activity": {
            "session_id": id,
            "parent_id": null,
            "states": state.into_iter().collect::<Vec<_>>(),
        },
        "model": null,
        "usage": null,
        "preview": null,
        "children": bcode_session_models::SessionGlanceChildren::default(),
        "pending_interactions": 0,
        "coverage": bcode_session_models::SessionActivityCoverage::Complete,
        "issues": [],
    });
    SessionGlanceEntry {
        session_id: id,
        glance: Ok(serde_json::from_value(glance).unwrap()),
    }
}

impl Glances for Daemon {
    type Watch = (Vec<SessionId>, usize);

    fn watch(&self, ids: Vec<SessionId>) -> impl Future<Output = Option<Self::Watch>> + Send {
        let mut watched = self.watched.lock().unwrap();
        watched.push(ids.clone());
        ready((watched.len() > self.refused).then_some((ids, self.deliveries)))
    }

    fn next(
        &self,
        (ids, left): &mut Self::Watch,
    ) -> impl Future<Output = Option<Vec<SessionGlanceEntry>>> + Send {
        let is_open = *left > 0;
        *left = left.saturating_sub(1);
        ready(is_open.then(|| self.entries(ids)))
    }

    fn glance(
        &self,
        ids: Vec<SessionId>,
    ) -> impl Future<Output = Option<Vec<SessionGlanceEntry>>> + Send {
        self.asked.lock().unwrap().push(ids.clone());
        ready(Some(self.entries(&ids)))
    }
}

/// More sessions than are watched, of which the last is returned too.
fn listed(count: usize) -> (Vec<Listed>, SessionId) {
    let sessions: Vec<_> = (0..count)
        .map(|_| Listed {
            id: SessionId::new(),
            updated_at_ms: 1,
        })
        .collect();
    let last = sessions[count - 1].id;
    (sessions, last)
}

fn output() -> (Output, mpsc::Receiver<TuiEffectResult>) {
    let (sender, results) = mpsc::channel(8);
    let generation = 7;
    (Output { generation, sender }, results)
}

/// What the list says next about `id`.
async fn next_state(
    results: &mut mpsc::Receiver<TuiEffectResult>,
    id: SessionId,
) -> Option<&'static str> {
    loop {
        let TuiEffectResult::SessionPickerAdded {
            generation: 7,
            addition: SessionListAddition::Details(details),
        } = results.recv().await.expect("the list is open")
        else {
            panic!("expected details");
        };
        if let Some(details) = details.get(&id) {
            return details.state;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_watch_that_ended_is_opened_again_without_a_change_of_the_list() {
    let (sessions, id) = listed(1);
    let daemon = Daemon {
        refused: 1,
        deliveries: 1,
        ..Daemon::default()
    };
    daemon.set(id, SessionActivityState::Running);
    let (_shown, watched) = watch::channel(sessions);
    let (output, mut results) = output();
    let seen = async {
        assert_eq!(next_state(&mut results, id).await, Some("works"));
        daemon.set(id, SessionActivityState::Idle);
        assert_eq!(next_state(&mut results, id).await, Some("idle"));
    };
    tokio::select! {
        () = newest_details(&daemon, watched, &output) => panic!("the list is open"),
        () = seen => {}
    }
    assert!(daemon.watched.lock().unwrap().len() >= 3);
}

#[tokio::test(start_paused = true)]
async fn an_older_session_does_not_say_that_it_works_after_it_ended() {
    let (sessions, id) = listed(MAX_SESSION_GLANCE_BATCH + 2);
    let daemon = Daemon::default();
    daemon.set(id, SessionActivityState::Running);
    let (_shown, watched) = watch::channel(sessions);
    let (output, mut results) = output();
    let seen = async {
        assert_eq!(next_state(&mut results, id).await, Some("works"));
        daemon.set(id, SessionActivityState::Idle);
        assert_eq!(next_state(&mut results, id).await, Some("idle"));
        // Nothing more is asked of sessions at rest.
        tokio::time::sleep(LOOK_AGAIN * 10).await;
    };
    tokio::select! {
        () = older_details(&daemon, watched, &output) => panic!("the list is open"),
        () = seen => {}
    }
    let asked = daemon.asked.lock().unwrap();
    // The two that nobody watches, and then the busy one alone.
    assert_eq!(asked.iter().map(Vec::len).collect::<Vec<_>>(), [2, 1]);
    assert_eq!(asked[1], [id]);
}

#[tokio::test(start_paused = true)]
async fn an_older_session_that_changed_is_asked_for_again() {
    let (mut sessions, id) = listed(MAX_SESSION_GLANCE_BATCH + 2);
    let daemon = Daemon::default();
    daemon.set(id, SessionActivityState::Idle);
    let (shown, watched) = watch::channel(sessions.clone());
    let (output, mut results) = output();
    let seen = async {
        assert_eq!(next_state(&mut results, id).await, Some("idle"));
        daemon.set(id, SessionActivityState::PermissionWait);
        sessions.last_mut().unwrap().updated_at_ms = 2;
        shown.send_replace(sessions);
        assert_eq!(next_state(&mut results, id).await, Some("waits for you"));
        drop(shown);
        results
    };
    let ((), _results) = tokio::join!(older_details(&daemon, watched, &output), seen);
    assert_eq!(daemon.asked.lock().unwrap()[1], [id]);
}

fn summary(id: SessionId, directory: &str, updated_at_ms: u64) -> SessionSummary {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "name": null,
        "client_count": 0,
        "created_at_ms": 0,
        "updated_at_ms": updated_at_ms,
        "working_directory": directory,
    }))
    .unwrap()
}

fn foreign(external_session_id: &str) -> SessionSummary {
    SessionSummary {
        import: Some(bcode_session_models::SessionImportSummary {
            content_digest: None,
            source_id: "example".to_owned(),
            source_display_name: "Example Agent".to_owned(),
            external_session_id: external_session_id.to_owned(),
            imported_at_ms: 0,
        }),
        ..summary(SessionId::new(), "/work/web", 9)
    }
}

#[test]
fn details_are_read_first_for_what_is_seen_first() {
    let ids: Vec<_> = (0..4).map(|_| SessionId::new()).collect();
    let mut child = summary(ids[3], "/work/web", 9);
    child.parent_id = Some(ids[1]);
    let sessions = [
        summary(ids[0], "/elsewhere", 8),
        summary(ids[1], "/work/web", 1),
        child,
        // Another program has it, so that the daemon cannot tell what it does.
        foreign("one"),
        summary(ids[2], "/work/web", 2),
        summary(ids[2], "/work/web", 2),
    ];
    let project = Project::of(std::path::Path::new("/work/web"));
    let order: Vec<_> = (in_order(&sessions, &project).into_iter())
        .map(|session| session.id)
        .collect();
    assert_eq!(order, [ids[2], ids[1], ids[0], ids[3]]);
}

#[test]
fn sessions_of_other_programs_stay_while_they_are_looked_for_again() {
    let list = |status, sessions| bcode_client::SessionList {
        sessions,
        catalog_status: status,
        catalog_sources: Vec::new(),
        catalog_revision: 0,
    };
    let names = |catalog: &Catalog| -> BTreeSet<String> {
        (catalog.page().sessions.into_iter())
            .filter_map(|session| Some(session.import?.external_session_id))
            .collect()
    };
    let mut catalog = Catalog {
        status: SessionCatalogStatus::Loaded,
        ..Catalog::default()
    };
    catalog.read_foreign(list(
        SessionCatalogStatus::Loaded,
        vec![foreign("one"), foreign("two")],
    ));
    catalog.read_foreign(list(SessionCatalogStatus::Loading, vec![foreign("two")]));
    assert_eq!(names(&catalog), ["one", "two"].map(str::to_owned).into());
    assert_eq!(catalog.page().catalog_status, SessionCatalogStatus::Loading);
    catalog.read_foreign(list(SessionCatalogStatus::Loaded, vec![foreign("two")]));
    assert_eq!(names(&catalog), ["two".to_owned()].into());
    assert_eq!(catalog.page().catalog_status, SessionCatalogStatus::Loaded);
}
