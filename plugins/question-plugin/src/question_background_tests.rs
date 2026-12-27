use super::*;
use crate::parse_question_request;
use bcode_plugin_sdk::background_interaction::OpenInteractions;
use bcode_plugin_sdk::definition::invocation_services::HostAnswer;
use bcode_plugin_sdk::{InvocationHost, NestedCall, ServiceCancellation, ServiceOutcome};
use std::sync::{Arc, Mutex};

/// Answers every call with one outcome.
struct FakeHost {
    outcome: ServiceOutcome,
    calls: Mutex<Vec<NestedCall>>,
}

impl InvocationHost for FakeHost {
    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        self.calls.lock().unwrap().push(call);
        Box::pin(std::future::ready(self.outcome.clone()))
    }
}

fn host(outcome: ServiceOutcome) -> (Arc<FakeHost>, InvocationHostPort) {
    let host = Arc::new(FakeHost {
        outcome,
        calls: Mutex::new(Vec::new()),
    });
    let port = InvocationHostPort::serving(host.clone(), ServiceCancellation::default());
    (host, port)
}

fn failed(code: &str) -> ServiceOutcome {
    ServiceOutcome::failed(code, "refused")
}

fn interaction(report: Option<&str>) -> Interaction {
    Interaction {
        id: "call-question".into(),
        title: "Which database?".into(),
        turn_id: "turn".into(),
        report: report.map(str::to_owned),
    }
}

#[tokio::test]
async fn an_open_question_is_named_by_its_text_and_returns_its_id() {
    let request = parse_question_request(json!({
        "questions": [{"question": "Which database?", "options": ["SQLite"], "required": true}]
    }))
    .unwrap();
    let (host, port) = host(ServiceOutcome::answer::<client::OpenEndpoint>(
        &interaction(None),
    ));
    let Ok(Opened::Pending(opened)) = open(&port, "call-question", &request).await else {
        panic!("the question is open");
    };
    assert!(pending_result(&opened).contains("call-question"));

    let client::OpenRequest { request: sent } = host.calls.lock().unwrap()[0]
        .read::<client::OpenEndpoint>()
        .unwrap();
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

#[tokio::test]
async fn hosts_that_keep_nothing_open_are_told_apart_from_refusals() {
    let request = parse_question_request(json!({"question": "Proceed?"})).unwrap();
    let ask = async |outcome| open(&host(outcome).1, "call-question", &request).await;
    assert!(matches!(
        ask(ServiceOutcome::Unsupported).await,
        Ok(Opened::Unsupported)
    ));
    assert!(matches!(
        ask(failed(UNSUPPORTED)).await,
        Ok(Opened::Unsupported)
    ));
    assert!(matches!(
        ask(failed(NO_COMPATIBLE_CONSUMER)).await,
        Ok(Opened::NoConsumer)
    ));
    assert!(
        ask(failed("limit_reached"))
            .await
            .is_err_and(|error| error.contains("refused"))
    );
}

#[tokio::test]
async fn managing_questions_reports_what_the_host_knows() {
    let list = async |interactions| {
        let open = OpenInteractions { interactions };
        let answer = ServiceOutcome::answer::<client::ListEndpoint>(&open);
        manage(&host(answer).1, json!({})).await.unwrap()
    };
    let listed = list(vec![interaction(None)]).await;
    assert!(listed.contains("call-question") && listed.contains("Which database?"));
    assert_eq!(list(Vec::new()).await, "No question is open.");

    let answer = interaction(Some("selected=[SQLite]"));
    let read = manage(
        &host(ServiceOutcome::answer::<client::ReadEndpoint>(&answer)).1,
        json!({"action": "read", "id": "call-question"}),
    )
    .await
    .unwrap();
    assert!(read.contains("selected=[SQLite]"));

    let withdraw = async |withdrawn, report| {
        let answer = ServiceOutcome::answer::<client::WithdrawEndpoint>(&Withdrawal {
            interaction: interaction(report),
            withdrawn,
        });
        manage(
            &host(answer).1,
            json!({"action": "withdraw", "id": "call-question"}),
        )
        .await
        .unwrap()
    };
    assert!(
        withdraw(true, Some("cancelled"))
            .await
            .contains("is withdrawn")
    );
    // An answer that came first is reported, never hidden behind the withdrawal.
    assert!(
        withdraw(false, Some("selected=[SQLite]"))
            .await
            .contains("selected=[SQLite]")
    );
}

#[tokio::test]
async fn managing_one_question_needs_its_id() {
    let (host, port) = host(ServiceOutcome::Unsupported);
    assert!(manage(&port, json!({"action": "withdraw"})).await.is_err());
    assert!(manage(&port, json!({"action": "answer"})).await.is_err());
    assert!(host.calls.lock().unwrap().is_empty());
}
