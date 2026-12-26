#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Portable filesystem contracts. This crate has no plugin entrypoint or runtime.
//!
//! Path discovery (`filesystem-paths/v1`) is declared in `bpdl/path-search.bpdl`. Requests
//! never carry workspace grants; the provider authorizes each invocation through its
//! invocation-bound host bridge, and unknown request fields are refused.
//!
//! The provider answers [`SearchPathsState::Unavailable`] to a `search_query` over 1024 bytes
//! and to a non-empty `directory` that is over 4096 bytes or 64 components, or has a
//! backslash, a control character or an empty, `.` or `..` component (as in `src/`).

/// The path-discovery contract generated from `bpdl/path-search.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/path_search.rs"));
}

/// Interface identity, operations and endpoints of `filesystem-paths/v1`.
pub use bpdl::filesystem_paths as contract;
pub use bpdl::filesystem_paths::{
    SearchPathEntry, SearchPathKind, SearchPathMatchRange, SearchPathsInput, SearchPathsOutput,
    SearchPathsScope, SearchPathsState,
};

impl SearchPathsOutput {
    /// An outcome without results, for a search that ends with only a `state` and `reason`.
    ///
    /// It has no entries and counts no visited entries. `state` is not checked, so the
    /// caller must pass a non-complete state for the outcome not to read as success.
    /// `effective_scope` is always [`SearchPathsScope::Tracked`], whatever scope was
    /// requested.
    #[must_use]
    pub fn terminal(state: SearchPathsState, reason: &str) -> Self {
        Self {
            entries: Vec::new(),
            state,
            reason: Some(reason.into()),
            visited_entries: 0,
            effective_scope: SearchPathsScope::Tracked,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        SearchPathEntry, SearchPathsInput, SearchPathsOutput, SearchPathsScope, SearchPathsState,
        contract,
    };

    #[test]
    fn caller_cannot_supply_workspace_authority() {
        for payload in [
            serde_json::json!({"root": "/tmp"}),
            serde_json::json!({"grant": {"root": "/tmp"}}),
            serde_json::json!({"invocation_id": "invented"}),
        ] {
            assert!(serde_json::from_value::<SearchPathsInput>(payload).is_err());
        }
    }

    #[test]
    fn incomplete_and_cancelled_are_not_empty_success() {
        type Endpoint = contract::client::SearchPathsEndpoint;
        for state in [
            SearchPathsState::Incomplete,
            SearchPathsState::Cancelled,
            SearchPathsState::Unavailable,
        ] {
            let frame = bmux_plugin_sdk::encode_service_message(&SearchPathsOutput::terminal(
                state, "bounded",
            ))
            .expect("encode response");
            let decoded: <Endpoint as bmux_plugin_sdk::TypedServiceEndpoint>::Response =
                bmux_plugin_sdk::decode_service_message(&frame).expect("decode response");
            assert_eq!(decoded.state, state);
            assert_eq!(decoded.entries, [] as [SearchPathEntry; 0]);
            assert_eq!(decoded.reason.as_deref(), Some("bounded"));
        }
    }

    #[test]
    fn request_defaults_and_unicode_survive_wire_roundtrip() {
        let decoded: SearchPathsInput =
            serde_json::from_value(serde_json::json!({"search_query": "源/👩‍💻 e\u{301}"}))
                .expect("decode request");
        assert_eq!(decoded.search_query, "源/👩‍💻 e\u{301}");
        assert_eq!(
            decoded,
            SearchPathsInput {
                search_query: decoded.search_query.clone(),
                ..SearchPathsInput::default()
            }
        );
        assert_eq!(decoded.scope, SearchPathsScope::Tracked);
        assert!(decoded.recursive);
        assert_eq!(decoded.max_results, 100);
        assert!(!decoded.refresh);
    }
}
