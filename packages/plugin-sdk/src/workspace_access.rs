//! Generic invocation-bound workspace discovery authorization.
//!
//! The host bridge is bound to the active outer invocation. Nested calls inherit
//! identity, cancellation, deadline and workspace context; callers cannot provide
//! invocation identities or grants in workspace discovery payloads. Unsupported or
//! denied authorization fails closed. Discovery grants never authorize contents;
//! separate resource grants authorize bounded reads of one requested resource only.
//! Neither grant authorizes execution, writes or model attachments.

use serde::{Deserialize, Serialize};
use std::path::{Component, PathBuf};

/// The workspace-access contract generated from `bpdl/workspace-access.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/workspace_access.rs"));
}

/// Interface identity, operations and endpoints of `workspace-access/v1`.
pub use bpdl::workspace_access as contract;
/// Request discovery of one workspace directory; see [`WorkspaceAccessRequest::is_normalized`].
pub use bpdl::workspace_access::WorkspaceAccessRequest;
/// Request a bounded read of one workspace-relative resource. The host resolves canonical
/// confinement and evaluates `filesystem.read` read policy plus active skill restrictions under
/// the bound invocation; the request supplies no root, invocation identity or decision.
pub use bpdl::workspace_access::WorkspaceResourceRequest;

/// Request a bounded exact-resource read under the bound invocation's read policy.
///
/// This grants no discovery, workspace selection, write, attachment or execution authority.
/// Absolute paths must be normalized and canonical without symlink aliases; the host
/// returns the authorized parent root and basename only after evaluating read policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalResourceRequest {
    /// Exact absolute resource path; traversal is rejected, but interior `.` components and
    /// repeated or trailing separators are not detected.
    pub path: PathBuf,
}

impl ExternalResourceRequest {
    /// Whether this names one unambiguous absolute resource, not a root or traversal.
    #[must_use]
    pub fn is_normalized(&self) -> bool {
        self.path.is_absolute()
            && self.path.file_name().is_some()
            && self.path.components().all(|component| {
                matches!(
                    component,
                    Component::RootDir | Component::Prefix(_) | Component::Normal(_)
                )
            })
    }
}

/// Host-produced permission to read exactly one requested resource.
///
/// Consumers match the returned path to the request and enforce descriptor-based
/// confinement and bounded reads. Hosts reject symlink aliases and validate a
/// confined regular file before applying read policy; consumers do not read any
/// contents before receiving the grant. The grant inherits invocation cancellation and
/// deadline; it cannot authorize any other resource, attachment, write or execution.
/// Unsupported operations and malformed/mismatched grants fail closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceResourceGrant {
    /// Absolute canonical workspace root resolved and authorized by the host.
    pub workspace_root: PathBuf,
    /// Exact normalized relative path authorized for a bounded read.
    pub path: String,
}

impl WorkspaceResourceRequest {
    /// Validate nonempty lexical normalization, not authorization or confinement.
    #[must_use]
    pub fn is_normalized(&self) -> bool {
        !self.path.is_empty() && normalized_relative(&self.path)
    }
}

/// Portable outer service context hints; these are not grants or policy decisions.
///
/// Transport validates session identity and derives its canonical working directory.
/// Without a session, the host canonicalizes `launch_root` as an existing directory
/// and evaluates discovery policy before returning any grant. Missing context does
/// not authorize falling back to a daemon or plugin process working directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceContext {
    /// Optional session identity, checked by the application boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Optional frontend launch-directory hint, never trusted as canonical authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_root: Option<PathBuf>,
}

/// Host-produced discovery grant, never decoded from caller-controlled search JSON.
///
/// Host authorization evaluates canonical list/discovery policy facts. Denied
/// subroots may be represented as excluded prefixes; if policy cannot be safely
/// represented this way, the host must deny rather than broaden confinement.
/// Consumers must independently enforce canonical confinement during traversal,
/// including symlink handling. Grant possession does not authorize reading contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceAccessGrant {
    /// Absolute canonical workspace directory resolved and authorized by the host.
    pub workspace_root: PathBuf,
    /// Literal normalized relative excluded subroots. Empty prefix denies all.
    /// Invalid prefixes fail closed; this is not a glob or SQL expression language.
    pub excluded_prefixes: Vec<PathBuf>,
}

impl WorkspaceAccessRequest {
    /// Validate lexical normalization before host canonicalization and policy checks.
    /// This check is not itself authorization or proof of canonical confinement.
    #[must_use]
    pub fn is_normalized(&self) -> bool {
        normalized_relative(&self.directory)
    }
}

fn path_text(path: &std::path::Path) -> String {
    path.to_string_lossy().into_owned()
}

impl From<ExternalResourceRequest> for contract::ExternalResourceRequest {
    fn from(value: ExternalResourceRequest) -> Self {
        Self {
            path: path_text(&value.path),
        }
    }
}

impl From<contract::ExternalResourceRequest> for ExternalResourceRequest {
    fn from(value: contract::ExternalResourceRequest) -> Self {
        Self {
            path: PathBuf::from(value.path),
        }
    }
}

impl From<WorkspaceResourceGrant> for contract::WorkspaceResourceGrant {
    fn from(value: WorkspaceResourceGrant) -> Self {
        Self {
            workspace_root: path_text(&value.workspace_root),
            path: value.path,
        }
    }
}

impl From<contract::WorkspaceResourceGrant> for WorkspaceResourceGrant {
    fn from(value: contract::WorkspaceResourceGrant) -> Self {
        Self {
            workspace_root: PathBuf::from(value.workspace_root),
            path: value.path,
        }
    }
}

impl From<WorkspaceAccessGrant> for contract::WorkspaceAccessGrant {
    fn from(value: WorkspaceAccessGrant) -> Self {
        Self {
            workspace_root: path_text(&value.workspace_root),
            excluded_prefixes: value
                .excluded_prefixes
                .iter()
                .map(|prefix| path_text(prefix))
                .collect(),
        }
    }
}

impl From<contract::WorkspaceAccessGrant> for WorkspaceAccessGrant {
    fn from(value: contract::WorkspaceAccessGrant) -> Self {
        Self {
            workspace_root: PathBuf::from(value.workspace_root),
            excluded_prefixes: value
                .excluded_prefixes
                .into_iter()
                .map(PathBuf::from)
                .collect(),
        }
    }
}

/// One operation of `workspace-access/v1`, tying its generated endpoint to the domain request it
/// asks and the domain grant it answers. Paths cross as their text.
pub trait Operation: bmux_plugin_sdk::TypedServiceEndpoint {
    /// The domain request.
    type Asked;
    /// The domain grant.
    type Answer;

    /// The generated request frame carrying `asked`.
    fn request(asked: Self::Asked) -> Self::Request;

    /// The domain request a generated request frame carries.
    fn asked(request: Self::Request) -> Self::Asked;

    /// The generated response carrying `answer`.
    fn response(answer: Self::Answer) -> Self::Response;

    /// The domain grant a generated response carries.
    fn answer(response: Self::Response) -> Self::Answer;
}

macro_rules! operations {
    ($($endpoint:ident($request:ident: $asked:ty) -> $answer:ty;)+) => {
        $(
            impl Operation for contract::client::$endpoint {
                type Asked = $asked;
                type Answer = $answer;

                fn request(asked: $asked) -> contract::client::$request {
                    contract::client::$request {
                        request: asked.into(),
                    }
                }

                fn asked(request: contract::client::$request) -> $asked {
                    request.request.into()
                }

                fn response(answer: $answer) -> Self::Response {
                    answer.into()
                }

                fn answer(response: Self::Response) -> $answer {
                    response.into()
                }
            }
        )+
    };
}

operations! {
    AuthorizeEndpoint(AuthorizeRequest: WorkspaceAccessRequest) -> WorkspaceAccessGrant;
    AuthorizeResourceEndpoint(AuthorizeResourceRequest: WorkspaceResourceRequest)
        -> WorkspaceResourceGrant;
    AuthorizeExternalResourceEndpoint(
        AuthorizeExternalResourceRequest: ExternalResourceRequest
    ) -> WorkspaceResourceGrant;
}

/// The bridge operation and payload of a call to `E` asking `asked`: its operation name and the
/// JSON of its generated request frame.
#[must_use]
pub fn bridge_call<E: Operation>(asked: E::Asked) -> (String, serde_json::Value) {
    // A request frame of strings and booleans always encodes.
    let payload = serde_json::to_value(E::request(asked)).unwrap_or(serde_json::Value::Null);
    (E::OPERATION.as_str().to_owned(), payload)
}

/// The domain request a bridge call to `E` carries; `None` for anything else.
#[must_use]
pub fn read_call<E: Operation>(payload: serde_json::Value) -> Option<E::Asked>
where
    E::Request: serde::de::DeserializeOwned,
{
    serde_json::from_value::<E::Request>(payload)
        .ok()
        .map(E::asked)
}

/// The JSON of `E`'s generated response granting `answer`.
#[must_use]
pub fn grant_payload<E: Operation>(answer: E::Answer) -> Option<serde_json::Value>
where
    E::Response: Serialize,
{
    serde_json::to_value(E::response(answer)).ok()
}

/// The domain grant `E`'s generated response (as JSON) carries; `None` for anything else.
#[must_use]
pub fn read_grant<E: Operation>(payload: serde_json::Value) -> Option<E::Answer> {
    serde_json::from_value::<E::Response>(payload)
        .ok()
        .map(E::answer)
}

fn normalized_relative(directory: &str) -> bool {
    directory.is_empty()
        || (directory.len() <= 4096
            && !directory.chars().any(char::is_control)
            && !directory.contains('\\')
            && directory
                .split('/')
                .all(|part| !matches!(part, "" | "." | "..")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_relative_discovery_scope() {
        for directory in ["", "src", "src/文件", "a b/c"] {
            assert!(
                WorkspaceAccessRequest {
                    directory: directory.into(),
                    recursive: true,
                    include_hidden: false
                }
                .is_normalized()
            );
        }
        for directory in [
            "/tmp", "../src", "./src", "src/", "src//x", "src/../x", "a\\b", "a\0b",
        ] {
            assert!(
                !WorkspaceAccessRequest {
                    directory: directory.into(),
                    recursive: true,
                    include_hidden: false
                }
                .is_normalized()
            );
        }
    }

    #[test]
    fn resource_scope_is_exact_nonempty_and_typed() {
        for path in ["config.txt", "src/文件", "a b/c"] {
            let request = WorkspaceResourceRequest { path: path.into() };
            assert!(request.is_normalized());
            assert_eq!(
                serde_json::from_slice::<WorkspaceResourceRequest>(
                    &serde_json::to_vec(&request).unwrap()
                )
                .unwrap(),
                request
            );
        }
        for path in [
            "",
            "/etc/config",
            "../config",
            "./config",
            "a/",
            "a//b",
            "a/../b",
            "a\\b",
            "a\0b",
        ] {
            assert!(!WorkspaceResourceRequest { path: path.into() }.is_normalized());
        }
        assert!(
            !WorkspaceResourceRequest {
                path: "x".repeat(4097)
            }
            .is_normalized()
        );
        assert!(
            serde_json::from_str::<WorkspaceResourceRequest>(
                r#"{"path":"config.txt","workspace_root":"/untrusted"}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<WorkspaceResourceRequest>(
                r#"{"path":"config.txt","invocation_id":"spoof"}"#
            )
            .is_err()
        );
        let grant = WorkspaceResourceGrant {
            workspace_root: PathBuf::from("/workspace"),
            path: "config.txt".into(),
        };
        let payload =
            grant_payload::<contract::client::AuthorizeResourceEndpoint>(grant.clone()).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({"workspace_root": "/workspace", "path": "config.txt"})
        );
        assert_eq!(
            read_grant::<contract::client::AuthorizeResourceEndpoint>(payload),
            Some(grant)
        );
        assert_eq!(
            read_grant::<contract::client::AuthorizeResourceEndpoint>(
                serde_json::json!({"workspace_root": "/workspace"})
            ),
            None
        );
    }

    #[test]
    fn calls_cross_the_bridge_as_their_request_frames() {
        use contract::client::{AuthorizeEndpoint, AuthorizeExternalResourceEndpoint};
        let request = WorkspaceAccessRequest {
            directory: "src".into(),
            recursive: true,
            include_hidden: false,
        };
        let (operation, payload) = bridge_call::<AuthorizeEndpoint>(request.clone());
        assert_eq!(operation, contract::OP_AUTHORIZE.as_str());
        assert_eq!(
            read_call::<AuthorizeEndpoint>(payload.clone()),
            Some(request)
        );
        assert_eq!(
            read_call::<AuthorizeExternalResourceEndpoint>(payload),
            None
        );
        let external = ExternalResourceRequest {
            path: PathBuf::from("/repo/.git/config"),
        };
        let (_, payload) = bridge_call::<AuthorizeExternalResourceEndpoint>(external.clone());
        assert_eq!(
            payload,
            serde_json::json!({"request": {"path": "/repo/.git/config"}})
        );
        assert_eq!(
            read_call::<AuthorizeExternalResourceEndpoint>(payload),
            Some(external)
        );
    }

    #[test]
    fn context_and_capability_serde_are_typed_not_grants_from_requests() {
        let context: WorkspaceContext = serde_json::from_str("{}").unwrap();
        assert_eq!(context, WorkspaceContext::default());
        let context = WorkspaceContext {
            session_id: Some("session".into()),
            launch_root: Some(PathBuf::from("/workspace")),
        };
        assert_eq!(
            serde_json::from_slice::<WorkspaceContext>(&serde_json::to_vec(&context).unwrap())
                .unwrap(),
            context
        );
        assert!(serde_json::from_str::<WorkspaceAccessRequest>(r#"{"directory":"","recursive":true,"include_hidden":false,"workspace_root":"/untrusted"}"#).is_err());
        assert!(serde_json::from_str::<WorkspaceAccessRequest>(r#"{"directory":"","recursive":true,"include_hidden":false,"invocation_id":"spoof"}"#).is_err());
    }
}
