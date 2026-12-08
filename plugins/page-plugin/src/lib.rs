#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Agent-authored HTML pages.
//!
//! * Tools `page_create`, `page_update` (full replacement or a patch by element id) and
//!   `page_open` (inline, panel, browser or file) write versioned pages to the session's page
//!   store and return a [`bcode_page_models::PAGE_ARTIFACT_SCHEMA`] artifact whose metadata is
//!   the renderable [`PageRef`]. Model-visible output is a short, bounded confirmation with
//!   the page's fallback text.
//! * Service [`PAGE_SERVICE_INTERFACE_ID`] serves a page on its own localhost origin for the
//!   browser view ([`serve`]).
//! * The TUI adapter (feature `tui`) renders the artifact's header and embeds the page; the
//!   host lays it out with `bmux_html_view`. Without this plugin the artifact shows its
//!   generic fallback (title and fallback text).

#[cfg(feature = "tui")]
mod page_tui;
pub mod serve;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use bcode_page::store::{AssetInput, PageDraft, PageStore};
use bcode_page_models::{
    NetworkPolicy, OP_SERVE_PAGE, PAGE_ARTIFACT_SCHEMA, PAGE_ARTIFACT_SCHEMA_VERSION,
    PAGE_PLUGIN_ID, PAGE_SERVICE_INTERFACE_ID, PageId, PageOpen, PageOwner, PagePolicy, PageRef,
    PageVersionRecord, ScriptPolicy, ServePageRequest, ServePageResponse,
};
use bcode_plugin_sdk::prelude::*;
use bcode_tool::{
    ListToolsRequest, OP_INVOKE_TOOL, OP_LIST_TOOLS, TOOL_SERVICE_INTERFACE_ID, ToolArtifact,
    ToolDefinition, ToolInvocationRequest, ToolInvocationResponse, ToolInvocationResult, ToolList,
};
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
#[derive(Default)]
pub struct PagePlugin {
    server: Arc<serve::PageServer>,
}

/// `[page]` configuration as delivered to the plugin (merged by the host from `[page]`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct PluginPageConfig {
    js: Option<String>,
    network: Option<String>,
    network_hosts: Vec<String>,
    browser: Option<String>,
    open_default: Option<String>,
}

impl PluginPageConfig {
    fn of(context: &NativeServiceContext) -> Self {
        serde_json::from_value(context.config.config.clone()).unwrap_or_default()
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

impl RustPlugin for PagePlugin {
    fn component_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
        product_registrations()
    }

    fn deactivate(&mut self) -> Result<(), PluginError> {
        self.server.shutdown();
        Ok(())
    }

    fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
        match context.request.interface_id.as_str() {
            TOOL_SERVICE_INTERFACE_ID => self.invoke_tool_service(&context),
            PAGE_SERVICE_INTERFACE_ID => self.invoke_page_service(&context),
            _ => ServiceResponse::error(
                "unsupported_interface",
                "unsupported page plugin service interface",
            ),
        }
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

/// Preparation descriptor: the session's artifact root, when the session has one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PageDescriptor {
    artifact_root: Option<PathBuf>,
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

fn page_policy_operation(
    request: &bcode_tool::ToolPreparationRequest,
    definition: &ToolDefinition,
) -> Result<bcode_plugin_sdk::ToolPolicyPreparation, String> {
    let descriptor = PageDescriptor {
        artifact_root: artifact_root(request)?,
    };
    // Creating and updating pages writes only the session's own page store; opening one in a
    // browser or as a file is a user-visible side effect and asks first.
    let opens_outside = definition.name == PAGE_OPEN
        && serde_json::from_value::<OpenArguments>(request.invocation.arguments.clone())
            .map_err(|error| format!("invalid {PAGE_OPEN} arguments: {error}"))?
            .target
            .is_some_and(|target| matches!(target, PageOpen::Browser | PageOpen::File));
    let operation = if opens_outside {
        bcode_plugin_sdk::ToolPolicyOperation::Mutating
    } else {
        bcode_plugin_sdk::ToolPolicyOperation::ReadOnly
    };
    Ok(
        bcode_plugin_sdk::ToolPolicyPreparation::new(opens_outside, operation)
            .with_identity(bcode_plugin_sdk::ToolPolicyIdentity {
                permission_category: Some("page".to_owned()),
                ..bcode_plugin_sdk::ToolPolicyIdentity::default()
            })
            .with_descriptor(serde_json::to_value(descriptor).map_err(|error| error.to_string())?),
    )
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

fn json_response<T: Serialize>(value: &T) -> ServiceResponse {
    ServiceResponse::json(value)
        .unwrap_or_else(|error| ServiceResponse::error("encode_failed", error.to_string()))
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
        output.push(' ');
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
    let metadata = serde_json::to_value(page).unwrap_or(serde_json::Value::Null);
    ToolInvocationResponse {
        output,
        is_error: false,
        content: Vec::new(),
        full_output: None,
        result: Some(ToolInvocationResult::Artifact {
            artifact: Box::new(ToolArtifact {
                artifact_id: format!(
                    "{tool_call_id}-page-{}-{}",
                    page.page_id,
                    page.version.map_or(0, |version| version.0)
                ),
                producer_plugin_id: PAGE_PLUGIN_ID.to_owned(),
                schema: PAGE_ARTIFACT_SCHEMA.to_owned(),
                schema_version: PAGE_ARTIFACT_SCHEMA_VERSION,
                tool_call_id: Some(tool_call_id.to_owned()),
                title: Some(title),
                metadata,
                refs: Vec::new(),
            }),
        }),
    }
}

impl PagePlugin {
    fn invoke_tool_service(&self, context: &NativeServiceContext) -> ServiceResponse {
        let request = &context.request;
        match request.operation.as_str() {
            OP_LIST_TOOLS => {
                if let Err(error) = request.payload_json::<ListToolsRequest>() {
                    return ServiceResponse::error("invalid_request", error.to_string());
                }
                json_response(&ToolList::with_runtime_stable_discovery(
                    tool_definitions(),
                    |_tool| bcode_tool::ToolDiscoveryPolicy::new(true),
                ))
            }
            bcode_tool::OP_PREPARE_TOOL => bcode_plugin_sdk::prepare_tool_service_response(
                request,
                tool_definitions(),
                page_policy_operation,
            ),
            OP_INVOKE_TOOL => {
                let invocation = match request.payload_json::<ToolInvocationRequest>() {
                    Ok(invocation) => invocation,
                    Err(error) => {
                        return ServiceResponse::error("invalid_request", error.to_string());
                    }
                };
                if context.cancellation.is_cancelled() {
                    return json_response(&tool_error("page tool cancelled".to_owned()));
                }
                json_response(&self.invoke_tool(&invocation, &PluginPageConfig::of(context)))
            }
            _ => ServiceResponse::error(
                "unsupported_operation",
                "unsupported page tool service operation",
            ),
        }
    }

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
        let result = match invocation.name.as_str() {
            PAGE_CREATE => create(&store, invocation, config),
            PAGE_UPDATE => update(&store, invocation),
            PAGE_OPEN => self.open(&store, &root, invocation, config),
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
    ) -> Result<ToolInvocationResponse, String> {
        let arguments: OpenArguments = serde_json::from_value(invocation.arguments.clone())
            .map_err(|error| format!("invalid {PAGE_OPEN} arguments: {error}"))?;
        let page_id = PageId::new(arguments.page_id).map_err(|error| error.to_string())?;
        let record = arguments
            .version
            .map_or_else(
                || store.latest(&page_id),
                |version| store.get(&page_id, bcode_page_models::PageVersion(version)),
            )
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("page `{page_id}` does not exist"))?;
        let target = arguments.target.unwrap_or(record.policy.open);
        let target = if target == PageOpen::Browser && config.browser_file() {
            PageOpen::File
        } else {
            target
        };
        let page = store.page_ref(&record).map_err(|error| error.to_string())?;
        let note = match target {
            PageOpen::Inline => "Shown inline.".to_owned(),
            PageOpen::Panel => "The reader can open it in a panel with `p`.".to_owned(),
            PageOpen::Browser => {
                let url = self.serve_record(store, root, &record, config)?;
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
    ) -> Result<String, String> {
        let assets = store
            .resolve_assets(record)
            .map_err(|error| error.to_string())?;
        self.server
            .serve(
                &root.display().to_string(),
                record.page_id.as_str(),
                Some(record.version.0),
                serve::ServedVersion {
                    html: record.source.html.clone(),
                    assets,
                    policy: config.cap(&record.policy),
                    digest: record.html_digest.clone(),
                },
            )
            .map_err(|error| format!("cannot serve the page: {error}"))
    }

    fn invoke_page_service(&self, context: &NativeServiceContext) -> ServiceResponse {
        let request = &context.request;
        if request.operation == bcode_page_models::OP_TAKE_MESSAGES {
            return json_response(&bcode_page_models::TakePageMessagesResponse {
                messages: self.server.take_messages("client"),
            });
        }
        if request.operation != OP_SERVE_PAGE {
            return ServiceResponse::error(
                "unsupported_operation",
                "unsupported page service operation",
            );
        }
        let serve_request = match request.payload_json::<ServePageRequest>() {
            Ok(serve_request) => serve_request,
            Err(error) => return ServiceResponse::error("invalid_request", error.to_string()),
        };
        let config = PluginPageConfig::of(context);
        let page = serve_request.page;
        let Some(version) = serve::ServedVersion::of_page_ref(&page, config.cap(&page.policy))
        else {
            return ServiceResponse::error("unavailable", "the page carries no renderable HTML");
        };
        match self.server.serve(
            "client",
            page.page_id.as_str(),
            page.version.map(|version| version.0),
            version,
        ) {
            Ok(url) => {
                self.server
                    .set_title("client", page.page_id.as_str(), page.title.clone());
                json_response(&ServePageResponse { url })
            }
            Err(error) => ServiceResponse::error("serve_failed", error.to_string()),
        }
    }
}

fn create(
    store: &PageStore,
    invocation: &ToolInvocationRequest,
    config: &PluginPageConfig,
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
    let record = store
        .append(PageDraft {
            page_id,
            title: arguments.title,
            html: arguments.html,
            assets: assets(&arguments.assets)?,
            policy: config.cap(&policy),
            owner: PageOwner::ToolCall {
                tool_call_id: invocation.tool_call_id.clone(),
            },
            created_at_ms: now_ms(),
        })
        .map_err(|error| error.to_string())?;
    let page = store.page_ref(&record).map_err(|error| error.to_string())?;
    Ok(page_response(
        &invocation.tool_call_id,
        "Created",
        &page,
        None,
    ))
}

fn update(
    store: &PageStore,
    invocation: &ToolInvocationRequest,
) -> Result<ToolInvocationResponse, String> {
    let arguments: UpdateArguments = serde_json::from_value(invocation.arguments.clone())
        .map_err(|error| format!("invalid {PAGE_UPDATE} arguments: {error}"))?;
    let page_id = PageId::new(arguments.page_id).map_err(|error| error.to_string())?;
    let previous = store
        .latest(&page_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("page `{page_id}` does not exist; use {PAGE_CREATE}"))?;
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
    let record = store
        .append(PageDraft {
            page_id,
            title: arguments.title.or_else(|| previous.title.clone()),
            html,
            assets: assets(&arguments.assets)?,
            policy: previous.policy,
            owner: PageOwner::ToolCall {
                tool_call_id: invocation.tool_call_id.clone(),
            },
            created_at_ms: now_ms(),
        })
        .map_err(|error| error.to_string())?;
    let page = store.page_ref(&record).map_err(|error| error.to_string())?;
    Ok(page_response(
        &invocation.tool_call_id,
        "Updated",
        &page,
        None,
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
            "network_hosts": {"type": "array", "items": {"type": "string"}, "description": "Hosts the browser view may load from; omit to deny network access. The terminal never fetches: inline scripts and data the page needs."},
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

const DESIGN_NOTE: &str = "Pages render in the terminal on a cell grid (text, boxes, tables, colors; inline SVG, images and <canvas> as terminal images) and in a browser with full fidelity, so design for both: prefer flex/grid layouts and relative units, keep text in HTML (not only inside SVG or a canvas), and give images alt text. JavaScript runs in both (unless policy.js is off): DOM, events, timers, requestAnimationFrame, Canvas 2D (Chart.js and D3 work) and localStorage. Inline every script (<script> with its source); external <script src> URLs do not load in the terminal. The user can focus a page and type, click and tab through it. To hand an answer back to the conversation, call window.bcode.send(value) from a user action (a click or a form submit): the value arrives as a user message labelled with the page id. A submitted <form> without a script handler arrives the same way, as its field names and values. Messages scripts send on their own (timers, on load) are dropped.";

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
            description: "Publish a new version of a page: either replace its HTML, or patch one element by its id attribute (the element and its content are replaced by the given HTML). Open views update live. Inline ```page fences in messages are pages too; give them `id=<name>` in the info string to update them here.".to_owned(),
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

/// Component capabilities retained by the same shared plugin instance.
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    #[cfg(feature = "tui")]
    {
        bcode_plugin_sdk::definition::ProductRegistrations {
            frontend: Some(page_tui_registry),
            ..bcode_plugin_sdk::definition::ProductRegistrations::default()
        }
    }
    #[cfg(not(feature = "tui"))]
    {
        bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
}

bcode_plugin_sdk::define_plugin!(
    serial PagePlugin, include_str!("../bcode-plugin.toml"),
    registrations = product_registrations(),
);

/// Native TUI registry: the page artifact adapter.
#[cfg(feature = "tui")]
#[must_use]
pub fn page_tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    let mut registry = bcode_plugin_sdk::tui::PluginTuiRegistry::default();
    registry.register_visual_adapter(["page-card"], Box::new(page_tui::PageTuiVisualAdapter));
    registry
}

#[cfg(test)]
mod tests;
