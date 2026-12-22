//! The harness services on the shared author API.
//!
//! A harness plugin declares `harness/v1` like any service and provides its generated trait
//! through [`harness_provider!`](crate::harness_provider): every operation carries the same
//! request envelope, so one handler serves them all. The host remains responsible for
//! admission, credential delivery and ownership fencing.

use crate::ServiceResponse;
pub use bcode_harness_models::*;
use bmux_plugin_sdk::author;

/// Refuse a request that is not a valid `operation` addressed to `plugin_id`.
///
/// Every harness operation carries the same envelope, whose kind names its operation; the
/// generated contract cannot express that they agree.
///
/// # Errors
/// Returns the secret-safe `invalid_request` service error for an oversized or invalid request,
/// an operation mismatch, or a request addressed to another plugin.
pub fn admit_harness_request(
    request: &HarnessRequest,
    operation: HarnessOperation,
    plugin_id: &str,
) -> author::Result<()> {
    if request.validate().is_err()
        || request.kind.operation() != operation
        || request.instance.plugin_id != plugin_id
    {
        return Err(author::Error::service(
            "invalid_request",
            "Harness contract or operation mismatch",
        ));
    }
    Ok(())
}

/// Provide `harness/v1` through one inherent method:
/// `async fn serve(&self, cx: &Call, operation: HarnessOperation, request: HarnessRequest) ->
/// author::Result<HarnessServiceResponse>`.
#[macro_export]
macro_rules! harness_provider {
    ($plugin:ty, $serve:ident) => {
        $crate::harness_provider!(@operations $plugin, $serve,
            inspect => Inspect,
            open => Open,
            submit => Submit,
            observe => Observe,
            respond => Respond,
            interrupt => Interrupt,
            configure => Configure,
            close => Close,
            reconcile => Reconcile,
            auth_status => AuthStatus,
            auth_begin => AuthBegin,
            auth_continue => AuthContinue,
            auth_cancel => AuthCancel,
        );
    };
    (@operations $plugin:ty, $serve:ident, $($operation:ident => $variant:ident,)+) => {
        impl $crate::harness::contract::v1::Harness for $plugin {
            $(async fn $operation(
                &self,
                cx: &::bmux_plugin_sdk::author::Call,
                request: $crate::harness::HarnessRequest,
            ) -> ::bmux_plugin_sdk::author::Result<$crate::harness::HarnessServiceResponse> {
                self.$serve(cx, $crate::harness::HarnessOperation::$variant, request).await
            })+
        }
    };
}

/// The service response carrying `response`, an answer of any harness contract, as its
/// checked response frame.
///
/// # Errors
///
/// Returns an error when the response cannot be encoded.
pub fn harness_frame<T: serde::Serialize>(
    response: &T,
) -> Result<ServiceResponse, HarnessContractError> {
    encode_response_frame(response).map(ServiceResponse::ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_refuses_foreign_mismatched_and_oversized_requests() {
        let request = HarnessRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "inspect-1".into(),
            instance: HarnessInstance {
                instance_id: "instance".into(),
                plugin_id: "plugin".into(),
                executable: "/native/bin".into(),
                config_namespace: "/native/config".into(),
                auth: HarnessAuthBinding {
                    provider_id: "provider".into(),
                    profile: "profile".into(),
                    credential_namespace: "namespace".into(),
                    custody: HarnessAuthCustody::NativeManaged,
                },
            },
            kind: HarnessRequestKind::Inspect,
        };
        let admit = |request: &HarnessRequest, operation, plugin| {
            admit_harness_request(request, operation, plugin).is_ok()
        };
        assert!(admit(&request, HarnessOperation::Inspect, "plugin"));
        assert!(!admit(&request, HarnessOperation::Open, "plugin"));
        assert!(!admit(&request, HarnessOperation::Inspect, "other"));
        let mut oversized = request.clone();
        oversized.request_id = "x".repeat(MAX_HARNESS_WIRE_BYTES);
        assert!(!admit(&oversized, HarnessOperation::Inspect, "plugin"));
        let mut future = request;
        future.schema_version = u16::MAX;
        assert!(!admit(&future, HarnessOperation::Inspect, "plugin"));
    }
}
