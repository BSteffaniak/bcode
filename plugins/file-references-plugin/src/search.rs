//! Typed daemon search preparation. No client-local discovery or content IO.

use bcode_filesystem_models::{
    SearchPathKind, SearchPathsInput as SearchPathsRequest,
    SearchPathsOutput as SearchPathsResponse, SearchPathsScope, SearchPathsState, contract,
};
use bcode_plugin_sdk::composer::{ComposerSearchRequest, ComposerSnapshot};
use bcode_plugin_sdk::prelude::*;
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path};

/// Plugin-owned bounded discovery policy. Workspace roots are never configurable.
/// [`prepare`] clamps the numeric limits to fixed ranges.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Initial inventory scope. Live overrides last only for the current picker.
    pub scope: SearchPathsScope,
    /// Include dot entries only when the daemon policy also authorizes them.
    pub include_hidden: bool,
    /// Maximum displayed candidates (1 to 64), additionally bounded by the composer request.
    pub max_results: u64,
    /// Maximum examined entries (1 to 250,000).
    pub max_entries: u64,
    /// Maximum subtree depth (1 to 64).
    pub max_depth: u64,
    /// Cooperative search deadline in milliseconds (1 to 1000).
    pub timeout_ms: u64,
    /// Maximum path-only discovery storage in bytes (1024 to 33,554,432).
    ///
    /// The filesystem service uses at most 1,048,576.
    pub max_bytes: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            scope: SearchPathsScope::Tracked,
            include_hidden: false,
            max_results: 32,
            max_entries: 200_000,
            max_depth: 32,
            timeout_ms: 1000,
            max_bytes: 33_554_432,
        }
    }
}

/// Prepare a path-only search; invocation identity comes only from the bound bridge.
///
/// # Errors
/// Rejects invalid composer requests, local grammar mismatches, queries over
/// 1024 bytes, unknown scopes or actions, queries starting with a `.` component
/// (such as `./src`) and attempts to navigate outside the workspace. No
/// workspace root is accepted.
pub fn prepare(
    request: &ComposerSearchRequest,
    config: &Config,
) -> Result<SearchPathsRequest, &'static str> {
    request.validate().map_err(|_| "invalid_request")?;
    let active = crate::grammar::activate(&request.document.text, request.document.cursor)
        .ok_or("inactive_reference")?;
    if active.range.start != request.activation.range.start
        || active.range.end != request.activation.range.end
        || active.query != request.activation.query
    {
        return Err("activation_mismatch");
    }
    if request.activation.query.len() > 1024 {
        return Err("query_too_large");
    }
    let typed = workspace_query(&request.activation.query);
    if typed.starts_with('/')
        || Path::new(typed).is_absolute()
        || !Path::new(typed)
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err("invalid_directory");
    }
    let (directory, query) = typed
        .rsplit_once('/')
        .filter(|(directory, _)| {
            // A slash constrains only an explicitly navigated directory, not an
            // ordinary whole-path fuzzy query such as `sr/ht`.
            request
                .interaction_state
                .get("directory")
                .is_some_and(|value| {
                    *directory == value || directory.starts_with(&format!("{value}/"))
                })
        })
        .unwrap_or(("", typed));
    let mut scope = match request.interaction_state.get("scope").map(String::as_str) {
        None => config.scope,
        Some("tracked") => SearchPathsScope::Tracked,
        Some("workspace") => SearchPathsScope::Workspace,
        Some(_) => return Err("invalid_scope"),
    };
    let refresh = match request.action_id.as_deref() {
        None => false,
        Some("toggle_scope") => {
            scope = match scope {
                SearchPathsScope::Tracked => SearchPathsScope::Workspace,
                SearchPathsScope::Workspace => SearchPathsScope::Tracked,
            };
            false
        }
        Some("refresh") => true,
        Some(_) => return Err("unsupported_action"),
    };
    Ok(SearchPathsRequest {
        scope,
        refresh,
        search_query: query.to_owned(),
        directory: directory.to_owned(),
        recursive: true,
        include_hidden: config.include_hidden,
        max_results: config
            .max_results
            .clamp(1, 64)
            .min(u64::try_from(request.max_results).unwrap_or(u64::MAX)),
        max_entries: config.max_entries.clamp(1, 250_000),
        max_depth: config.max_depth.clamp(1, 64),
        timeout_ms: config.timeout_ms.clamp(1, 1000),
        max_bytes: config.max_bytes.clamp(1024, 33_554_432),
    })
}

/// The typed query without a leading `./`, which names the workspace root itself.
///
/// A lone `.` stays: it may be the start of a hidden name.
fn workspace_query(mut typed: &str) -> &str {
    while let Some(rest) = typed.strip_prefix("./") {
        typed = rest.trim_start_matches('/');
    }
    typed
}

/// Search via the invocation's nested service bridge.
///
/// The filesystem plugin authorizes and discovers paths in the daemon workspace;
/// there is no local fallback. A tracked search that reports a non-repository is
/// retried once with workspace scope.
///
/// # Errors
/// Returns stable path-free diagnostics for invalid configuration and for
/// unavailable, denied, cancelled, malformed or invalid searches. No partial
/// invalid snapshot is published.
pub fn search(
    context: &NativeServiceContext,
    request: &ComposerSearchRequest,
) -> Result<ComposerSnapshot, &'static str> {
    if context.cancellation.is_cancelled() {
        return Err("cancelled");
    }
    let config = context
        .config
        .typed_or_default::<Config>()
        .map_err(|_| "invalid_config")?;
    let mut prepared = prepare(request, &config)?;
    let mut paths = discover(context, request, &prepared)?;
    if paths.state == SearchPathsState::Unavailable
        && paths.reason.as_deref() == Some("non_repository")
        && prepared.scope == SearchPathsScope::Tracked
    {
        // An explicit non-repository result is not an authorization failure.
        // Retry under the same bound workspace/policy with truthful scope chrome.
        prepared.scope = SearchPathsScope::Workspace;
        paths = discover(context, request, &prepared)?;
    }
    snapshot(request, paths)
}

fn discover(
    context: &NativeServiceContext,
    request: &ComposerSearchRequest,
    prepared: &SearchPathsRequest,
) -> Result<SearchPathsResponse, &'static str> {
    // The nested route bridges this JSON call to the contract's checked frame. Authority
    // and cancellation stay in the invocation-bound bridge, never in the request record.
    let payload = serde_json::to_value(contract::client::SearchPathsRequest {
        request: prepared.clone(),
    })
    .map_err(|_| "encode_failed")?;
    let response = context
        .bridge
        .request(&ServiceBridgeRequest::InvokeService(
            ToolInvocationServiceRequest {
                invocation_id: String::new(),
                request_id: format!("{}:paths", request.request_id),
                route_id: None,
                interface_id: contract::INTERFACE_ID_STR.to_owned(),
                operation: contract::OP_SEARCH_PATHS.as_str().to_owned(),
                payload,
            },
        ))
        .map_err(|_| "search_unavailable")?;
    match response {
        ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Responded { payload }) => {
            if context.cancellation.is_cancelled() {
                return Err("cancelled");
            }
            serde_json::from_value(payload).map_err(|_| "invalid_response")
        }
        ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Cancelled) => {
            Err("cancelled")
        }
        ServiceBridgeResponse::Service(_) => Err("search_unavailable"),
    }
}

const fn validate_search_outcome(state: SearchPathsState) -> Result<(), &'static str> {
    match state {
        SearchPathsState::Complete | SearchPathsState::Incomplete => Ok(()),
        SearchPathsState::Cancelled => Err("cancelled"),
        SearchPathsState::Unavailable => Err("search_unavailable"),
    }
}

/// Convert bounded daemon results into validated text-only edits.
///
/// Candidates are ordered by ascending score, then path. An entry that cannot be
/// encoded or presented is omitted and the snapshot is marked truncated.
///
/// # Errors
/// Rejects invalid requests, unavailable/cancelled responses, more entries than
/// requested, empty, absolute, `..`-bearing or `./`-prefixed paths,
/// unrepresentable match offsets and a snapshot that fails validation.
pub fn snapshot(
    request: &ComposerSearchRequest,
    mut paths: SearchPathsResponse,
) -> Result<ComposerSnapshot, &'static str> {
    request.validate().map_err(|_| "invalid_request")?;
    validate_search_outcome(paths.state)?;
    if paths.entries.len() > request.max_results {
        return Err("oversized_response");
    }
    paths.entries.sort_by(|left, right| {
        left.score
            .cmp(&right.score)
            .then_with(|| left.path.cmp(&right.path))
    });
    let mut incomplete = paths.state == SearchPathsState::Incomplete;
    let mut candidates = Vec::with_capacity(paths.entries.len());
    let scope = paths.effective_scope;
    let mut interaction_state = std::collections::BTreeMap::from([(
        "scope".to_owned(),
        match scope {
            SearchPathsScope::Tracked => "tracked",
            SearchPathsScope::Workspace => "workspace",
        }
        .to_owned(),
    )]);
    if let Some(directory) = request.interaction_state.get("directory")
        && workspace_query(&request.activation.query).starts_with(&format!("{directory}/"))
    {
        interaction_state.insert("directory".to_owned(), directory.clone());
    }
    for entry in paths.entries {
        if entry.path.is_empty()
            || !Path::new(&entry.path)
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err("invalid_path");
        }
        let Ok(mut candidate) = crate::state::path_candidate(
            request,
            entry.path.clone(),
            &entry.path,
            entry.kind == SearchPathKind::Directory,
        ) else {
            incomplete = true;
            continue;
        };
        candidate.matched_ranges = entry
            .match_ranges
            .into_iter()
            .map(|range| {
                Ok(bcode_plugin_sdk::composer::ComposerTextRange {
                    start: usize::try_from(range.start).map_err(|_| "invalid_range")?,
                    end: usize::try_from(range.end).map_err(|_| "invalid_range")?,
                })
            })
            .collect::<Result<_, &'static str>>()?;
        if entry.kind == SearchPathKind::Directory {
            let mut state = interaction_state.clone();
            state.insert("directory".to_owned(), entry.path);
            candidate.next_interaction_state = Some(state);
        }
        // Use the portable contract's own display/edit validation instead of
        // duplicating its private size limits. Unpresentable names are omitted.
        let probe = ComposerSnapshot {
            request_id: request.request_id.clone(),
            document_id: request.document.document_id.clone(),
            revision: request.document.revision,
            state: bcode_plugin_sdk::composer::ComposerSnapshotState::Ready,
            candidates: vec![candidate.clone()],
            interaction_state: std::collections::BTreeMap::new(),
            presentation: None,
            incomplete: false,
        };
        if probe.validate_for(request).is_err() {
            incomplete = true;
            continue;
        }
        candidates.push(candidate);
    }
    let snapshot = ComposerSnapshot {
        request_id: request.request_id.clone(),
        document_id: request.document.document_id.clone(),
        revision: request.document.revision,
        state: if incomplete {
            bcode_plugin_sdk::composer::ComposerSnapshotState::Truncated
        } else {
            bcode_plugin_sdk::composer::ComposerSnapshotState::Ready
        },
        candidates,
        interaction_state,
        presentation: Some(presentation(scope)),
        incomplete,
    };
    snapshot
        .validate_for(request)
        .map_err(|_| "invalid_snapshot")?;
    Ok(snapshot)
}

fn presentation(scope: SearchPathsScope) -> bcode_plugin_sdk::composer::ComposerPresentation {
    bcode_plugin_sdk::composer::ComposerPresentation {
        version: 1,
        title: match scope {
            SearchPathsScope::Tracked => "Files · Tracked",
            SearchPathsScope::Workspace => "Files · Workspace",
        }
        .to_owned(),
        hint: Some("Toggle scope · Refresh inventory".to_owned()),
        actions: vec![
            bcode_plugin_sdk::composer::ComposerAction {
                id: "toggle_scope".to_owned(),
                label: "Toggle scope".to_owned(),
                binding: Some("bcode.file-references.toggle_scope".to_owned()),
            },
            bcode_plugin_sdk::composer::ComposerAction {
                id: "refresh".to_owned(),
                label: "Refresh".to_owned(),
                binding: Some("bcode.file-references.refresh".to_owned()),
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_plugin_sdk::composer::{ComposerDocument, PluginComposerContributor};
    use bcode_plugin_sdk::{PluginConfigContext, ServiceCancellation};

    fn request(text: &str) -> ComposerSearchRequest {
        let document = ComposerDocument {
            document_id: "doc".into(),
            revision: 0,
            text: text.into(),
            cursor: text.len(),
            selection: None,
        };
        ComposerSearchRequest {
            contribution_id: crate::CONTRIBUTION_ID.into(),
            request_id: "request".into(),
            activation: crate::FileReferenceContributor.activate(&document).unwrap(),
            document,
            max_results: 8,
            interaction_state: std::collections::BTreeMap::new(),
            action_id: None,
        }
    }

    #[test]
    fn scopes_actions_whole_path_queries_and_stable_identity() {
        let mut input = request("@shtml");
        let config = Config::default();
        assert_eq!(
            prepare(&input, &config).unwrap().scope,
            SearchPathsScope::Tracked
        );
        input.action_id = Some("toggle_scope".into());
        assert_eq!(
            prepare(&input, &config).unwrap().scope,
            SearchPathsScope::Workspace
        );
        input
            .interaction_state
            .insert("scope".into(), "workspace".into());
        input.action_id = Some("refresh".into());
        let prepared = prepare(&input, &config).unwrap();
        assert!(prepared.refresh);
        assert_eq!(prepared.scope, SearchPathsScope::Workspace);
        input.action_id = Some("unknown".into());
        assert!(prepare(&input, &config).is_err());
        let fuzzy = prepare(&request("@sr/ht"), &config).unwrap();
        assert_eq!(fuzzy.directory, "");
        assert_eq!(fuzzy.search_query, "sr/ht");
        input.action_id = None;
        let path = "src/how-to-my-life.txt";
        let response = SearchPathsResponse {
            entries: vec![bcode_filesystem_models::SearchPathEntry {
                path: path.into(),
                kind: SearchPathKind::File,
                score: 0,
                match_ranges: vec![bcode_filesystem_models::SearchPathMatchRange {
                    start: 0,
                    end: 1,
                }],
            }],
            state: SearchPathsState::Complete,
            reason: None,
            visited_entries: 1,
            effective_scope: SearchPathsScope::Workspace,
        };
        let result = snapshot(&input, response).unwrap();
        assert_eq!(result.candidates[0].id, path);
        assert_eq!(result.candidates[0].matched_ranges[0].start, 0);
        assert_eq!(result.interaction_state["scope"], "workspace");
        assert_eq!(result.presentation.unwrap().actions.len(), 2);
    }

    #[test]
    fn bounded_config_and_workspace_relative_navigation() {
        let mut input = request("@\"two words/src/\"");
        input
            .interaction_state
            .insert("directory".into(), "two words/src".into());
        let prepared = prepare(
            &input,
            &Config {
                max_results: u64::MAX,
                max_entries: u64::MAX,
                timeout_ms: 0,
                ..Config::default()
            },
        )
        .unwrap();
        assert_eq!(prepared.directory, "two words/src");
        assert_eq!(prepared.search_query, "");
        assert_eq!(prepared.max_results, 8);
        assert_eq!(prepared.max_entries, 250_000);
        assert_eq!(prepared.timeout_ms, 1);
        for text in ["@/absolute", "@../outside", "@a/../../outside"] {
            assert!(prepare(&request(text), &Config::default()).is_err());
        }
    }

    #[test]
    fn leading_dots_are_accepted_while_typing() {
        for (text, query) in [
            ("@.", "."),
            ("@.gitignore", ".gitignore"),
            ("@./", ""),
            ("@./src", "src"),
            ("@././/src", "src"),
            ("@./.gitignore", ".gitignore"),
            ("@src/.", "src/."),
        ] {
            let prepared = prepare(&request(text), &Config::default()).expect(text);
            assert_eq!(prepared.search_query, query, "{text}");
            assert_eq!(prepared.directory, "", "{text}");
        }
        let mut navigated = request("@./src/l");
        navigated
            .interaction_state
            .insert("directory".into(), "src".into());
        let prepared = prepare(&navigated, &Config::default()).unwrap();
        assert_eq!(prepared.directory, "src");
        assert_eq!(prepared.search_query, "l");
        for text in ["@..", "@./..", "@./../outside", "@/."] {
            assert!(
                prepare(&request(text), &Config::default()).is_err(),
                "{text}"
            );
        }
    }

    extern "C" fn bound_host(
        request_ptr: *const u8,
        request_len: usize,
        output_ptr: *mut u8,
        output_capacity: usize,
        output_len: *mut usize,
        _user_data: *mut std::ffi::c_void,
    ) -> i32 {
        // SAFETY: ServiceBridge supplies live request/output buffers for this callback.
        let bytes = unsafe { std::slice::from_raw_parts(request_ptr, request_len) };
        let Ok(ServiceBridgeRequest::InvokeService(call)) = serde_json::from_slice(bytes) else {
            return 1;
        };
        if !call.invocation_id.is_empty()
            || call.interface_id != "filesystem-paths/v1"
            || call.operation != "search-paths"
            || call.payload.get("invocation_id").is_some()
            || call.payload.get("workspace_root").is_some()
        {
            return 1;
        }
        let response = ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Responded {
            payload: serde_json::json!({
                "entries": [{"path": "src/lib.rs", "kind": "file", "score": 0}],
                "state": "complete", "reason": null, "visited_entries": 1, "effective_scope": "tracked"
            }),
        });
        let Ok(encoded) = serde_json::to_vec(&response) else {
            return 1;
        };
        if encoded.len() > output_capacity {
            return 1;
        }
        // SAFETY: capacity was checked; bridge owns valid output_len/output_ptr.
        unsafe {
            *output_len = encoded.len();
            std::ptr::copy_nonoverlapping(encoded.as_ptr(), output_ptr, encoded.len());
        }
        bcode_plugin_sdk::SERVICE_BRIDGE_STATUS_OK
    }

    #[test]
    fn nested_bound_host_search_and_unavailable_without_fallback() {
        let request = request("@s");
        let context = NativeServiceContext {
            plugin_id: "bcode.file-references".into(),
            request: ServiceRequest {
                interface_id: bcode_plugin_sdk::composer::contract::INTERFACE_ID_STR.into(),
                operation: bcode_plugin_sdk::composer::contract::OP_SEARCH
                    .as_str()
                    .into(),
                payload: Vec::new(),
            },
            config: PluginConfigContext::default(),
            events: ServiceEventEmitter::default(),
            cancellation: ServiceCancellation::default(),
            bridge: ServiceBridge::new(
                Some(bound_host),
                std::ptr::null_mut(),
                ServiceCancellation::default(),
            ),
            host: bcode_plugin_sdk::InvocationHostPort::default(),
            transient_progress_limits: TransientProgressLimits::default(),
        };
        let result = search(&context, &request).unwrap();
        assert_eq!(result.candidates[0].label, "src/lib.rs");
        assert_eq!(
            result.candidates[0].continuation,
            bcode_plugin_sdk::composer::ComposerContinuation::Finish
        );
        let unbound = NativeServiceContext {
            bridge: ServiceBridge::default(),
            host: bcode_plugin_sdk::InvocationHostPort::default(),
            ..context
        };
        assert!(search(&unbound, &request).is_err());
    }

    #[test]
    fn directory_acceptance_keeps_scope_while_typing() {
        use bcode_plugin_sdk::composer::ComposerContinuation;
        for directory in ["src", "two words/界", "quote\"dir"] {
            let initial = request("before @d");
            let candidate =
                crate::state::path_candidate(&initial, "directory".into(), directory, true)
                    .unwrap();
            assert_eq!(candidate.continuation, ComposerContinuation::Reactivate);
            let mut document = candidate.edit.apply(&initial.document).unwrap();
            document.text.insert(document.cursor, '文');
            document.cursor += "文".len();
            document.revision += 1;
            let activation = crate::FileReferenceContributor.activate(&document).unwrap();
            let mut next = ComposerSearchRequest {
                document,
                activation,
                ..initial
            };
            next.interaction_state
                .insert("directory".into(), directory.into());
            let prepared = prepare(&next, &Config::default()).unwrap();
            assert_eq!(prepared.directory, directory);
            assert_eq!(prepared.search_query, "文");
            let file = crate::state::path_candidate(
                &next,
                "file".into(),
                &format!("{directory}/文件.rs"),
                false,
            )
            .unwrap();
            assert_eq!(file.continuation, ComposerContinuation::Finish);
            assert!(
                file.edit
                    .apply(&next.document)
                    .unwrap()
                    .text
                    .starts_with("before @")
            );
        }
    }

    #[test]
    fn mixed_unpresentable_names_keep_valid_peers_and_mark_truncation() {
        use bcode_filesystem_models::SearchPathEntry;
        for name in [
            "bad\nname".to_owned(),
            "x".repeat(1025),
            "界".repeat(400),
            "x".repeat(5000),
        ] {
            let request = request("@s");
            let result = snapshot(
                &request,
                SearchPathsResponse {
                    entries: vec![
                        SearchPathEntry {
                            path: name,
                            kind: SearchPathKind::File,
                            score: 0,
                            match_ranges: Vec::new(),
                        },
                        SearchPathEntry {
                            path: "src/文件.rs".into(),
                            kind: SearchPathKind::File,
                            score: 1,
                            match_ranges: Vec::new(),
                        },
                    ],
                    state: SearchPathsState::Complete,
                    reason: None,
                    visited_entries: 2,
                    effective_scope: SearchPathsScope::Tracked,
                },
            )
            .unwrap();
            assert_eq!(result.candidates.len(), 1);
            assert_eq!(result.candidates[0].label, "src/文件.rs");
            assert!(result.incomplete);
            assert_eq!(
                result.state,
                bcode_plugin_sdk::composer::ComposerSnapshotState::Truncated
            );
            result.validate_for(&request).unwrap();
        }
    }

    #[test]
    fn deterministic_ranked_snapshot_and_rejection() {
        use bcode_filesystem_models::SearchPathEntry;
        let request = request("@s");
        let response = SearchPathsResponse {
            entries: vec![
                SearchPathEntry {
                    path: "src/z".into(),
                    kind: SearchPathKind::File,
                    score: 2,
                    match_ranges: Vec::new(),
                },
                SearchPathEntry {
                    path: "src/a".into(),
                    kind: SearchPathKind::Directory,
                    score: 2,
                    match_ranges: Vec::new(),
                },
            ],
            state: SearchPathsState::Incomplete,
            reason: Some("budget".into()),
            visited_entries: 100,
            effective_scope: SearchPathsScope::Tracked,
        };
        let result = snapshot(&request, response.clone()).unwrap();
        assert_eq!(result.candidates[0].label, "src/a");
        assert!(result.incomplete);
        let mut bad = response;
        bad.entries[0].path = "../outside".into();
        assert!(snapshot(&request, bad).is_err());
    }
}
