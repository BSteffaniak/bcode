//! Portable activation contributions for the shared plugin host.
//!
//! These are observations, not registration authority. The host associates a
//! snapshot with its actual loaded instance/activation and publishes it only
//! after activation succeeds. Unknown versions must be rejected, never reset.

/// The contract generated from `bpdl/activation.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/activation.rs"));
}

/// One plugin's activation contributions.
pub use bpdl::activation_types::ActivationContributions;
#[cfg(not(target_arch = "wasm32"))]
/// The `bcode.activation.activation-contributions/v1` extension point.
pub use bpdl::extension_points::activation_contributions_v1 as point;

#[cfg(not(target_arch = "wasm32"))]
/// The extension point's id, as a plugin manifest lists it.
pub const EXTENSION_POINT: &str = <point::Point as bmux_plugin_sdk::author::ExtensionPoint>::ID;

#[cfg(not(target_arch = "wasm32"))]
/// The request frame of a `contributions` read.
///
/// # Errors
/// Returns an error when the frame cannot be encoded.
pub fn contributions_request() -> bmux_plugin_sdk::Result<Vec<u8>> {
    bmux_plugin_sdk::encode_service_message(&point::Request::Contributions {})
}

#[cfg(not(target_arch = "wasm32"))]
/// Read a `contributions` response frame.
///
/// # Errors
/// Returns an error when `payload` is not an encoded [`ActivationContributions`].
pub fn decode_contributions(payload: &[u8]) -> bmux_plugin_sdk::Result<ActivationContributions> {
    bmux_plugin_sdk::decode_service_message(payload)
}

#[cfg(not(target_arch = "wasm32"))]
/// The data a contribution to the extension point supplies: none.
///
/// # Errors
/// Returns an error when the data cannot be encoded.
pub fn contribution_data() -> bmux_plugin_sdk::Result<Vec<u8>> {
    bmux_plugin_sdk::encode_service_message(&point::Data {})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contributions_cross_the_extension_point_with_their_owning_representation() {
        let snapshot = ActivationContributions {
            commands: vec![serde_json::json!({"id": "example.open"})],
            ..ActivationContributions::default()
        };
        let encoded = bmux_plugin_sdk::encode_service_message(&snapshot).unwrap();
        assert_eq!(decode_contributions(&encoded).unwrap(), snapshot);
        let request: point::Request =
            bmux_plugin_sdk::decode_service_message(&contributions_request().unwrap()).unwrap();
        assert_eq!(request, point::Request::Contributions {});
        assert_eq!(
            EXTENSION_POINT,
            "bcode.activation.activation-contributions/v1"
        );
    }
}
