//! What the running calls of external agents ask through Bcode's own tools.

use bcode_session_models::{ExecutionInteractionRoute, SessionId};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The running calls that external agents made through the managed tool bridge.
///
/// Such a call belongs to no turn of Bcode, so nothing else knows where its questions surface or
/// closes them when it ends.
#[derive(Debug, Default)]
pub struct BridgedCalls(Mutex<BTreeMap<(SessionId, String), BridgedCall>>);

#[derive(Debug)]
struct BridgedCall {
    route: Option<ExecutionInteractionRoute>,
    /// Exchanges whose resolution is not being recorded yet.
    open: BTreeSet<String>,
    generation: u64,
    suspended: bool,
}

impl BridgedCalls {
    fn calls(&self) -> MutexGuard<'_, BTreeMap<(SessionId, String), BridgedCall>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Note that a call starts, and in which other session its questions surface too.
    pub fn begin(
        &self,
        session_id: SessionId,
        invocation_id: &str,
        generation: u64,
        route: Option<ExecutionInteractionRoute>,
    ) {
        self.calls().insert(
            (session_id, invocation_id.to_owned()),
            BridgedCall {
                route,
                open: BTreeSet::new(),
                generation,
                suspended: false,
            },
        );
    }

    /// Whether this is a running call of an external agent.
    pub fn is_running(&self, session_id: SessionId, invocation_id: &str) -> bool {
        self.calls()
            .contains_key(&(session_id, invocation_id.to_owned()))
    }

    /// Where the questions of the call surface besides its own session.
    pub fn route(
        &self,
        session_id: SessionId,
        invocation_id: &str,
    ) -> Option<ExecutionInteractionRoute> {
        self.calls()
            .get(&(session_id, invocation_id.to_owned()))
            .and_then(|call| call.route.clone())
    }

    /// Note an exchange before its request is recorded.
    pub fn asks(&self, session_id: SessionId, invocation_id: &str, exchange_id: &str) {
        if let Some(call) = self
            .calls()
            .get_mut(&(session_id, invocation_id.to_owned()))
        {
            call.open.insert(exchange_id.to_owned());
        }
    }

    /// Note that the outcome of an exchange is being recorded, or that its request never was.
    pub fn settled(&self, session_id: SessionId, invocation_id: &str, exchange_id: &str) {
        if let Some(call) = self
            .calls()
            .get_mut(&(session_id, invocation_id.to_owned()))
        {
            call.open.remove(exchange_id);
        }
    }

    /// Withdraw the sole open exchange before shutdown revokes the grant.
    pub fn suspend(&self, session: SessionId, invocation: &str, exchange: &str) -> Option<u64> {
        let mut calls = self.calls();
        let call = calls.get_mut(&(session, invocation.to_owned()))?;
        if call.open.len() != 1 || !call.open.remove(exchange) {
            return None;
        }
        call.suspended = true;
        let generation = call.generation;
        drop(calls);
        Some(generation)
    }

    /// Whether shutdown already withdrew the waiting question.
    pub fn suspended(&self, session: SessionId, invocation: &str) -> bool {
        self.calls()
            .get(&(session, invocation.to_owned()))
            .is_some_and(|call| call.suspended)
    }

    /// Forget an ended call and return the exchanges it left open.
    pub fn end(&self, session_id: SessionId, invocation_id: &str) -> BTreeSet<String> {
        self.calls()
            .remove(&(session_id, invocation_id.to_owned()))
            .map_or_default(|call| call.open)
    }
}
