//! Behavioral coverage only: no microphone, network, shell, clipboard or inference.
use bcode_command::contract::v1::Commands as _;
use bcode_plugin_sdk::{
    ServiceRequest, ServiceResponse, decode_endpoint_response, endpoint_request,
};
use bcode_vox::contracts::{Action, Error, Status};
use bcode_vox_plugin::{
    VoxPlugin,
    frontend::LocalFrontend,
    service::{self, LocalControl, StatusResponse, contract},
};
use bmux_plugin_sdk::author::Call;
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

#[derive(Default)]
struct Fake {
    actions: Rc<RefCell<Vec<Action>>>,
    fail: bool,
}
impl LocalControl for Fake {
    fn action(&mut self, action: Action) -> bcode_vox::Result<()> {
        self.actions.borrow_mut().push(action);
        if self.fail {
            Err(Error::Backend("private transcript credential".into()))
        } else {
            Ok(())
        }
    }
    fn status(&self) -> bcode_vox::Result<Status> {
        Ok(Status::Failed {
            message: "the model was not found".into(),
        })
    }
}
type ActionEndpoint = contract::vox_actions::client::ActionEndpoint;
type StatusEndpoint = contract::vox_status::client::StatusEndpoint;

fn action_request(action: service::Action) -> ServiceRequest {
    endpoint_request::<ActionEndpoint>(&contract::vox_actions::client::ActionRequest { action })
        .unwrap()
}
fn status_request() -> ServiceRequest {
    endpoint_request::<StatusEndpoint>(&()).unwrap()
}
/// The error code of a response: the contract's failure or the invocation's own.
fn code(response: &ServiceResponse) -> Option<String> {
    if let Some(error) = &response.error {
        return Some(error.code.clone());
    }
    match decode_endpoint_response::<ActionEndpoint>(response) {
        Ok(result) => result.err().map(|failure| failure.code),
        Err(_) => decode_endpoint_response::<StatusEndpoint>(response)
            .unwrap()
            .err()
            .map(|failure| failure.code),
    }
}
fn status(response: &ServiceResponse) -> StatusResponse {
    decode_endpoint_response::<StatusEndpoint>(response)
        .unwrap()
        .unwrap()
}
const ACTIONS: [service::Action; 5] = [
    service::Action::Start,
    service::Action::Stop,
    service::Action::Toggle,
    service::Action::Cancel,
    service::Action::Retry,
];

#[test]
fn absent_frontend_never_claims_idle_or_accepts_actions() {
    for action in ACTIONS {
        let refused = service::accept_action(action, None).unwrap_err();
        assert_eq!(refused.code, "local_frontend_required");
    }
    let value = service::read_status(None).unwrap();
    assert!(!value.local_frontend);
    assert!(value.status.is_none());
}

#[test]
fn bound_frontend_consumes_each_user_action_once() {
    let fake = Fake::default();
    let observed = fake.actions.clone();
    let mut frontend = LocalFrontend::new(fake);
    for action in ACTIONS {
        let response = frontend.invoke(&action_request(action));
        let value = decode_endpoint_response::<ActionEndpoint>(&response)
            .unwrap()
            .unwrap();
        assert!(value.accepted);
    }
    assert_eq!(
        *observed.borrow(),
        [
            Action::Start,
            Action::Stop,
            Action::Toggle,
            Action::Cancel,
            Action::Retry
        ]
    );
}

#[test]
fn error_details_are_normalized_and_failures_not_retried() {
    let fake = Fake {
        fail: true,
        ..Fake::default()
    };
    let observed = fake.actions.clone();
    let mut frontend = LocalFrontend::new(fake);
    let response = frontend.invoke(&action_request(service::Action::Stop));
    let failure = decode_endpoint_response::<ActionEndpoint>(&response)
        .unwrap()
        .unwrap_err();
    assert_eq!(failure.code, "local_runtime_failed");
    assert!(!failure.message.contains("private"));
    assert_eq!(observed.borrow().len(), 1);
    let value = status(&frontend.invoke(&status_request()));
    assert!(value.local_frontend);
    assert_eq!(
        value.status,
        Some(service::Status::Failed {
            message: "the model was not found".into()
        })
    );
    assert_eq!(observed.borrow().len(), 1);
}

#[test]
fn only_configuration_errors_are_called_invalid_configuration() {
    struct Failing(fn(String) -> Error);
    impl LocalControl for Failing {
        fn action(&mut self, _: Action) -> bcode_vox::Result<()> {
            Err((self.0)("private detail".into()))
        }
        fn status(&self) -> bcode_vox::Result<Status> {
            Err((self.0)("private detail".into()))
        }
    }
    for (error, code) in [
        (
            Error::Configuration as fn(String) -> Error,
            "invalid_configuration",
        ),
        (Error::Connection, "service_connection_failed"),
        (Error::Invalid, "invalid_input"),
        (|_| Error::NothingToRetry, "nothing_to_retry"),
    ] {
        let mut failing = Failing(error);
        let action = service::action(service::Action::Start, Some(&mut failing)).unwrap_err();
        let status = service::status(Some(&failing)).unwrap_err();
        assert_eq!((action.0, status.0), (code, code));
        assert!(!action.1.contains("private"));
    }
}

#[test]
fn invalid_payloads_cannot_select_or_spoof_locality() {
    let fake = Fake::default();
    let observed = fake.actions.clone();
    let mut frontend = LocalFrontend::new(fake);
    let interface = contract::vox_actions::INTERFACE_ID;
    // Anything that is not the generated client's checked frame is refused,
    // including the retired JSON contract and its locality field.
    for payload in [
        br#"{"version":1,"action":"start"}"#.as_slice(),
        br#"{"version":1,"action":"start","local_frontend":true}"#.as_slice(),
        b"".as_slice(),
    ] {
        let request = ServiceRequest {
            interface_id: interface.as_str().into(),
            operation: "action".into(),
            payload: payload.to_vec(),
        };
        assert_eq!(
            code(&frontend.invoke(&request)).as_deref(),
            Some("invalid_request")
        );
    }
    let mut oversized = action_request(service::Action::Start);
    oversized.payload.resize(service::MAX_REQUEST_BYTES + 1, 0);
    assert_eq!(
        code(&frontend.invoke(&oversized)).as_deref(),
        Some("request_too_large")
    );
    let mut unknown = action_request(service::Action::Start);
    unknown.operation = "microphone".into();
    assert_eq!(
        code(&frontend.invoke(&unknown)).as_deref(),
        Some("unsupported_operation")
    );
    let mut retired = action_request(service::Action::Start);
    retired.interface_id = "bcode.vox.control/v1".into();
    assert_eq!(
        code(&frontend.invoke(&retired)).as_deref(),
        Some("unsupported_interface")
    );
    assert!(observed.borrow().is_empty());
}

#[test]
fn command_discovery_and_local_dispatch_agree() {
    let fake = Fake::default();
    let observed = fake.actions.clone();
    let mut frontend = LocalFrontend::new(fake);
    let commands = bcode_vox_plugin::commands();
    assert_eq!(commands.len(), 5);
    for command in commands {
        let payload = bcode_plugin_sdk::command_service::invoke_payload(
            bcode_command::InvokeCommandRequest {
                command_id: command.id,
                args: BTreeMap::new(),
                context: None,
            },
        )
        .unwrap();
        let request = ServiceRequest {
            interface_id: bcode_command::contract::INTERFACE_ID_STR.into(),
            operation: bcode_command::contract::OP_INVOKE.as_str().into(),
            payload,
        };
        let response = frontend.invoke(&request);
        assert!(response.error.is_none());
        let value: bcode_command::InvokeCommandResponse =
            bcode_plugin_sdk::command_service::decode_response(&response.payload).unwrap();
        assert!(value.success);
        assert!(value.effects.is_empty());
        assert!(!value.message.unwrap().contains("private"));
    }
    assert_eq!(observed.borrow().len(), 4);
    frontend.shutdown().unwrap();
    assert_eq!(observed.borrow().last(), Some(&Action::Cancel));
}

#[tokio::test]
async fn daemon_commands_fail_closed_and_reject_arguments() {
    let invoke = async |command: &str, args: &[(&str, &str)]| {
        let request = bcode_command::InvokeCommandRequest {
            command_id: command.into(),
            args: args
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            context: None,
        };
        VoxPlugin.invoke(&Call::detached(), request).await
    };
    let oversized = "x".repeat(service::MAX_REQUEST_BYTES);
    for (command, args, code) in [
        ("vox.start", [].as_slice(), "local_frontend_required"),
        (
            "vox.start",
            [("arguments", "clipboard")].as_slice(),
            "invalid_arguments",
        ),
        ("vox.unknown", [].as_slice(), "unknown_command"),
        (oversized.as_str(), [].as_slice(), "request_too_large"),
    ] {
        let refused = invoke(command, args).await.unwrap_err();
        assert_eq!(refused.service_code(), Some(code));
    }
    let status = invoke("vox.status", &[]).await.unwrap();
    assert!(status.success);
    assert_eq!(
        status.message.as_deref(),
        Some("Vox unavailable: no client-local frontend")
    );
}
