#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Model-scoped prompt-profile contract (`prompt-profile/v1`), generated from
//! `bpdl/prompt-profile.bpdl`.

/// The prompt-profile contract generated from `bpdl/prompt-profile.bpdl`.
#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::cargo,
    missing_docs,
    unreachable_pub
)]
pub mod bpdl {
    include!(concat!(env!("OUT_DIR"), "/prompt_profile.rs"));
}

/// Interface identity, operations and endpoints of `prompt-profile/v1`.
pub use bpdl::prompt_profile as contract;
pub use bpdl::prompt_profile::{
    PromptModelTarget, PromptProfileResponse, ResolvePromptProfileRequest, TextOverrideMode,
    ToolDescriptionOverride,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn response_round_trips_through_its_checked_frame() {
        type Endpoint = contract::client::ResolvePromptProfileEndpoint;
        let response = PromptProfileResponse {
            system_prompt_appends: vec!["Use complete tool output.".to_string()],
            tool_description_overrides: BTreeMap::from([(
                "shell.run".to_string(),
                vec![ToolDescriptionOverride {
                    mode: TextOverrideMode::Append,
                    text: "Do not self-truncate output.".to_string(),
                }],
            )]),
            applied_layers: vec!["catalog_entry:anthropic.claude-opus-5".to_string()],
            ..PromptProfileResponse::default()
        };
        let frame = bmux_plugin_sdk::encode_service_message(&response).unwrap();
        let decoded: <Endpoint as bmux_plugin_sdk::TypedServiceEndpoint>::Response =
            bmux_plugin_sdk::decode_service_message(&frame).unwrap();
        assert_eq!(decoded, response);
    }
}
