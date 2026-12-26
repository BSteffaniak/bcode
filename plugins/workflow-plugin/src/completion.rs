//! Completion of `/workflows <target>` in bcode's composer.
//!
//! [`TargetContributor`] is the local grammar: it activates while the cursor is in the one
//! argument of `/workflows`, without IO. The search runs in the daemon through
//! `composer/v1` ([`search`]) and offers what the argument can name: catalog entries,
//! the workflows of recent runs, and recent run ids.
//!
//! The catalog is the one seen from the composer's workspace. A search request names no
//! workspace; the host resolves the invocation's canonical workspace when asked through
//! `workspace-access/v1` ([`workspace`]). When it cannot, only the catalog every
//! workspace shares (configured, user and plugin sources) is offered.

use bcode_plugin_sdk::composer::{
    ComposerActivation, ComposerCandidate, ComposerContinuation, ComposerDocument, ComposerEdit,
    ComposerSearchRequest, ComposerSnapshot, ComposerSnapshotState, ComposerTextRange,
    PluginComposerContributor, PluginComposerRegistry,
};
use std::path::PathBuf;

use bcode_plugin_sdk::workspace_access::WorkspaceAccessRequest;
use bcode_plugin_sdk::{NativeServiceContext, ServiceBridgeRequest, ServiceBridgeResponse};
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};
use bcode_workflow_plugin_models::contract::client as endpoint;
use bcode_workflow_plugin_models::{CatalogRequest, ListRunsRequest};

use crate::host::WorkflowHost;

/// The activation kind of [`TargetContributor`], as the manifest declares it.
pub const ACTIVATION_KIND: &str = "bcode.workflow.target";

/// The manifest's composer contribution id.
pub const CONTRIBUTION_ID: &str = "targets";

/// The command the grammar completes.
const COMMAND: &str = "/workflows";

/// Recent runs offered at most.
const RECENT_RUNS: u32 = 20;

/// The `/workflows <target>` grammar.
#[derive(Debug, Default)]
pub struct TargetContributor;

impl PluginComposerContributor for TargetContributor {
    fn kind(&self) -> &'static str {
        ACTIVATION_KIND
    }

    fn activate(&self, document: &ComposerDocument) -> Option<ComposerActivation> {
        document.validate().ok()?;
        if !document.allows_activation() {
            return None;
        }
        activate(&document.text, document.cursor)
    }
}

/// The argument of `/workflows` under `cursor` in `text`: the command must start the text and
/// be followed by a space or tab, and the cursor, a byte offset, must be in its first argument.
///
/// # Panics
///
/// * When `cursor` falls inside a character of that argument.
#[must_use]
pub fn activate(text: &str, cursor: usize) -> Option<ComposerActivation> {
    let rest = text.strip_prefix(COMMAND)?;
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    let start = text.len() - rest.trim_start_matches([' ', '\t']).len();
    let argument = &text[start..];
    let end = start + argument.find(char::is_whitespace).unwrap_or(argument.len());
    if !(start..=end).contains(&cursor) {
        return None;
    }
    Some(ComposerActivation {
        range: ComposerTextRange { start, end },
        query: text[start..cursor].to_owned(),
    })
}

/// A completion offer before it is matched.
struct Offer {
    label: String,
    detail: String,
}

/// The canonical workspace of the invocation `context` serves, as its host resolves and
/// authorizes it; `None` when the host does not say.
#[must_use]
pub fn workspace(context: &NativeServiceContext) -> Option<PathBuf> {
    use bcode_plugin_sdk::workspace_access::{self, contract::client::AuthorizeEndpoint};
    let (operation, payload) =
        workspace_access::bridge_call::<AuthorizeEndpoint>(WorkspaceAccessRequest {
            directory: String::new(),
            recursive: false,
            include_hidden: false,
        });
    let request = ServiceBridgeRequest::InvokeService(ToolInvocationServiceRequest {
        invocation_id: String::new(),
        request_id: "workflow-targets-workspace".into(),
        route_id: None,
        interface_id: workspace_access::contract::INTERFACE_ID_STR.into(),
        operation,
        payload,
    });
    match context.bridge.request(&request) {
        Ok(ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Responded {
            payload,
        })) => workspace_access::read_grant::<AuthorizeEndpoint>(payload)
            .map(|grant| grant.workspace_root)
            .filter(|root| root.is_absolute()),
        _ => None,
    }
}

/// Answer a search for `request` from `host`'s catalog seen from `workspace` and its run
/// list.
///
/// Without a host the answer is an error state, which leaves ordinary input
/// untouched; a catalog or run list that cannot be read offers nothing.
pub async fn search(
    host: Option<&WorkflowHost>,
    workspace: Option<PathBuf>,
    request: &ComposerSearchRequest,
) -> ComposerSnapshot {
    let mut snapshot = ComposerSnapshot {
        request_id: request.request_id.clone(),
        document_id: request.document.document_id.clone(),
        revision: request.document.revision,
        state: ComposerSnapshotState::Ready,
        candidates: Vec::new(),
        interaction_state: request.interaction_state.clone(),
        presentation: None,
        incomplete: false,
    };
    let Some(host) = host else {
        snapshot.state = ComposerSnapshotState::Error {
            code: "unavailable".into(),
        };
        return snapshot;
    };
    let offers = offers(host, workspace).await;
    // A name that needs quotes is inserted with them; what is typed after a quote is the name.
    let query = request.activation.query.trim_start_matches(['"', '\'']);
    let query = query.to_lowercase();
    let range = request.activation.range;
    let expected = request
        .document
        .text
        .get(range.start..range.end)
        .unwrap_or_default()
        .to_owned();
    let mut matched: Vec<(usize, Offer)> = offers
        .into_iter()
        .filter_map(|offer| {
            let position = offer.label.to_lowercase().find(&query)?;
            Some((position, offer))
        })
        .collect();
    // Prefix matches first, then the order offered (catalog, recent workflows, runs).
    matched.sort_by_key(|(position, _)| usize::from(*position != 0));
    let total = matched.len();
    for (index, (position, offer)) in matched.into_iter().take(request.max_results).enumerate() {
        // Byte ranges into the label hold only where lowercasing kept its bytes.
        let matched_ranges = if query.is_empty() || !offer.label.is_ascii() {
            Vec::new()
        } else {
            vec![ComposerTextRange {
                start: position,
                end: position + query.len(),
            }]
        };
        let replacement = bcode_command::arguments::typed_value(&offer.label).into_owned();
        snapshot.candidates.push(ComposerCandidate {
            id: format!("target-{index}"),
            matched_ranges,
            next_interaction_state: None,
            detail: Some(offer.detail),
            edit: ComposerEdit {
                document_id: request.document.document_id.clone(),
                revision: request.document.revision,
                range,
                expected_text: expected.clone(),
                cursor: range.start + replacement.len(),
                replacement,
            },
            continuation: ComposerContinuation::Finish,
            label: offer.label,
        });
    }
    if total > snapshot.candidates.len() {
        snapshot.state = ComposerSnapshotState::Truncated;
        snapshot.incomplete = true;
    }
    snapshot
}

/// Everything the argument can name, catalog entries first.
async fn offers(host: &WorkflowHost, workspace: Option<PathBuf>) -> Vec<Offer> {
    let mut offers: Vec<Offer> = Vec::new();
    let catalog = host
        .call::<endpoint::CatalogEndpoint>(endpoint::CatalogRequest {
            request: CatalogRequest {
                workspace: workspace.map(|path| path.to_string_lossy().into_owned()),
            },
        })
        .await
        .ok();
    if let Some(catalog) = catalog {
        for entry in catalog.snapshot.entries() {
            offers.push(Offer {
                label: entry.name.clone(),
                detail: entry.description().map_or_else(
                    || "workflow".to_owned(),
                    |text| format!("workflow · {text}"),
                ),
            });
        }
    }
    let runs = host
        .call::<endpoint::ListRunsEndpoint>(endpoint::ListRunsRequest {
            request: ListRunsRequest {
                status: None,
                limit: Some(RECENT_RUNS),
                before: None,
            },
        })
        .await
        .ok();
    if let Some(runs) = runs {
        for run in &runs.list.runs {
            let name = &run.definition.name;
            if !offers.iter().any(|offer| &offer.label == name) {
                offers.push(Offer {
                    label: name.clone(),
                    detail: "workflow · ran recently".to_owned(),
                });
            }
        }
        for run in runs.list.runs {
            offers.push(Offer {
                label: run.run_id.to_string(),
                detail: format!("run of {} · {}", run.definition.name, run.status.as_str()),
            });
        }
    }
    offers
}

/// The composer grammar this plugin registers while it is enabled.
///
/// # Panics
///
/// Never: one valid contributor goes into a fresh registry.
#[must_use]
pub fn composer_registry() -> PluginComposerRegistry {
    let mut registry = PluginComposerRegistry::default();
    registry
        .register(Box::new(TargetContributor))
        .expect("one valid contributor in a fresh registry");
    registry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_argument_of_workflows_activates() {
        let activation = activate("/workflows rev", 14).expect("in the argument");
        assert_eq!(activation.range, ComposerTextRange { start: 11, end: 14 });
        assert_eq!(activation.query, "rev");
        let empty = activate("/workflows ", 11).expect("an empty argument");
        assert_eq!(empty.range, ComposerTextRange { start: 11, end: 11 });
        assert_eq!(empty.query, "");
        let middle = activate("/workflows review", 13).expect("inside the word");
        assert_eq!(middle.range, ComposerTextRange { start: 11, end: 17 });
        assert_eq!(middle.query, "re");

        assert!(activate("/workflows", 10).is_none(), "no argument yet");
        assert!(activate("/workflowsx a", 13).is_none());
        assert!(
            activate("/workflows review more", 22).is_none(),
            "second word"
        );
        assert!(activate("/workflows review", 4).is_none(), "in the command");
        assert!(activate("say /workflows a", 16).is_none());
    }
}
