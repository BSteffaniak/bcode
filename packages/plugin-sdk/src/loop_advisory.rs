//! The loop plugin's advisory services for ordinary sessions.
//!
//! The contracts (`progress-monitoring/v1`, [`progress_contract`], and
//! `tool-result-triage/v1`, [`triage_contract`]) are declared in `bpdl/loop-advisory.bpdl` and
//! cross as checked frames: the daemon supplies a bounded window of settled observations or a
//! settled tool result, and the provider answers with transient advice and the central
//! judgement facts of its optional request.

/// The loop advisory contracts generated from `bpdl/loop-advisory.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/loop_advisory.rs"));
}

/// Interface identity, operations and endpoints of `progress-monitoring/v1`: `observe`.
pub use bpdl::progress_monitoring as progress_contract;
/// Interface identity, operations and endpoints of `tool-result-triage/v1`: `triage`.
pub use bpdl::tool_result_triage as triage_contract;

/// The registration that declares the `progress-monitoring/v1` contract a progress provider
/// serves.
#[must_use]
pub const fn progress_service_contract() -> crate::definition::ProductServiceContract {
    crate::definition::ProductServiceContract::new(
        progress_contract::INTERFACE_ID,
        progress_contract::SERVICE_CONTRACT,
        bpdl::SERVICE_PACKAGES,
    )
}

/// The registration that declares the `tool-result-triage/v1` contract a triage provider
/// serves.
#[must_use]
pub const fn triage_service_contract() -> crate::definition::ProductServiceContract {
    crate::definition::ProductServiceContract::new(
        triage_contract::INTERFACE_ID,
        triage_contract::SERVICE_CONTRACT,
        bpdl::SERVICE_PACKAGES,
    )
}
