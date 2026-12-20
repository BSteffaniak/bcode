use super::{Arc, ProductHostSession, SessionCode, Uuid};
use bcode_plugin_sdk::definition::host_session::ProductHostSessionClient;
use bcode_plugin_sdk::definition::host_session_models::SessionOutcome;
use bcode_plugin_sdk::definition::host_session_models::SessionServiceKind;
use bcode_plugin_sdk::definition::host_session_models::{
    HostSessionRequest as Q, HostSessionResponse as R, JobReservation,
};
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn typed_close_join_retains_producer_and_exact_receipt() {
    let (instance, activation) = super::super::product_host_tests::active();
    let gate = Arc::new(tokio::sync::Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let services =
        bmux_plugin_sdk::definition::PluginHostServices::new(|_| panic!("no sync fallback"))
            .with_async({
                let gate = Arc::clone(&gate);
                let calls = Arc::clone(&calls);
                move |request| {
                    let gate = Arc::clone(&gate);
                    let calls = Arc::clone(&calls);
                    Box::pin(async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        gate.notified().await;
                        Ok(request.payload)
                    })
                }
            });
    let session = ProductHostSession::new(&activation, services, Arc::new(())).unwrap();
    let client = session.typed_client().unwrap();
    let admission = Q::BeginJob {
        request_id: Uuid::new_v4(),
        reservation: JobReservation {
            operations: 1,
            request_bytes: 256,
            response_bytes: 256,
        },
    };
    let begun = client.request(admission.clone()).await.unwrap();
    assert_eq!(client.request(admission).await.unwrap(), begun);
    let R::JobBegun { job } = begun else {
        panic!("job")
    };
    let start = Q::Start {
        job,
        request_id: Uuid::new_v4(),
        capability: "test/v1".into(),
        kind: SessionServiceKind::Command,
        interface: "test/v1".into(),
        operation: "run".into(),
        payload: vec![7],
        timeout: None,
    };
    let started = client.request(start.clone()).await.unwrap();
    assert_eq!(client.request(start).await.unwrap(), started);
    let R::Started { operation } = started else {
        panic!("operation")
    };
    assert_eq!(
        client.request(Q::JoinJob { job }).await.unwrap(),
        R::Pending
    );
    assert_eq!(
        client.request(Q::CloseSession).await.unwrap(),
        R::AdmissionsClosed
    );
    assert_eq!(client.request(Q::JoinSession).await.unwrap(), R::Pending);
    // Producer is still owned after all request futures returned.
    gate.notify_one();
    let outcome = loop {
        let response = client.observe(job, operation).await.unwrap();
        if response != R::Pending {
            break response;
        }
        tokio::task::yield_now().await;
    };
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let R::Terminal {
        receipt,
        outcome: SessionOutcome::Completed { payload },
    } = outcome
    else {
        panic!("terminal")
    };
    assert_eq!(payload, vec![7]);
    acknowledge_exact_outcome(&client, job, operation, receipt).await;
    assert_eq!(client.request(Q::JoinJob { job }).await.unwrap(), R::Joined);
    assert_eq!(
        client.request(Q::ReleaseJob { job }).await.unwrap(),
        R::Released
    );
    assert_eq!(client.request(Q::JoinSession).await.unwrap(), R::Joined);
    assert_eq!(
        client.request(Q::ReleaseSession).await.unwrap(),
        R::Released
    );
    super::super::product_host_tests::finish(&instance, &activation).await;
}

async fn acknowledge_exact_outcome(
    client: &ProductHostSessionClient,
    job: Uuid,
    operation: Uuid,
    receipt: Uuid,
) {
    assert_eq!(
        client
            .request(Q::Acknowledge {
                job,
                operation,
                receipt: Uuid::new_v4()
            })
            .await
            .unwrap(),
        R::Rejected {
            code: SessionCode::StaleReceipt
        }
    );
    assert_eq!(
        client
            .request(Q::Acknowledge {
                job,
                operation,
                receipt
            })
            .await
            .unwrap(),
        R::Acknowledged
    );
    assert_eq!(
        client
            .request(Q::Acknowledge {
                job,
                operation,
                receipt
            })
            .await
            .unwrap(),
        R::Acknowledged
    );
}

#[tokio::test]
async fn started_operation_reaches_host_services_with_the_callers_timeout() {
    let (instance, activation) = super::super::product_host_tests::active();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let services =
        bmux_plugin_sdk::definition::PluginHostServices::new(|_| panic!("no sync fallback"))
            .with_async({
                let seen = Arc::clone(&seen);
                move |request| {
                    seen.lock().unwrap().push(request.timeout);
                    Box::pin(async move { Ok(request.payload) })
                }
            });
    let session = ProductHostSession::new(&activation, services, Arc::new(())).unwrap();
    let client = session.typed_client().unwrap();
    let timeout = std::time::Duration::from_millis(1_500);
    for forwarded in [Some(timeout), None] {
        let R::JobBegun { job } = client
            .request(Q::BeginJob {
                request_id: Uuid::new_v4(),
                reservation: JobReservation {
                    operations: 1,
                    request_bytes: 256,
                    response_bytes: 256,
                },
            })
            .await
            .unwrap()
        else {
            panic!("job")
        };
        let start = Q::Start {
            job,
            request_id: Uuid::new_v4(),
            capability: "test/v1".into(),
            kind: SessionServiceKind::Command,
            interface: "test/v1".into(),
            operation: "run".into(),
            payload: vec![7],
            timeout: forwarded,
        };
        // The wire form carries the deadline, and no deadline when there is none.
        let (operation, frame) =
            bcode_plugin_sdk::definition::host_session::wire::request_call(&start).unwrap();
        assert_eq!(
            bcode_plugin_sdk::definition::host_session::wire::decode_request(
                operation.as_str(),
                &frame
            ),
            Some(start.clone())
        );
        let R::Started { operation } = client.request(start).await.unwrap() else {
            panic!("operation")
        };
        let receipt = loop {
            match client.observe(job, operation).await.unwrap() {
                R::Pending => tokio::task::yield_now().await,
                R::Terminal {
                    receipt,
                    outcome: SessionOutcome::Completed { payload },
                } => {
                    assert_eq!(payload, vec![7]);
                    break receipt;
                }
                other => panic!("unexpected {other:?}"),
            }
        };
        assert_eq!(seen.lock().unwrap().last().copied(), Some(forwarded));
        acknowledge_exact_outcome(&client, job, operation, receipt).await;
        assert_eq!(
            client.request(Q::CloseJob { job }).await.unwrap(),
            R::AdmissionsClosed
        );
        assert_eq!(client.request(Q::JoinJob { job }).await.unwrap(), R::Joined);
        assert_eq!(
            client.request(Q::ReleaseJob { job }).await.unwrap(),
            R::Released
        );
    }
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(
        client.request(Q::CloseSession).await.unwrap(),
        R::AdmissionsClosed
    );
    assert_eq!(client.request(Q::JoinSession).await.unwrap(), R::Joined);
    assert_eq!(
        client.request(Q::ReleaseSession).await.unwrap(),
        R::Released
    );
    super::super::product_host_tests::finish(&instance, &activation).await;
}
