//! A plugin with several providers, as one behind the daemon.
use super::*;
use crate::find::tests::{Fake, Fakes, machine};
use bcode_machine_models::{CredentialsConcern, Entry, EntryAnswer, EntryList};
use bmux_plugin_sdk::{decode_service_message, encode_service_message, service_contract};

/// The plugin `several`, whose entries are the fakes.
struct Several {
    fakes: Fakes,
    /// Why it cannot name them.
    broken: Option<&'static str>,
}

fn said<T: serde::Serialize>(answer: &T) -> ServiceResponse {
    let payload = encode_service_message(answer).expect("answer");
    ServiceResponse {
        payload: service_contract::encode_response(&payload),
        error: None,
    }
}

impl Several {
    async fn enabled(&self) -> Providers<'_> {
        let serves = [entries::INTERFACE_ID_STR, credential::INTERFACE_ID_STR];
        let plugin = ("several".to_owned(), serves.map(str::to_owned).into());
        Providers::new(self, with_entries(self, plugin).await)
    }
}

impl Host for Several {
    fn invoke(&self, plugin_id: String, request: ServiceRequest) -> BoxFuture<'_, ServiceResponse> {
        assert_eq!(plugin_id, "several", "the daemon knows no other plugin");
        if request.interface_id != entries::INTERFACE_ID_STR {
            let error = ServiceResponse::error("unsupported", "it serves no machines".to_owned());
            return Box::pin(async { error });
        }
        if request.operation == "entries" {
            let entry = |id: &str| {
                let fake = self.fakes.plugins.get(id);
                let kind = fake.is_some_and(|fake| fake.against.is_some());
                let interfaces = [
                    Some(contract::INTERFACE_ID_STR),
                    kind.then_some(kind::INTERFACE_ID_STR),
                ];
                Entry {
                    id: id.to_owned(),
                    interfaces: interfaces
                        .into_iter()
                        .flatten()
                        .map(str::to_owned)
                        .collect(),
                }
            };
            let named = self.fakes.plugins.keys().copied();
            // One that no plugin may have.
            let entries = named.chain(["Odd/one"]).map(entry).collect();
            let answer = self.broken.map_or_else(
                || said(&EntryList { entries }),
                |error| ServiceResponse::error("failed", error.to_owned()),
            );
            return Box::pin(async { answer });
        }
        let body = service_contract::decode_for(
            entries::INTERFACE_ID_STR,
            entries::SERVICE_CONTRACT,
            &request.payload,
        );
        let asked: entries::client::AskRequest =
            decode_service_message(body.expect("request")).expect("question");
        let asked = asked.request;
        let request = ServiceRequest {
            interface_id: asked.interface_id,
            operation: asked.operation,
            payload: asked.request,
        };
        let answer = self
            .fakes
            .invoke(format!("plugin.{}", asked.entry), request);
        Box::pin(async {
            let ServiceResponse { payload, error } = answer.await;
            error.map_or_else(
                || said(&EntryAnswer { response: payload }),
                |error| ServiceResponse::error(error.code, error.message),
            )
        })
    }
}

fn several() -> Several {
    let one = |id: &str| Fake {
        machines: vec![machine(id, "web")],
        ..Fake::default()
    };
    Several {
        fakes: Fakes::new([("alpha", one("a1")), ("beta", one("b1"))]),
        broken: None,
    }
}

#[tokio::test]
async fn each_entry_of_a_plugin_is_a_provider() {
    let several = several();
    let providers = several.enabled().await;
    let all = providers.all().await;
    let names: Vec<_> = all.iter().map(|one| &*one.info.provider_id).collect();
    assert_eq!(names, ["alpha", "beta"]);
    assert_eq!(
        providers.credentials().1,
        ["several"],
        "what else it serves is its own"
    );
    let beta = providers.named("beta").await.expect("named");
    assert_eq!(beta.info.problem, None);
    let machines = beta.machines().await.expect("listed").machines;
    assert_eq!(machines[0].id, "b1");
    // It is known as before that a machine is gone, and not that something failed.
    assert!(beta.look_up("b1").await.expect("asked").is_some());
    assert_eq!(
        beta.look_up("a1").await,
        Ok(None),
        "that is at the other one"
    );
}

#[tokio::test]
async fn a_plugin_that_cannot_name_its_entries_says_so() {
    let several = Several {
        broken: Some("the settings are wrong"),
        ..several()
    };
    let providers = several.enabled().await;
    let all = providers.all().await;
    assert_eq!(all.len(), 1);
    assert!(all[0].problem().is_some());
}

#[tokio::test]
async fn each_entry_has_its_own_say_about_credentials() {
    let forbids = CredentialsConcern {
        why: "They forbid it.".to_owned(),
        link: Some("https://example.com/terms".to_owned()),
    };
    let mut several = several();
    let mut says = |id, against| several.fakes.plugins.get_mut(id).expect("fake").against = against;
    says("alpha", Some(Ok(Some(forbids))));
    says("beta", Some(Ok(None)));
    let providers = several.enabled().await;
    let alpha = providers.named("alpha").await.expect("named");
    let concern = alpha.concern.as_ref().expect("a concern");
    assert_eq!(concern.why, "They forbid it. https://example.com/terms");
    assert!(!concern.is_unsure);
    let beta = providers.named("beta").await.expect("named");
    assert_eq!(beta.concern, None);
    drop(providers);

    // They stay here when nobody can say whether they may go.
    let mut says = |id, against| several.fakes.plugins.get_mut(id).expect("fake").against = against;
    says("beta", Some(Err("no answer")));
    let providers = several.enabled().await;
    let beta = providers.named("beta").await.expect("named");
    let concern = beta.concern.as_ref().expect("a concern");
    assert!(
        concern.is_unsure && concern.why.contains("no answer"),
        "{}",
        concern.why
    );
}
