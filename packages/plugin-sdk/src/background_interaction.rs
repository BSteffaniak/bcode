//! Interactive requests a session keeps open after the invocation that asked them returned.
//!
//! A tool that can go on without an answer opens its request through the nested host service
//! `background-interaction-host/v1` ([`host_contract`]) instead of a blocking exchange, and
//! returns at once. The session owns the request from then on: clients answer it like any other
//! exchange, before or after the turn ended and across daemon restarts, and the host delivers the
//! outcome to the session once. The plugin's durable interaction controller stays the only
//! authority on what an answer means and how it is reported.
//!
//! The contract is declared in `bpdl/background-interaction.bpdl`; requests and responses cross
//! the invocation bridge as their generated frames' JSON.

/// The contract generated from `bpdl/background-interaction.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/background_interaction.rs"));
}

/// The generated host-side contract for background interactions.
pub use bpdl::background_interaction_host as host_contract;
pub use bpdl::background_interaction_host::{
    Interaction, OpenInteractions, OpenRequest, Withdrawal,
};

/// Largest interaction identifier or schema name, in bytes.
pub const MAX_ID_BYTES: usize = 256;
/// Largest title, in bytes.
pub const MAX_TITLE_BYTES: usize = 1024;
/// Failure code of an `open` whose invocation cannot leave an interaction behind. Nothing was
/// asked, so the plugin may ask through a blocking exchange instead.
pub const UNSUPPORTED: &str = "unsupported";
/// Failure code of an `open` no connected client can answer: the background counterpart of
/// [`bcode_tool::ToolExchangeResolution::NoCompatibleConsumer`]. Nothing was asked.
pub const NO_COMPATIBLE_CONSUMER: &str = "no_compatible_consumer";

impl OpenRequest {
    /// Whether `id`, `schema` and `title` are nonblank and within their bounds and
    /// `schema_version` is nonzero. `payload` is not checked.
    #[must_use]
    pub fn is_bounded(&self) -> bool {
        let text = |value: &str, limit: usize| !value.trim().is_empty() && value.len() <= limit;
        text(&self.id, MAX_ID_BYTES)
            && text(&self.schema, MAX_ID_BYTES)
            && self.schema_version > 0
            && text(&self.title, MAX_TITLE_BYTES)
    }
}

/// Shorten `title` to [`MAX_TITLE_BYTES`] at a character boundary, marking the cut.
#[must_use]
pub fn bounded_title(title: &str) -> String {
    const MARK: &str = "...";
    let title = title.trim();
    if title.len() <= MAX_TITLE_BYTES {
        return title.to_owned();
    }
    let mut end = MAX_TITLE_BYTES - MARK.len();
    while !title.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{MARK}", &title[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_are_cut_at_a_character_boundary_and_marked() {
        assert_eq!(bounded_title(" Which database? "), "Which database?");
        let cut = bounded_title(&"\u{754c}".repeat(MAX_TITLE_BYTES));
        assert!(cut.len() <= MAX_TITLE_BYTES);
        assert!(cut.ends_with("\u{754c}..."));
    }

    #[test]
    fn open_requests_are_bounded() {
        let request = OpenRequest {
            id: "call-question".into(),
            schema: "example.request".into(),
            schema_version: 1,
            title: "Which database?".into(),
            payload: serde_json::json!({"any": "payload"}),
            required: false,
        };
        assert!(request.is_bounded());
        assert!(
            !OpenRequest {
                title: " ".into(),
                ..request.clone()
            }
            .is_bounded()
        );
        assert!(
            !OpenRequest {
                schema_version: 0,
                ..request
            }
            .is_bounded()
        );
    }
}
