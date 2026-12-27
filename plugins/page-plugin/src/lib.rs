#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Agent-authored HTML pages.
//!
//! * Tools `page_create` and `page_update` (full replacement or a patch by element id) write
//!   versioned pages to the session's page store; `page_open` (inline, panel, browser or file)
//!   shows a stored version. Each returns a [`bcode_page_models::PAGE_ARTIFACT_SCHEMA`]
//!   artifact whose metadata is the renderable [`PageRef`]. Model-visible output is a short,
//!   bounded confirmation with the page's fallback text.
//! * External resources the HTML references by absolute URL (scripts, stylesheets, images,
//!   media) are fetched when a page is written, as the `[page] sources` policy allows, and
//!   stored as page assets ([`bcode_page::resources`]). URLs the policy asks about need the
//!   tool approval first (preparation reports them as web operations), unless the page store
//!   already holds them. The result reports what was not fetched.
//! * Service `page/v1` ([`contract`]) serves a page on its own localhost origin for the
//!   browser view ([`serve`]), stores the `page` fences of assistant messages and handles
//!   their external resources, and hands a session the messages its served pages sent.
//! * Prompt contributions tell the model when and how to show answers as pages.
//! * The TUI adapter (feature `tui`) renders the artifact's header and embeds the page; the
//!   host lays it out with `bmux_html_view`. Without this plugin the artifact shows its
//!   generic fallback (title and fallback text).

pub(crate) mod fences;
mod guidance;
#[cfg(feature = "tui")]
mod page_tui;
pub mod serve;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use bcode_page::resources::{
    FetchLimits, Fetcher, ResourceIssue, SourceDecision, SourceRules, Transport,
};
use bcode_page::store::{AssetInput, PageDraft, PageStore};
use bcode_page_models::{
    FenceResourcesRequest, LibraryRange, NetworkPolicy, ObserveMessageRequest,
    PAGE_ARTIFACT_SCHEMA, PAGE_ARTIFACT_SCHEMA_VERSION, PAGE_PLUGIN_ID, PageId, PageOpen,
    PageOwner, PagePolicy, PageRef, PageResourcesResponse, PageVersionRecord,
    PendingFenceResources, ReadLibraryRangeRequest, ResolveFenceResourcesRequest, ScriptPolicy,
    ServePageRequest, ServePageResponse, TakePageMessagesRequest, TakePageMessagesResponse,
    contract,
};
use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::{PluginConfigContext, prompt_contribution};
use bcode_tool::{
    ToolArtifact, ToolDefinition, ToolInvocationRequest, ToolInvocationResponse,
    ToolInvocationResult, ToolList,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Tool names.
pub const PAGE_CREATE: &str = "page_create";
/// See [`PAGE_CREATE`].
pub const PAGE_UPDATE: &str = "page_update";
/// See [`PAGE_CREATE`].
pub const PAGE_OPEN: &str = "page_open";
/// Most bytes of fallback text echoed to the model.
pub const MAX_OUTPUT_FALLBACK_BYTES: usize = 2048;

/// Page plugin.
pub struct PagePlugin {
    server: Arc<serve::PageServer>,
    fetcher: Arc<dyn Fetcher + Send + Sync>,
}

impl Default for PagePlugin {
    fn default() -> Self {
        Self {
            server: Arc::default(),
            fetcher: Arc::new(bcode_page::fetch::HttpFetcher::new()),
        }
    }
}

impl PagePlugin {
    /// A plugin that fetches page resources with `fetcher`.
    #[must_use]
    pub fn with_fetcher(fetcher: Arc<dyn Fetcher + Send + Sync>) -> Self {
        Self {
            server: Arc::default(),
            fetcher,
        }
    }
}

/// `[page] sources` as delivered to the plugin.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct SourcesConfig {
    allow: Vec<String>,
    ask: Vec<String>,
    deny: Vec<String>,
}

/// `[page.limits]` as delivered to the plugin.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct LimitsConfig {
    library_mb: Option<u32>,
}

/// `[page]` configuration as delivered to the plugin (merged by the host from `[page]`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct PluginPageConfig {
    limits: LimitsConfig,
    /// `[page] inline`: whether fences render as pages (default on).
    inline: Option<bool>,
    /// `[plugins.config."bcode.page"] guidance`: see [`guidance::GuidanceMode`].
    guidance: Option<String>,
    js: Option<String>,
    network: Option<String>,
    network_hosts: Vec<String>,
    browser: Option<String>,
    open_default: Option<String>,
    sources: SourcesConfig,
}

impl PluginPageConfig {
    /// The configuration, or why it cannot be read: it may turn scripts off or deny sources.
    fn of(settings: &PluginConfigContext) -> Result<Self, String> {
        if settings.config.is_null() {
            return Ok(Self::default());
        }
        serde_json::from_value(settings.config.clone())
            .map_err(|error| format!("the [page] configuration cannot be read: {error}"))
    }

    fn source_rules(&self) -> SourceRules {
        SourceRules {
            allow: self.sources.allow.clone(),
            ask: self.sources.ask.clone(),
            deny: self.sources.deny.clone(),
        }
    }

    /// `policy` narrowed by configuration (scripts off, network denied or host-limited).
    fn cap(&self, policy: &PagePolicy) -> PagePolicy {
        let mut capped = policy.clone();
        if self.js.as_deref() == Some("off") {
            capped.js = ScriptPolicy::Off;
        }
        let allow = self.network.as_deref() == Some("allow");
        capped.network = match (&policy.network, allow) {
            (NetworkPolicy::Deny, _) | (_, false) => NetworkPolicy::Deny,
            (NetworkPolicy::Allow { hosts }, true) if self.network_hosts.is_empty() => {
                NetworkPolicy::Allow {
                    hosts: hosts.clone(),
                }
            }
            (NetworkPolicy::Allow { hosts }, true) => {
                let configured = self.network_hosts.iter().cloned().collect();
                let hosts = if hosts.is_empty() {
                    configured
                } else {
                    hosts.intersection(&configured).cloned().collect()
                };
                if hosts.is_empty() {
                    NetworkPolicy::Deny
                } else {
                    NetworkPolicy::Allow { hosts }
                }
            }
        };
        capped
    }

    /// Fetch bounds: the defaults, with libraries capped by `[page.limits] library_mb`
    /// (never above what the page store keeps).
    fn fetch_limits(&self) -> FetchLimits {
        self.limits
            .library_mb
            .map_or_else(FetchLimits::default, FetchLimits::with_library_mb)
    }

    fn browser_file(&self) -> bool {
        self.browser.as_deref() == Some("file")
    }

    fn default_open(&self) -> PageOpen {
        match self.open_default.as_deref() {
            Some("panel") => PageOpen::Panel,
            Some("browser") => PageOpen::Browser,
            Some("file") => PageOpen::File,
            _ => PageOpen::Inline,
        }
    }
}

impl Plugin for PagePlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_tool::contract::v2::Tool>()
            .provide::<dyn contract::v1::Page>()
            .provide::<dyn prompt_contribution::contract::v1::PromptContribution>();
    }

    fn deactivate(
        &self,
        _cx: &mut author::Deactivation,
    ) -> impl Future<Output = author::Result<()>> + Send {
        self.server.shutdown();
        std::future::ready(Ok(()))
    }
}

/// The plugin configuration the host resolved for the invocation `cx` serves.
fn configuration(cx: &Call) -> author::Result<PluginPageConfig> {
    bcode_plugin_sdk::definition::product_invocation(cx)
        .map_err(|error| author::Error::service("unavailable", error.message()))
        .and_then(|invocation| {
            PluginPageConfig::of(&invocation.config)
                .map_err(|error| author::Error::service("invalid_configuration", error))
        })
}

/// The page tools.
impl bcode_tool::contract::v2::Tool for PagePlugin {
    fn list_tools(&self, _cx: &Call) -> impl Future<Output = author::Result<ToolList>> + Send {
        std::future::ready(Ok(ToolList::with_runtime_stable_discovery(
            tool_definitions(),
            |_tool| bcode_tool::ToolDiscoveryPolicy::new(true),
        )))
    }

    fn prepare_tool(
        &self,
        cx: &Call,
        request: bcode_tool::ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<bcode_tool::ToolPreparationResponse>> + Send {
        std::future::ready(configuration(cx).and_then(|config| {
            prepare_tool(&request, tool_definitions(), |request, definition| {
                page_policy_operation(request, definition, &config)
            })
            .map_err(author::Error::from)
        }))
    }

    fn invoke_tool(
        &self,
        cx: &Call,
        request: ToolInvocationRequest,
        _events: bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<bcode_tool::ToolEvent>,
        cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> impl Future<Output = author::Result<ToolInvocationResponse>> + Send {
        std::future::ready(if cancellation.is_cancelled() {
            Ok(tool_error("page tool cancelled".to_owned()))
        } else {
            configuration(cx).map(|config| self.invoke_tool(&request, &config))
        })
    }
}

/// The page view service: browser serving, fence resources and page messages.
impl contract::v1::Page for PagePlugin {
    fn serve(
        &self,
        cx: &Call,
        request: ServePageRequest,
    ) -> impl Future<Output = author::Result<ServePageResponse>> + Send {
        std::future::ready(
            configuration(cx).and_then(|config| self.serve_for_client(request, &config)),
        )
    }

    fn observe_message(
        &self,
        cx: &Call,
        request: ObserveMessageRequest,
    ) -> impl Future<Output = author::Result<PageResourcesResponse>> + Send {
        std::future::ready(configuration(cx).and_then(|config| {
            fences::observe_message(self.fetcher.as_ref(), &config, &request)
                .map_err(|error| author::Error::service("observe_failed", error))
        }))
    }

    fn resolve_fence_resources(
        &self,
        cx: &Call,
        request: ResolveFenceResourcesRequest,
    ) -> impl Future<Output = author::Result<PageResourcesResponse>> + Send {
        std::future::ready(configuration(cx).and_then(|config| {
            fences::resolve(self.fetcher.as_ref(), &config, &request)
                .map_err(|error| author::Error::service("resolve_failed", error))
        }))
    }

    fn pending_fence_resources(
        &self,
        _cx: &Call,
        request: FenceResourcesRequest,
    ) -> impl Future<Output = author::Result<PendingFenceResources>> + Send {
        std::future::ready(
            fences::pending(&request)
                .map_err(|error| author::Error::service("pending_failed", error)),
        )
    }

    fn read_library_range(
        &self,
        _cx: &Call,
        request: ReadLibraryRangeRequest,
    ) -> impl Future<Output = author::Result<LibraryRange>> + Send {
        std::future::ready(
            fences::library_range(&request)
                .map_err(|error| author::Error::service("read_failed", error)),
        )
    }

    fn take_messages(
        &self,
        _cx: &Call,
        request: TakePageMessagesRequest,
    ) -> impl Future<Output = author::Result<TakePageMessagesResponse>> + Send {
        std::future::ready(Ok(self.server.take_messages(&request.session_id)))
    }
}

/// Guidance on when to show answers as pages.
impl prompt_contribution::contract::v1::PromptContribution for PagePlugin {
    fn contribute(
        &self,
        cx: &Call,
        request: prompt_contribution::PromptContributionRequest,
    ) -> impl Future<Output = author::Result<prompt_contribution::PromptContributionResponse>> + Send
    {
        std::future::ready(configuration(cx).map(|config| {
            prompt_contribution::PromptContributionResponse {
                sections: guidance::configured_sections(&request, &config),
            }
        }))
    }
}

// ---- tool arguments ------------------------------------------------------------------------

/// One asset supplied by the model.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct AssetArgument {
    /// Base64 bytes.
    base64: String,
    /// Media type.
    content_type: String,
}

/// Policy fields the model may set; configuration narrows them.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PolicyArgument {
    js: Option<ScriptPolicy>,
    network_hosts: Option<Vec<String>>,
    storage: Option<bcode_page_models::StoragePolicy>,
    open: Option<PageOpen>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateArguments {
    page_id: Option<String>,
    title: Option<String>,
    html: String,
    #[serde(default)]
    assets: BTreeMap<String, AssetArgument>,
    #[serde(default)]
    policy: PolicyArgument,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchArgument {
    element_id: String,
    html: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateArguments {
    page_id: String,
    html: Option<String>,
    patch: Option<PatchArgument>,
    title: Option<String>,
    #[serde(default)]
    assets: BTreeMap<String, AssetArgument>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenArguments {
    page_id: String,
    version: Option<u32>,
    target: Option<PageOpen>,
}

/// Preparation descriptor: the session's artifact root, when the session has one, the
/// external resources the invocation may fetch, and where a page opens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PageDescriptor {
    artifact_root: Option<PathBuf>,
    /// The session that owns the pages; it gets the messages a served page sends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    /// Where `page_open` opens the page, as the approval names it. `None` when the call names
    /// no target and the page did not exist yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open: Option<PageOpen>,
    /// URLs the invocation may fetch: allowed by `[page] sources`, or asked about (they are
    /// the preparation's web operations, which the approval covers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    fetch: Vec<String>,
    /// URLs not fetched, with the reason (denied by `[page] sources`, not https, over the
    /// resource count bound).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    skipped: Vec<SkippedResource>,
}

/// A resource preparation decided not to fetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SkippedResource {
    url: String,
    reason: String,
}

/// The HTML a page tool call writes that may reference new external resources: the page of
/// `page_create`, the replacement or patch of `page_update`.
fn written_html(name: &str, arguments: &serde_json::Value) -> Result<Option<String>, String> {
    Ok(match name {
        PAGE_CREATE => Some(
            serde_json::from_value::<CreateArguments>(arguments.clone())
                .map_err(|error| format!("invalid {PAGE_CREATE} arguments: {error}"))?
                .html,
        ),
        PAGE_UPDATE => {
            let arguments = serde_json::from_value::<UpdateArguments>(arguments.clone())
                .map_err(|error| format!("invalid {PAGE_UPDATE} arguments: {error}"))?;
            arguments
                .html
                .or_else(|| arguments.patch.map(|patch| patch.html))
        }
        _ => None,
    })
}

/// External resources of written HTML, sorted by the source policy: what may be fetched
/// without asking, what needs the approval, and what is skipped.
#[derive(Debug, Default)]
struct ResourcePlan {
    allowed: Vec<String>,
    asked: Vec<String>,
    skipped: Vec<SkippedResource>,
}

/// Whether the page store already holds `resource` as fetched before (and, when the element
/// pins it with `integrity`, the stored copy matches): writing it reaches no network.
fn already_stored(
    store: Option<&PageStore>,
    resource: &bcode_page::resources::ResourceRef,
) -> bool {
    store
        .and_then(|store| store.known_source(resource.url.as_str()).ok().flatten())
        .is_some_and(|(_, bytes)| {
            resource.integrity.as_deref().is_none_or(|integrity| {
                bcode_page::resources::verify_integrity(integrity, &bytes).is_ok()
            })
        })
}

fn resource_plan(
    html: &str,
    rules: &SourceRules,
    transport: &Transport,
    store: Option<&PageStore>,
) -> ResourcePlan {
    let limit = FetchLimits::default().max_resources;
    let mut plan = ResourcePlan::default();
    for resource in bcode_page::resources::discover(html, None) {
        let url = resource.url.to_string();
        let skip = |reason: String| SkippedResource {
            url: url.clone(),
            reason,
        };
        if let Err(reason) = transport.admits(&resource.url) {
            plan.skipped.push(skip(reason));
            continue;
        }
        let decision = rules.decide(&resource.url);
        if decision == SourceDecision::Deny {
            plan.skipped
                .push(skip("denied by [page] sources".to_owned()));
            continue;
        }
        if plan.allowed.len() + plan.asked.len() >= limit {
            plan.skipped
                .push(skip(format!("a page fetches at most {limit} resources")));
            continue;
        }
        // A resource fetched for an earlier page is reused from the store: no web operation.
        if decision == SourceDecision::Allow || already_stored(store, &resource) {
            plan.allowed.push(url);
        } else {
            plan.asked.push(url);
        }
    }
    plan
}

fn artifact_root(request: &bcode_tool::ToolPreparationRequest) -> Result<Option<PathBuf>, String> {
    let mut entries = request
        .host_context
        .iter()
        .filter(|entry| entry.schema == bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA);
    let Some(entry) = entries.next() else {
        return Ok(None);
    };
    if entries.next().is_some() {
        return Err("duplicate artifact host context".to_owned());
    }
    if entry.schema_version != bcode_tool::TOOL_ARTIFACT_CONTEXT_SCHEMA_VERSION {
        return Err(format!(
            "unsupported artifact host context version {}",
            entry.schema_version
        ));
    }
    let root = entry
        .payload
        .get("root")
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| "artifact host context root is missing".to_owned())?;
    if !root.is_absolute() {
        return Err("artifact root must be absolute".to_owned());
    }
    Ok(Some(root))
}

/// Whether a page opened at `target` leaves the transcript, which needs the user's approval.
const fn opens_outside(target: PageOpen) -> bool {
    matches!(target, PageOpen::Browser | PageOpen::File)
}

/// The page a `page_open` call names: the version it asks for, else the latest.
fn page_to_open(
    store: &PageStore,
    arguments: &OpenArguments,
) -> Result<Option<PageVersionRecord>, String> {
    let page_id = PageId::new(arguments.page_id.clone()).map_err(|error| error.to_string())?;
    arguments
        .version
        .map_or_else(
            || store.latest(&page_id),
            |version| store.get(&page_id, bcode_page_models::PageVersion(version)),
        )
        .map_err(|error| error.to_string())
}

/// Where a `page_open` call opens its page: the target it names, else the one stored with the
/// page. `None` when neither is known.
fn open_target(
    arguments: &OpenArguments,
    store: Option<&PageStore>,
    config: &PluginPageConfig,
) -> Option<PageOpen> {
    let target = arguments.target.or_else(|| {
        store
            .and_then(|store| page_to_open(store, arguments).ok().flatten())
            .map(|record| record.policy.open)
    })?;
    Some(if target == PageOpen::Browser && config.browser_file() {
        PageOpen::File
    } else {
        target
    })
}

/// What the approval of opening `page_id` at `target` says.
fn open_summary(page_id: &str, target: PageOpen) -> Option<String> {
    let page = PageId::new(page_id).map_or_else(
        |_| "a page".to_owned(),
        |page_id| format!("page `{page_id}`"),
    );
    match target {
        PageOpen::Browser => Some(format!("Opens {page} in your browser")),
        PageOpen::File => Some(format!(
            "Exports {page} to an .html file and opens it in your browser"
        )),
        PageOpen::Inline | PageOpen::Panel => None,
    }
}

fn page_policy_operation(
    request: &bcode_tool::ToolPreparationRequest,
    definition: &ToolDefinition,
    config: &PluginPageConfig,
) -> Result<bcode_plugin_sdk::ToolPolicyPreparation, String> {
    let artifact_root = artifact_root(request)?;
    let store = artifact_root.as_deref().map(PageStore::for_artifact_root);
    let plan =
        written_html(&definition.name, &request.invocation.arguments)?.map_or_default(|html| {
            resource_plan(
                &html,
                &config.source_rules(),
                &Transport::from_environment(),
                store.as_ref(),
            )
        });
    let opened = (definition.name == PAGE_OPEN)
        .then(|| serde_json::from_value::<OpenArguments>(request.invocation.arguments.clone()))
        .transpose()
        .map_err(|error| format!("invalid {PAGE_OPEN} arguments: {error}"))?;
    let open = opened
        .as_ref()
        .and_then(|arguments| open_target(arguments, store.as_ref(), config));
    let summary = opened
        .as_ref()
        .zip(open)
        .and_then(|(arguments, target)| open_summary(&arguments.page_id, target));
    let descriptor = PageDescriptor {
        artifact_root,
        session_id: bcode_tool::ToolSessionRuntimeContext::from_host_context(&request.host_context)
            .map(|context| context.session_id),
        open,
        fetch: plan.allowed.iter().chain(&plan.asked).cloned().collect(),
        skipped: plan.skipped,
    };
    // Creating and updating pages writes only the session's own page store; fetching the
    // resources a page references reads the network (web operations the approval lists), and
    // opening a page in a browser or as a file is a user-visible side effect: both ask first.
    let mut web = plan
        .asked
        .into_iter()
        .map(|url| bcode_plugin_sdk::ToolPolicyOperation::Web { url: Some(url) })
        .collect::<Vec<_>>();
    let (requires_permission, operation) = if open.is_some_and(opens_outside) {
        (true, bcode_plugin_sdk::ToolPolicyOperation::Mutating)
    } else if web.len() > 1 {
        (
            true,
            bcode_plugin_sdk::ToolPolicyOperation::Compound { operations: web },
        )
    } else if let Some(operation) = web.pop() {
        (true, operation)
    } else {
        (false, bcode_plugin_sdk::ToolPolicyOperation::ReadOnly)
    };
    let preparation = bcode_plugin_sdk::ToolPolicyPreparation::new(requires_permission, operation)
        .with_identity(bcode_plugin_sdk::ToolPolicyIdentity {
            permission_category: Some("page".to_owned()),
            ..bcode_plugin_sdk::ToolPolicyIdentity::default()
        })
        .with_descriptor(serde_json::to_value(descriptor).map_err(|error| error.to_string())?);
    Ok(match summary {
        Some(summary) => preparation.with_summary(summary),
        None => preparation,
    })
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

fn assets(arguments: &BTreeMap<String, AssetArgument>) -> Result<Vec<AssetInput>, String> {
    arguments
        .iter()
        .map(|(path, asset)| {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(asset.base64.trim())
                .map_err(|error| format!("asset {path}: invalid base64: {error}"))?;
            Ok(AssetInput {
                path: bcode_page::html::normalize_relative(path),
                content_type: asset.content_type.clone(),
                bytes,
            })
        })
        .collect()
}

fn fresh_page_id(store: &PageStore) -> Result<PageId, String> {
    for index in 1..10_000 {
        let id = PageId::new(format!("page-{index}")).map_err(|error| error.to_string())?;
        if store
            .versions(&id)
            .map_err(|error| error.to_string())?
            .is_empty()
        {
            return Ok(id);
        }
    }
    PageId::new(format!("page-{}", now_ms())).map_err(|error| error.to_string())
}

const fn tool_error(output: String) -> ToolInvocationResponse {
    ToolInvocationResponse {
        output,
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

/// The tool response of a stored version: a bounded confirmation and a page artifact.
fn page_response(
    tool_call_id: &str,
    verb: &str,
    page: &PageRef,
    extra: Option<String>,
) -> ToolInvocationResponse {
    let title = page.display_title().to_owned();
    let version = page
        .version
        .map_or_else(String::new, |version| format!(" {version}"));
    let mut output = format!("{verb} page `{}`{version} \"{title}\".", page.page_id);
    if let Some(extra) = extra {
        output.push(if extra.contains('\n') { '\n' } else { ' ' });
        output.push_str(&extra);
    }
    if page.html.is_none() {
        output.push_str(" The page is too large to render inline; open it in a browser.");
    }
    output.push_str("\n\nFallback text:\n");
    output.push_str(&bcode_page::bounded(
        &page.fallback_text,
        MAX_OUTPUT_FALLBACK_BYTES,
    ));
    let artifact_id = format!(
        "{tool_call_id}-page-{}-{}",
        page.page_id,
        page.version.map_or(0, |version| version.0)
    );
    // Libraries are served by this artifact's references (the shared stored copy), never
    // inlined into the page.
    let mut page = page.clone();
    let refs = page
        .libraries
        .iter()
        .map(|library| bcode_tool::ToolArtifactRef {
            key: bcode_page_models::library_reference_key(&library.asset.digest),
            content_type: Some(library.asset.content_type.clone()),
            storage_uri: Some(PageStore::asset_relative_path(&library.asset.digest)),
            byte_len: Some(library.asset.byte_len),
            metadata: None,
        })
        .collect::<Vec<_>>();
    page.library_artifact = (!refs.is_empty()).then(|| artifact_id.clone());
    let metadata = serde_json::to_value(&page).unwrap_or(serde_json::Value::Null);
    ToolInvocationResponse {
        output,
        is_error: false,
        content: Vec::new(),
        full_output: None,
        result: Some(ToolInvocationResult::Artifact {
            artifact: ToolArtifact {
                artifact_id,
                producer_plugin_id: PAGE_PLUGIN_ID.to_owned(),
                schema: PAGE_ARTIFACT_SCHEMA.to_owned(),
                schema_version: PAGE_ARTIFACT_SCHEMA_VERSION,
                tool_call_id: Some(tool_call_id.to_owned()),
                title: Some(title),
                metadata,
                refs,
            },
        }),
    }
}

impl PagePlugin {
    fn invoke_tool(
        &self,
        invocation: &ToolInvocationRequest,
        config: &PluginPageConfig,
    ) -> ToolInvocationResponse {
        let descriptor = match serde_json::from_value::<PageDescriptor>(
            invocation.preparation_descriptor.clone(),
        ) {
            Ok(descriptor) => descriptor,
            Err(error) => return tool_error(format!("invalid page preparation: {error}")),
        };
        let Some(root) = descriptor.artifact_root else {
            return tool_error(
                "pages need a persistent session: this session has no artifact storage".to_owned(),
            );
        };
        let store = PageStore::for_artifact_root(&root);
        let resources = Resources {
            store: &store,
            limits: config.fetch_limits(),
            approved: descriptor.fetch.into_iter().collect(),
            skipped: descriptor.skipped,
            rules: config.source_rules(),
            fetcher: self.fetcher.as_ref(),
        };
        let result = match invocation.name.as_str() {
            PAGE_CREATE => create(&store, invocation, config, &resources),
            PAGE_UPDATE => update(&store, invocation, &resources),
            PAGE_OPEN => {
                let place = OpenPlace {
                    session_id: descriptor.session_id,
                    prepared: descriptor.open,
                };
                self.open(&store, &root, invocation, config, place)
            }
            name => Err(format!("unsupported page tool: {name}")),
        };
        result.unwrap_or_else(tool_error)
    }

    fn open(
        &self,
        store: &PageStore,
        root: &Path,
        invocation: &ToolInvocationRequest,
        config: &PluginPageConfig,
        place: OpenPlace,
    ) -> Result<ToolInvocationResponse, String> {
        let arguments: OpenArguments = serde_json::from_value(invocation.arguments.clone())
            .map_err(|error| format!("invalid {PAGE_OPEN} arguments: {error}"))?;
        let page_id = PageId::new(arguments.page_id.clone()).map_err(|error| error.to_string())?;
        let record = page_to_open(store, &arguments)?.ok_or_else(|| not_in_session(&page_id))?;
        let target = match place.prepared {
            Some(target) => target,
            // The page did not exist when the user could have been asked.
            None if opens_outside(record.policy.open) => {
                return Err(format!(
                    "page `{page_id}` opens outside the transcript, which the user was not asked \
                     about because the page did not exist when this call was prepared; call \
                     {PAGE_OPEN} again"
                ));
            }
            None => record.policy.open,
        };
        let page = store.page_ref(&record).map_err(|error| error.to_string())?;
        let note = match target {
            PageOpen::Inline => "Shown inline.".to_owned(),
            PageOpen::Panel => "The reader can open it in a panel with `p`.".to_owned(),
            PageOpen::Browser => {
                let url = self.serve_record(store, root, &record, config, place.session_id)?;
                open::that_detached(&url)
                    .map_err(|error| format!("cannot open a browser: {error}"))?;
                format!("Opened in the browser at {url}.")
            }
            PageOpen::File => {
                let path = export_file(store, root, &record, config)?;
                open::that_detached(&path)
                    .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
                format!("Exported to {} and opened it.", path.display())
            }
        };
        Ok(page_response(
            &invocation.tool_call_id,
            "Opened",
            &page,
            Some(note),
        ))
    }

    fn serve_record(
        &self,
        store: &PageStore,
        root: &Path,
        record: &PageVersionRecord,
        config: &PluginPageConfig,
        session: Option<String>,
    ) -> Result<String, String> {
        let assets = store
            .resolve_assets(record)
            .map_err(|error| error.to_string())?;
        self.server
            .serve(
                &serve::PageKey {
                    session,
                    source: serve::PageSource::Store(root.to_owned()),
                    page_id: record.page_id.as_str().to_owned(),
                },
                Some(record.version.0),
                serve::ServedVersion {
                    html: bcode_page::html::link_bridge(&record.source.html),
                    assets,
                    policy: config.cap(&record.policy),
                    digest: record.html_digest.clone(),
                    title: record.title.clone(),
                },
            )
            .map_err(|error| format!("cannot serve the page: {error}"))
    }

    fn serve_for_client(
        &self,
        request: ServePageRequest,
        config: &PluginPageConfig,
    ) -> author::Result<ServePageResponse> {
        let page = serde_json::from_value::<PageRef>(request.page)
            .map_err(|error| author::Error::service("invalid_request", error.to_string()))?;
        let version = serve::ServedVersion::of_page_ref(&page, config.cap(&page.policy))
            .ok_or_else(|| {
                author::Error::service("unavailable", "the page carries no renderable HTML")
            })?;
        let url = self
            .server
            .serve(
                &serve::PageKey {
                    session: request.session_id,
                    source: serve::PageSource::Client,
                    page_id: page.page_id.as_str().to_owned(),
                },
                page.version.map(|version| version.0),
                version,
            )
            .map_err(|error| author::Error::service("serve_failed", error.to_string()))?;
        Ok(ServePageResponse { url })
    }
}

/// Where `page_open` opens a page, decided at preparation.
struct OpenPlace {
    /// The session that owns the page.
    session_id: Option<String>,
    /// The target the approval covers, when it was known.
    prepared: Option<PageOpen>,
}

/// What an invocation may fetch, decided at preparation.
struct Resources<'a> {
    store: &'a PageStore,
    limits: FetchLimits,
    approved: std::collections::BTreeSet<String>,
    skipped: Vec<SkippedResource>,
    rules: SourceRules,
    fetcher: &'a (dyn Fetcher + Send + Sync),
}

/// The page HTML with its approved external resources fetched into assets.
struct LocalizedPage {
    html: String,
    assets: Vec<AssetInput>,
    report: Option<String>,
    /// Resources fetched from the network (URL and asset path).
    fetched: Vec<(String, String)>,
}

/// Most resources the model-visible report names in each of its lists.
const MAX_REPORTED_RESOURCES: usize = 32;

impl Resources<'_> {
    fn localize(&self, html: String) -> LocalizedPage {
        let localized = if self.approved.is_empty() {
            bcode_page::resources::Localized {
                html,
                ..bcode_page::resources::Localized::default()
            }
        } else {
            bcode_page::resources::localize_with(
                &html,
                None,
                &self.approved,
                &self.rules,
                &Transport::from_environment(),
                self.fetcher,
                self.limits,
                self.store,
            )
        };
        let issues = self
            .skipped
            .iter()
            .map(|skipped| ResourceIssue {
                url: skipped.url.clone(),
                reason: skipped.reason.clone(),
            })
            .chain(localized.issues)
            .collect::<Vec<_>>();
        LocalizedPage {
            report: resource_report(&localized.fetched, &issues),
            html: localized.html,
            assets: localized.assets,
            fetched: localized
                .fetched
                .into_iter()
                .filter(|resource| !resource.reused)
                .map(|resource| (resource.url, resource.path))
                .collect(),
        }
    }

    /// Remember what `localized` fetched into `record`, so later pages reuse it.
    fn remember(&self, localized: &LocalizedPage, record: &PageVersionRecord) {
        for (url, path) in &localized.fetched {
            if let Some(asset) = record.source.assets.get(path) {
                // Reuse is an optimization: a page whose source is not remembered fetches
                // it again later.
                let _ = self.store.remember_source(url, asset);
            }
        }
    }
}

/// The model-visible report of fetched and skipped resources.
fn resource_report(
    fetched: &[bcode_page::resources::FetchedResource],
    issues: &[ResourceIssue],
) -> Option<String> {
    use std::fmt::Write as _;
    if fetched.is_empty() && issues.is_empty() {
        return None;
    }
    let mut report = String::new();
    if !fetched.is_empty() {
        let bytes: u64 = fetched.iter().map(|resource| resource.bytes).sum();
        let _ = write!(
            report,
            "Fetched {} external resource{} ({} KiB) into the page's assets:",
            fetched.len(),
            if fetched.len() == 1 { "" } else { "s" },
            bytes.div_ceil(1024)
        );
        for resource in fetched.iter().take(MAX_REPORTED_RESOURCES) {
            let _ = write!(report, "\n- {}", bcode_page::bounded(&resource.url, 300));
        }
    }
    if !issues.is_empty() {
        if !report.is_empty() {
            report.push('\n');
        }
        let _ = write!(
            report,
            "Not fetched (they do not load in the terminal; inline them or drop them):"
        );
        for issue in issues.iter().take(MAX_REPORTED_RESOURCES) {
            let _ = write!(
                report,
                "\n- {}: {}",
                bcode_page::bounded(&issue.url, 300),
                bcode_page::bounded(&issue.reason, 200)
            );
        }
        if issues.len() > MAX_REPORTED_RESOURCES {
            let _ = write!(
                report,
                "\n- and {} more",
                issues.len() - MAX_REPORTED_RESOURCES
            );
        }
    }
    Some(report)
}

fn create(
    store: &PageStore,
    invocation: &ToolInvocationRequest,
    config: &PluginPageConfig,
    resources: &Resources<'_>,
) -> Result<ToolInvocationResponse, String> {
    let arguments: CreateArguments = serde_json::from_value(invocation.arguments.clone())
        .map_err(|error| format!("invalid {PAGE_CREATE} arguments: {error}"))?;
    let page_id = match arguments.page_id {
        Some(id) => {
            let id = PageId::new(id).map_err(|error| error.to_string())?;
            if !store
                .versions(&id)
                .map_err(|error| error.to_string())?
                .is_empty()
            {
                return Err(format!(
                    "page `{id}` already exists; use {PAGE_UPDATE} to change it"
                ));
            }
            id
        }
        None => fresh_page_id(store)?,
    };
    let policy = PagePolicy {
        js: arguments.policy.js.unwrap_or_default(),
        network: arguments
            .policy
            .network_hosts
            .map_or(NetworkPolicy::Deny, |hosts| NetworkPolicy::Allow {
                hosts: hosts.into_iter().collect(),
            }),
        open: arguments
            .policy
            .open
            .unwrap_or_else(|| config.default_open()),
        storage: arguments.policy.storage.unwrap_or_default(),
    };
    let mut supplied = assets(&arguments.assets)?;
    let mut localized = resources.localize(arguments.html);
    supplied.append(&mut localized.assets);
    let record = store
        .append(PageDraft {
            page_id,
            title: arguments.title,
            html: std::mem::take(&mut localized.html),
            assets: supplied,
            policy: config.cap(&policy),
            owner: PageOwner::ToolCall {
                tool_call_id: invocation.tool_call_id.clone(),
            },
            created_at_ms: now_ms(),
            resources: None,
        })
        .map_err(|error| error.to_string())?;
    resources.remember(&localized, &record);
    let page = store.page_ref(&record).map_err(|error| error.to_string())?;
    Ok(page_response(
        &invocation.tool_call_id,
        "Created",
        &page,
        localized.report,
    ))
}

/// The error for a page this session's store does not have. Pages belong to the session that
/// wrote them, so a page another session wrote (one a parent or a sub-agent made, seen through
/// something that collects pages across sessions) is missing here although it exists.
fn not_in_session(page_id: &PageId) -> String {
    format!(
        "this session has no page `{page_id}`. Pages belong to the session that wrote them: \
         if another session (the one that delegated to you, or a sub-agent) wrote it, ask that \
         session to change it, or publish your own version with {PAGE_CREATE} and \
         page_id `{page_id}`, giving the whole page. If no session wrote it yet, create it with \
         {PAGE_CREATE}."
    )
}

fn update(
    store: &PageStore,
    invocation: &ToolInvocationRequest,
    resources: &Resources<'_>,
) -> Result<ToolInvocationResponse, String> {
    let arguments: UpdateArguments = serde_json::from_value(invocation.arguments.clone())
        .map_err(|error| format!("invalid {PAGE_UPDATE} arguments: {error}"))?;
    let page_id = PageId::new(arguments.page_id).map_err(|error| error.to_string())?;
    let previous = store
        .latest(&page_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| not_in_session(&page_id))?;
    let html = match (arguments.html, arguments.patch) {
        (Some(html), None) => html,
        (None, Some(patch)) => {
            bcode_page::html::replace_element(&previous.source.html, &patch.element_id, &patch.html)
                .ok_or_else(|| {
                    format!(
                        "page `{page_id}` has no element with id `{}`",
                        patch.element_id
                    )
                })?
        }
        (None, None) if !arguments.assets.is_empty() || arguments.title.is_some() => {
            previous.source.html.clone()
        }
        _ => return Err("provide exactly one of `html` or `patch`".to_owned()),
    };
    let mut supplied = assets(&arguments.assets)?;
    let mut localized = resources.localize(html);
    supplied.append(&mut localized.assets);
    let record = store
        .append(PageDraft {
            page_id,
            title: arguments.title.or_else(|| previous.title.clone()),
            html: std::mem::take(&mut localized.html),
            assets: supplied,
            policy: previous.policy,
            owner: PageOwner::ToolCall {
                tool_call_id: invocation.tool_call_id.clone(),
            },
            created_at_ms: now_ms(),
            resources: None,
        })
        .map_err(|error| error.to_string())?;
    resources.remember(&localized, &record);
    let page = store.page_ref(&record).map_err(|error| error.to_string())?;
    Ok(page_response(
        &invocation.tool_call_id,
        "Updated",
        &page,
        localized.report,
    ))
}

/// Write a self-contained export of `record` under the session's artifact root.
fn export_file(
    store: &PageStore,
    root: &Path,
    record: &PageVersionRecord,
    config: &PluginPageConfig,
) -> Result<PathBuf, String> {
    let mut record = record.clone();
    record.policy = config.cap(&record.policy);
    let html = store.export(&record).map_err(|error| error.to_string())?;
    let dir = root.join("pages").join("export");
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let path = dir.join(format!("{}-v{}.html", record.page_id, record.version.0));
    std::fs::write(&path, html).map_err(|error| error.to_string())?;
    Ok(path)
}

fn policy_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "description": "What the page may do; user configuration can narrow it.",
        "properties": {
            "js": {"type": "string", "enum": ["on", "off"], "description": "Whether scripts may run (default on), in the terminal and in the browser."},
            "network_hosts": {"type": "array", "items": {"type": "string"}, "description": "Hosts the browser view may reach at runtime (fetch, XHR); omit to deny runtime network access. The terminal never fetches at runtime. Scripts, stylesheets and images referenced by URL do not need this: they are fetched into the page when it is written."},
            "storage": {"type": "string", "enum": ["memory", "persisted"], "description": "Whether localStorage survives reloads (persisted with the session) or lives as long as the page is shown (memory, the default)."},
            "open": {"type": "string", "enum": ["inline", "panel", "browser", "file"], "description": "Where the page opens by default."}
        },
        "additionalProperties": false
    })
}

fn assets_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "description": "Images, fonts or data files referenced by relative URL from the HTML, keyed by that path.",
        "additionalProperties": {
            "type": "object",
            "properties": {
                "base64": {"type": "string"},
                "content_type": {"type": "string"}
            },
            "required": ["base64", "content_type"],
            "additionalProperties": false
        }
    })
}

const DESIGN_NOTE: &str = "Pages render in the terminal on a cell grid (text, boxes, tables, colors; inline SVG, images and <canvas> as terminal images) and in a browser with full fidelity, so design for both: prefer flex/grid layouts and relative units, keep text in HTML (not only inside SVG or a canvas), and give images alt text. Style for the reader's theme: leave the root background unset (the page then takes the terminal's own colors) or pick colors under @media (prefers-color-scheme: dark) and light; never force a light page background. JavaScript runs in both (unless policy.js is off): DOM, events, timers, requestAnimationFrame, Canvas 2D (Chart.js and D3 work) and localStorage. Libraries can come from a CDN: external https <script src>, <link rel=stylesheet>, images and media are fetched once when the page is written (after the user approves the listed URLs) and stored with the page, so they work in the terminal, the browser and exports, offline. Use version-pinned CDN URLs (https://cdn.jsdelivr.net/npm/chart.js@4.4.1/dist/chart.umd.min.js, not @latest), classic (non-module) UMD builds, and add integrity= when you know the hash. Large libraries render in the terminal too, and a library is stored once and shared by every page that uses it (later pages reuse it without asking). Mermaid: load https://cdn.jsdelivr.net/npm/mermaid@10.9.1/dist/mermaid.min.js, call mermaid.initialize({startOnLoad:false}), then mermaid.render('d1', 'graph TD; A-->B').then(({svg}) => { el.innerHTML = svg; }). The result lists any URL that was not fetched (denied, failed, too large, integrity mismatch); inline that resource or drop it. If the user denies the approval, the call fails: retry without the external URLs. Inline ```page fences (see the system prompt) share this resource pipeline and library store; their resources wait for approval from the page's card. Runtime fetch()/XMLHttpRequest from page scripts does not reach the network in the terminal. The user clicks, drags, scrolls, types and tabs through a page, so make every interaction work by mouse and by keyboard: use real <button>, <a href>, <input> (including type=range), <select> and <form> elements rather than click handlers on plain elements. To hand an answer back to the conversation, call window.bcode.send(value) from a user action (a click or a form submit): the value is proposed to the user as a message labelled with the page id, and arrives once the user sends it. A submitted <form> without a script handler proposes its field names and values the same way in the terminal. Messages scripts send on their own (timers, on load) are dropped. The page shows while you write it (scripts and external resources wait until the call completes): putting the <style> first and writing the page top to bottom gives the reader a better live view, though nothing requires it.";

fn tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: PAGE_CREATE.to_owned(),
            description: format!(
                "Create an HTML page (HTML + CSS + inline SVG) shown to the user in the transcript, a panel or a browser. Use it for explanations that benefit from layout: diagrams, before/after comparisons, tables, dashboards. Returns the page id for page_update and page_open. {DESIGN_NOTE}"
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "page_id": {"type": "string", "description": "Optional stable id (letters, digits, '-', '_'); generated when omitted."},
                    "title": {"type": "string"},
                    "html": {"type": "string", "description": "A complete HTML document or fragment."},
                    "assets": assets_schema(),
                    "policy": policy_schema()
                },
                "required": ["html"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: PAGE_UPDATE.to_owned(),
            description: "Publish a new version of a page this session wrote (pages belong to the session that wrote them; another session's page cannot be updated here): either replace its HTML, or patch one element by its id attribute (the element and its content are replaced by the given HTML). Open views update live. External https resources the new HTML references are fetched into the page like page_create's (after approval). Inline ```page fences with `id=<name>` are pages too and can be updated here.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "page_id": {"type": "string"},
                    "html": {"type": "string", "description": "Replacement HTML for the whole page."},
                    "patch": {
                        "type": "object",
                        "properties": {
                            "element_id": {"type": "string"},
                            "html": {"type": "string", "description": "Replacement for the element, including the element itself."}
                        },
                        "required": ["element_id", "html"],
                        "additionalProperties": false
                    },
                    "title": {"type": "string"},
                    "assets": assets_schema()
                },
                "required": ["page_id"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: PAGE_OPEN.to_owned(),
            description: "Show a page: inline in the transcript, in a panel, in the user's browser (a sandboxed localhost origin), or as an exported self-contained .html file. Opening in a browser or as a file asks the user first.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "page_id": {"type": "string"},
                    "version": {"type": "integer", "minimum": 1},
                    "target": {"type": "string", "enum": ["inline", "panel", "browser", "file"]}
                },
                "required": ["page_id"],
                "additionalProperties": false
            }),
        },
    ]
}

/// The plugin's product registrations: its TUI registry (`page_tui_registry`) with feature
/// `tui`, otherwise none.
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    #[cfg(feature = "tui")]
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations {
        frontend: Some(page_tui_registry),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    };
    #[cfg(not(feature = "tui"))]
    let registrations = bcode_plugin_sdk::definition::ProductRegistrations::default();
    registrations
}

bcode_plugin_sdk::declared_plugin!(
    PagePlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_tool::contract::SERVICE_DESCRIPTOR,
            bcode_tool::bpdl::SERVICE_PACKAGES
        ),
        (
            contract::SERVICE_DESCRIPTOR,
            bcode_page_models::bpdl::SERVICE_PACKAGES
        ),
        (
            prompt_contribution::contract::SERVICE_DESCRIPTOR,
            prompt_contribution::bpdl::SERVICE_PACKAGES
        ),
    ],
    frontend = product_registrations(),
);

/// Native TUI registry: the page artifact adapter and the request-draft adapter of the page
/// tools.
#[cfg(feature = "tui")]
#[must_use]
pub fn page_tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    let mut registry = bcode_plugin_sdk::tui::PluginTuiRegistry::default();
    registry.register_visual_adapter(["page-card"], Box::new(page_tui::PageTuiVisualAdapter));
    registry.register_visual_adapter(
        ["page-request-draft"],
        Box::new(page_tui::PageRequestDraftAdapter),
    );
    registry
}

#[cfg(test)]
mod tests;
