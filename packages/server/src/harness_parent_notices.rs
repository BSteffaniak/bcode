//! Notices to a parent whose agent works in a harness.
//!
//! Such an agent takes one message at a time and is started for it, maybe with a process of its own.
//! What its children did is therefore collected while it works, and told with one message when it
//! comes to rest.
//!
//! The [reminder](super::child_outcome_reminders) of a child stays until the message that has its
//! notice left the parent's queue. It names that message before the message is queued, so that the
//! next daemon queues the same one again, which the queue then knows, instead of telling it twice.

use super::ServerState;
use super::child_outcome_notifications as notifications;
use super::child_outcome_reminders::{Held, News};
use super::session_notifications::{self, Delivery, SessionNotification};
use bcode_session_models::SessionId;

/// Remember `news`, which tells `parent` of `child`, until the parent can take it.
pub async fn hold(
    state: &ServerState,
    parent: SessionId,
    child: SessionId,
    news: News,
) -> Delivery {
    if !state.child_outcome_reminders.hold(child, news) {
        // Its parent gave it something else meanwhile.
        return Delivery::AlreadyDelivered;
    }
    Box::pin(flush(state, parent)).await;
    Delivery::Held
}

/// Give `parent` what is held for it, if its agent is at rest and nobody stopped it.
pub async fn flush(state: &ServerState, parent: SessionId) {
    let reminders = &state.child_outcome_reminders;
    if !reminders.has_news(parent) {
        return;
    }
    let _one_at_a_time = reminders.flushing().await;
    if let Some(backend) = state.managed_sessions.get() {
        let states = backend.native_session_states(parent);
        if backend.native_session_busy(parent)
            || (super::harness_wake::holds_back(state, parent, &states).await).is_some()
        {
            return;
        }
    }
    let root = notifications::root(state);
    let mut waits = false;
    for (key, members) in reminders.batches(parent) {
        waits |= deliver(state, parent, &key, &members).await;
    }
    if waits {
        return;
    }
    let mut members = reminders.unsent(parent);
    members.retain(|one| {
        let seen = (state.observed_child_outcomes).contains(parent, &one.news.key);
        if seen {
            reminders.told(root.as_deref(), one);
        }
        !seen
    });
    let mut size = 0;
    let fitting = members.iter().take_while(|one| {
        size += one.news.text.len() + SEPARATOR.len();
        size <= session_notifications::MAX_TEXT_BYTES && one.producer == members[0].producer
    });
    let count = fitting.count();
    members.truncate(count);
    let key = match &members[..] {
        [] => return,
        [one] => one.news.key.clone(),
        several => {
            let keys: Vec<_> = several.iter().map(|one| one.news.key.as_str()).collect();
            session_notifications::digest("children", &keys.join("\n"))
        }
    };
    reminders.batch(root.as_deref(), &members, &key);
    deliver(state, parent, &key, &members).await;
}

const SEPARATOR: &str = "\n\n";

/// Queue the message `key` with the news of `members` once. Whether it still waits in the queue, or
/// could not be queued yet.
async fn deliver(state: &ServerState, parent: SessionId, key: &str, members: &[Held]) -> bool {
    let reminders = &state.child_outcome_reminders;
    let [first, ..] = members else {
        return false;
    };
    let id = session_notifications::submission_id(&first.producer, key);
    let delivery = if members.iter().all(|one| one.queued) {
        super::harness_wake::is_queued(state, parent, &id)
            .await
            .map(|queued| {
                if queued {
                    super::harness_wake::wake(state, parent);
                    Delivery::FollowUp
                } else {
                    Delivery::AlreadyDelivered
                }
            })
    } else {
        let texts: Vec<_> = members.iter().map(|one| one.news.text.as_str()).collect();
        let notification = SessionNotification {
            producer: first.producer.clone(),
            idempotency_key: key.to_owned(),
            text: texts.join(SEPARATOR),
            display_label: first.news.label.clone(),
        };
        Box::pin(session_notifications::deliver(state, parent, notification)).await
    };
    match delivery {
        Ok(Delivery::AlreadyDelivered) => {
            let root = notifications::root(state);
            for one in members {
                reminders.told(root.as_deref(), one);
            }
            false
        }
        Ok(_) => {
            for one in members {
                reminders.queued(one);
            }
            true
        }
        Err(reason) => {
            tracing::warn!(%parent, reason, "a parent could not be told about its children yet");
            for one in members {
                reminders.again(one.child, true);
            }
            true
        }
    }
}

/// `parent` saw what the notice `key` of `child` tells, so that it needs no message about that.
pub async fn observed(state: &ServerState, parent: SessionId, child: SessionId, key: &str) {
    let reminders = &state.child_outcome_reminders;
    let Some(seen) = reminders.seen(child, key) else {
        return;
    };
    let Some(batch) = &seen.batch else {
        return reminders.told(notifications::root(state).as_deref(), &seen);
    };
    let batches = reminders.batches(parent);
    let all = batches.iter().find(|(key, _)| key == batch);
    if let Some((_, members)) = all
        && (members.iter())
            .all(|one| (state.observed_child_outcomes).contains(parent, &one.news.key))
        && let Err(reason) =
            session_notifications::withdraw(state, parent, &seen.producer, batch).await
    {
        tracing::warn!(%parent, reason, "a message about children that their parent saw was not withdrawn");
    }
}

/// Whether children of `session` still work, or it is about to be told of them, so that it goes on
/// although its agent rests. One that waits for an answer, as `session` knows, does not count.
pub async fn is_not_finished(state: &ServerState, session: SessionId) -> bool {
    if state.harness_wakes.sessions().contains(&session) {
        return true;
    }
    for child in state.child_outcome_reminders.at_work(session) {
        let requests = notifications::requests(state, child).await;
        if requests.is_empty() || !(state.child_outcome_reminders).knows(child, &requests) {
            return true;
        }
    }
    false
}
