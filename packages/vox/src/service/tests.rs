use super::*;

#[derive(Default)]
struct Fake {
    actions: Vec<Action>,
    fail: bool,
}

impl Handler for Fake {
    fn action(&mut self, action: Action) -> Result<Status> {
        self.actions.push(action);
        if self.fail {
            Err(Error::Backend("private transcript and credential".into()))
        } else {
            Ok(Status::Recording { operation: 7 })
        }
    }

    fn status(&self) -> Status {
        Status::Failed {
            message: "the model was not found".into(),
        }
    }

    fn shutdown(&mut self) {
        self.actions.push(Action::Cancel);
    }
}

const INSTANCE: &str = "11111111111111111111111111111111";
const CLIENT_ID: &str = "22222222222222222222222222222222";

fn id(sequence: u64) -> OperationId {
    OperationId {
        instance: INSTANCE.into(),
        client: CLIENT_ID.into(),
        sequence,
    }
}

const fn request(command: Command) -> Request {
    Request {
        version: VERSION,
        command,
    }
}

fn action_request(sequence: u64, action: Action) -> Request {
    request(Command::Action {
        id: id(sequence),
        action,
    })
}

#[test]
fn duplicate_mutation_returns_original_result_without_another_action() {
    let mut server = Dispatcher::new(Fake::default(), INSTANCE.into());
    let first = server.dispatch(&action_request(1, Action::Toggle));
    let repeated = server.dispatch(&action_request(1, Action::Toggle));
    assert_eq!(first.result, repeated.result);
    assert_eq!(server.handler.actions, [Action::Toggle]);
}

#[test]
fn conflicting_duplicate_and_older_sequence_never_execute() {
    let mut server = Dispatcher::new(Fake::default(), INSTANCE.into());
    server.dispatch(&action_request(4, Action::Stop));
    assert_eq!(
        server.dispatch(&action_request(4, Action::Start)).result,
        Err(Failure::Conflict)
    );
    assert_eq!(
        server.dispatch(&action_request(3, Action::Toggle)).result,
        Err(Failure::Expired)
    );
    assert_eq!(server.handler.actions, [Action::Stop]);
    assert!(
        server
            .dispatch(&action_request(5, Action::Cancel))
            .result
            .is_ok()
    );
    assert_eq!(server.handler.actions, [Action::Stop, Action::Cancel]);
}

#[test]
fn errors_are_cached_and_never_disclose_runtime_error_text() {
    let mut server = Dispatcher::new(
        Fake {
            fail: true,
            ..Fake::default()
        },
        INSTANCE.into(),
    );
    let first = server.dispatch(&action_request(1, Action::Stop));
    server.handler.fail = false;
    let repeated = server.dispatch(&action_request(1, Action::Stop));
    assert_eq!(first.result, Err(Failure::Backend));
    assert_eq!(repeated.result, first.result);
    assert_eq!(server.handler.actions, [Action::Stop]);
    let encoded = serde_json::to_string(&first).unwrap();
    assert!(!encoded.contains("private transcript"));
    assert!(!encoded.contains("credential"));
}

#[test]
fn polling_shows_the_reason_of_a_failure_and_is_no_mutation() {
    let mut server = Dispatcher::new(Fake::default(), INSTANCE.into());
    for _ in 0..10 {
        let response = server.dispatch(&request(Command::Status));
        assert_eq!(
            response.result,
            Ok(Status::Failed {
                message: "the model was not found".into(),
            })
        );
    }
    assert!(server.clients.is_empty());
    assert_eq!(server.handler.actions, [] as [crate::contracts::Action; 0]);
}

#[test]
fn foreign_service_and_bad_mutation_ids_fail_closed() {
    let mut server = Dispatcher::new(Fake::default(), INSTANCE.into());
    for invalid_id in [
        OperationId {
            instance: "33333333333333333333333333333333".into(),
            ..id(1)
        },
        OperationId {
            client: "not-a-client".into(),
            ..id(1)
        },
        id(0),
    ] {
        let response = server.dispatch(&request(Command::Action {
            id: invalid_id,
            action: Action::Start,
        }));
        assert_eq!(response.result, Err(Failure::Identity));
    }
    assert_eq!(server.handler.actions, [] as [crate::contracts::Action; 0]);
    assert!(server.clients.is_empty());
}

#[test]
fn unknown_version_cannot_mutate() {
    let mut server = Dispatcher::new(Fake::default(), INSTANCE.into());
    let mut unknown = action_request(1, Action::Toggle);
    unknown.version = VERSION + 1;
    assert_eq!(server.dispatch(&unknown).result, Err(Failure::Version));
    assert_eq!(server.handler.actions, [] as [crate::contracts::Action; 0]);
}

fn other_client(client: usize) -> OperationId {
    OperationId {
        client: format!("{client:032x}"),
        ..id(1)
    }
}

#[test]
fn any_number_of_clients_can_act_while_only_the_latest_are_remembered() {
    let mut server = Dispatcher::new(Fake::default(), INSTANCE.into());
    let calls = 2 * MAX_CLIENTS + 10;
    let toggle = |client| {
        request(Command::Action {
            id: other_client(client),
            action: Action::Toggle,
        })
    };
    for client in 0..calls {
        assert!(server.dispatch(&toggle(client)).result.is_ok(), "{client}");
    }
    assert_eq!(server.clients.len(), MAX_CLIENTS);
    assert_eq!(server.handler.actions.len(), calls);
    // The oldest client that is still remembered, and the latest, recover their results.
    for client in [calls - MAX_CLIENTS, calls - 1] {
        assert!(server.dispatch(&toggle(client)).result.is_ok());
    }
    assert_eq!(server.handler.actions.len(), calls);
}

#[test]
fn a_client_that_keeps_acting_is_not_forgotten() {
    let mut server = Dispatcher::new(Fake::default(), INSTANCE.into());
    server.dispatch(&action_request(1, Action::Start));
    for client in 0..MAX_CLIENTS - 1 {
        server.dispatch(&request(Command::Action {
            id: other_client(client),
            action: Action::Stop,
        }));
    }
    server.dispatch(&action_request(2, Action::Stop));
    server.dispatch(&request(Command::Action {
        id: other_client(MAX_CLIENTS),
        action: Action::Stop,
    }));
    assert_eq!(server.clients.len(), MAX_CLIENTS);
    assert_eq!(
        server.dispatch(&action_request(1, Action::Start)).result,
        Err(Failure::Expired)
    );
}

#[test]
fn shutdown_ends_the_service_once_even_if_the_runtime_refuses_actions() {
    for fail in [false, true] {
        let mut server = Dispatcher::new(
            Fake {
                fail,
                ..Fake::default()
            },
            INSTANCE.into(),
        );
        for _ in 0..2 {
            let shutdown = request(Command::Shutdown { id: id(1) });
            assert!(server.dispatch(&shutdown).result.is_ok());
            assert!(server.stopping);
            assert_eq!(server.handler.actions, [Action::Cancel]);
        }
    }
}

#[cfg(target_os = "linux")]
mod with_a_runtime {
    use super::*;
    use crate::runtime::fakes::{Stage, dictate, until_status};

    fn act(server: &mut Dispatcher<RuntimeHandler>, client: usize, action: Action) -> Status {
        server
            .dispatch(&request(Command::Action {
                id: other_client(client),
                action,
            }))
            .result
            .unwrap()
    }

    #[test]
    fn a_cancel_during_loading_does_not_end_dictation() {
        let stage = Stage::default();
        stage.with(|script| script.hold_load = true);
        let handle = stage.spawn(Config::default());
        let mut server = Dispatcher::new(RuntimeHandler(handle.clone()), INSTANCE.into());
        assert_eq!(act(&mut server, 1, Action::Cancel), Status::Idle);
        assert_eq!(
            act(&mut server, 2, Action::Toggle),
            Status::Recording { operation: 1 }
        );
        stage.until("it records", |script| script.recordings == 1);
        act(&mut server, 3, Action::Toggle);
        stage.with(|script| script.hold_load = false);
        until_status(&handle, "it is recognized", |status| {
            *status == Status::Idle
        });
        assert_eq!(handle.take_final_text().unwrap().text, "text 1");
    }

    #[test]
    fn a_retry_without_a_kept_text_says_so_and_changes_nothing() {
        let handle = Stage::default().spawn(Config::default());
        let mut server = Dispatcher::new(RuntimeHandler(handle), INSTANCE.into());
        let response = server.dispatch(&action_request(1, Action::Retry));
        assert_eq!(response.result, Err(Failure::NothingToRetry));
        assert!(matches!(
            Failure::NothingToRetry.into_error(),
            Error::NothingToRetry
        ));
        let status = server.dispatch(&request(Command::Status)).result;
        assert_eq!(status, Ok(Status::Idle));
    }

    #[test]
    fn a_failed_load_can_be_read_retried_and_shut_down() {
        let stage = Stage::default();
        stage.with(|script| {
            script.load_errors.extend([
                Error::Backend("first".into()),
                Error::Backend("second".into()),
            ]);
        });
        let handle = stage.spawn(Config::default());
        let mut server = Dispatcher::new(RuntimeHandler(handle.clone()), INSTANCE.into());
        for reason in ["first", "second"] {
            until_status(
                &handle,
                reason,
                |status| matches!(status, Status::Failed { message } if message.contains(reason)),
            );
            let status = server.dispatch(&request(Command::Status)).result.unwrap();
            assert_eq!(status, handle.status());
            if reason == "first" {
                act(&mut server, 1, Action::Start);
            }
        }
        dictate(&stage, &handle);
        assert_eq!(
            server
                .dispatch(&request(Command::Shutdown { id: id(1) }))
                .result,
            Ok(Status::Idle)
        );
        assert!(server.stopping);
    }
}

#[test]
fn protocol_round_trip_and_unknown_fields_are_explicit() {
    let input = action_request(9, Action::Stop);
    let bytes = serde_json::to_vec(&input).unwrap();
    let decoded: Request = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(decoded.version, VERSION);
    assert_eq!(decoded.command, input.command);
    assert!(
        serde_json::from_str::<Request>(
            r#"{"version":1,"command":{"command":"status"},"transcript":"not allowed"}"#,
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<Request>(
            r#"{"version":1,"command":{"command":"type_text","text":"not allowed"}}"#,
        )
        .is_err()
    );
}
