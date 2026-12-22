use super::*;
use crate::parse_question_request;
use bcode_plugin_sdk::{ProductHostBridge, ServiceBridgeError, ServiceCancellation};
use std::sync::{Arc, Mutex};

/// Host side of the bridge: answers every service request with one resolution.
#[derive(Debug)]
struct FakeHost {
    resolution: ToolInvocationServiceResolution,
    requests: Mutex<Vec<ToolInvocationServiceRequest>>,
}

impl ProductHostBridge for FakeHost {
    fn request(
        &self,
        request: &ServiceBridgeRequest,
    ) -> Result<ServiceBridgeResponse, ServiceBridgeError> {
        let ServiceBridgeRequest::InvokeService(request) = request else {
            return Err(ServiceBridgeError::Unavailable);
        };
        self.requests.lock().unwrap().push(request.clone());
        Ok(ServiceBridgeResponse::Service(self.resolution.clone()))
    }
}

fn host(resolution: ToolInvocationServiceResolution) -> (Arc<FakeHost>, ServiceBridge) {
    let host = Arc::new(FakeHost {
        resolution,
        requests: Mutex::new(Vec::new()),
    });
    let bridge = ServiceBridge::from_owned(host.clone(), ServiceCancellation::default());
    (host, bridge)
}

fn failed(code: &str) -> ToolInvocationServiceResolution {
    ToolInvocationServiceResolution::Failed {
        code: code.to_owned(),
        message: "refused".to_owned(),
    }
}

fn interaction(report: Option<&str>) -> Value {
    json!({
        "id": "call-question", "title": "Which database?", "turn_id": "turn", "report": report,
    })
}

#[test]
fn an_open_question_is_named_by_its_text_and_returns_its_id() {
    let request = parse_question_request(json!({
        "questions": [{"question": "Which database?", "options": ["SQLite"], "required": true}]
    }))
    .unwrap();
    let (host, bridge) = host(ToolInvocationServiceResolution::Responded {
        payload: interaction(None),
    });
    let Ok(Opened::Pending(opened)) = open(&bridge, "call", "call-question", &request) else {
        panic!("the question is open");
    };
    assert!(pending_result(&opened).contains("call-question"));

    let requests = host.requests.lock().unwrap();
    let host_contract::client::OpenRequest { request: sent } =
        serde_json::from_value(requests[0].payload.clone()).unwrap();
    drop(requests);
    assert!(sent.is_bounded());
    assert_eq!(sent.title, "Which database?");
    assert!(sent.required);
    // The payload clients open still is the request the controller parses.
    assert_eq!(sent.payload["title"], "Which database?");
    assert_eq!(parse_question_request(sent.payload), Ok(request));
}

#[test]
fn several_questions_are_numbered_in_the_title() {
    let request = parse_question_request(json!({
        "questions": [{"question": "Which database?"}, {"question": "Which port?"}]
    }))
    .unwrap();
    assert_eq!(title(&request), "1. Which database?\n2. Which port?");
}

#[test]
fn hosts_that_keep_nothing_open_are_told_apart_from_refusals() {
    let request = parse_question_request(json!({"question": "Proceed?"})).unwrap();
    let ask = |resolution| open(&host(resolution).1, "call", "call-question", &request);
    assert!(matches!(
        ask(ToolInvocationServiceResolution::Unsupported),
        Ok(Opened::Unsupported)
    ));
    assert!(matches!(ask(failed(UNSUPPORTED)), Ok(Opened::Unsupported)));
    assert!(matches!(
        ask(failed(NO_COMPATIBLE_CONSUMER)),
        Ok(Opened::NoConsumer)
    ));
    assert!(ask(failed("limit_reached")).is_err_and(|error| error.contains("refused")));
}

#[test]
fn managing_questions_reports_what_the_host_knows() {
    let respond = |payload| host(ToolInvocationServiceResolution::Responded { payload }).1;
    let listed = manage(
        &respond(json!({"interactions": [interaction(None)]})),
        "call",
        json!({}),
    )
    .unwrap();
    assert!(listed.contains("call-question") && listed.contains("Which database?"));
    assert_eq!(
        manage(&respond(json!({"interactions": []})), "call", json!({})).unwrap(),
        "No question is open."
    );

    let read = manage(
        &respond(interaction(Some("selected=[SQLite]"))),
        "call",
        json!({"action": "read", "id": "call-question"}),
    )
    .unwrap();
    assert!(read.contains("selected=[SQLite]"));

    let withdraw = |withdrawn, report| {
        manage(
            &respond(json!({"interaction": interaction(report), "withdrawn": withdrawn})),
            "call",
            json!({"action": "withdraw", "id": "call-question"}),
        )
        .unwrap()
    };
    assert!(withdraw(true, Some("cancelled")).contains("is withdrawn"));
    // An answer that came first is reported, never hidden behind the withdrawal.
    assert!(withdraw(false, Some("selected=[SQLite]")).contains("selected=[SQLite]"));
}

#[test]
fn managing_one_question_needs_its_id() {
    let (host, bridge) = host(ToolInvocationServiceResolution::Unsupported);
    assert!(manage(&bridge, "call", json!({"action": "withdraw"})).is_err());
    assert!(manage(&bridge, "call", json!({"action": "answer"})).is_err());
    assert!(host.requests.lock().unwrap().is_empty());
}
