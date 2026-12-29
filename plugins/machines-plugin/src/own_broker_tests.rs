//! The broker of `bcode broker`, as machines get it.
use crate::{
    claude::SignIn,
    cli::Wares,
    config::Settings,
    credentials::Slot,
    github,
    providers::{Host, Providers},
    record::Record,
};
use bcode_broker_models::{
    BrokerCredential, BrokerEnded, BrokerGrantRequest, BrokerGranted, BrokerHost, BrokerLook,
    BrokerRenamed, BrokerView, access, access::client as api,
};
use bcode_machine_models::{
    CredentialsConcern, KindOfMachines, MachineDeleted, MachineProviderInfo,
    agent::{
        self, AgentDescription, FoundSignIn, FoundSignIns, SignInOffer, SignInState, SignInWay,
    },
    contract, kind, sleep,
};
use bcode_plugin_sdk::{ServiceRequest, ServiceResponse, decode_endpoint_request_payload};
use bmux_plugin_sdk::{encode_service_message, service_contract};
use futures_util::future::BoxFuture;
use std::sync::Mutex;

/// Stands in for one provider and for the broker's plugin.
#[derive(Default)]
struct Plugins {
    broker: Option<BrokerView>,
    /// Whether something speaks against credentials on the machines.
    forbids: bool,
    /// Why it ends an access only later.
    later: Option<String>,
    asked: Mutex<Vec<String>>,
}

fn answer(response: &impl serde::Serialize) -> ServiceResponse {
    ServiceResponse {
        payload: service_contract::encode_response(
            &encode_service_message(response).expect("answer"),
        ),
        error: None,
    }
}

impl Host for Plugins {
    fn invoke(&self, plugin: String, request: ServiceRequest) -> BoxFuture<'_, ServiceResponse> {
        let note = |what: String| self.asked.lock().expect("asked").push(what);
        let answer = match &*request.operation {
            "describe" if plugin == "agents" => answer(&AgentDescription {
                programs: Vec::new(),
            }),
            "find" => answer(&FoundSignIns {
                sign_ins: vec![codex()],
            }),
            "describe" => answer(&MachineProviderInfo {
                provider_id: "one".to_owned(),
                display_name: "One".to_owned(),
                problem: None,
                not_set_up: false,
                existing: false,
                no_copies: false,
                disposable: false,
            }),
            "kind" => answer(&KindOfMachines {
                private: true,
                kept: true,
                against_credentials: self.forbids.then(|| CredentialsConcern {
                    why: "Its terms forbid them.".to_owned(),
                    link: None,
                }),
            }),
            "look" => answer(&BrokerLook {
                broker: self.broker.clone(),
            }),
            "grant" => {
                let request =
                    decode_endpoint_request_payload::<api::GrantEndpoint>(&request.payload)
                        .expect("grant");
                let request = request.request;
                note(format!(
                    "{} may use {} by {}/{}, sleeps {}",
                    request.name,
                    request.credentials.join("+"),
                    request.route.plugin_id,
                    request.route.machine,
                    request.route.sleeps
                ));
                answer(&BrokerGranted { name: request.name })
            }
            "end" => {
                let request = decode_endpoint_request_payload::<api::EndEndpoint>(&request.payload)
                    .expect("end");
                note(format!("{} ends", request.request.name));
                answer(&BrokerEnded {
                    name: request.request.name,
                    later: self.later.clone(),
                })
            }
            "renamed" => {
                let request =
                    decode_endpoint_request_payload::<api::RenamedEndpoint>(&request.payload)
                        .expect("renamed")
                        .request;
                note(format!(
                    "{}/{} is {} ({})",
                    request.plugin_id, request.machine, request.now, request.name
                ));
                answer(&BrokerRenamed { is_known: true })
            }
            "delete" => {
                note("deleted".to_owned());
                answer(&MachineDeleted { id: String::new() })
            }
            other => panic!("{other}"),
        };
        Box::pin(std::future::ready(answer))
    }
}

/// Copies of it end each other, so that machines can only have it through a broker.
fn codex() -> FoundSignIn {
    let way = |way, exclusive| SignInOffer {
        way,
        risk: None,
        exclusive,
        missing: None,
        fix: None,
        credential: None,
    };
    FoundSignIn {
        name: "codex".to_owned(),
        title: "Codex".to_owned(),
        harnesses: vec!["codex".to_owned()],
        state: SignInState::SignedIn,
        reason: None,
        account: None,
        ends_at: None,
        fingerprint: None,
        sign_in: None,
        sign_in_there: None,
        ways: vec![way(SignInWay::Relay, false), way(SignInWay::Copy, true)],
    }
}

fn view(through_here: bool, credentials: &[(&str, &str)]) -> BrokerView {
    let credentials = credentials.iter().map(|(name, used_by)| BrokerCredential {
        name: (*name).to_owned(),
        title: (*name).to_owned(),
        used_by: (*used_by).to_owned(),
    });
    BrokerView {
        address: "http://127.0.0.1:4000".to_owned(),
        place: "this computer".to_owned(),
        host: None,
        through_here,
        credentials: credentials.collect(),
    }
}

fn plugins(host: &Plugins, sleeps: bool, has_broker: bool) -> Providers<'_> {
    let mut serves = vec![
        contract::INTERFACE_ID_STR.to_owned(),
        kind::INTERFACE_ID_STR.to_owned(),
    ];
    if sleeps {
        serves.push(sleep::INTERFACE_ID_STR.to_owned());
    }
    let broker = (
        "broker".to_owned(),
        [access::INTERFACE_ID_STR.to_owned()].into(),
    );
    let machines = ("machines".to_owned(), serves.into_iter().collect());
    Providers::new(
        host,
        std::iter::once(machines).chain(has_broker.then_some(broker)),
    )
}

#[tokio::test]
async fn machines_use_what_the_broker_is_signed_in_to() {
    let all = [
        ("key", "claude"),
        ("other", "claude"),
        ("plan", "codex"),
        ("x", "unknown"),
    ];
    for (broker, sleeps, has_broker, claude) in [
        (Some(view(true, &all)), false, true, Some("key")),
        // It would be kept awake by its way to a broker without an address of its own.
        (Some(view(true, &all)), true, true, None),
        (Some(view(false, &all)), true, true, Some("key")),
        (Some(view(true, &[("x", "unknown")])), false, true, None),
        (None, false, true, None),
        (Some(view(true, &all)), false, false, None),
    ] {
        let host = Plugins {
            broker,
            ..Plugins::default()
        };
        let providers = plugins(&host, sleeps, has_broker);
        let provider = providers.of("machines").await.expect("provider");
        let settings = provider.own_broker().await.expect("broker");
        assert_eq!(settings.is_some(), claude.is_some());
        if let Some(settings) = settings {
            assert!(settings.is_own);
            assert_eq!(settings.url, "http://127.0.0.1:4000");
            assert_eq!(settings.claude.as_deref(), claude);
            assert_eq!(settings.codex.as_deref(), Some("plan"));
            assert_eq!(settings.github, None);
        }
    }
}

#[tokio::test]
async fn the_accounts_know_what_the_broker_has() {
    let directory = tempfile::tempdir().expect("directory");
    crate::record::use_directory(directory.path().join("machines"));
    let missing = |why: &str| Some(why.to_owned());
    for (broker, lacks) in [
        (Some(view(true, &[("plan", "codex")])), None),
        (
            Some(view(true, &[("key", "claude")])),
            missing("relay: no broker has it"),
        ),
        (None, missing("relay: no broker has it")),
    ] {
        let host = Plugins {
            broker,
            ..Plugins::default()
        };
        let broker = [access::INTERFACE_ID_STR.to_owned()].into();
        let agents = [agent::INTERFACE_ID_STR.to_owned()].into();
        let plugins = [("broker".to_owned(), broker), ("agents".to_owned(), agents)];
        let providers = Providers::new(&host, plugins);
        let config = Settings::of("").unplaced(None).expect("settings");
        let list = crate::accounts::collect(&providers, config, false).await;
        let account = &list.expect("accounts").accounts[0];
        match (&account.missing, &lacks) {
            (None, None) => {}
            (Some(told), Some(why)) => assert!(told.contains(why.as_str()), "{told}"),
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn a_machine_is_admitted_with_its_way_and_ended_by_its_name() {
    let host = Plugins::default();
    let providers = plugins(&host, true, true);
    let provider = providers.of("machines").await.expect("provider");
    let request = BrokerGrantRequest {
        name: "box".to_owned(),
        public_key: "key".to_owned(),
        credentials: vec!["key".to_owned(), "plan".to_owned()],
        daily_tokens: None,
        route: provider.route("id-1"),
    };
    provider.admit(request).await.expect("admitted");
    provider.end_admission("box").await.expect("ended");
    let asked = host.asked.lock().expect("asked").clone();
    assert_eq!(
        asked,
        [
            "box may use key+plan by machines/id-1, sleeps true",
            "box ends"
        ]
    );
    // Without the plugin there is nothing to end.
    let without = plugins(&host, true, false);
    let provider = without.of("machines").await.expect("provider");
    assert_eq!(provider.end_admission("box").await, Ok(None));
}

#[tokio::test]
async fn the_machine_that_the_broker_runs_on_is_not_deleted() {
    let host = |machine: &str| {
        Some(BrokerHost {
            plugin_id: "machines".to_owned(),
            machine: machine.to_owned(),
        })
    };
    let host = Plugins {
        broker: Some(BrokerView {
            host: host("id-1"),
            ..view(true, &[])
        }),
        ..Plugins::default()
    };
    let providers = plugins(&host, false, true);
    let provider = providers.of("machines").await.expect("provider");
    let refused = provider
        .delete("id-1")
        .await
        .expect_err("the broker is there");
    assert!(refused.contains("bcode broker move"), "{refused}");
    provider.delete("id-2").await.expect("another one");
    assert_eq!(*host.asked.lock().expect("asked"), ["deleted"]);
}

#[tokio::test]
async fn the_broker_hears_of_a_new_name_and_may_end_an_access_later() {
    let host = Plugins {
        later: Some("no answer".to_owned()),
        ..Plugins::default()
    };
    let providers = plugins(&host, false, true);
    let provider = providers.of("machines").await.expect("provider");
    let renamed = bcode_machine_models::Machine {
        id: "id-2".to_owned(),
        name: "web".to_owned(),
        state: bcode_machine_models::MachineState::Running,
        detail: None,
        stops_at: None,
        size: None,
    };
    provider.tell_broker("id-1", &renamed).await.expect("told");
    let later = provider.end_admission("box").await.expect("noted");
    assert_eq!(later.as_deref(), Some("no answer"));
    let asked = host.asked.lock().expect("asked").clone();
    assert_eq!(asked, ["machines/id-1 is id-2 (web)", "box ends"]);
}

#[tokio::test]
async fn the_broker_takes_the_place_of_a_sign_in_that_has_to_stay_here() {
    let token = format!("sk-ant-oat01-{}", "a".repeat(95));
    crate::claude::write_private(&Slot::Claude.file(), &token).expect("saved");
    let all = [("key", "claude"), ("hub", "github")];
    for (broker, forbids, claude) in [
        (Some(view(true, &all)), true, SignIn::Broker),
        (None, true, SignIn::None),
        // Nothing keeps the user's own from going there.
        (
            Some(view(true, &all)),
            false,
            SignIn::Subscription(token.clone()),
        ),
    ] {
        let host = Plugins {
            forbids,
            broker: broker.clone(),
            ..Plugins::default()
        };
        let providers = plugins(&host, false, true);
        let provider = providers.of("machines").await.expect("provider");
        let settings = Settings::of("");
        let wares = Wares::look(&settings, provider, Record::default(), None, false);
        let wares = wares.await.expect("settled");
        assert_eq!(wares.sign_in, Some(claude));
        assert_eq!(github::brokered(&wares.config), broker.is_some());
    }
}
