//! Worktree contributions to the Atlas plane (`bcode.atlas/v1`).
//!
//! * Each Git worktree of a repository the plane shows becomes a node in that repository's
//!   zone, titled by its branch.
//! * A "Worktrees" view preset groups sessions by project, then worktree.
//! * Session panels running inside a Bcode-managed worktree carry a badge naming it.
//!
//! Changes are pushed: the host's notification watch is served from the plugin's
//! [`AtlasWatch`] feed, which a bounded filesystem watcher on the listed repositories' Git
//! metadata bumps (see [`crate::atlas_watch`]).
//!
//! Everything here is display data: listing is read-only and bounded, and disabling the
//! plugin simply removes these contributions from Atlas.

use std::collections::BTreeSet;
use std::hash::{Hash, Hasher};
use std::path::{Component, Path, PathBuf};

use bcode_atlas_models::plugin::{
    ATLAS_PLUGIN_CONTRACT_VERSION, ATLAS_PLUGIN_INTERFACE_ID, AtlasBadge, AtlasContributions,
    DecorateRequest, DecorateResponse, ListNodesRequest, MAX_NODE_PAGE, NodeKindDeclaration,
    NodePage, NodeParent, NodePresentation, NodeScope, OP_DECORATE, OP_DESCRIBE, OP_LIST_NODES,
    PanelDecoration, PluginNode, ViewPreset,
};
use bcode_atlas_models::{GroupingStrategy, ViewSettings};
use bcode_plugin_models::tui_visual::{SerializedTuiStyleRole, SerializedTuiToolPresentation};
use bcode_plugin_sdk::notifications::OP_WATCH_NOTIFICATIONS;
use bcode_plugin_sdk::prelude::*;
use bcode_worktree_models::WorktreeInfo;

use crate::atlas_watch::AtlasWatch;

/// Repositories listed per request; further scope directories are ignored.
const MAX_REPOSITORIES: usize = 16;
/// Worktree nodes contributed in total.
const MAX_NODES: usize = 256;
/// Node kind of a worktree.
const WORKTREE_KIND: &str = "worktree";
/// Directory components that mark a Bcode-managed worktree: `<repo>/.bcode/worktrees/<name>`.
const MANAGED_MARKER: [&str; 2] = [".bcode", "worktrees"];

/// Whether `request` targets the Atlas interface.
pub fn is_atlas_request(request: &ServiceRequest) -> bool {
    request.interface_id == ATLAS_PLUGIN_INTERFACE_ID
}

/// Serve one Atlas operation. The notification watch blocks for as long as the host keeps it
/// open.
pub fn invoke_atlas_service(watch: &AtlasWatch, context: &NativeServiceContext) -> ServiceResponse {
    let request = &context.request;
    let response = match request.operation.as_str() {
        OP_WATCH_NOTIFICATIONS => return watch.feed().serve(context),
        OP_DESCRIBE => ServiceResponse::json(&contributions()),
        OP_LIST_NODES => match request.payload_json::<ListNodesRequest>() {
            Ok(request) => ServiceResponse::json(&list_nodes(&request, |directory| {
                let listed = list_repository(directory);
                if let Some((root, _)) = &listed {
                    // Watch before the listing is answered, so no change can fall between.
                    watch.register(root);
                }
                listed
            })),
            Err(error) => return invalid(&error),
        },
        OP_DECORATE => match request.payload_json::<DecorateRequest>() {
            Ok(request) => ServiceResponse::json(&decorate(&request)),
            Err(error) => return invalid(&error),
        },
        _ => {
            return ServiceResponse::error(
                "unsupported_operation",
                "unsupported worktree atlas operation",
            );
        }
    };
    response.unwrap_or_else(|_| {
        ServiceResponse::error("encode_failed", "worktree atlas response failed to encode")
    })
}

fn invalid(error: &serde_json::Error) -> ServiceResponse {
    ServiceResponse::error("invalid_request", error.to_string())
}

fn contributions() -> AtlasContributions {
    AtlasContributions {
        node_kinds: vec![NodeKindDeclaration {
            kind: WORKTREE_KIND.to_owned(),
            label: "Worktree".to_owned(),
            description: Some("A Git worktree of a repository on the plane".to_owned()),
            visual: None,
        }],
        groupers: Vec::new(),
        view_presets: vec![ViewPreset {
            id: "worktrees".to_owned(),
            label: "Worktrees".to_owned(),
            description: Some("Sessions grouped by project, then by worktree".to_owned()),
            settings: ViewSettings {
                grouping: vec![GroupingStrategy::Project, GroupingStrategy::Worktree],
                ..ViewSettings::default()
            },
        }],
        decorations: true,
        ..AtlasContributions::new()
    }
}

/// The worktrees of the repository containing `directory`, or `None` outside a repository.
fn list_repository(directory: &Path) -> Option<(PathBuf, Vec<WorktreeInfo>)> {
    let listed = bcode_worktree::list_worktrees(directory).ok()?;
    Some((listed.repo_root, listed.worktrees))
}

/// Every worktree node of the repositories in `scope`, sorted by key and bounded.
fn worktree_nodes(
    scope: &NodeScope,
    list: impl Fn(&Path) -> Option<(PathBuf, Vec<WorktreeInfo>)>,
) -> Vec<PluginNode> {
    let mut repositories = BTreeSet::new();
    let mut nodes = Vec::new();
    for directory in &scope.working_directories {
        if repositories.len() == MAX_REPOSITORIES {
            break;
        }
        // A managed worktree resolves to the same repository as its root; skip repeats early.
        if repositories.contains(&managed_root(directory).unwrap_or_else(|| directory.clone())) {
            continue;
        }
        let Some((root, worktrees)) = list(directory) else {
            continue;
        };
        if !repositories.insert(root) {
            continue;
        }
        nodes.extend(worktrees.iter().map(worktree_node));
    }
    nodes.sort_by(|left, right| left.key.cmp(&right.key));
    nodes.dedup_by(|left, right| left.key == right.key);
    nodes.truncate(MAX_NODES);
    nodes
}

fn worktree_node(worktree: &WorktreeInfo) -> PluginNode {
    let name = worktree.path.file_name().map_or_else(
        || display(&worktree.path),
        |name| name.to_string_lossy().into_owned(),
    );
    let title = worktree.branch.clone().unwrap_or_else(|| name.clone());
    let status = if worktree.is_main {
        AtlasBadge::new("main", Some(SerializedTuiStyleRole::Info))
    } else if worktree.branch.is_none() {
        AtlasBadge::new("detached", Some(SerializedTuiStyleRole::Warning))
    } else {
        AtlasBadge::new("worktree", Some(SerializedTuiStyleRole::Accent))
    };
    let summary = match (&worktree.branch, &worktree.commit) {
        (Some(branch), Some(commit)) => Some(format!("{branch} at {commit}")),
        (None, Some(commit)) => Some(format!("detached at {commit}")),
        (Some(branch), None) => Some(branch.clone()),
        (None, None) => None,
    };
    PluginNode {
        key: format!("worktree:{}", worktree.path.display()),
        kind: WORKTREE_KIND.to_owned(),
        parent: NodeParent::Zone {
            working_directory: Some(worktree.path.clone()),
            created_at_ms: None,
        },
        presentation: NodePresentation {
            title,
            status: Some(status),
            badges: Vec::new(),
            body: SerializedTuiToolPresentation {
                summary,
                target: Some(display(&worktree.path)),
                sections: Vec::new(),
            },
        },
        activation: None,
        visual: None,
    }
}

fn display(path: &Path) -> String {
    path.display().to_string()
}

fn list_nodes(
    request: &ListNodesRequest,
    list: impl Fn(&Path) -> Option<(PathBuf, Vec<WorktreeInfo>)>,
) -> NodePage {
    let nodes = worktree_nodes(&request.scope, list);
    let revision = revision(&nodes);
    let start = request
        .cursor
        .as_deref()
        .and_then(|cursor| cursor.parse::<usize>().ok())
        .unwrap_or(0)
        .min(nodes.len());
    let limit = usize::try_from(request.limit)
        .unwrap_or(MAX_NODE_PAGE)
        .clamp(1, MAX_NODE_PAGE);
    let end = start.saturating_add(limit).min(nodes.len());
    NodePage {
        contract_version: ATLAS_PLUGIN_CONTRACT_VERSION,
        nodes: nodes[start..end].to_vec(),
        next_cursor: (end < nodes.len()).then(|| end.to_string()),
        revision,
    }
}

/// A revision derived from the listed nodes, so it changes exactly when they do.
fn revision(nodes: &[PluginNode]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for node in nodes {
        node.key.hash(&mut hasher);
        node.presentation.title.hash(&mut hasher);
        node.presentation.body.summary.hash(&mut hasher);
    }
    hasher.finish()
}

/// The repository root and worktree name of a `<repo>/.bcode/worktrees/<name>` checkout.
fn managed_worktree(directory: &Path) -> Option<(PathBuf, String)> {
    let components: Vec<Component<'_>> = directory.components().collect();
    components
        .windows(3)
        .enumerate()
        .find_map(|(index, window)| {
            let marker = [&window[0], &window[1]]
                .map(|component| component.as_os_str().to_string_lossy().into_owned());
            (marker == MANAGED_MARKER).then(|| {
                (
                    components[..index].iter().collect(),
                    window[2].as_os_str().to_string_lossy().into_owned(),
                )
            })
        })
}

fn managed_root(directory: &Path) -> Option<PathBuf> {
    managed_worktree(directory).map(|(root, _)| root)
}

fn decorate(request: &DecorateRequest) -> DecorateResponse {
    let decorations = request
        .subjects
        .iter()
        .filter_map(|subject| {
            let (_, name) = managed_worktree(&subject.working_directory)?;
            Some(PanelDecoration {
                session_id: subject.session_id,
                badges: vec![AtlasBadge {
                    label: format!("⎇ {name}"),
                    role: Some(SerializedTuiStyleRole::Accent),
                    detail: Some(display(&subject.working_directory)),
                }],
                status: Some(format!("In worktree {name}")),
            })
        })
        .collect();
    DecorateResponse {
        contract_version: ATLAS_PLUGIN_CONTRACT_VERSION,
        decorations,
    }
}

#[cfg(test)]
mod tests {
    use bcode_atlas_models::plugin::SessionSubject;
    use bcode_session_models::SessionId;

    use super::*;

    fn info(path: &str, main: bool, branch: Option<&str>) -> WorktreeInfo {
        WorktreeInfo {
            path: path.into(),
            is_main: main,
            branch: branch.map(str::to_owned),
            commit: Some("abc1234".into()),
        }
    }

    fn fake_list(directory: &Path) -> Option<(PathBuf, Vec<WorktreeInfo>)> {
        directory.starts_with("/repo").then(|| {
            (
                PathBuf::from("/repo"),
                vec![
                    info("/repo", true, Some("main")),
                    info("/repo/.bcode/worktrees/auth", false, Some("feature/auth")),
                    info("/repo/.bcode/worktrees/spike", false, None),
                ],
            )
        })
    }

    fn scope(directories: &[&str]) -> NodeScope {
        NodeScope {
            working_directories: directories.iter().map(PathBuf::from).collect(),
            sessions: Vec::new(),
        }
    }

    #[test]
    fn description_is_valid() {
        let mut described = contributions();
        described.normalize();
        described.validate().unwrap();
    }

    #[test]
    fn worktrees_become_valid_zone_nodes_once_per_repository() {
        let described = contributions();
        let nodes = worktree_nodes(
            &scope(&["/elsewhere", "/repo", "/repo/.bcode/worktrees/auth"]),
            fake_list,
        );
        assert_eq!(nodes.len(), 3);
        for node in &nodes {
            node.validate(&described).unwrap();
        }
        let auth = nodes
            .iter()
            .find(|node| node.key.ends_with("auth"))
            .unwrap();
        assert_eq!(auth.presentation.title, "feature/auth");
        assert_eq!(
            auth.parent,
            NodeParent::Zone {
                working_directory: Some("/repo/.bcode/worktrees/auth".into()),
                created_at_ms: None,
            }
        );
        let spike = nodes
            .iter()
            .find(|node| node.key.ends_with("spike"))
            .unwrap();
        assert_eq!(
            spike.presentation.status.as_ref().unwrap().label,
            "detached"
        );
    }

    #[test]
    fn pages_follow_the_cursor_and_revision_tracks_content() {
        let request = |cursor: Option<&str>| ListNodesRequest {
            contract_version: ATLAS_PLUGIN_CONTRACT_VERSION,
            scope: scope(&["/repo"]),
            cursor: cursor.map(str::to_owned),
            limit: 2,
        };
        let first = list_nodes(&request(None), fake_list);
        assert_eq!(first.nodes.len(), 2);
        let second = list_nodes(&request(first.next_cursor.as_deref()), fake_list);
        assert_eq!(second.nodes.len(), 1);
        assert_eq!(second.next_cursor, None);
        assert_eq!(first.revision, second.revision);
        let empty = list_nodes(
            &ListNodesRequest {
                scope: scope(&["/elsewhere"]),
                ..request(None)
            },
            fake_list,
        );
        assert_eq!(empty.nodes.len(), 0);
        assert_ne!(empty.revision, first.revision);
    }

    #[test]
    fn sessions_in_managed_worktrees_are_badged() {
        let inside = SessionId::new();
        let outside = SessionId::new();
        let response = decorate(&DecorateRequest {
            contract_version: ATLAS_PLUGIN_CONTRACT_VERSION,
            subjects: vec![
                SessionSubject {
                    session_id: inside,
                    working_directory: "/repo/.bcode/worktrees/auth/packages".into(),
                    parent_id: None,
                    created_at_ms: 0,
                },
                SessionSubject {
                    session_id: outside,
                    working_directory: "/repo".into(),
                    parent_id: None,
                    created_at_ms: 0,
                },
            ],
        });
        assert_eq!(response.decorations.len(), 1);
        assert_eq!(response.decorations[0].session_id, inside);
        assert_eq!(response.decorations[0].badges[0].label, "⎇ auth");
    }

    #[test]
    fn unknown_operations_and_bad_payloads_fail_closed() {
        let watch = AtlasWatch::default();
        let invoke = |operation: &str, payload: &[u8]| {
            invoke_atlas_service(
                &watch,
                &NativeServiceContext {
                    plugin_id: "bcode.worktree".to_owned(),
                    request: ServiceRequest {
                        interface_id: ATLAS_PLUGIN_INTERFACE_ID.to_owned(),
                        operation: operation.to_owned(),
                        payload: payload.to_vec(),
                    },
                    config: bcode_plugin_sdk::PluginConfigContext::default(),
                    events: ServiceEventEmitter::default(),
                    cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
                    bridge: ServiceBridge::default(),
                    transient_progress_limits: TransientProgressLimits::default(),
                },
            )
        };
        assert!(invoke("activate", b"{}").error.is_some());
        assert!(invoke(OP_LIST_NODES, b"not json").error.is_some());
        // Without a host event stream the watch is refused rather than blocking.
        assert!(invoke(OP_WATCH_NOTIFICATIONS, b"{}").error.is_some());
        let described = invoke(OP_DESCRIBE, b"{}");
        assert!(described.error.is_none());
        let decoded: AtlasContributions = serde_json::from_slice(&described.payload).unwrap();
        assert_eq!(decoded.view_presets[0].id, "worktrees");
    }
}
