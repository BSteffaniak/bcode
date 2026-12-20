//! Worktree contributions to the Atlas plane (`atlas/v1`).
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
    AtlasBadge, AtlasContributions, DecorateRequest, DecorateResponse, ListNodesRequest,
    MAX_NODE_PAGE, NodeKindDeclaration, NodePage, NodeParent, NodePresentation, NodeScope,
    NodeVisualDeclaration, PanelDecoration, PluginNode, ViewPreset, contract,
};
use bcode_atlas_models::{GroupingStrategy, ViewSettings};
use bcode_plugin_models::tui_visual::{
    RenderTuiVisualResponse, SerializedTuiRow, SerializedTuiSpan, SerializedTuiStyleRole,
    SerializedTuiToolPresentation, TUI_VISUAL_ADAPTER_CONTRACT_VERSION, contract as visual,
};
use bcode_plugin_sdk::prelude::*;
use bcode_worktree_models::WorktreeInfo;

use crate::atlas_watch::AtlasWatch;
use crate::{WORKTREE_NODE_ADAPTER, WORKTREE_NODE_SCHEMA};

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
    request.interface_id == contract::INTERFACE_ID_STR
}

/// Serve a `plugin-notification/v1` watch of the Atlas interface. It blocks for as long as
/// the host keeps it open.
pub fn invoke_notification_service(
    watch: &AtlasWatch,
    context: &NativeServiceContext,
) -> ServiceResponse {
    match bcode_plugin_sdk::notifications::watched_interface(&context.request) {
        Ok(interface) if interface == contract::INTERFACE_ID_STR => watch.feed().serve(context),
        Ok(_) => ServiceResponse::error(
            "unsupported_interface",
            "the worktree plugin pushes notifications only for Atlas",
        ),
        Err(response) => response,
    }
}

/// Serve one Atlas operation.
pub fn invoke_atlas_service(watch: &AtlasWatch, context: &NativeServiceContext) -> ServiceResponse {
    let request = &context.request;
    let operation = request.operation.as_str();
    match operation {
        _ if operation == contract::OP_DESCRIBE.as_str() => {
            answer::<contract::client::DescribeEndpoint>(request, |()| contributions().into())
        }
        _ if operation == contract::OP_LIST_NODES.as_str() => {
            answer::<contract::client::ListNodesEndpoint>(request, |call| {
                list_nodes(&call.request.into(), |directory| {
                    let listed = list_repository(directory);
                    if let Some((root, _)) = &listed {
                        // Watch before the listing is answered, so no change can fall between.
                        watch.register(root);
                    }
                    listed
                })
                .into()
            })
        }
        _ if operation == contract::OP_DECORATE.as_str() => {
            answer::<contract::client::DecorateEndpoint>(request, |call| {
                decorate(&call.request.into()).into()
            })
        }
        _ => ServiceResponse::error(
            "unsupported_operation",
            "unsupported worktree atlas operation",
        ),
    }
}

/// Answer one `atlas/v1` call with its checked response frame.
fn answer<E>(
    request: &ServiceRequest,
    respond: impl FnOnce(E::Request) -> E::Response,
) -> ServiceResponse
where
    E: bcode_atlas_models::plugin::TypedServiceEndpoint,
    E::Request: serde::de::DeserializeOwned,
    E::Response: serde::Serialize,
{
    match bcode_plugin_sdk::decode_endpoint_request::<E>(request) {
        Ok(call) => bcode_plugin_sdk::endpoint_response::<E>(&respond(call)),
        Err(error) => error,
    }
}

/// Whether `request` targets the plugin's serialized visual adapter
/// (`tui-visual-adapter/v1`), which renders worktree node cards for Atlas.
pub fn is_visual_request(request: &ServiceRequest) -> bool {
    request.interface_id == visual::INTERFACE_ID_STR
}

/// Render one worktree node card (`render` of `tui-visual-adapter/v1`).
pub fn invoke_visual_service(request: &ServiceRequest) -> ServiceResponse {
    let render = match bcode_plugin_sdk::tui_visual::decode_render(request) {
        Ok(render) => render,
        Err(response) => return response,
    };
    if render.adapter_id != WORKTREE_NODE_ADAPTER
        || render.schema != WORKTREE_NODE_SCHEMA
        || render.schema_version != 1
    {
        return ServiceResponse::error("unsupported_visual", "unsupported worktree visual");
    }
    let response = RenderTuiVisualResponse {
        version: TUI_VISUAL_ADAPTER_CONTRACT_VERSION,
        render_mode: "transcript_block".to_owned(),
        title: None,
        timeout_ms: None,
        rows: node_card(&render.payload),
        anchors: Vec::new(),
    };
    bcode_plugin_sdk::tui_visual::render_response(response)
}

fn span(text: impl Into<String>, role: SerializedTuiStyleRole) -> SerializedTuiSpan {
    SerializedTuiSpan {
        text: text.into(),
        role: Some(role),
        ..SerializedTuiSpan::default()
    }
}

/// A worktree node's card: branch (or detached HEAD) and commit, its role in the repository,
/// and where it lives relative to the repository root. Styles are semantic roles; the
/// renderer owns their presentation and wraps or clips the rows.
fn node_card(payload: &serde_json::Value) -> Vec<SerializedTuiRow> {
    let text = |key: &str| payload.get(key).and_then(serde_json::Value::as_str);
    let row = |spans: Vec<SerializedTuiSpan>| SerializedTuiRow { spans };
    let detail = |label: &str, value: String| {
        row(vec![
            span(format!("{label:<6}"), SerializedTuiStyleRole::Muted),
            span(value, SerializedTuiStyleRole::Text),
        ])
    };
    let mut rows = vec![row(vec![
        span("⎇ ", SerializedTuiStyleRole::Accent),
        span(
            text("branch").unwrap_or("detached HEAD"),
            SerializedTuiStyleRole::Accent,
        ),
    ])];
    if let Some(commit) = text("commit") {
        rows.push(detail("head", commit.to_owned()));
    }
    let role = if payload.get("main").and_then(serde_json::Value::as_bool) == Some(true) {
        "main checkout".to_owned()
    } else if let Some(name) = text("managed") {
        format!("Bcode worktree \"{name}\"")
    } else {
        "linked worktree".to_owned()
    };
    rows.push(detail("role", role));
    if let Some(place) = text("relative_path")
        .map(|relative| format!("./{relative}"))
        .or_else(|| text("path").map(str::to_owned))
    {
        rows.push(detail("path", place));
    }
    if let Some(repository) = text("repository") {
        rows.push(detail("repo", repository.to_owned()));
    }
    rows
}

fn contributions() -> AtlasContributions {
    AtlasContributions {
        node_kinds: vec![NodeKindDeclaration {
            kind: WORKTREE_KIND.to_owned(),
            label: "Worktree".to_owned(),
            description: Some("A Git worktree of a repository on the plane".to_owned()),
            visual: Some(NodeVisualDeclaration {
                schema: WORKTREE_NODE_SCHEMA.to_owned(),
                schema_version: 1,
                adapter: Some(WORKTREE_NODE_ADAPTER.to_owned()),
            }),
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
        if !repositories.insert(root.clone()) {
            continue;
        }
        nodes.extend(
            worktrees
                .iter()
                .map(|worktree| worktree_node(&root, worktree)),
        );
    }
    nodes.sort_by(|left, right| left.key.cmp(&right.key));
    nodes.dedup_by(|left, right| left.key == right.key);
    nodes.truncate(MAX_NODES);
    nodes
}

fn worktree_node(root: &Path, worktree: &WorktreeInfo) -> PluginNode {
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
        visual: Some(node_visual(root, worktree)),
    }
}

/// The payload of a worktree node's card (`bcode.worktree.node` v1): what the generic
/// presentation cannot lay out, namely its role in the repository and where it lives.
pub fn node_visual(root: &Path, worktree: &WorktreeInfo) -> serde_json::Value {
    let managed = managed_worktree(&worktree.path).map(|(_, name)| name);
    let relative = worktree
        .path
        .strip_prefix(root)
        .ok()
        .filter(|relative| !relative.as_os_str().is_empty())
        .map(display);
    serde_json::json!({
        "branch": worktree.branch,
        "commit": worktree.commit,
        "main": worktree.is_main,
        "managed": managed,
        "path": display(&worktree.path),
        "relative_path": relative,
        "repository": display(root),
    })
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
        node.visual
            .as_ref()
            .map(ToString::to_string)
            .hash(&mut hasher);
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
    DecorateResponse { decorations }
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
    fn worktree_nodes_carry_a_card_for_their_declared_adapter() {
        let described = contributions();
        let declared = described.node_kinds[0].visual.as_ref().unwrap();
        assert_eq!(declared.adapter.as_deref(), Some(WORKTREE_NODE_ADAPTER));
        let nodes = worktree_nodes(&scope(&["/repo"]), fake_list);
        let auth = nodes
            .iter()
            .find(|node| node.key.ends_with("auth"))
            .unwrap();
        let visual = auth.visual.as_ref().unwrap();
        assert_eq!(visual["managed"], "auth");
        assert_eq!(visual["relative_path"], ".bcode/worktrees/auth");
        assert_eq!(visual["repository"], "/repo");
        let main = nodes
            .iter()
            .find(|node| node.key == "worktree:/repo")
            .unwrap();
        assert_eq!(main.visual.as_ref().unwrap()["main"], true);
        assert!(main.visual.as_ref().unwrap()["relative_path"].is_null());
    }

    fn card_text(rows: &[SerializedTuiRow]) -> String {
        rows.iter()
            .map(|row| {
                row.spans
                    .iter()
                    .map(|span| span.text.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn render(payload: serde_json::Value, adapter: &str) -> ServiceResponse {
        let request = bcode_plugin_models::tui_visual::RenderTuiVisualRequest {
            version: TUI_VISUAL_ADAPTER_CONTRACT_VERSION,
            adapter_id: adapter.to_owned(),
            invocation_id: "atlas".to_owned(),
            schema: WORKTREE_NODE_SCHEMA.to_owned(),
            schema_version: 1,
            payload,
            context: serde_json::from_value(serde_json::json!({
                "width": 60,
                "diff_layout": "unified",
                "working_directory": null
            }))
            .unwrap(),
        };
        invoke_visual_service(&bcode_plugin_sdk::tui_visual::render_request(&request).unwrap())
    }

    #[test]
    fn the_visual_service_renders_node_cards_a_renderer_accepts() {
        let nodes = worktree_nodes(&scope(&["/repo"]), fake_list);
        let card = |suffix: &str| {
            let node = nodes
                .iter()
                .find(|node| node.key.ends_with(suffix))
                .unwrap();
            let response = render(node.visual.clone().unwrap(), WORKTREE_NODE_ADAPTER);
            assert!(response.error.is_none(), "{:?}", response.error);
            let decoded = bcode_plugin_sdk::tui_visual::decode_render_response(&response.payload)
                .unwrap()
                .response;
            decoded.validate().unwrap();
            card_text(&decoded.rows)
        };
        let auth = card("auth");
        assert!(auth.starts_with("⎇ feature/auth"), "{auth}");
        assert!(auth.contains("abc1234"), "{auth}");
        assert!(auth.contains("Bcode worktree \"auth\""), "{auth}");
        assert!(auth.contains("./.bcode/worktrees/auth"), "{auth}");
        assert!(card("worktree:/repo").contains("main checkout"));
        let spike = card("spike");
        assert!(spike.starts_with("⎇ detached HEAD"), "{spike}");
        // Another adapter or operation is refused.
        assert!(render(serde_json::json!({}), "other").error.is_some());
    }

    #[test]
    fn pages_follow_the_cursor_and_revision_tracks_content() {
        let request = |cursor: Option<&str>| ListNodesRequest {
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
    fn manifest_declares_the_served_atlas_and_notification_contracts() {
        let manifest = include_str!("../bcode-plugin.toml");
        for interface in [
            contract::INTERFACE_ID_STR,
            bcode_plugin_sdk::notifications::contract::INTERFACE_ID_STR,
        ] {
            assert!(
                manifest.contains(&format!("interface_id = \"{interface}\"")),
                "{interface}"
            );
        }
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
                        interface_id: contract::INTERFACE_ID_STR.to_owned(),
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
        assert!(
            invoke(contract::OP_LIST_NODES.as_str(), b"not a frame")
                .error
                .is_some()
        );
        let frame =
            bcode_plugin_sdk::endpoint_request_payload::<contract::client::DescribeEndpoint>(&())
                .unwrap();
        let described = invoke(contract::OP_DESCRIBE.as_str(), &frame);
        assert!(described.error.is_none());
        let decoded = bcode_plugin_sdk::decode_endpoint_response_payload::<
            contract::client::DescribeEndpoint,
        >(&described.payload)
        .unwrap();
        let decoded = AtlasContributions::try_from(decoded).unwrap();
        assert_eq!(decoded.view_presets[0].id, "worktrees");
    }
}
