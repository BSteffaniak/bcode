//! `harness-tool-queue/v1` for the harness plugins tests declare.

/// Provide `harness-tool-queue/v1` through one inherent method, as
/// [`harness_provider!`](bcode_plugin_sdk::harness_provider) provides `harness/v1`:
/// `fn serve(&self, cx: &Call, operation: &str, request: ManagedToolQueueRequest)`.
macro_rules! tool_queue_provider {
    ($plugin:ty, $serve:ident) => {
        crate::harness::test_tool_queue::tool_queue_provider!(@operations
            $plugin, $serve, bind, drain, complete, revoke);
    };
    (@operations $plugin:ty, $serve:ident, $($operation:ident),+) => {
        impl bcode_harness_models::tool_queue_contract::v1::HarnessToolQueue for $plugin {
            $(async fn $operation(
                &self,
                cx: &bmux_plugin_sdk::author::Call,
                request: bcode_harness_models::ManagedToolQueueRequest,
            ) -> bmux_plugin_sdk::author::Result<bcode_harness_models::ManagedToolQueueResponse>
            {
                self.$serve(cx, stringify!($operation), request).await
            })+
        }
    };
}
pub(super) use tool_queue_provider;
