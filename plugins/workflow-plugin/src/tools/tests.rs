//! Tool definitions and preparation.

use bcode_plugin_sdk::ToolPolicyOperation;
use bcode_tool::{
    TOOL_WORKSPACE_CONTEXT_SCHEMA, TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION, ToolHostContextEntry,
    ToolInvocationDescriptor, ToolPreparationRequest,
};
use serde_json::{Value, json};

use super::*;

fn request(tool: &str) -> ToolPreparationRequest {
    ToolPreparationRequest {
        invocation: ToolInvocationDescriptor {
            invocation_id: "call-1".into(),
            tool_name: tool.into(),
            arguments: Value::Null,
        },
        host_context: vec![ToolHostContextEntry {
            schema: TOOL_WORKSPACE_CONTEXT_SCHEMA.into(),
            schema_version: TOOL_WORKSPACE_CONTEXT_SCHEMA_VERSION,
            payload: json!({ "working_directory": "/src/app", "workspace_id": "session-1" }),
        }],
    }
}

fn definition(tool: &str) -> ToolDefinition {
    definitions()
        .into_iter()
        .find(|definition| definition.name == tool)
        .expect("defined")
}

#[test]
fn every_tool_has_a_closed_object_schema_and_a_description() {
    let names: Vec<String> = definitions().into_iter().map(|tool| tool.name).collect();
    assert_eq!(names, TOOLS);
    for tool in definitions() {
        assert!(!tool.description.is_empty(), "{}", tool.name);
        assert_eq!(tool.input_schema["type"], "object", "{}", tool.name);
        assert_eq!(
            tool.input_schema["additionalProperties"],
            Value::Bool(false),
            "{}",
            tool.name
        );
    }
}

#[test]
fn reading_needs_no_permission_and_changing_work_does() {
    let read = prepare(&request(CONTEXT), &definition(CONTEXT)).expect("prepare");
    assert!(!read.requires_permission);
    assert_eq!(read.operation, ToolPolicyOperation::ReadOnly);
    for tool in [RUN, SPAWN, EDIT_PLAN, SIGNAL] {
        let prepared = prepare(&request(tool), &definition(tool)).expect("prepare");
        assert!(prepared.requires_permission, "{tool}");
        assert_eq!(prepared.operation, ToolPolicyOperation::Mutating, "{tool}");
        assert_eq!(
            prepared.identity.permission_category.as_deref(),
            Some(CATEGORY),
            "{tool}"
        );
    }
}

#[test]
fn preparation_carries_the_calling_session_to_the_invocation() {
    let prepared = prepare(&request(RUN), &definition(RUN)).expect("prepare");
    let descriptor: Descriptor = serde_json::from_value(prepared.descriptor).expect("descriptor");
    assert_eq!(descriptor.session_id.as_deref(), Some("session-1"));
    assert_eq!(
        descriptor.working_directory,
        Some(PathBuf::from("/src/app"))
    );
    let mut without = request(RUN);
    without.host_context.clear();
    let prepared = prepare(&without, &definition(RUN)).expect("prepare");
    let descriptor: Descriptor = serde_json::from_value(prepared.descriptor).expect("descriptor");
    assert_eq!(descriptor, Descriptor::default());
}
