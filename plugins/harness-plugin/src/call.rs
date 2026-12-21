//! Bounded managed-session call payloads the plugin sends over the tool bridge.
//!
//! The payload is a JSON `ManagedSessionCall` of `managed-session/v1`, validated with the
//! contract's own rules before it leaves the plugin; the host validates it again and admits
//! the caller independently. Parent and assistance destinations are hints, never authority.
use bcode_harness_models::MAX_HARNESS_WIRE_BYTES;
use bcode_plugin_sdk::managed_session::{CallOperation, ManagedSessionCall};
use serde::Serialize;
use serde_json::Value;

/// The call operations offered as tools and commands; none implicitly grants authority.
pub const OPERATIONS: [CallOperation; 5] = [
    CallOperation::Start,
    CallOperation::Inspect,
    CallOperation::Followup,
    CallOperation::Respond,
    CallOperation::Interrupt,
];

/// Maximum encoded request or result bytes.
pub const MAX_REQUEST_BYTES: usize = MAX_HARNESS_WIRE_BYTES;

/// The offered operation named `name`.
pub fn operation(name: &str) -> Option<CallOperation> {
    OPERATIONS
        .into_iter()
        .find(|operation| operation.as_str() == name)
}

fn bounded(value: &impl Serialize) -> Result<(), &'static str> {
    struct Limit(usize);
    impl std::io::Write for Limit {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or_else(|| std::io::Error::other("response limit"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Limit(MAX_REQUEST_BYTES), value)
        .map_err(|_| "managed session payload exceeds bound")
}

/// Decode once and retain the exact validated payload for preparation binding.
///
/// # Errors
/// Rejects invalid shapes, operation mismatches and excessive payloads.
pub fn validated_payload(operation: CallOperation, value: Value) -> Result<Value, &'static str> {
    bounded(&value)?;
    let call: ManagedSessionCall =
        serde_json::from_value(value.clone()).map_err(|_| "invalid managed session request")?;
    call.validate(operation)?;
    // The original exact payload is retained; unknown nested fields cannot disappear into
    // a different mutation after policy has inspected the preparation descriptor.
    Ok(value)
}

/// Check a bridged response against the wire bound before it is decoded or presented.
///
/// # Errors
/// Rejects a response over the bound.
pub fn bounded_response(value: &Value) -> Result<(), &'static str> {
    bounded(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CHILD: &str = "062eb7ca-1970-4e5c-9f2e-43121a388b11";
    const PARENT: &str = "6b1d0e0e-8f4b-4f5e-9c8f-6a3e3c0f2a11";

    fn request(operation: &str, body: Value) -> Value {
        let mut request = json!({"harness": {"schema_version":1,"request_id":"retained", "instance": {
            "instance_id":"instance", "plugin_id":"test.harness", "executable":"/explicit/harness", "config_namespace":"isolated",
            "auth":{"provider_id":"test.auth", "profile":"native", "credential_namespace":"isolated", "custody":"native_managed"}
        }, "kind":{"operation":operation}}, "parent_session_id":null, "assistance_destination_session_id":null});
        // Cases carrying one request record nest it under `request`; the others
        // carry their fields beside the tag.
        if matches!(operation, "submit" | "respond" | "auth_status") {
            if let (Some(kind), Some(fields)) =
                (request["harness"]["kind"].as_object_mut(), body.as_object())
            {
                kind.extend(fields.clone());
            }
        } else {
            request["harness"]["kind"]["request"] = body;
        }
        request
    }

    fn binding() -> Value {
        json!({"state":"confirmed","session":{"schema_version":1,"session_id":CHILD,"instance_id":"instance", "native_session_id":"native","native_version":"1.0.0","generation":2}})
    }

    #[test]
    fn top_level_and_child_creation_share_one_typed_operation() {
        let top = request(
            "open",
            json!({"open_id":"retained","session_id":CHILD, "generation":2, "working_directory":"/workspace", "resume":null}),
        );
        assert!(validated_payload(CallOperation::Start, top.clone()).is_ok());
        let mut child = top;
        child["parent_session_id"] = json!(PARENT);
        child["assistance_destination_session_id"] = json!(PARENT);
        assert!(validated_payload(CallOperation::Start, child.clone()).is_ok());
        assert!(validated_payload(CallOperation::Followup, child).is_err());
    }

    #[test]
    fn assistance_remains_available_independently_of_parent_execution_state() {
        // There is intentionally no parent-running prerequisite. Admission and authority
        // belong to the host; these fields express requested destination, not a grant.
        let mut response = request(
            "respond",
            json!({"target":binding(), "response": {
                "response_id":"retained", "request_id":"question", "session_id":CHILD, "generation":2,
                "value":{"kind":"assistance", "text":"Use the documented API"}
            }}),
        );
        response["assistance_destination_session_id"] = json!(PARENT);
        assert!(validated_payload(CallOperation::Respond, response.clone()).is_ok());
        response["harness"]["kind"]["response"]["generation"] = json!(1);
        assert!(validated_payload(CallOperation::Respond, response).is_err());
    }

    #[test]
    fn retained_steering_and_control_ids_cannot_be_silently_replaced() {
        let mut followup = request(
            "submit",
            json!({"target":binding(), "submission": {
                "submission_id":"retained", "attempt_id":"attempt", "session_id":CHILD, "generation":2,
                "text":"Follow up", "placement":{"kind":"steer", "expected_native_turn_id":"native-turn"}
            }}),
        );
        assert!(validated_payload(CallOperation::Followup, followup.clone()).is_ok());
        followup["harness"]["kind"]["submission"]["submission_id"] = json!("replacement");
        assert!(validated_payload(CallOperation::Followup, followup).is_err());
        let control = request(
            "interrupt",
            json!({"target":binding(),"mutation_id":"retained"}),
        );
        assert!(validated_payload(CallOperation::Interrupt, control).is_ok());
    }

    #[test]
    fn prepared_first_followup_is_typed_and_cannot_steer_an_unconfirmed_turn() {
        let mut call = request(
            "submit",
            json!({"target":{"state":"prepared","session":{
            "open_id":"open","session_id":CHILD,"instance_id":"instance","generation":2,
            "native_version":"1.0.0","requested_native_session_id":null
        }},"submission":{"submission_id":"retained","attempt_id":"attempt","session_id":CHILD,"generation":2,
            "text":"First user input","placement":{"kind":"next_turn"}}}),
        );
        assert!(validated_payload(CallOperation::Followup, call.clone()).is_ok());
        call["harness"]["kind"]["submission"]["placement"] =
            json!({"kind":"steer","expected_native_turn_id":"invented"});
        assert!(validated_payload(CallOperation::Followup, call).is_err());
    }

    #[test]
    fn malformed_requests_and_authority_smuggling_fail_closed() {
        assert!(validated_payload(CallOperation::Start, json!({"authority": "parent"})).is_err());
        assert!(
            validated_payload(
                CallOperation::Followup,
                json!({"harness": {"operation": "auth_begin"}})
            )
            .is_err()
        );
        assert_eq!(operation("auth-begin"), None);
        assert_eq!(operation("close"), None);
        assert_eq!(operation("start"), Some(CallOperation::Start));
    }

    #[test]
    fn output_is_bounded_before_model_or_command_presentation() {
        assert!(bounded_response(&json!({"text": "x".repeat(MAX_REQUEST_BYTES)})).is_err());
        assert!(bounded_response(&json!({"receipt": "retained"})).is_ok());
    }
}
