//! Edits that the permission mode accepts, until Bcode's rules have judged them.
//!
//! "Accept edits" answers for the user, not for the rules. Each file of an edit goes to the host as
//! a native call, and only an edit of which no rule denies a file is allowed.
use crate::session::{Asked, Request};
use bcode_harness_models::{
    HarnessNativeCall, HarnessNativeVerdict, HarnessNativeVerdictKind, MAX_HARNESS_ID_BYTES,
    MAX_HARNESS_NATIVE_CALL_BYTES, MAX_HARNESS_NATIVE_CALLS,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// Tool name of an edit in the manifest's `[[native_tools]]`.
const EDIT: &str = "edit";
/// Said to the agent if the host gives no reason.
const DENIED: &str = "the conversation's agent permission rules do not allow it";

struct Held {
    request: Request,
    /// The files that are not judged yet, by call ID.
    calls: BTreeMap<String, HarnessNativeCall>,
    /// A file could not be judged for certain.
    unjudged: bool,
}

/// The edits that wait, by the ID of their request.
#[derive(Default)]
pub struct Edits {
    held: BTreeMap<String, Held>,
    /// Calls that a page carried since the host's last request.
    offered: BTreeSet<String>,
}

impl Edits {
    /// Keep `request` until all its files are judged.
    ///
    /// # Errors
    /// * Gives the request back if it is no edit that fits in one page. The user has to be asked.
    pub fn hold(&mut self, request: Request) -> Result<(), Box<Request>> {
        let id = &request.interaction.request_id;
        let calls: BTreeMap<_, _> = match &request.asked {
            Asked::Permission { resources, .. } => resources.iter().enumerate(),
            Asked::Form(_) => return Err(Box::new(request)),
        }
        .map(|(index, path)| {
            let call = HarnessNativeCall {
                call_id: format!("{id}-{index}"),
                tool_name: EDIT.to_owned(),
                input_json: json!({ "path": path }).to_string(),
            };
            (call.call_id.clone(), call)
        })
        .collect();
        let fits = !calls.is_empty()
            && calls.len() <= MAX_HARNESS_NATIVE_CALLS
            && calls.keys().all(|id| id.len() <= MAX_HARNESS_ID_BYTES)
            && calls.values().map(size).sum::<usize>() <= MAX_HARNESS_NATIVE_CALL_BYTES;
        if !fits {
            return Err(Box::new(request));
        }
        let held = Held {
            calls,
            unjudged: false,
            request,
        };
        self.held
            .insert(held.request.interaction.request_id.clone(), held);
        Ok(())
    }

    fn calls(&self) -> impl Iterator<Item = &HarnessNativeCall> {
        self.held.values().flat_map(|held| held.calls.values())
    }

    /// Whether a call waits that no page carried since the host's last request.
    pub fn unoffered(&self) -> bool {
        self.calls()
            .any(|call| !self.offered.contains(&call.call_id))
    }

    /// The calls for the next page, as many as fit.
    pub fn offer(&mut self) -> Vec<HarnessNativeCall> {
        let mut room = MAX_HARNESS_NATIVE_CALL_BYTES;
        let calls: Vec<HarnessNativeCall> = self
            .calls()
            .map_while(|call| {
                room = room.checked_sub(size(call))?;
                Some(call.clone())
            })
            .take(MAX_HARNESS_NATIVE_CALLS)
            .collect();
        self.offered
            .extend(calls.iter().map(|call| call.call_id.clone()));
        calls
    }

    /// Take the verdicts that the host's next request brings. Returns the edits that are decided:
    /// without a reason the edit is allowed. A call without a verdict is offered again.
    pub fn judge(&mut self, verdicts: &[HarnessNativeVerdict]) -> Vec<(Request, Option<String>)> {
        self.offered.clear();
        let mut denied = BTreeMap::new();
        for verdict in verdicts {
            for (id, held) in &mut self.held {
                if held.calls.remove(&verdict.call_id).is_none() {
                    continue;
                }
                match verdict.decision {
                    HarnessNativeVerdictKind::Pass => {}
                    HarnessNativeVerdictKind::Ask => held.unjudged = true,
                    HarnessNativeVerdictKind::Deny => {
                        let reason = verdict.reason.clone();
                        denied.insert(id.clone(), reason.unwrap_or_else(|| DENIED.to_owned()));
                    }
                }
            }
        }
        self.take(|id, held| denied.contains_key(id) || held.calls.is_empty() && !held.unjudged)
            .into_iter()
            .map(|request| {
                let reason = denied.remove(&request.interaction.request_id);
                (request, reason)
            })
            .collect()
    }

    /// Take the edits that no rule denies, but that the rules cannot judge for certain.
    pub fn take_unjudged(&mut self) -> Vec<Request> {
        self.take(|_, held| held.calls.is_empty() && held.unjudged)
    }

    /// Take every edit.
    pub fn take_all(&mut self) -> Vec<Request> {
        self.take(|_, _| true)
    }

    /// Forget the edits that are `over`.
    pub fn forget(&mut self, over: impl Fn(&Request) -> bool) {
        self.held.retain(|_, held| !over(&held.request));
    }

    fn take(&mut self, wanted: impl Fn(&str, &Held) -> bool) -> Vec<Request> {
        self.held
            .extract_if(.., |id, held| wanted(id, held))
            .map(|(_, held)| held.request)
            .collect()
    }
}

/// The bytes that `call` takes in a page, where its input is escaped once more.
fn size(call: &HarnessNativeCall) -> usize {
    serde_json::to_vec(call).map_or(usize::MAX / MAX_HARNESS_NATIVE_CALLS, |encoded| {
        encoded.len()
    })
}
