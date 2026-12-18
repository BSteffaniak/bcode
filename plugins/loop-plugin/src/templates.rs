//! The `loop` and `goal` workflow templates, contributed through `workflow-template/v1`.
//!
//! Each template is a definition file shipped with the plugin. The workflow host reads it like
//! any definition and catalogs it after every discovery root, so a workspace file with the same
//! name shadows it.

use bcode_plugin_sdk::prelude::*;
use bcode_workflow_models::Format;
use bcode_workflow_models::contract::template::client::DescribeEndpoint;
use bcode_workflow_models::contract::{CONTRACT_VERSION, TemplateDescriptor, TemplatesDescription};

/// The `/loop` template's name.
pub const LOOP: &str = "loop";
/// The `/goal` and `bcode goal` template's name.
pub const GOAL: &str = "goal";

/// The `loop` template's source.
pub const LOOP_SOURCE: &str = include_str!("../workflows/loop.workflow.yaml");
/// The `goal` template's source.
pub const GOAL_SOURCE: &str = include_str!("../workflows/goal.workflow.yaml");

/// The templates this plugin contributes.
#[must_use]
pub fn description() -> TemplatesDescription {
    TemplatesDescription {
        contract_version: CONTRACT_VERSION,
        templates: [LOOP_SOURCE, GOAL_SOURCE]
            .into_iter()
            .map(|source| TemplateDescriptor {
                format: Format::Yaml,
                source: source.to_owned(),
            })
            .collect(),
    }
}

/// Answer a `workflow-template/v1` call: its checked request frame in, its checked response
/// frame out.
#[must_use]
pub fn invoke(context: &NativeServiceContext) -> ServiceResponse {
    bcode_plugin_sdk::decode_endpoint_request::<DescribeEndpoint>(&context.request)
        .map_or_else(std::convert::identity, |()| {
            bcode_plugin_sdk::endpoint_response::<DescribeEndpoint>(&description())
        })
}
