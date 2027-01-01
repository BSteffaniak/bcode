//! Home page for the Bcode `HyperChad` application.

mod activity;
mod adapters;
mod components;
mod composer;
mod controls;
mod interactions;
mod jobs;
mod navigation;
mod permissions;
mod regions;
mod shell;
mod theme;
mod tools;
mod transcript;
mod usage;

#[must_use]
pub(super) fn semantic_dom_id(prefix: &str, value: &str) -> String {
    format!(
        "{prefix}-{:016x}-{}",
        content_hash(value.as_bytes()),
        value.len()
    )
}

fn content_hash(content: &[u8]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    content.iter().fold(FNV_OFFSET, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME)
    })
}

pub use controls::{session_controls_region, slash_confirmation_region};
pub use interactions::{emptied_custom_answer, question_updates};
pub use jobs::stop_background_job_question;
pub use regions::{ACTION_NOTICE_ID, PageRegion, RequestKind, history_refresh, liveness_region};
pub use shell::{
    action_notice, composer_identity, composer_region, history_window, home, home_content,
    home_content_with_controls, live_regions, request_content, request_region, session_page,
    session_page_with_controls, status_regions,
};

#[cfg(test)]
mod tests;
