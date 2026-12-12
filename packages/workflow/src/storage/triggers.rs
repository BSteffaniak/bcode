//! Backend-independent rules for trigger cursors and binding leases.
//!
//! A binding lease follows the run lease's rules: an owner acquires it by storing `epoch + 1`,
//! allowed when the binding is unowned, released, expired, or held by the same owner. A cursor
//! advance must carry the stored revision plus one and, when it names a lease, the binding's
//! current lease, so a writer that lost the binding can neither admit runs for it nor move its
//! cursor.

use bcode_workflow_models::{Lease, LeaseState, OwnerId, Timestamp};

use super::apply::Txn;
use super::{AdvanceOutcome, LeaseOutcome, StorageResult, TriggerAdvance};
use crate::error::Refusal;

fn current(state: Option<&LeaseState>) -> Option<Lease> {
    state.filter(|state| !state.released).map(LeaseState::token)
}

fn holds(state: Option<&LeaseState>, lease: &Lease) -> bool {
    state.is_some_and(|state| {
        !state.released && state.owner == lease.owner && state.epoch == lease.epoch
    })
}

/// Check and store a cursor advance. Returns the refusal instead when it is fenced off.
pub async fn advance<T: Txn + ?Sized>(
    txn: &mut T,
    advance: &TriggerAdvance,
) -> StorageResult<Result<(), Refusal>> {
    let binding = advance.cursor.binding.as_str();
    if let Some(lease) = &advance.lease {
        let state = txn.trigger_lease(binding).await?;
        if !holds(state.as_ref(), lease) {
            return Ok(Err(Refusal::StaleLease {
                current: current(state.as_ref()),
            }));
        }
    }
    let stored = txn.trigger_cursor(binding).await?;
    let expected = stored.as_ref().map_or(1, |cursor| cursor.revision + 1);
    if advance.cursor.revision != expected {
        return Ok(Err(Refusal::Conflict(format!(
            "trigger cursor {binding} is at revision {}",
            expected - 1
        ))));
    }
    txn.put_trigger_cursor(&advance.cursor, stored.is_none())
        .await?;
    Ok(Ok(()))
}

/// Advance a cursor on its own.
pub async fn advance_alone<T: Txn + ?Sized>(
    txn: &mut T,
    request: &TriggerAdvance,
) -> StorageResult<AdvanceOutcome> {
    Ok(match advance(txn, request).await? {
        Ok(()) => AdvanceOutcome::Advanced,
        Err(refusal) => AdvanceOutcome::Refused(refusal),
    })
}

/// Acquire a binding's lease.
pub async fn acquire<T: Txn + ?Sized>(
    txn: &mut T,
    binding: &str,
    owner: &OwnerId,
    now: Timestamp,
    ttl_ms: u64,
) -> StorageResult<LeaseOutcome> {
    let state = txn.trigger_lease(binding).await?;
    let epoch = match &state {
        None => 1,
        Some(state) if state.is_available(now) || state.owner == *owner => state.epoch + 1,
        Some(state) => {
            return Ok(LeaseOutcome::Refused(Refusal::LeaseBusy {
                holder: state.token(),
            }));
        }
    };
    let next = LeaseState {
        owner: owner.clone(),
        epoch,
        heartbeat_at: now,
        ttl_ms,
        released: false,
    };
    txn.put_trigger_lease(binding, &next, state.is_none())
        .await?;
    Ok(LeaseOutcome::Held(next.token()))
}

/// Renew or release a binding's lease.
pub async fn touch<T: Txn + ?Sized>(
    txn: &mut T,
    binding: &str,
    lease: &Lease,
    now: Timestamp,
    release: bool,
) -> StorageResult<LeaseOutcome> {
    let state = txn.trigger_lease(binding).await?;
    let Some(mut next) = state.clone().filter(|_| holds(state.as_ref(), lease)) else {
        return Ok(LeaseOutcome::Refused(Refusal::StaleLease {
            current: current(state.as_ref()),
        }));
    };
    if release {
        next.released = true;
    } else {
        next.heartbeat_at = now;
    }
    txn.put_trigger_lease(binding, &next, false).await?;
    Ok(LeaseOutcome::Held(lease.clone()))
}
