#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Portable models for agent-authored HTML pages.
//!
//! A page is versioned HTML (plus content-addressed assets) with a policy and a
//! renderer-neutral fallback text. These types carry no engine, terminal or BMUX types:
//! renderers adapt a [`PageRef`] into their own presentation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

/// Tool artifact schema of a page produced by a tool.
pub const PAGE_ARTIFACT_SCHEMA: &str = "bcode.page";
/// Current [`PAGE_ARTIFACT_SCHEMA`] version; its metadata is a [`PageRef`].
pub const PAGE_ARTIFACT_SCHEMA_VERSION: u32 = 1;
/// Fenced code block info string (first word) of an inline page in a message.
pub const PAGE_FENCE_INFO: &str = "page";
/// Prefix of the identity of an inline page whose fence names no `id`.
pub const INLINE_PAGE_ID_PREFIX: &str = "inline-";
/// Longest page identity, in bytes.
pub const MAX_PAGE_ID_BYTES: usize = 64;
/// Versioned service interface of the page owner (serving and export).
pub const PAGE_SERVICE_INTERFACE_ID: &str = "bcode.page/v1";
/// Plugin identity of the bundled page plugin.
pub const PAGE_PLUGIN_ID: &str = "bcode.page";
/// Service operation: serve a page on a local origin and return its URL.
pub const OP_SERVE_PAGE: &str = "serve";

/// Stable page identity within its owner (a session).
///
/// One to [`MAX_PAGE_ID_BYTES`] ASCII letters, digits, `-` or `_`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PageId(String);

/// Why a string is not a [`PageId`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidPageId(pub String);

impl fmt::Display for InvalidPageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid page id {:?}: use 1-{MAX_PAGE_ID_BYTES} ASCII letters, digits, '-' or '_'",
            self.0
        )
    }
}

impl std::error::Error for InvalidPageId {}

impl PageId {
    /// Validate a page identity.
    ///
    /// # Errors
    ///
    /// Returns an error when `value` is empty, longer than [`MAX_PAGE_ID_BYTES`], or contains
    /// anything but ASCII letters, digits, `-` and `_`.
    pub fn new(value: impl Into<String>) -> Result<Self, InvalidPageId> {
        let value = value.into();
        let valid = !value.is_empty()
            && value.len() <= MAX_PAGE_ID_BYTES
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
        if valid {
            Ok(Self(value))
        } else {
            Err(InvalidPageId(value))
        }
    }

    /// The identity text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for PageId {
    type Error = InvalidPageId;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<PageId> for String {
    fn from(value: PageId) -> Self {
        value.0
    }
}

/// Version of a page, starting at 1.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(transparent)]
pub struct PageVersion(pub u32);

impl PageVersion {
    /// The first version.
    pub const FIRST: Self = Self(1);

    /// The version after this one.
    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

impl fmt::Display for PageVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}", self.0)
    }
}

/// SHA-256 digest (lowercase hex) of an asset's bytes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AssetDigest(pub String);

impl AssetDigest {
    /// Whether the digest is 64 lowercase hex characters (safe as a file name).
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.0.len() == 64
            && self
                .0
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }
}

/// A content-addressed asset referenced by a relative URL from the page.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AssetRef {
    /// Digest of the bytes.
    pub digest: AssetDigest,
    /// Media type served with the asset.
    pub content_type: String,
    /// Size in bytes.
    pub byte_len: u64,
}

/// Page source: HTML plus assets by relative path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageSource {
    /// Document HTML (sanitized when stored).
    pub html: String,
    /// Assets by normalized relative path (`img/chart.png`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub assets: BTreeMap<String, AssetRef>,
}

/// Whether a page may run JavaScript.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ScriptPolicy {
    /// Scripts run where a script engine is available.
    #[default]
    On,
    /// Scripts never run.
    Off,
}

/// Which hosts a page may request.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "mode")]
pub enum NetworkPolicy {
    /// No network requests.
    #[default]
    Deny,
    /// Requests to the listed hosts; an empty list permits every host.
    Allow {
        /// Permitted host names.
        #[serde(default)]
        hosts: BTreeSet<String>,
    },
}

/// Where page `localStorage` lives once scripts run.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum StoragePolicy {
    /// In memory for the life of the rendering.
    #[default]
    Memory,
    /// Persisted with the page.
    Persisted,
}

/// Where a page opens by default.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PageOpen {
    /// Inline in the transcript.
    #[default]
    Inline,
    /// In a panel over the transcript.
    Panel,
    /// In a web browser through the local page origin.
    Browser,
    /// As a self-contained `.html` file.
    File,
}

impl PageOpen {
    /// Stable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Panel => "panel",
            Self::Browser => "browser",
            Self::File => "file",
        }
    }
}

/// What a page may do. Presentation never authorizes anything beyond this.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
pub struct PagePolicy {
    /// Whether scripts run.
    #[serde(default)]
    pub js: ScriptPolicy,
    /// Network access.
    #[serde(default)]
    pub network: NetworkPolicy,
    /// Script storage.
    #[serde(default)]
    pub storage: StoragePolicy,
    /// Default open target.
    #[serde(default)]
    pub open: PageOpen,
}

/// What owns a page.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum PageOwner {
    /// A fenced `page` block of an assistant message, promoted when the message completed.
    Message {
        /// Canonical event sequence of the completed message.
        sequence: u64,
    },
    /// A page tool call.
    ToolCall {
        /// The tool call.
        tool_call_id: String,
    },
    /// A review guide section.
    ReviewGuideSection {
        /// The review.
        review_id: String,
        /// The section.
        section_id: String,
    },
    /// A plugin surface.
    PluginSurface {
        /// The plugin.
        plugin_id: String,
        /// The surface.
        surface: String,
    },
}

/// One stored page version (the durable record).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageVersionRecord {
    /// Page identity.
    pub page_id: PageId,
    /// Version.
    pub version: PageVersion,
    /// Title, when the author or document names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Source.
    pub source: PageSource,
    /// Policy.
    #[serde(default)]
    pub policy: PagePolicy,
    /// Owner.
    pub owner: PageOwner,
    /// Renderer-neutral text shown where the page cannot render.
    pub fallback_text: String,
    /// SHA-256 (hex) of the sanitized HTML, for deduplicating promotions.
    pub html_digest: String,
    /// Creation time, Unix milliseconds.
    pub created_at_ms: u64,
    /// External resources of a promoted `page` fence (pages written by fence promotion).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<FenceResources>,
}

/// Portable reference to one rendering of a page, carried by tool artifacts
/// ([`PAGE_ARTIFACT_SCHEMA`] metadata) and message segments.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PageRef {
    /// Page identity.
    pub page_id: PageId,
    /// Stored version, when known (inline message pages are versioned by the store).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<PageVersion>,
    /// Title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Policy.
    #[serde(default)]
    pub policy: PagePolicy,
    /// Renderer-neutral fallback text.
    pub fallback_text: String,
    /// Self-contained sanitized HTML (assets inlined), absent when it exceeded the inline
    /// bound; renderers then show [`Self::fallback_text`] and offer the browser view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    /// SHA-256 (hex) of the sanitized source HTML: a stable content identity.
    pub html_digest: String,
    /// Library assets (fetched scripts and stylesheets) [`Self::html`] references by relative
    /// path instead of inlining them, so pages that use the same library share one stored
    /// copy. Renderers load them by digest through [`Self::library_artifact`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub libraries: Vec<PageLibrary>,
    /// Session artifact whose references ([`library_reference_key`]) serve
    /// [`Self::libraries`], when the page has libraries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_artifact: Option<String>,
}

/// Default largest library asset, in bytes (`[page.limits] library_mb`).
pub const DEFAULT_MAX_LIBRARY_BYTES: u64 = 12 * 1024 * 1024;

/// Prefix of the artifact reference key of a page library ([`library_reference_key`]).
pub const LIBRARY_REFERENCE_PREFIX: &str = "page-library/";

/// Artifact reference key under which a page artifact serves the library `digest`.
#[must_use]
pub fn library_reference_key(digest: &AssetDigest) -> String {
    format!("{LIBRARY_REFERENCE_PREFIX}{}", digest.0)
}

/// A library asset a page references by relative path: a fetched script or stylesheet,
/// content-addressed in the page store and shared by every page that uses it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PageLibrary {
    /// Page-relative path the HTML references it by (`ext/<hash>-<name>`).
    pub path: String,
    /// The stored asset.
    pub asset: AssetRef,
}

impl PageRef {
    /// Stable renderer identity of this rendering (page and content).
    #[must_use]
    pub fn render_key(&self) -> String {
        let digest = self.html_digest.get(..16).unwrap_or(&self.html_digest);
        format!("{}@{digest}", self.page_id)
    }

    /// Title, or the page identity.
    #[must_use]
    pub fn display_title(&self) -> &str {
        self.title.as_deref().unwrap_or(self.page_id.as_str())
    }
}

/// A page resource that was not fetched, and why.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PageResourceIssue {
    /// The URL.
    pub url: String,
    /// Why it was not fetched.
    pub reason: String,
}

/// The external resources of a promoted `page` fence.
///
/// What was fetched, what waits for the user's approval and what was not fetched. Stored with
/// the page version, so reopening a session neither asks nor fetches again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FenceResources {
    /// SHA-256 (hex) of the fence's sanitized HTML: which fence this state belongs to.
    pub source_digest: String,
    /// Canonical sequence of the message that holds the fence.
    pub message_sequence: u64,
    /// Agent that authored the message; its policy and remembered rules decide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// URLs fetched into the page.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fetched: Vec<String>,
    /// URLs waiting for the user's approval.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<String>,
    /// URLs not fetched, with the reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_fetched: Vec<PageResourceIssue>,
}

/// Service operation: promote the complete `page` fences of a completed assistant message,
/// fetching the external resources `[page.sources]` allows ([`ObserveMessageRequest`] →
/// [`PageResourcesResponse`]).
pub const OP_OBSERVE_MESSAGE: &str = "observe_message";
/// Service operation: fetch (approved) or refuse (denied) the resources a fence waits for
/// ([`ResolveFenceResourcesRequest`] → [`PageResourcesResponse`]).
pub const OP_RESOLVE_FENCE_RESOURCES: &str = "resolve_fence_resources";
/// Service operation: the resources a fence still waits for ([`FenceResourcesRequest`] →
/// [`PendingFenceResources`]).
pub const OP_PENDING_FENCE_RESOURCES: &str = "pending_fence_resources";

/// Session artifact identity under which the page store serves its libraries.
///
/// Libraries are keyed by digest ([`library_reference_key`]). Pages no tool artifact carries (promoted `page` fences) name it
/// as their [`PageRef::library_artifact`]; the host routes reads of it to the page owner
/// ([`OP_READ_LIBRARY_RANGE`]).
pub const PAGE_STORE_ARTIFACT_ID: &str = "bcode.page.store";

/// Service operation: one bounded range of a library in a session's page store
/// ([`ReadLibraryRangeRequest`] → [`LibraryRange`]).
pub const OP_READ_LIBRARY_RANGE: &str = "read_library_range";

/// Request of [`OP_READ_LIBRARY_RANGE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadLibraryRangeRequest {
    /// The session's artifact directory (absolute).
    pub artifact_root: String,
    /// The library.
    pub digest: AssetDigest,
    /// First byte.
    pub offset: u64,
    /// Most bytes.
    pub length: u32,
}

/// Response of [`OP_READ_LIBRARY_RANGE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryRange {
    /// The library's size.
    pub total_bytes: u64,
    /// The bytes from the requested offset (at most the requested length).
    pub bytes: Vec<u8>,
}

/// Request of [`OP_OBSERVE_MESSAGE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObserveMessageRequest {
    /// The session's artifact directory (absolute).
    pub artifact_root: String,
    /// Canonical sequence of the message.
    pub message_sequence: u64,
    /// Creation time of the message, Unix milliseconds.
    pub created_at_ms: u64,
    /// The message text.
    pub text: String,
    /// Agent that authored the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

/// One fence of a message, by identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FenceResourcesRequest {
    /// The session's artifact directory (absolute).
    pub artifact_root: String,
    /// Page identity.
    pub page_id: PageId,
    /// SHA-256 (hex) of the fence's sanitized HTML.
    pub source_digest: String,
}

/// Request of [`OP_RESOLVE_FENCE_RESOURCES`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveFenceResourcesRequest {
    /// The fence.
    pub fence: FenceResourcesRequest,
    /// Whether the user approved fetching.
    pub approved: bool,
    /// The URLs the decision covers (those the approval listed).
    pub urls: Vec<String>,
}

/// Response of [`OP_PENDING_FENCE_RESOURCES`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingFenceResources {
    /// Canonical sequence of the message that holds the fence.
    pub message_sequence: u64,
    /// URLs waiting for approval.
    pub urls: Vec<String>,
    /// Agent that authored the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

/// A fence's resources changed state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FenceResourcesUpdate {
    /// Page identity.
    pub page_id: PageId,
    /// SHA-256 (hex) of the fence's sanitized HTML.
    pub source_digest: String,
    /// Canonical sequence of the message that holds the fence.
    pub message_sequence: u64,
    /// The page with what was fetched, when a version with resources was stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<PageRef>,
    /// URLs waiting for approval.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<String>,
    /// URLs not fetched, with the reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_fetched: Vec<PageResourceIssue>,
    /// Agent that authored the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
}

/// Response of [`OP_OBSERVE_MESSAGE`] and [`OP_RESOLVE_FENCE_RESOURCES`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageResourcesResponse {
    /// Fences whose resources changed state.
    pub updates: Vec<FenceResourcesUpdate>,
}

/// Service operation: take the messages served pages sent through `window.bcode.send`.
///
/// Messages come oldest first; the caller delivers them to the session the same way as
/// messages from pages in the terminal.
pub const OP_TAKE_MESSAGES: &str = "take_messages";
/// Most bytes of one bridge message payload.
pub const MAX_BRIDGE_PAYLOAD_BYTES: usize = 16 * 1024;

/// A `window.bcode.<method>(payload)` call from a page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageBridgeMessage {
    /// The page.
    pub page_id: PageId,
    /// Page title, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The bridge method (`send`).
    pub method: String,
    /// The argument as JSON (`null` when absent), at most [`MAX_BRIDGE_PAYLOAD_BYTES`].
    pub payload: String,
}

/// Response of [`OP_TAKE_MESSAGES`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakePageMessagesResponse {
    /// Messages, oldest first.
    #[serde(default)]
    pub messages: Vec<PageBridgeMessage>,
}

/// Request of [`OP_SERVE_PAGE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServePageRequest {
    /// The page rendering to serve.
    pub page: PageRef,
}

/// Response of [`OP_SERVE_PAGE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServePageResponse {
    /// Capability URL of the served page on its local origin.
    pub url: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_ids_are_validated_on_decode() {
        assert!(PageId::new("report_1-a").is_ok());
        assert!(PageId::new("").is_err());
        assert!(PageId::new("../x").is_err());
        assert!(PageId::new("a".repeat(MAX_PAGE_ID_BYTES + 1)).is_err());
        assert!(serde_json::from_str::<PageId>("\"a/b\"").is_err());
        assert_eq!(
            serde_json::from_str::<PageId>("\"ok\"").unwrap().as_str(),
            "ok"
        );
    }

    #[test]
    fn policy_defaults_and_wire_names_are_stable() {
        let policy: PagePolicy = serde_json::from_str("{}").unwrap();
        assert_eq!(policy, PagePolicy::default());
        assert_eq!(policy.js, ScriptPolicy::On);
        assert_eq!(policy.network, NetworkPolicy::Deny);
        assert_eq!(policy.open, PageOpen::Inline);
        let value = serde_json::to_value(PagePolicy {
            js: ScriptPolicy::Off,
            network: NetworkPolicy::Allow {
                hosts: BTreeSet::from(["example.com".to_owned()]),
            },
            storage: StoragePolicy::Persisted,
            open: PageOpen::Browser,
        })
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "js": "off",
                "network": {"mode": "allow", "hosts": ["example.com"]},
                "storage": "persisted",
                "open": "browser",
            })
        );
    }

    #[test]
    fn page_refs_decode_without_optional_fields() {
        let page: PageRef = serde_json::from_value(serde_json::json!({
            "page_id": "p1",
            "fallback_text": "Hello",
            "html_digest": "abcdef0123456789abcdef",
        }))
        .unwrap();
        assert_eq!(page.version, None);
        assert_eq!(page.html, None);
        assert_eq!(page.render_key(), "p1@abcdef0123456789");
        assert_eq!(page.display_title(), "p1");
        assert_eq!(page.libraries.len(), 0);
        let round = serde_json::to_value(&page).unwrap();
        assert!(round.get("html").is_none());
        assert!(round.get("libraries").is_none());
    }

    #[test]
    fn asset_digests_must_be_hex_file_names() {
        assert!(AssetDigest("a".repeat(64)).is_valid());
        assert!(!AssetDigest("../".repeat(21) + "a").is_valid());
        assert!(!AssetDigest("A".repeat(64)).is_valid());
    }
}
