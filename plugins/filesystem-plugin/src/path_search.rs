//! Path-only composer search over an invocation-authorized workspace.
//!
//! Serves `filesystem-paths/v1` (`bcode_filesystem_models::contract`), declared in BPDL.
//! Authorization is NOT part of the caller's payload: the invocation-bound host
//! bridge must implement `workspace-access/v1` `authorize`, `authorize-resource` and
//! `authorize-external-resource`.
//! It must verify the invocation identity, derive canonical workspace context,
//! evaluate canonical enumeration/read policy facts, and return grants
//! only after authorization. Unsupported/denied/missing bridges fail closed.
//! Only separately authorized, bounded ignore/Git metadata reads are performed.
//! No content is returned or attached. Unsupported ignore syntax fails closed.

mod git_config;
mod git_policy;
mod ignore_policy;
mod inventory;
mod matcher;
mod prepared;
mod workspace_inventory;

use std::path::PathBuf;
use std::path::{Component, Path};
use std::time::{Duration, Instant};

use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::workspace_access::contract::client::{
    AuthorizeEndpoint, AuthorizeExternalResourceEndpoint, AuthorizeResourceEndpoint,
};
use bcode_plugin_sdk::workspace_access::{
    ExternalResourceRequest, WorkspaceAccessGrant as SearchPathsGrant, WorkspaceAccessRequest,
    WorkspaceResourceGrant, WorkspaceResourceRequest, bridge_call, read_grant,
};
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};

/// Invocation-bound host authorization interface, version 1.
pub const PATH_SEARCH_AUTHORIZATION_INTERFACE: &str =
    bcode_plugin_sdk::workspace_access::contract::INTERFACE_ID_STR;

pub use bcode_filesystem_models::{
    SearchPathEntry, SearchPathKind, SearchPathMatchRange, SearchPathsInput as SearchPathsRequest,
    SearchPathsOutput as SearchPathsResponse, SearchPathsScope, SearchPathsState,
};

#[cfg(test)]
type SearchPathsEndpoint = bcode_filesystem_models::contract::client::SearchPathsEndpoint;

/// Source of the instants a search's `timeout_ms` budget is measured on.
///
/// The budget is user-facing: a search that runs out of it answers `time_limit`. In
/// `Workspace` scope, a matching request (not a `refresh`) made soon afterwards resumes
/// an unfinished traversal from retained progress. The budget starts after the initial
/// directory authorization, but later host authorization round trips count against it,
/// so on a loaded machine the wall clock alone can decide whether a small search
/// completes. A caller that wants results rather than latency (a test) supplies a clock
/// that only moves when it says so.
pub trait SearchClock: Send + Sync {
    /// The current instant.
    fn now(&self) -> Instant;
}

/// The operating system's monotonic clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl SearchClock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// One search's `timeout_ms` budget, started on its clock.
#[derive(Clone, Copy)]
struct Deadline<'a> {
    clock: &'a dyn SearchClock,
    started: Instant,
    limit: Duration,
}

impl<'a> Deadline<'a> {
    fn start(clock: &'a dyn SearchClock, timeout_ms: u64) -> Self {
        Self {
            clock,
            started: clock.now(),
            limit: Duration::from_millis(timeout_ms.clamp(1, 1000)),
        }
    }

    fn expired(&self) -> bool {
        self.clock.now().saturating_duration_since(self.started) >= self.limit
    }
}

/// Largest encoded search request served; a larger one is refused before any authorization.
const MAX_REQUEST_BYTES: usize = 16_384;

/// Answer one decoded search request: refused when its encoding exceeds the request bound,
/// otherwise authorized and run exactly as a framed request is. Every failure is a terminal
/// search state, never a service error.
pub(crate) fn serve_search(
    context: &NativeServiceContext,
    request: &SearchPathsRequest,
    clock: &dyn SearchClock,
) -> SearchPathsResponse {
    let oversized = bmux_plugin_sdk::encode_service_message(request)
        .map_or(true, |encoded| encoded.len() > MAX_REQUEST_BYTES);
    if oversized {
        return SearchPathsResponse::terminal(SearchPathsState::Unavailable, "request_too_large");
    }
    authorized_search(context, request, clock)
}

#[cfg(test)]
pub(crate) fn invoke(context: &NativeServiceContext, clock: &dyn SearchClock) -> ServiceResponse {
    let response = if context.request.payload.len() > MAX_REQUEST_BYTES {
        SearchPathsResponse::terminal(SearchPathsState::Unavailable, "request_too_large")
    } else {
        bcode_plugin_sdk::decode_endpoint_request::<SearchPathsEndpoint>(&context.request)
            .map_or_else(
                |_| SearchPathsResponse::terminal(SearchPathsState::Unavailable, "invalid_request"),
                |call| authorized_search(context, &call.request, clock),
            )
    };
    bcode_plugin_sdk::endpoint_response::<SearchPathsEndpoint>(&response)
}

fn authorized_search(
    context: &NativeServiceContext,
    request: &SearchPathsRequest,
    clock: &dyn SearchClock,
) -> SearchPathsResponse {
    use bcode_plugin_sdk::{ServiceBridgeRequest, ServiceBridgeResponse};
    if context.cancellation.is_cancelled() {
        return SearchPathsResponse::terminal(SearchPathsState::Cancelled, "cancelled");
    }
    if !valid_request(request) {
        return SearchPathsResponse::terminal(SearchPathsState::Unavailable, "invalid_request");
    }
    let authorization = WorkspaceAccessRequest {
        directory: request.directory.clone(),
        recursive: request.recursive,
        include_hidden: request.include_hidden,
    };
    let (operation, payload) = bridge_call::<AuthorizeEndpoint>(authorization);
    let bridge_request = ServiceBridgeRequest::InvokeService(ToolInvocationServiceRequest {
        invocation_id: String::new(),
        request_id: "filesystem-search-paths-authorization".into(),
        route_id: None,
        interface_id: PATH_SEARCH_AUTHORIZATION_INTERFACE.into(),
        operation,
        payload,
    });
    let grant = match context.bridge.request(&bridge_request) {
        Ok(ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Responded {
            payload,
        })) => match read_grant::<AuthorizeEndpoint>(payload) {
            Some(grant) => grant,
            None => {
                return SearchPathsResponse::terminal(
                    SearchPathsState::Unavailable,
                    "invalid_grant",
                );
            }
        },
        Ok(ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Cancelled)) => {
            return SearchPathsResponse::terminal(SearchPathsState::Cancelled, "cancelled");
        }
        _ => {
            return SearchPathsResponse::terminal(
                if context.cancellation.is_cancelled() {
                    SearchPathsState::Cancelled
                } else {
                    SearchPathsState::Unavailable
                },
                "authorization_unavailable",
            );
        }
    };
    search_with_metadata(
        request,
        &grant,
        clock,
        &|| context.cancellation.is_cancelled(),
        &|path| {
            let request = WorkspaceResourceRequest { path: path.into() };
            if !request.is_normalized() {
                return None;
            }
            let (operation, payload) = bridge_call::<AuthorizeResourceEndpoint>(request);
            let nested = ServiceBridgeRequest::InvokeService(ToolInvocationServiceRequest {
                invocation_id: String::new(),
                request_id: format!("filesystem-ignore:{path}"),
                route_id: None,
                interface_id: PATH_SEARCH_AUTHORIZATION_INTERFACE.into(),
                operation,
                payload,
            });
            match context.bridge.request(&nested) {
                Ok(ServiceBridgeResponse::Service(
                    ToolInvocationServiceResolution::Responded { payload },
                )) => read_grant::<AuthorizeResourceEndpoint>(payload),
                _ => None,
            }
        },
        &|path| {
            let (operation, payload) =
                bridge_call::<AuthorizeExternalResourceEndpoint>(ExternalResourceRequest {
                    path: path.to_owned(),
                });
            let nested = ServiceBridgeRequest::InvokeService(ToolInvocationServiceRequest {
                invocation_id: String::new(),
                request_id: "filesystem-git-metadata-authorization".into(),
                route_id: None,
                interface_id: PATH_SEARCH_AUTHORIZATION_INTERFACE.into(),
                operation,
                payload,
            });
            match context.bridge.request(&nested) {
                Ok(ServiceBridgeResponse::Service(
                    ToolInvocationServiceResolution::Responded { payload },
                )) => read_grant::<AuthorizeExternalResourceEndpoint>(payload),
                _ => None,
            }
        },
    )
}

/// A request bound as a count, clamped to `min..=max`.
fn request_bound(value: u64, min: usize, max: usize) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX).clamp(min, max)
}

fn valid_relative(path: &Path) -> bool {
    path.to_str().is_some_and(|directory| {
        WorkspaceAccessRequest {
            directory: directory.into(),
            recursive: false,
            include_hidden: false,
        }
        .is_normalized()
    })
}

fn valid_request(request: &SearchPathsRequest) -> bool {
    request.search_query.len() <= 1024
        && WorkspaceAccessRequest {
            directory: request.directory.clone(),
            recursive: request.recursive,
            include_hidden: request.include_hidden,
        }
        .is_normalized()
        && Path::new(&request.directory).components().count() <= 64
}

/// Join a `/`-separated workspace-relative path onto an absolute root, one component at a
/// time. Windows verbatim (`\\?\`) roots do not treat `/` as a separator, so a plain
/// `join` would form a single invalid component.
fn under(root: &Path, relative: impl AsRef<Path>) -> std::path::PathBuf {
    let mut path = root.to_path_buf();
    for part in relative.as_ref().components() {
        path.push(part);
    }
    path
}

/// Extend a workspace-relative path with one name using `/`, the wire separator on every
/// platform, so results match Git-index paths and host resource grants.
fn child(relative: &Path, name: impl AsRef<std::ffi::OsStr>) -> std::path::PathBuf {
    if relative.as_os_str().is_empty() {
        return name.as_ref().into();
    }
    let mut path = relative.as_os_str().to_owned();
    path.push("/");
    path.push(name);
    path.into()
}

fn excluded(path: &Path, grant: &SearchPathsGrant, hidden: bool) -> bool {
    path.components().any(|part| {
        let Component::Normal(name) = part else {
            return true;
        };
        name == ".git" || (!hidden && name.to_str().is_none_or(|name| name.starts_with('.')))
    }) || grant
        .excluded_prefixes
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

fn search_with_metadata(
    request: &SearchPathsRequest,
    grant: &SearchPathsGrant,
    clock: &dyn SearchClock,
    cancelled: &dyn Fn() -> bool,
    authorize_resource: &dyn Fn(&str) -> Option<WorkspaceResourceGrant>,
    authorize_external: &dyn Fn(&Path) -> Option<WorkspaceResourceGrant>,
) -> SearchPathsResponse {
    walk::search_with_metadata(
        request,
        grant,
        clock,
        cancelled,
        authorize_resource,
        authorize_external,
        true,
    )
}

/// Confined traversal: directories are opened without following links, either relative to
/// a pinned parent handle or by strict path traversal, and bindings are revalidated by
/// identity.
mod walk {
    use super::{
        Component, Deadline, Path, PathBuf, SearchClock, SearchPathEntry, SearchPathKind,
        SearchPathsGrant, SearchPathsRequest, SearchPathsResponse, SearchPathsState,
        WorkspaceResourceGrant, child, excluded, git_policy, ignore_policy, inventory, matcher,
        prepared, request_bound, under, valid_relative, valid_request, workspace_inventory,
    };
    use bcode_confined_fs::{Dir, EntryKind, FileIdentity, Metadata};
    use std::io::Read as _;

    fn open_child(parent: &Dir, name: &Path) -> std::io::Result<Dir> {
        parent.open_dir(name.as_os_str())
    }

    fn read_policy(
        resource: &WorkspaceResourceGrant,
        expected: &Metadata,
        max_bytes: usize,
        tick: &mut dyn FnMut() -> Result<(), &'static str>,
    ) -> Result<Vec<u8>, &'static str> {
        // Re-traverse the grant's exact absolute target with existing no-follow machinery.
        let Ok((_, input)) =
            super::super::confined::open_target(&under(&resource.workspace_root, &resource.path))
        else {
            return Err("ignore_policy_unavailable");
        };
        let Ok(metadata) = bcode_confined_fs::file_metadata(&input) else {
            return Err("ignore_policy_unavailable");
        };
        if metadata.kind() != EntryKind::File
            || metadata.len() > 16_384
            || metadata.link_count() != 1
            || metadata.identity() != expected.identity()
        {
            return Err("ignore_policy_unavailable");
        }
        tick()?;
        let length = usize::try_from(metadata.len()).map_err(|_| "byte_limit")?;
        if length.saturating_add(1) > max_bytes {
            return Err("byte_limit");
        }
        let mut bytes = Vec::with_capacity(length.saturating_add(1));
        let mut chunk = [0; 1024];
        let mut input = input;
        loop {
            tick()?;
            let remaining = max_bytes.saturating_sub(bytes.len()).min(chunk.len());
            if remaining == 0 {
                return Err("ignore_policy_changed");
            }
            let count = input
                .read(&mut chunk[..remaining])
                .map_err(|_| "ignore_policy_unavailable")?;
            if count == 0 {
                break;
            }
            if bytes.len().saturating_add(count) > length {
                return Err("ignore_policy_changed");
            }
            bytes.extend_from_slice(&chunk[..count]);
        }
        let Ok(after) = bcode_confined_fs::file_metadata(&input) else {
            return Err("ignore_policy_unavailable");
        };
        if metadata.len() != after.len()
            || metadata.modified() != after.modified()
            || metadata.changed() != after.changed()
        {
            return Err("ignore_policy_changed");
        }
        Ok(bytes)
    }

    struct Budget<'a> {
        request: &'a SearchPathsRequest,
        cancelled: &'a dyn Fn() -> bool,
        authorize_resource: &'a dyn Fn(&str) -> Option<WorkspaceResourceGrant>,
        deadline: Deadline<'a>,
        bytes: usize,
        root_identity: Option<FileIdentity>,
        bindings: Vec<(PathBuf, FileIdentity)>,
        tracked_paths: Option<std::sync::Arc<std::collections::BTreeSet<String>>>,
        capture: Option<std::collections::BTreeSet<String>>,
        resources: std::collections::BTreeMap<String, Option<[u8; 32]>>,
        response: SearchPathsResponse,
    }

    impl<'a> Budget<'a> {
        fn new(
            request: &'a SearchPathsRequest,
            clock: &'a dyn SearchClock,
            cancelled: &'a dyn Fn() -> bool,
            authorize_resource: &'a dyn Fn(&str) -> Option<WorkspaceResourceGrant>,
        ) -> Self {
            Self {
                request,
                cancelled,
                authorize_resource,
                deadline: Deadline::start(clock, request.timeout_ms),
                bytes: 256,
                root_identity: None,
                bindings: Vec::new(),
                tracked_paths: None,
                capture: None,
                resources: std::collections::BTreeMap::new(),
                response: SearchPathsResponse {
                    entries: Vec::new(),
                    state: SearchPathsState::Complete,
                    reason: None,
                    visited_entries: 0,
                    effective_scope: request.scope,
                },
            }
        }
    }
    impl Budget<'_> {
        fn descend(
            &mut self,
            mut root: Dir,
            relative: &Path,
            grant: &SearchPathsGrant,
        ) -> Option<(Dir, Vec<ignore_policy::Rule>)> {
            let mut rules = Vec::new();
            let mut ancestor = PathBuf::new();
            for part in relative.components() {
                if !self.ignore_rules(&root, &ancestor, grant, &mut rules) {
                    return None;
                }
                if self.stop() {
                    return None;
                }
                let Component::Normal(name) = part else {
                    unreachable!();
                };
                ancestor = child(&ancestor, name);
                let ignored = self.ignored(&ancestor, true, &rules)?;
                if ignored {
                    self.response = SearchPathsResponse::terminal(
                        SearchPathsState::Unavailable,
                        "directory_ignored",
                    );
                    return None;
                }
                if let Ok(child) = open_child(&root, Path::new(name)) {
                    root = child;
                } else {
                    self.response = SearchPathsResponse::terminal(
                        SearchPathsState::Unavailable,
                        "directory_unavailable",
                    );
                    return None;
                }
            }
            Some((root, rules))
        }
        fn workspace(
            &mut self,
            root: &Dir,
            relative: &Path,
            grant: &SearchPathsGrant,
            rules: &[ignore_policy::Rule],
            authorize_external: &dyn Fn(&Path) -> Option<WorkspaceResourceGrant>,
        ) {
            let policy = match git_policy::load(
                grant,
                self.authorize_resource,
                authorize_external,
                &mut || self.tick(),
            ) {
                Ok(policy) => policy,
                Err(reason) => {
                    self.mark(reason);
                    return;
                }
            };
            let incomplete = policy.incomplete;
            let mut inherited = policy.rules;
            inherited.extend_from_slice(rules);
            let rules = inherited.as_slice();
            let mut build_request = self.request.clone();
            build_request.max_entries = 250_000;
            build_request.recursive = false;
            build_request.timeout_ms = self.request.timeout_ms;
            // Inventory acquisition gets a fresh budget of its own from this point.
            let deadline = Deadline::start(self.deadline.clock, self.request.timeout_ms);
            let cancelled = self.cancelled;
            let inventory = workspace_inventory::load(
                self.request,
                policy.fingerprint,
                self.tracked_paths.as_ref(),
                grant,
                &|| {
                    if cancelled() {
                        Err("cancelled")
                    } else if deadline.expired() {
                        Err("time_limit")
                    } else {
                        Ok(())
                    }
                },
                self.authorize_resource,
                &mut |progress| self.resume_workspace(progress, &build_request, grant, rules),
            );
            match inventory {
                Ok((paths, capture_incomplete)) => {
                    if let Ok(workspace_root) =
                        super::super::confined::open_directory(&grant.workspace_root)
                    {
                        self.tracked(&workspace_root, &paths, grant);
                    } else {
                        self.mark("root_unavailable");
                    }
                    if let Some(reason) = capture_incomplete {
                        self.mark(&reason);
                    }
                }
                Err(reason) => self.mark(&reason),
            }
            self.response.entries.sort_by(|left, right| {
                left.score
                    .cmp(&right.score)
                    .then_with(|| left.path.cmp(&right.path))
            });
            if let Some(reason) = incomplete {
                self.mark(reason);
            }
            self.bound(root, relative, grant);
            self.stop();
        }
        fn resume_workspace(
            &self,
            progress: &mut workspace_inventory::Progress,
            request: &SearchPathsRequest,
            grant: &SearchPathsGrant,
            inherited: &[ignore_policy::Rule],
        ) -> Result<(), String> {
            while let Some((relative, depth, rules)) = progress.pending.last().cloned() {
                let directory = super::super::confined::open_directory(&under(
                    &grant.workspace_root,
                    &relative,
                ))
                .map_err(|_| "directory_changed")?;
                let before = workspace_inventory::directory_identity(&directory)?;
                let mut build = Budget::new(
                    request,
                    self.deadline.clock,
                    self.cancelled,
                    self.authorize_resource,
                );
                build.deadline = self.deadline;
                build.root_identity = self.root_identity;
                build.tracked_paths.clone_from(&self.tracked_paths);
                build.capture = Some(std::collections::BTreeSet::new());
                let mut rules = if progress.pending.len() == 1 && progress.directories.is_empty() {
                    inherited.to_vec()
                } else {
                    rules
                };
                if !build.ignore_rules(&directory, &relative, grant, &mut rules)
                    || !build.walk_entries(&directory, &relative, depth, grant, &mut rules)
                    || !build.bound(&directory, &relative, grant)
                {
                    return Err(build
                        .response
                        .reason
                        .unwrap_or_else(|| "inventory_incomplete".into()));
                }
                if workspace_inventory::directory_identity(&directory)? != before {
                    return Err("directory_changed".into());
                }
                let captured = build.capture.take().expect("capture active");
                if progress.paths.len() + captured.len() > 250_000 {
                    return Err("inventory_entry_limit".into());
                }
                progress.bytes = progress.bytes.saturating_add(build.bytes);
                if progress.bytes > 32 * 1024 * 1024 {
                    return Err("inventory_byte_limit".into());
                }
                progress.pending.pop();
                for path in &captured {
                    if let Some(child) = path.strip_suffix('/') {
                        if depth >= request_bound(request.max_depth, 1, 64) {
                            return Err("depth_limit".into());
                        }
                        progress.bytes = progress.bytes.saturating_add(
                            child.len()
                                + rules.len() * std::mem::size_of::<ignore_policy::Rule>()
                                + 128,
                        );
                        if progress.bytes > 32 * 1024 * 1024 {
                            return Err("inventory_byte_limit".into());
                        }
                        progress
                            .pending
                            .push((child.into(), depth + 1, rules.clone()));
                    }
                }
                // Successful enumeration may retain valid peers while skipping
                // non-UTF-8 names. Preserve that status with the cached paths.
                if progress.incomplete.is_none() {
                    progress.incomplete = build.response.reason.take();
                }
                progress.directories.insert(relative, before);
                progress.paths.extend(captured);
                progress.resources.extend(build.resources);
                // UTF-8 omissions are not traversal failure: retain valid peers,
                // but preserve the incomplete evidence through publication/cache hits.
                if progress.incomplete.is_none() {
                    progress.incomplete = build.response.reason;
                }
            }
            Ok(())
        }
        fn mark(&mut self, reason: &str) {
            if self.response.state == SearchPathsState::Complete {
                self.response.state = if reason == "cancelled" {
                    SearchPathsState::Cancelled
                } else {
                    SearchPathsState::Incomplete
                };
                self.response.reason = Some(reason.into());
            }
        }
        fn stop(&mut self) -> bool {
            if (self.cancelled)() {
                self.response.state = SearchPathsState::Cancelled;
                self.response.reason = Some("cancelled".into());
                return true;
            }
            if self.deadline.expired() {
                self.mark("time_limit");
                return true;
            }
            false
        }
        fn tick(&mut self) -> Result<(), &'static str> {
            if !self.stop() {
                return Ok(());
            }
            if self.response.state == SearchPathsState::Cancelled {
                Err("cancelled")
            } else {
                Err("time_limit")
            }
        }
        fn charge(&mut self, bytes: usize) -> bool {
            let Some(total) = self.bytes.checked_add(bytes) else {
                self.mark("byte_limit");
                return false;
            };
            let limit = if self.capture.is_some() {
                32 * 1024 * 1024
            } else {
                request_bound(self.request.max_bytes, 1024, 1_048_576)
            };
            if total > limit {
                self.mark("byte_limit");
                return false;
            }
            self.bytes = total;
            true
        }
        fn admit(&mut self, bytes: usize) -> Result<(), &'static str> {
            self.tick()?;
            if self.charge(bytes) {
                Ok(())
            } else {
                Err("byte_limit")
            }
        }
        fn bound(&mut self, file: &Dir, relative: &Path, grant: &SearchPathsGrant) -> bool {
            if self.stop() {
                return false;
            }
            let valid = (|| {
                if excluded(relative, grant, self.request.include_hidden) {
                    return None;
                }
                let root = super::super::confined::open_directory(&grant.workspace_root).ok()?;
                let root = root.metadata().ok()?;
                if self.root_identity != Some(root.identity()) {
                    return None;
                }
                let current =
                    super::super::confined::open_directory(&under(&grant.workspace_root, relative))
                        .ok()?;
                let current = current.metadata().ok()?;
                let pinned = file.metadata().ok()?;
                (current.identity() == pinned.identity()).then_some(())
            })()
            .is_some();
            if !valid {
                self.mark("directory_changed");
                self.response.entries.clear();
            }
            valid
        }
        fn ignored(
            &mut self,
            path: &Path,
            directory: bool,
            rules: &[ignore_policy::Rule],
        ) -> Option<bool> {
            if self.tracked_paths.as_ref().is_some_and(|paths| {
                path.to_str().is_some_and(|text| paths.contains(text))
                    || (directory
                        && paths
                            .range(format!("{}/", path.display())..)
                            .next()
                            .is_some_and(|text| text.starts_with(&format!("{}/", path.display()))))
            }) {
                return Some(false);
            }
            let mut ancestor = path.parent();
            while let Some(parent) = ancestor.filter(|parent| !parent.as_os_str().is_empty()) {
                match ignore_policy::ignored(parent, true, rules, &mut || self.tick()) {
                    Ok(true) => return Some(true),
                    Ok(false) => (),
                    Err(reason) => {
                        self.mark(reason);
                        return None;
                    }
                }
                ancestor = parent.parent();
            }
            match ignore_policy::ignored(path, directory, rules, &mut || self.tick()) {
                Ok(ignored) => Some(ignored),
                Err(reason) => {
                    self.mark(reason);
                    None
                }
            }
        }
        fn remember(&mut self, file: &Dir, relative: &Path, grant: &SearchPathsGrant) -> bool {
            if !self.bound(file, relative, grant) {
                return false;
            }
            if !self.charge(relative.as_os_str().len().saturating_add(128)) {
                return false;
            }
            let Ok(metadata) = file.metadata() else {
                self.mark("directory_changed");
                return false;
            };
            self.bindings.push((relative.into(), metadata.identity()));
            true
        }
        fn validate_results(&mut self, grant: &SearchPathsGrant) {
            for index in 0..self.bindings.len() {
                if self.stop() {
                    self.response.entries.clear();
                    return;
                }
                let (relative, identity) = &self.bindings[index];
                let matches =
                    super::super::confined::open_directory(&under(&grant.workspace_root, relative))
                        .and_then(|directory| directory.metadata())
                        .is_ok_and(|metadata| metadata.identity() == *identity);
                if !matches {
                    self.mark("directory_changed");
                    self.response.entries.clear();
                    return;
                }
            }
        }
        fn names(
            &mut self,
            file: &Dir,
            relative: &Path,
            grant: &SearchPathsGrant,
        ) -> Option<Vec<String>> {
            if !self.remember(file, relative, grant) {
                return None;
            }
            let Ok(entries) = file.entries() else {
                self.mark("entry_unavailable");
                return None;
            };
            let mut names = Vec::new();
            for entry in entries {
                if (self.capture.is_none() || names.len() % 128 == 0)
                    && !self.bound(file, relative, grant)
                {
                    return None;
                }
                let Ok(entry) = entry else {
                    self.mark("entry_unavailable");
                    return None;
                };
                if self.response.visited_entries >= self.request.max_entries.clamp(1, 250_000) {
                    self.mark("entry_limit");
                    return None;
                }
                self.response.visited_entries += 1;
                if !self.charge(entry.name().len().saturating_add(64)) {
                    return None;
                }
                let Some(name) = entry.name().to_str() else {
                    self.mark("non_utf8_path");
                    continue;
                };
                names.push(name.to_owned());
            }
            if !self.bound(file, relative, grant) {
                return None;
            }
            names.sort();
            Some(names)
        }
        fn ignore_rules(
            &mut self,
            file: &Dir,
            relative: &Path,
            grant: &SearchPathsGrant,
            rules: &mut Vec<ignore_policy::Rule>,
        ) -> bool {
            if !self.bound(file, relative, grant) {
                return false;
            }
            let path = child(relative, ".gitignore");
            if excluded(&path, grant, true) {
                self.mark("ignore_policy_denied");
                return false;
            }
            if self.stop() {
                return false;
            }
            self.resources
                .insert(path.to_string_lossy().into_owned(), None);
            let stat = match file.metadata_at(std::ffi::OsStr::new(".gitignore")) {
                Ok(stat) => stat,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
                Err(_) => {
                    self.mark("ignore_policy_unavailable");
                    return false;
                }
            };
            if stat.kind() != EntryKind::File || stat.len() > 16_384 {
                self.mark("ignore_policy_unavailable");
                return false;
            }
            let Some(path_text) = path.to_str() else {
                self.mark("ignore_policy_unavailable");
                return false;
            };
            let Ok(length) = usize::try_from(stat.len()) else {
                self.mark("ignore_policy_unavailable");
                return false;
            };
            let reserved = length.saturating_add(1);
            if !self.charge(reserved.saturating_mul(8).saturating_add(128)) {
                return false;
            }
            let Some(resource) = (self.authorize_resource)(path_text) else {
                self.mark("ignore_policy_denied");
                self.stop();
                return false;
            };
            if self.stop() {
                return false;
            }
            if resource.workspace_root != grant.workspace_root || resource.path != path_text {
                self.mark("ignore_grant_mismatch");
                return false;
            }
            if !self.bound(file, relative, grant) {
                return false;
            }
            let bytes = match read_policy(&resource, &stat, reserved, &mut || self.tick()) {
                Ok(bytes) => bytes,
                Err(reason) => {
                    self.mark(reason);
                    return false;
                }
            };
            if !self.bound(file, relative, grant) {
                return false;
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                self.mark("ignore_policy_unsupported");
                return false;
            };
            let parsed = match ignore_policy::parse(
                relative,
                text,
                1024_usize.saturating_sub(rules.len()),
                &mut |cost| self.admit(cost),
            ) {
                Ok(parsed) => parsed,
                Err(reason) => {
                    self.mark(reason);
                    return false;
                }
            };
            self.resources.insert(
                path.to_string_lossy().into_owned(),
                Some(<sha2::Sha256 as sha2::Digest>::digest(&bytes).into()),
            );
            rules.extend(parsed);
            true
        }
        fn candidate(&mut self, path: &str, kind: SearchPathKind) -> bool {
            if let Some(capture) = self.capture.as_mut() {
                if capture.len() >= 250_000 {
                    self.mark("inventory_entry_limit");
                    return false;
                }
                if !self.charge(path.len() + 64) {
                    return false;
                }
                let captured = if kind == SearchPathKind::Directory {
                    format!("{path}/")
                } else {
                    path.into()
                };
                self.capture
                    .as_mut()
                    .expect("capture active")
                    .insert(captured);
                return true;
            }
            let request = self.request;
            let matched = match matcher::find(path, &request.search_query, &mut || self.tick()) {
                Ok(Some(matched)) => matched,
                Ok(None) => return true,
                Err(reason) => {
                    self.mark(reason);
                    return false;
                }
            };
            let entry = SearchPathEntry {
                path: path.into(),
                kind,
                score: u64::try_from(matched.score).unwrap_or(u64::MAX),
                match_ranges: matched.ranges,
            };
            let limit = request_bound(request.max_results, 1, 256);
            if self.response.entries.len() == limit {
                let worst = self
                    .response
                    .entries
                    .iter()
                    .enumerate()
                    .max_by(|(_, left), (_, right)| {
                        left.score
                            .cmp(&right.score)
                            .then_with(|| left.path.cmp(&right.path))
                    })
                    .map(|(index, _)| index)
                    .expect("nonempty bounded results");
                self.mark("result_limit");
                let old = &self.response.entries[worst];
                if (entry.score, &entry.path) >= (old.score, &old.path) {
                    return true;
                }
                let old_bytes = old.path.len() * 6 + old.match_ranges.len() * 32 + 128;
                self.bytes = self.bytes.saturating_sub(old_bytes);
                self.response.entries.swap_remove(worst);
            }
            if !self.charge(entry.path.len() * 6 + entry.match_ranges.len() * 32 + 128) {
                return false;
            }
            self.response.entries.push(entry);
            true
        }
        fn rank_prepared<'a>(
            &mut self,
            prepared: &'a prepared::Prepared,
            grant: &SearchPathsGrant,
        ) -> Option<Vec<(usize, &'a str, SearchPathKind)>> {
            let query = matcher::Query::new(&self.request.search_query);
            let mut ranked = Vec::new();
            let directory = self.request.directory.as_str();
            let prefix = if directory.is_empty() {
                String::new()
            } else {
                format!("{directory}/")
            };
            let base_depth = directory.bytes().filter(|byte| *byte == b'/').count()
                + usize::from(!directory.is_empty());
            for (index, entry) in prepared.entries.iter().enumerate() {
                if index % 128 == 0 && self.stop() {
                    return None;
                }
                if (!self.request.include_hidden && entry.hidden)
                    || !entry.path.starts_with(&prefix)
                    || grant
                        .excluded_prefixes
                        .iter()
                        .any(|prefix| Path::new(&entry.path).starts_with(prefix))
                {
                    continue;
                }
                let depth = entry.depth - base_depth;
                if depth == 0
                    || depth > request_bound(self.request.max_depth, 1, 64)
                    || (!self.request.recursive && depth != 1)
                {
                    continue;
                }
                self.response.visited_entries += 1;
                if self.response.visited_entries > self.request.max_entries.clamp(1, 250_000) {
                    self.mark("entry_limit");
                    return None;
                }
                if let Some(score) = query.score(&entry.lower, entry.mask) {
                    ranked.push((score, entry.path.as_str(), entry.kind));
                }
            }
            Some(ranked)
        }
        fn tracked(
            &mut self,
            root: &Dir,
            paths: &std::sync::Arc<std::collections::BTreeSet<String>>,
            grant: &SearchPathsGrant,
        ) {
            let prepared = match prepared::load(
                paths,
                self.request.scope == super::SearchPathsScope::Workspace,
                &mut || self.tick(),
            ) {
                Ok(prepared) => prepared,
                Err(reason) => {
                    self.mark(reason);
                    return;
                }
            };
            let Some(mut ranked) = self.rank_prepared(&prepared, grant) else {
                return;
            };
            ranked.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(right.1)));
            if self.stop() {
                return;
            }
            for (_, path, kind) in ranked {
                if self.response.entries.len() >= request_bound(self.request.max_results, 1, 256) {
                    self.mark("result_limit");
                    break;
                }
                if !self.bound(root, Path::new(""), grant) {
                    return;
                }
                let path_ref = Path::new(path);
                let Some(parent) = path_ref.parent() else {
                    continue;
                };
                let Ok(directory) =
                    super::super::confined::open_directory(&under(&grant.workspace_root, parent))
                else {
                    continue;
                };
                if !self.remember(&directory, parent, grant) {
                    return;
                }
                let Some(name) = path_ref.file_name() else {
                    continue;
                };
                // Never follow links: the entry itself must still have the indexed kind.
                let Ok(stat) = directory.metadata_at(name) else {
                    continue;
                };
                if (kind == SearchPathKind::File && stat.kind() != EntryKind::File)
                    || (kind == SearchPathKind::Directory && stat.kind() != EntryKind::Directory)
                {
                    continue;
                }
                if !self.candidate(path, kind) {
                    return;
                }
            }
            self.validate_results(grant);
        }
        fn walk(
            &mut self,
            file: &Dir,
            relative: &Path,
            depth: usize,
            grant: &SearchPathsGrant,
            rules: &mut Vec<ignore_policy::Rule>,
        ) -> bool {
            let inherited = rules.len();
            if !self.ignore_rules(file, relative, grant, rules) {
                return false;
            }
            let result = self.walk_entries(file, relative, depth, grant, rules);
            let bound = self.bound(file, relative, grant);
            rules.truncate(inherited);
            result && bound
        }
        fn walk_entries(
            &mut self,
            file: &Dir,
            relative: &Path,
            depth: usize,
            grant: &SearchPathsGrant,
            rules: &mut Vec<ignore_policy::Rule>,
        ) -> bool {
            let Some(names) = self.names(file, relative, grant) else {
                return false;
            };
            for (index, name) in names.into_iter().enumerate() {
                if (self.capture.is_none() || index % 128 == 0)
                    && !self.bound(file, relative, grant)
                {
                    return false;
                }
                let path = child(relative, &name);
                if excluded(&path, grant, self.request.include_hidden) {
                    continue;
                }
                // Never follows links; links and special files are not candidates.
                let Ok(stat) = file.metadata_at(std::ffi::OsStr::new(&name)) else {
                    self.mark("entry_unavailable");
                    continue;
                };
                let kind = match stat.kind() {
                    EntryKind::File => SearchPathKind::File,
                    EntryKind::Directory => SearchPathKind::Directory,
                    EntryKind::Symlink | EntryKind::Other => continue,
                };
                match self.ignored(&path, kind == SearchPathKind::Directory, rules) {
                    Some(true) => continue,
                    Some(false) => (),
                    None => return false,
                }
                if self.capture.is_none() && !self.bound(file, relative, grant) {
                    return false;
                }
                let path_text = path.to_str().expect("validated UTF-8 path");
                if !self.candidate(path_text, kind) {
                    return false;
                }
                if kind == SearchPathKind::Directory && self.request.recursive {
                    if depth >= request_bound(self.request.max_depth, 1, 64) {
                        self.mark("depth_limit");
                        continue;
                    }
                    match open_child(file, Path::new(&name)) {
                        Ok(child) => {
                            if !self.walk(&child, &path, depth + 1, grant, rules) {
                                return false;
                            }
                        }
                        Err(_) => self.mark("entry_unavailable"),
                    }
                }
            }
            true
        }
    }

    fn valid_grant(grant: &SearchPathsGrant) -> bool {
        grant.workspace_root.is_absolute()
            && grant.workspace_root.components().all(|part| {
                matches!(
                    part,
                    Component::Prefix(_) | Component::RootDir | Component::Normal(_)
                )
            })
            && grant.workspace_root.as_os_str().len() <= 4096
            && grant.workspace_root.components().count() <= 64
            && grant.excluded_prefixes.len() <= 4096
            && grant
                .excluded_prefixes
                .iter()
                .all(|prefix| valid_relative(prefix))
            && grant
                .excluded_prefixes
                .iter()
                .map(|prefix| prefix.as_os_str().len())
                .sum::<usize>()
                <= 262_144
    }

    pub(super) fn search_with_metadata(
        request: &SearchPathsRequest,
        grant: &SearchPathsGrant,
        clock: &dyn SearchClock,
        cancelled: &dyn Fn() -> bool,
        authorize_resource: &dyn Fn(&str) -> Option<WorkspaceResourceGrant>,
        authorize_external: &dyn Fn(&Path) -> Option<WorkspaceResourceGrant>,
        use_inventory: bool,
    ) -> SearchPathsResponse {
        let mut budget = Budget::new(request, clock, cancelled, authorize_resource);
        if budget.stop() {
            return budget.response;
        }
        if !valid_request(request) || !valid_grant(grant) {
            return SearchPathsResponse::terminal(SearchPathsState::Unavailable, "invalid_grant");
        }
        let relative = Path::new(&request.directory);
        if excluded(relative, grant, request.include_hidden) {
            return SearchPathsResponse::terminal(
                SearchPathsState::Unavailable,
                "directory_denied",
            );
        }
        // Reuse canonical no-follow handle traversal; never canonicalize untrusted
        // paths via symlink-following filesystem operations. No regular file is opened.
        let Ok(root) = super::super::confined::open_directory(&grant.workspace_root) else {
            return SearchPathsResponse::terminal(
                SearchPathsState::Unavailable,
                "root_unavailable",
            );
        };
        let Ok(metadata) = root.metadata() else {
            return SearchPathsResponse::terminal(
                SearchPathsState::Unavailable,
                "root_unavailable",
            );
        };
        if metadata.kind() != EntryKind::Directory {
            return SearchPathsResponse::terminal(
                SearchPathsState::Unavailable,
                "root_unavailable",
            );
        }
        budget.root_identity = Some(metadata.identity());
        let tracked = if use_inventory {
            match inventory::load(
                request,
                grant,
                authorize_resource,
                authorize_external,
                &mut || budget.tick(),
            ) {
                Ok(paths) => paths,
                Err(reason) => {
                    budget.mark(reason);
                    return budget.response;
                }
            }
        } else {
            None
        };
        if request.scope == super::SearchPathsScope::Tracked {
            let Some(paths) = tracked else {
                let mut response =
                    SearchPathsResponse::terminal(SearchPathsState::Unavailable, "non_repository");
                response.effective_scope = request.scope;
                return response;
            };
            budget.tracked(&root, &paths, grant);
            budget.bound(&root, Path::new(""), grant);
            budget.stop();
            budget.response.entries.sort_by(|left, right| {
                left.score
                    .cmp(&right.score)
                    .then_with(|| left.path.cmp(&right.path))
            });
            return budget.response;
        }
        budget.tracked_paths = tracked;
        let Some((root, mut rules)) = budget.descend(root, relative, grant) else {
            return budget.response;
        };
        if use_inventory && request.scope == super::SearchPathsScope::Workspace {
            budget.workspace(&root, relative, grant, &rules, authorize_external);
            return budget.response;
        }
        budget.walk(&root, relative, 1, grant, &mut rules);
        budget.bound(&root, relative, grant);
        budget.validate_results(grant);
        budget.stop();
        budget.response.entries.sort_by(|left, right| {
            left.score
                .cmp(&right.score)
                .then_with(|| left.path.cmp(&right.path))
        });
        budget.response
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
fn search(
    request: &SearchPathsRequest,
    grant: &SearchPathsGrant,
    cancelled: &dyn Fn() -> bool,
    authorize_resource: &dyn Fn(&str) -> Option<WorkspaceResourceGrant>,
) -> SearchPathsResponse {
    walk::search_with_metadata(
        request,
        grant,
        &SystemClock,
        cancelled,
        authorize_resource,
        &|_| None,
        false,
    )
}

#[cfg(test)]
fn inventory_search(
    request: &SearchPathsRequest,
    grant: &SearchPathsGrant,
    cancelled: &dyn Fn() -> bool,
    authorize_resource: &dyn Fn(&str) -> Option<WorkspaceResourceGrant>,
) -> SearchPathsResponse {
    search_with_metadata(
        request,
        grant,
        &SystemClock,
        cancelled,
        authorize_resource,
        &|_| None,
    )
}
