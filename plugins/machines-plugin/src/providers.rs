//! The enabled providers and their machines.
use crate::channel::Channels;
use bcode_client::BcodeClient;
use bcode_machine_models::{
    Machine, MachineAllowance, MachineCommand, MachineCommandRequest, MachineCreateRequest,
    MachineExtendRequest, MachineList, MachineProviderInfo, MachineRequest, MachineState, contract,
    contract::client as api,
};
use bcode_plugin_sdk::{ServiceError, ServiceRequest, ServiceResponse};
use bmux_plugin_sdk::TypedServiceEndpoint;
use futures_util::future::{BoxFuture, join_all};
use tokio::sync::OnceCell;

/// What reaches plugins: the daemon's client.
pub trait Host: Sync {
    fn invoke(&self, plugin_id: String, request: ServiceRequest) -> BoxFuture<'_, ServiceResponse>;
}

impl Host for BcodeClient {
    fn invoke(&self, plugin_id: String, request: ServiceRequest) -> BoxFuture<'_, ServiceResponse> {
        Box::pin(async move {
            let response = self
                .invoke_plugin_service(
                    plugin_id,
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
        })
    }
}

/// The enabled provider plugins. Each is first asked when it is needed, because that may take time
/// and requests to its service.
pub struct Providers<'a> {
    host: &'a dyn Host,
    plugins: Vec<(String, OnceCell<Provider<'a>>)>,
}

impl<'a> Providers<'a> {
    pub fn new(host: &'a dyn Host, plugin_ids: impl IntoIterator<Item = String>) -> Self {
        let plugins = plugin_ids
            .into_iter()
            .map(|plugin_id| (plugin_id, OnceCell::new()))
            .collect();
        Self { host, plugins }
    }

    /// Every provider, whether or not it can be used now.
    pub async fn all(&self) -> Vec<&Provider<'a>> {
        let plugins = self.plugins.iter();
        join_all(plugins.map(|(plugin_id, provider)| self.described(plugin_id, provider))).await
    }

    /// The provider of a plugin, unless that is not enabled.
    pub async fn of(&self, plugin_id: &str) -> Option<&Provider<'a>> {
        let (plugin_id, provider) = self.plugins.iter().find(|(id, _)| id == plugin_id)?;
        Some(self.described(plugin_id, provider).await)
    }

    /// The provider that the user named. Its plugin's identifier will do, as when it cannot tell
    /// its own.
    pub async fn named(&self, id: &str) -> Result<&Provider<'a>, String> {
        let all = self.all().await;
        let named = |provider: &&&Provider<'a>| provider.info.provider_id == id;
        if let Some(provider) = all.iter().find(named) {
            return Ok(provider);
        }
        if let Some(provider) = all.iter().find(|provider| provider.plugin_id == id) {
            return Ok(provider);
        }
        let known: Vec<_> = all.iter().map(|one| &*one.info.provider_id).collect();
        let silent = all.iter().filter(|provider| !provider.is_described);
        let problems: String = silent
            .filter_map(|provider| provider.problem())
            .flat_map(|problem| ["\n".to_owned(), problem])
            .collect();
        Err(format!(
            "no provider is called {id}; there are {}{problems}",
            known.join(", ")
        ))
    }

    async fn described<'b>(
        &self,
        plugin_id: &str,
        provider: &'b OnceCell<Provider<'a>>,
    ) -> &'b Provider<'a> {
        let describe = async || {
            let info = call::<api::DescribeEndpoint>(self.host, plugin_id, &()).await;
            Provider {
                is_described: info.is_ok(),
                host: self.host,
                plugin_id: plugin_id.to_owned(),
                // One that cannot even say this must not stop the others.
                info: info.unwrap_or_else(|error| MachineProviderInfo {
                    provider_id: plugin_id.to_owned(),
                    display_name: plugin_id.to_owned(),
                    problem: Some(error.message),
                    not_set_up: false,
                    existing: false,
                    no_copies: false,
                    disposable: false,
                    tells_allowance: false,
                }),
                channels: Channels::default(),
            }
        };
        provider.get_or_init(describe).await
    }
}

/// One provider plugin.
pub struct Provider<'a> {
    host: &'a dyn Host,
    plugin_id: String,
    /// Whether it told about itself. Otherwise its identifier here is that of its plugin.
    pub is_described: bool,
    pub info: MachineProviderInfo,
    pub channels: Channels,
}

impl Provider<'_> {
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    /// A message with the provider's name.
    pub fn says(&self, message: &str) -> String {
        format!("{}: {message}", self.info.display_name)
    }

    /// Why it cannot be used now, if it cannot.
    pub fn problem(&self) -> Option<String> {
        self.info
            .problem
            .as_deref()
            .map(|problem| self.says(problem))
    }

    pub async fn machines(&self) -> Result<MachineList, String> {
        self.call::<api::ListMachinesEndpoint>(&()).await
    }

    /// The machine as it is now, or nothing when it no longer exists.
    pub async fn look_up(&self, id: &str) -> Result<Option<Machine>, String> {
        let request = api::GetRequest {
            request: MachineRequest { id: id.to_owned() },
        };
        match call::<api::GetEndpoint>(self.host, &self.plugin_id, &request).await {
            // One that keeps nothing is no machine any more once it has ended.
            Ok(machine) if self.info.disposable && machine.state == MachineState::Failed => {
                Ok(None)
            }
            Ok(machine) => Ok(Some(machine)),
            Err(error) if error.code == "machine_not_found" => Ok(None),
            Err(error) => Err(self.says(&error.message)),
        }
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

    /// What is left to use there. Only one that says so can tell.
    pub async fn allowance(&self) -> Result<MachineAllowance, String> {
        self.call::<api::AllowanceEndpoint>(&()).await
    }

    async fn call<E: TypedServiceEndpoint>(
        &self,
        request: &E::Request,
    ) -> Result<E::Response, String> {
        call::<E>(self.host, &self.plugin_id, request)
            .await
            .map_err(|error| self.says(&error.message))
    }
}

/// Call one operation of a selected plugin.
pub async fn call<E: TypedServiceEndpoint>(
    host: &dyn Host,
    plugin_id: &str,
    request: &E::Request,
) -> Result<E::Response, ServiceError> {
    bcode_plugin_sdk::call_endpoint::<E, _, _>(
        |request: ServiceRequest| host.invoke(plugin_id.to_owned(), request),
        request,
    )
    .await
}

/// The enabled providers.
pub async fn enabled(client: &BcodeClient) -> Result<Providers<'_>, String> {
    let services = client
        .plugin_services()
        .await
        .map_err(|error| error.to_string())?;
    let plugin_ids = services
        .into_iter()
        .filter(|service| service.interface_id == contract::INTERFACE_ID_STR)
        .map(|service| service.plugin_id);
    Ok(Providers::new(client, plugin_ids))
}

/// The provider to make a machine with, or with `existing` to add a computer with: the named one,
/// or the only one that is ready.
pub async fn choose<'a, 'b>(
    providers: &'b Providers<'a>,
    named: Option<&str>,
    existing: bool,
) -> Result<&'b Provider<'a>, String> {
    let providers = providers.all().await;
    let infos: Vec<_> = providers.iter().map(|provider| &provider.info).collect();
    choose_index(&infos, named, existing).map(|index| providers[index])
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
            tells_allowance: false,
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
