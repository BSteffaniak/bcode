use std::future::Future;
use std::time::Duration;

use bcode_plugin_sdk::application::{
    PluginApplication, PluginApplicationFailure, PluginServiceContext, PluginServiceError,
    PluginServiceResponse, PluginServiceSummary,
};
use bcode_workflow::{PluginCall, PluginCallError, PluginServices};
use serde_json::{Value, json};

use super::ApplicationPluginServices;

/// An application whose plugins echo the request, fail, or never answer, by operation.
#[derive(Debug, Default)]
struct FakeApplication;

fn unused() -> PluginApplicationFailure {
    PluginApplicationFailure {
        code: "unused".into(),
        message: "not used by the engine".into(),
    }
}

impl PluginApplication for FakeApplication {
    fn list_plugin_services(
        &self,
    ) -> impl Future<Output = Result<Vec<PluginServiceSummary>, PluginApplicationFailure>> + Send
    {
        std::future::ready(Err(unused()))
    }

    fn list_plugin_contributions(
        &self,
    ) -> impl Future<
        Output = Result<bcode_plugin_sdk::PluginContributions, PluginApplicationFailure>,
    > + Send {
        std::future::ready(Err(unused()))
    }

    async fn invoke_plugin_service(
        &self,
        plugin_id: String,
        _interface_id: String,
        operation: String,
        payload: Vec<u8>,
    ) -> Result<PluginServiceResponse, PluginApplicationFailure> {
        match operation.as_str() {
            "echo" => {
                let request: Value = serde_json::from_slice(&payload).expect("request");
                Ok(PluginServiceResponse {
                    payload: serde_json::to_vec(
                        &json!({ "plugin": plugin_id, "request": request }),
                    )
                    .expect("encode"),
                    error: None,
                })
            }
            "fail" => Ok(PluginServiceResponse {
                payload: Vec::new(),
                error: Some(PluginServiceError {
                    code: "invalid_config".into(),
                    message: "no command".into(),
                }),
            }),
            "route" => Err(PluginApplicationFailure {
                code: "plugin_unavailable".into(),
                message: "gone".into(),
            }),
            _ => std::future::pending().await,
        }
    }

    fn call_plugin_service(
        &self,
        _interface_id: String,
        _operation: String,
        _payload: Vec<u8>,
    ) -> impl Future<Output = Result<PluginServiceResponse, PluginApplicationFailure>> + Send {
        std::future::ready(Err(unused()))
    }

    fn invoke_plugin_service_contextual(
        &self,
        _context: PluginServiceContext,
        _plugin_id: String,
        _interface_id: String,
        _operation: String,
        _payload: Vec<u8>,
    ) -> impl Future<Output = Result<PluginServiceResponse, PluginApplicationFailure>> + Send {
        std::future::ready(Err(unused()))
    }

    fn cancel_plugin_service_invocation(
        &self,
        _invocation_id: String,
    ) -> impl Future<Output = Result<bool, PluginApplicationFailure>> + Send {
        std::future::ready(Err(unused()))
    }

    fn publish_plugin_event(
        &self,
        _topic: String,
        _payload: Vec<u8>,
    ) -> impl Future<Output = Result<usize, PluginApplicationFailure>> + Send {
        std::future::ready(Err(unused()))
    }

    fn send_plugin_invocation_input(
        &self,
        _session_id: bcode_session_models::SessionId,
        _input: bcode_tool::ToolInvocationInput,
    ) -> impl Future<Output = Result<(), PluginApplicationFailure>> + Send {
        std::future::ready(Err(unused()))
    }
}

fn summary(plugin_id: &str, interface_id: &str) -> PluginServiceSummary {
    PluginServiceSummary {
        plugin_id: plugin_id.into(),
        interface_id: interface_id.into(),
        name: None,
        description: None,
    }
}

fn services() -> ApplicationPluginServices<FakeApplication> {
    ApplicationPluginServices::new(
        FakeApplication,
        vec![
            summary("zeta.steps", "bcode.workflow-step/v1"),
            summary("alpha.steps", "bcode.workflow-step/v1"),
            summary("bcode.shell", "bcode.tool/v1"),
        ],
    )
}

fn call(plugin_id: &str, operation: &str, timeout: Duration) -> PluginCall {
    PluginCall {
        plugin_id: plugin_id.into(),
        interface_id: "bcode.workflow-step/v1".into(),
        operation: operation.into(),
        payload: json!({ "kind": "x.y" }),
        timeout,
    }
}

#[test]
fn providers_are_the_listed_plugins_in_plugin_id_order() {
    let services = services();
    assert_eq!(
        services.providers("bcode.workflow-step/v1"),
        vec!["alpha.steps".to_owned(), "zeta.steps".to_owned()]
    );
    assert_eq!(
        services.providers("bcode.workflow-trigger/v1"),
        Vec::<String>::new()
    );
    assert_eq!(
        services.enabled_plugins().into_iter().collect::<Vec<_>>(),
        vec!["alpha.steps", "bcode.shell", "zeta.steps"]
    );
}

#[tokio::test]
async fn a_call_reaches_the_plugin_and_returns_its_json() {
    let response = services()
        .call(call("alpha.steps", "echo", Duration::from_secs(5)))
        .await
        .expect("call");
    assert_eq!(
        response,
        json!({ "plugin": "alpha.steps", "request": { "kind": "x.y" } })
    );
}

#[tokio::test]
async fn failures_keep_their_kind() {
    let services = services();
    assert_eq!(
        services
            .call(call("alpha.steps", "fail", Duration::from_secs(5)))
            .await,
        Err(PluginCallError::Service {
            code: "invalid_config".into(),
            message: "no command".into(),
        })
    );
    assert!(matches!(
        services
            .call(call("alpha.steps", "route", Duration::from_secs(5)))
            .await,
        Err(PluginCallError::Transport(message)) if message.contains("plugin_unavailable")
    ));
    assert_eq!(
        services
            .call(call("bcode.shell", "echo", Duration::from_secs(5)))
            .await,
        Err(PluginCallError::Unavailable("bcode.shell".into())),
        "a plugin that does not provide the interface is not called"
    );
    assert_eq!(
        services
            .call(call("alpha.steps", "hang", Duration::from_millis(50)))
            .await,
        Err(PluginCallError::TimedOut)
    );
}
