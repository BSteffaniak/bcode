//! What reaches other plugins: the daemon's client.
use bcode_client::BcodeClient;
use bcode_plugin_sdk::{ServiceError, ServiceRequest, ServiceResponse};
use bmux_plugin_sdk::TypedServiceEndpoint;
use std::time::Duration;

/// How long one request may take. A service may need minutes to make something.
const LIMIT: Duration = Duration::from_mins(10);

/// The enabled plugins, by what they serve.
pub struct Plugins {
    client: BcodeClient,
    /// Interfaces with the plugin that serves each.
    services: Vec<(String, String)>,
}

impl Plugins {
    /// # Errors
    /// Bcode's daemon does not answer.
    pub async fn read() -> Result<Self, String> {
        let client = BcodeClient::default_endpoint_without_runtime_context();
        let limit = client.request_timeout().max(LIMIT);
        let client = client.with_request_timeout(limit);
        let services = client
            .plugin_services()
            .await
            .map_err(|error| error.to_string())?;
        let services = services
            .into_iter()
            .map(|service| (service.interface_id, service.plugin_id));
        Ok(Self {
            services: services.collect(),
            client,
        })
    }

    /// The plugins that serve this interface.
    pub fn serving<'a>(&'a self, interface: &'a str) -> impl Iterator<Item = &'a str> {
        (self.services.iter())
            .filter(move |(served, _)| served == interface)
            .map(|(_, plugin)| &**plugin)
    }

    pub fn serves(&self, plugin_id: &str, interface: &str) -> bool {
        self.serving(interface).any(|plugin| plugin == plugin_id)
    }

    /// Call one operation of a plugin.
    ///
    /// # Errors
    /// What the plugin says.
    pub async fn call<E: TypedServiceEndpoint>(
        &self,
        plugin_id: &str,
        request: &E::Request,
    ) -> Result<E::Response, ServiceError> {
        let invoke = async |request: ServiceRequest| {
            let response = self
                .client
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
        };
        bcode_plugin_sdk::call_endpoint::<E, _, _>(invoke, request).await
    }
}

/// Text from a plugin, a service or a machine must not control this terminal.
pub fn printable(text: &str) -> String {
    text.trim()
        .replace(|one: char| one.is_control() && one != '\n', " ")
}
