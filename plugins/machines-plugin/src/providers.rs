//! The enabled providers and their machines.
use crate::channel::Channels;
use bcode_client::BcodeClient;
use bcode_machine_models::{
    Machine, MachineCommand, MachineCommandRequest, MachineCreateRequest, MachineExtendRequest,
    MachineProviderInfo, MachineRequest, contract, contract::client as api,
};
use bcode_plugin_sdk::{ServiceError, ServiceRequest, ServiceResponse};
use bmux_plugin_sdk::TypedServiceEndpoint;

/// One provider plugin.
pub struct Provider<'a> {
    client: &'a BcodeClient,
    plugin_id: String,
    pub info: MachineProviderInfo,
    pub channels: Channels,
}

impl Provider<'_> {
    pub async fn machines(&self) -> Result<Vec<Machine>, String> {
        self.call::<api::ListMachinesEndpoint>(&())
            .await
            .map(|list| list.machines)
    }

    pub async fn get(&self, id: &str) -> Result<Machine, String> {
        let request = MachineRequest { id: id.to_owned() };
        self.call::<api::GetEndpoint>(&api::GetRequest { request })
            .await
    }

    pub async fn create(&self, request: MachineCreateRequest) -> Result<Machine, String> {
        self.call::<api::CreateEndpoint>(&api::CreateRequest { request })
            .await
    }

    pub async fn extend(&self, id: &str, lifetime_seconds: u64) -> Result<Machine, String> {
        let request = MachineExtendRequest {
            id: id.to_owned(),
            lifetime_seconds,
        };
        self.call::<api::ExtendEndpoint>(&api::ExtendRequest { request })
            .await
    }

    pub async fn start(&self, id: &str, lifetime_seconds: u64) -> Result<Machine, String> {
        let request = MachineExtendRequest {
            id: id.to_owned(),
            lifetime_seconds,
        };
        self.call::<api::StartEndpoint>(&api::StartRequest { request })
            .await
    }

    pub async fn stop(&self, id: &str) -> Result<Machine, String> {
        drop(self.channels.take(id));
        let request = MachineRequest { id: id.to_owned() };
        self.call::<api::StopEndpoint>(&api::StopRequest { request })
            .await
    }

    pub async fn delete(&self, id: &str) -> Result<(), String> {
        drop(self.channels.take(id));
        let request = MachineRequest { id: id.to_owned() };
        self.call::<api::DeleteEndpoint>(&api::DeleteRequest { request })
            .await
            .map(drop)
    }

    pub async fn reach(&self, id: &str, terminal: bool) -> Result<MachineCommand, String> {
        let request = MachineCommandRequest {
            id: id.to_owned(),
            terminal,
        };
        self.call::<api::ReachEndpoint>(&api::ReachRequest { request })
            .await
    }

    async fn call<E: TypedServiceEndpoint>(
        &self,
        request: &E::Request,
    ) -> Result<E::Response, String> {
        call::<E>(self.client, &self.plugin_id, request)
            .await
            .map_err(|error| format!("{}: {}", self.info.display_name, error.message))
    }
}

/// Call one operation of a selected plugin.
pub async fn call<E: TypedServiceEndpoint>(
    client: &BcodeClient,
    plugin_id: &str,
    request: &E::Request,
) -> Result<E::Response, ServiceError> {
    bcode_plugin_sdk::call_endpoint::<E, _, _>(
        |request: ServiceRequest| async move {
            let response = client
                .invoke_plugin_service(
                    plugin_id.to_owned(),
                    request.interface_id,
                    request.operation,
                    request.payload,
                )
                .await;
            match response {
                Ok(response) => ServiceResponse {
                    payload: response.payload,
                    error: response.error.map(|error| ServiceError {
                        code: error.code,
                        message: error.message,
                    }),
                },
                Err(error) => ServiceResponse::error("daemon_unavailable", error.to_string()),
            }
        },
        request,
    )
    .await
}

/// Every enabled provider, whether or not it can be used now.
pub async fn all(client: &BcodeClient) -> Result<Vec<Provider<'_>>, String> {
    let services = client
        .plugin_services()
        .await
        .map_err(|error| error.to_string())?;
    let mut providers = Vec::new();
    for service in services {
        if service.interface_id != contract::INTERFACE_ID_STR {
            continue;
        }
        let info = call::<api::DescribeEndpoint>(client, &service.plugin_id, &())
            .await
            .map_err(|error| format!("{}: {}", service.plugin_id, error.message))?;
        providers.push(Provider {
            client,
            plugin_id: service.plugin_id,
            info,
            channels: Channels::default(),
        });
    }
    Ok(providers)
}

/// The provider to make a machine with, or with `existing` to add a computer with: the named one,
/// or the only one that is ready.
pub fn choose<'a, 'b>(
    providers: &'b [Provider<'a>],
    named: Option<&str>,
    existing: bool,
) -> Result<&'b Provider<'a>, String> {
    let infos: Vec<_> = providers.iter().map(|provider| &provider.info).collect();
    choose_index(&infos, named, existing).map(|index| &providers[index])
}

fn choose_index(
    providers: &[&MachineProviderInfo],
    named: Option<&str>,
    existing: bool,
) -> Result<usize, String> {
    let explain = |info: &MachineProviderInfo| {
        info.problem
            .as_ref()
            .map(|problem| format!("{} is not ready: {problem}", info.display_name))
    };
    if let Some(named) = named {
        let index = providers
            .iter()
            .position(|info| info.provider_id == named)
            .ok_or_else(|| {
                let known: Vec<_> = providers.iter().map(|info| &*info.provider_id).collect();
                format!(
                    "no machine provider is called {named} (available: {})",
                    known.join(", ")
                )
            })?;
        let info = providers[index];
        return match explain(info) {
            Some(problem) => Err(problem),
            None if info.existing == existing => Ok(index),
            None if existing => Err(format!(
                "{} makes its own machines; use `bcode machine create`",
                info.display_name
            )),
            None => Err(format!(
                "{} machines are computers you already have; use `bcode machine add`",
                info.display_name
            )),
        };
    }
    let fitting: Vec<_> = (0..providers.len())
        .filter(|index| providers[*index].existing == existing)
        .collect();
    let ready: Vec<_> = fitting
        .iter()
        .copied()
        .filter(|index| providers[*index].problem.is_none())
        .collect();
    match ready[..] {
        [index] => Ok(index),
        [] if fitting.is_empty() => Err("no machine provider plugin is enabled".to_owned()),
        [] => Err(fitting
            .iter()
            .filter_map(|index| explain(providers[*index]))
            .collect::<Vec<_>>()
            .join("\n")),
        _ => Err(format!(
            "choose a provider with --provider: {}",
            ready
                .iter()
                .map(|index| &*providers[*index].provider_id)
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: &str, problem: Option<&str>) -> MachineProviderInfo {
        MachineProviderInfo {
            provider_id: id.into(),
            display_name: id.to_uppercase(),
            problem: problem.map(str::to_owned),
            not_set_up: false,
            existing: false,
            no_copies: false,
            disposable: false,
        }
    }

    #[test]
    fn the_only_ready_provider_is_chosen_and_a_choice_is_never_guessed() {
        let (one, two, out) = (
            info("one", None),
            info("two", None),
            info("out", Some("sign in")),
        );
        assert_eq!(choose_index(&[&out, &one], None, false), Ok(1));
        assert_eq!(choose_index(&[&one, &two], Some("two"), false), Ok(1));
        assert!(choose_index(&[&one, &two], None, false).is_err());
        assert!(choose_index(&[&one], Some("missing"), false).is_err());
        for named in [None, Some("out")] {
            let error = choose_index(&[&out], named, false).expect_err("not ready");
            assert_eq!(error, "OUT is not ready: sign in");
        }
        assert!(choose_index(&[], None, false).is_err());
    }

    #[test]
    fn existing_computers_are_added_and_never_created() {
        let service = info("service", None);
        let mut own = info("own", None);
        own.existing = true;
        let both = [&service, &own];
        assert_eq!(choose_index(&both, None, false), Ok(0));
        assert_eq!(choose_index(&both, None, true), Ok(1));
        assert!(choose_index(&both, Some("own"), false).is_err());
        assert!(choose_index(&both, Some("service"), true).is_err());
        assert!(choose_index(&[&service], None, true).is_err());
    }
}
