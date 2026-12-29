#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! The contracts around the user's auth broker.
//!
//! * [`place`]: a service where it can run
//! * [`offers`]: a service whose sign-ins it can use for machines
//! * [`refusals`]: what the refusals of such a service say about a key, which is optional
//! * [`access`]: whether there is one, and which machine may use it

/// The contracts generated from `bpdl/broker.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/broker.rs"));
}

/// Interface identity, operations and endpoints of `broker-access/v1`.
pub use bpdl::broker_access as access;
pub use bpdl::broker_access::{
    BrokerCredential, BrokerEndRequest, BrokerEnded, BrokerGrantRequest, BrokerGranted, BrokerHost,
    BrokerLook, BrokerRenamed, BrokerRenamedRequest, BrokerRoute, BrokerView,
};
/// Interface identity, operations and endpoints of `broker-offers/v1`.
pub use bpdl::broker_offers as offers;
pub use bpdl::broker_offers::{BrokerOffer, BrokerOfferList, OfferHeader, OfferSignIn};
/// Interface identity, operations and endpoints of `broker-place/v1`.
pub use bpdl::broker_place as place;
pub use bpdl::broker_place::{
    PlaceApplyRequest, PlaceCommand, PlaceCost, PlaceFile, PlaceInfo, PlaceLog, PlacePlan,
    PlacePlanRequest, PlaceReachRequest, PlaceRemoved, PlaceRequest, PlaceState, PlaceStatus,
};
/// Interface identity, operations and endpoints of `broker-refusals/v1`.
pub use bpdl::broker_refusals as refusals;
pub use bpdl::broker_refusals::{
    OfferRefusalList, OfferRefusals, Refusal, RefusalEnd, RefusalMeaning,
};

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    /// Plugins that were built with an interface send and expect its identity, so what is new needs
    /// an interface of its own.
    #[test]
    fn published_interfaces_stay_as_they_are() {
        for (interface, identity, published) in [
            (
                "broker-place",
                crate::place::SERVICE_CONTRACT,
                "06dc5e5c3b6872099ac3b9f8730bc51ac27f2c8d51cd31d9360ad01b6a3e1b27",
            ),
            (
                "broker-offers",
                crate::offers::SERVICE_CONTRACT,
                "28c285f31b7c525600c171dce59d164b7a11f9ad8b799b47f4d4143f157713ce",
            ),
            (
                "broker-refusals",
                crate::refusals::SERVICE_CONTRACT,
                "2eebfef36b75a125e3b27be03157a4a163f0fc36a426e071b724214f8246d001",
            ),
            (
                "broker-access",
                crate::access::SERVICE_CONTRACT,
                "6190259cc87d83cc5d0d33fbf103ced2c6644dc0e2df5028d3aaf7d0e248b0dc",
            ),
        ] {
            let identity = identity.iter().fold(String::new(), |mut text, byte| {
                let _ = write!(text, "{byte:02x}");
                text
            });
            assert_eq!(identity, published, "{interface}/v1 changed");
        }
    }
}
