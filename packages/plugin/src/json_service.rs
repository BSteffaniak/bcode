//! JSON calls to services, as a generic caller (the CLI, a script) holds them.
//!
//! A BPDL-generated service takes checked frames, not JSON. Its plugin's declaration
//! carries the contract's schema (`service_schemas`), through which a JSON request is
//! encoded as exactly the frame the generated request type would send and the
//! response decoded back to the JSON the generated response type writes
//! (`bmux_plugin_schema::json_bridge`). Hand-written services take the JSON as is.

use std::collections::BTreeSet;

use bmux_plugin_schema::json_bridge::{ManifestService, manifest_service};

use crate::ServiceResponse;

/// The service schemas one plugin's projected declaration carries
/// (`LoadedPlugin::declaration_toml`), read once when it loads.
#[derive(Debug)]
pub struct JsonServiceSchemas {
    declaration: String,
    interfaces: BTreeSet<String>,
}

impl JsonServiceSchemas {
    /// The schemas `declaration` carries; `None` when it carries none, so every call to
    /// the plugin takes its JSON as is.
    #[must_use]
    pub fn from_declaration(declaration: &str) -> Option<Self> {
        let view = toml::from_str::<DeclarationView>(declaration).ok()?;
        let interfaces: BTreeSet<String> = view
            .service_schemas?
            .interfaces
            .into_iter()
            .map(|(interface, _)| interface)
            .collect();
        (!interfaces.is_empty()).then(|| Self {
            declaration: declaration.to_owned(),
            interfaces,
        })
    }
}

/// One JSON call prepared for its provider: the payload to send and, for a generated
/// service, the schema that decodes the response back to JSON.
#[derive(Debug)]
pub struct JsonServiceCall {
    payload: Vec<u8>,
    bridge: Option<(Box<ManifestService>, String)>,
}

impl JsonServiceCall {
    /// Prepare a JSON call of `operation` on `interface_id` to the plugin declaring
    /// `schemas`.
    ///
    /// A service with a declared schema is bridged: the JSON request (an object of the
    /// operation's parameters; an empty payload is the `null` an operation without
    /// parameters takes) becomes the generated request's checked frame. Hand-written
    /// services, and payloads that already are checked frames, are sent unchanged.
    ///
    /// # Errors
    /// The contract refuses the request: the service error to answer with, without
    /// invoking the provider.
    pub fn prepare(
        schemas: Option<&JsonServiceSchemas>,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> Result<Self, ServiceResponse> {
        let Some(schemas) = schemas
            .filter(|_| !bmux_plugin_sdk::service_contract::is_checked(&payload))
            .filter(|schemas| schemas.interfaces.contains(interface_id))
        else {
            return Ok(Self {
                payload,
                bridge: None,
            });
        };
        let service = manifest_service(&schemas.declaration, interface_id)
            .map_err(|error| refusal("invalid_contract", &error))?;
        if !service
            .schema
            .operations()
            .any(|function| function.name == operation)
        {
            return Err(ServiceResponse::error(
                "unsupported_operation",
                format!("interface `{interface_id}` has no operation `{operation}`"),
            ));
        }
        let request = if payload.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&payload).map_err(|error| refusal("invalid_request", &error))?
        };
        let typed = service
            .schema
            .encode_request(operation, &request)
            .map_err(|error| refusal("invalid_request", &error))?;
        let frame =
            bmux_plugin_sdk::service_contract::encode(interface_id, &service.contract, &typed)
                .map_err(|error| refusal("invalid_request", &error))?;
        Ok(Self {
            payload: frame,
            bridge: Some((Box::new(service), operation.to_owned())),
        })
    }

    /// The payload to send to the provider.
    #[must_use]
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// Take the payload to send, keeping what decodes the response.
    #[must_use]
    pub fn take_payload(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.payload)
    }

    /// The provider's response as the caller reads it: decoded to JSON for a bridged
    /// call (a response the contract does not describe becomes an `invalid_response`
    /// error), unchanged otherwise. Service errors pass through.
    #[must_use]
    pub fn finish(&self, response: ServiceResponse) -> ServiceResponse {
        let Some((service, operation)) = &self.bridge else {
            return response;
        };
        if response.error.is_some() {
            return response;
        }
        let decoded = bmux_plugin_sdk::service_contract::decode_response(&response.payload)
            .map_err(|error| refusal("invalid_response", &error))
            .and_then(|accepted| {
                service
                    .schema
                    .decode_response(operation, accepted)
                    .map_err(|error| refusal("invalid_response", &error))
            })
            .and_then(|value| {
                serde_json::to_vec(&value).map_err(|error| refusal("invalid_response", &error))
            });
        decoded.map_or_else(|error| error, ServiceResponse::ok)
    }
}

#[derive(serde::Deserialize)]
struct DeclarationView {
    service_schemas: Option<SchemasView>,
}

#[derive(serde::Deserialize)]
struct SchemasView {
    interfaces: Vec<(String, String)>,
}

fn refusal(code: &str, error: &impl std::fmt::Display) -> ServiceResponse {
    ServiceResponse::error(code, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{JsonServiceCall, JsonServiceSchemas};

    const HAND_WRITTEN: &str = "id = 'example'\n[[services]]\ninterface_id = 'example/v1'\n";

    #[test]
    fn hand_written_services_take_json_as_is() {
        assert!(JsonServiceSchemas::from_declaration(HAND_WRITTEN).is_none());
        let call = JsonServiceCall::prepare(None, "example/v1", "op", b"{}".to_vec()).unwrap();
        assert_eq!(call.payload(), b"{}");
        let response = crate::ServiceResponse::ok(b"[1]".to_vec());
        assert_eq!(call.finish(response.clone()), response);
    }
}
