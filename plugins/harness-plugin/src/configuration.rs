//! Plugin-owned, non-secret configured-instance discovery (`harness-configuration/v1`) and
//! local native registrations (`harness-registrations/v1`). Preparation grants no execution
//! authority.
//!
//! Configuration is `{ enabled, default_instance?, instances: { reference: { enabled, instance } } }`.
//! Each strict `instance` contains the portable identity fields (`instance_id`, `plugin_id`,
//! `executable`, `config_namespace`, `auth`); `auth` contains only provider/profile/namespace/custody
//! references. Keys must equal instance IDs. Defaults must name enabled entries. Missing settings
//! are not defaults. Paths and native plugin availability remain host/native admission concerns.
//! The host must register this service only for the enabled generic plugin and must re-admit the
//! returned instance through the managed application boundary before any execution or auth effect.

mod registrations;
pub(crate) use registrations::with_local_instances;

use std::collections::BTreeMap;

use bcode_harness_models::configuration_contract::client::{
    CatalogEndpoint, PrepareEndpoint, PrepareRequest, PrepareSetupEndpoint, PrepareSetupRequest,
};
use bcode_harness_models::{
    HarnessConfigurationFailure as Failure, HarnessInstance, HarnessInstanceCatalog,
    HarnessInstanceSelection, HarnessInstanceSetup, HarnessNativeSetup, HarnessNativeSetupRequest,
    HarnessPrepareCandidateResponseKind, HarnessPreparedInstance, configuration_contract,
};
use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::{decode_endpoint_request, endpoint_response};
use serde::Deserialize;

const MAX_CONFIG_BYTES: usize = 256 * 1024;
const MAX_INSTANCES: usize = 128;
const MAX_REQUEST_BYTES: usize = 4096;

// Strict settings DTOs reject unknown fields, including inline credentials.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    enabled: bool,
    #[serde(default)]
    default_instance: Option<String>,
    instances: BTreeMap<String, InstanceSettings>,
    /// Native Bcode child settings, validated by [`crate::native::settings`].
    #[serde(default, rename = "native")]
    _native: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstanceSettings {
    enabled: bool,
    instance: HarnessInstance,
}

/// Resolve the enabled instance catalog from plugin configuration without native inspection.
pub(crate) fn catalog_value(config: &serde_json::Value) -> Result<HarnessInstanceCatalog, ()> {
    catalog(config).map_err(drop)
}

fn catalog(config: &serde_json::Value) -> Result<HarnessInstanceCatalog, Failure> {
    // Check the encoded budget without allocating an unbounded serialization buffer.
    struct Budget(usize);
    impl std::io::Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or_else(|| std::io::Error::other("configuration budget exceeded"))?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    // An absent section means the feature is unconfigured, not a malformed configuration.
    if config.is_null() || config.as_object().is_some_and(serde_json::Map::is_empty) {
        return Err(Failure::Disabled);
    }
    serde_json::to_writer(Budget(MAX_CONFIG_BYTES), config)
        .map_err(|_| Failure::InvalidConfiguration)?;
    let settings: Settings =
        serde_json::from_value(config.clone()).map_err(|_| Failure::InvalidConfiguration)?;
    if !settings.enabled {
        return Err(Failure::Disabled);
    }
    if settings.instances.len() > MAX_INSTANCES {
        return Err(Failure::InvalidConfiguration);
    }
    let mut instances = BTreeMap::new();
    for (reference, entry) in settings.instances {
        if reference != entry.instance.instance_id || entry.instance.validate().is_err() {
            return Err(Failure::InvalidConfiguration);
        }
        if entry.enabled {
            instances.insert(reference, entry.instance);
        }
    }
    if settings
        .default_instance
        .as_ref()
        .is_some_and(|reference| !instances.contains_key(reference))
    {
        return Err(Failure::InvalidConfiguration);
    }
    Ok(HarnessInstanceCatalog {
        default_instance: settings.default_instance,
        instances,
    })
}

fn prepare(
    config: &serde_json::Value,
    selection: HarnessInstanceSelection,
) -> Result<HarnessPreparedInstance, Failure> {
    let catalog = catalog(config)?;
    let reference = match &selection {
        HarnessInstanceSelection::Default => catalog.default_instance.as_deref(),
        HarnessInstanceSelection::Instance { instance_id } => Some(instance_id.as_str()),
    };
    let instance = reference
        .and_then(|id| catalog.instances.get(id))
        .ok_or(Failure::InstanceUnavailable)?;
    Ok(HarnessPreparedInstance {
        selection,
        instance: instance.clone(),
    })
}

/// Serve `harness-configuration/v1` and, through [`registrations`], `harness-registrations/v1`.
pub(crate) fn invoke(context: &NativeServiceContext) -> ServiceResponse {
    if context.plugin_id != crate::PLUGIN_ID {
        return ServiceResponse::error("invalid_context", "invalid managed configuration context");
    }
    if context.request.interface_id
        == bcode_harness_models::registrations_contract::INTERFACE_ID.as_str()
    {
        return registrations::invoke(context);
    }
    let setup = context.request.operation == configuration_contract::OP_PREPARE_SETUP.as_str();
    let budget = if setup {
        MAX_CONFIG_BYTES
    } else {
        MAX_REQUEST_BYTES
    };
    if context.request.payload.len() > budget {
        return ServiceResponse::error("invalid_request", "invalid managed configuration request");
    }
    let config = &context.config.config;
    if setup {
        return match decode_endpoint_request::<PrepareSetupEndpoint>(&context.request) {
            Ok(PrepareSetupRequest { request }) => {
                endpoint_response::<PrepareSetupEndpoint>(&prepare_setup(config, request))
            }
            Err(response) => response,
        };
    }
    if context.request.operation == configuration_contract::OP_PREPARE.as_str() {
        return match decode_endpoint_request::<PrepareEndpoint>(&context.request) {
            Ok(PrepareRequest { selection }) => {
                endpoint_response::<PrepareEndpoint>(&prepare(config, selection))
            }
            Err(response) => response,
        };
    }
    match decode_endpoint_request::<CatalogEndpoint>(&context.request) {
        Ok(()) => endpoint_response::<CatalogEndpoint>(&catalog(config)),
        Err(response) => response,
    }
}

/// Add `instance` to the generic configuration as an enabled entry, making it the default only
/// on explicit consent. Only absent or empty settings permit first setup: disabled or malformed
/// existing settings are never silently repaired or re-enabled by selecting a candidate.
fn prepare_instance_setup(
    config: &serde_json::Value,
    instance: &HarnessInstance,
    make_default: bool,
) -> Result<HarnessInstanceSetup, Failure> {
    instance.validate().map_err(|_| Failure::InvalidRequest)?;
    let mut configuration =
        if config.is_null() || config.as_object().is_some_and(serde_json::Map::is_empty) {
            serde_json::json!({"enabled": true, "instances": {}})
        } else {
            catalog(config)?;
            config.clone()
        };
    let reference = instance.instance_id.clone();
    let instances = configuration
        .get_mut("instances")
        .and_then(serde_json::Value::as_object_mut)
        .ok_or(Failure::InvalidConfiguration)?;
    // Setup cannot overwrite/re-enable an existing instance. Reusing an identical enabled
    // entry is harmless; changed account/custody/namespace needs a separate reviewed editor.
    let entry = serde_json::json!({"enabled": true, "instance": instance});
    if instances
        .get(&reference)
        .is_some_and(|existing| existing != &entry)
    {
        return Err(Failure::InstanceConflict);
    }
    instances.insert(reference.clone(), entry);
    if make_default {
        configuration["default_instance"] = serde_json::Value::String(reference.clone());
    }
    // Reuse the catalog validator and budgets, not a second resolver or native readiness probe.
    let instance = catalog(&configuration)?
        .instances
        .remove(&reference)
        .ok_or(Failure::InstanceUnavailable)?;
    Ok(HarnessInstanceSetup {
        prepared: HarnessPreparedInstance {
            selection: HarnessInstanceSelection::Instance {
                instance_id: reference,
            },
            instance,
        },
        configuration,
    })
}

/// Combine a native plugin's correlated preparation with the generic catalog entry, as one
/// reviewable proposal. Adapter settings stay native-owned; nothing is written.
fn prepare_setup(
    config: &serde_json::Value,
    request: HarnessNativeSetupRequest,
) -> Result<HarnessNativeSetup, Failure> {
    request
        .response
        .validate_for(&request.request, &request.request.candidate.plugin_id)
        .map_err(|_| Failure::InvalidRequest)?;
    let HarnessPrepareCandidateResponseKind::Prepared { response: native } = request.response.kind
    else {
        return Err(Failure::CandidateUnavailable);
    };
    if native.instance.plugin_id == crate::PLUGIN_ID {
        return Err(Failure::InvalidRequest);
    }
    let mut adapter = request.adapter_configuration;
    if adapter.is_null() {
        adapter = serde_json::json!({});
    }
    let table = adapter.as_object_mut().ok_or(Failure::InvalidRequest)?;
    if table
        .get("enabled")
        .is_some_and(|value| value != &serde_json::Value::Bool(true))
    {
        return Err(Failure::Disabled);
    }
    let instances = table
        .entry("instances")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or(Failure::InvalidRequest)?;
    if instances.len() >= MAX_INSTANCES && !instances.contains_key(&native.instance.instance_id) {
        return Err(Failure::InvalidRequest);
    }
    if instances
        .get(&native.instance.instance_id)
        .is_some_and(|value| value != &native.adapter_settings)
    {
        return Err(Failure::InstanceConflict);
    }
    instances.insert(
        native.instance.instance_id.clone(),
        native.adapter_settings.clone(),
    );
    if serde_json::to_vec(&adapter).map_or(true, |bytes| bytes.len() > MAX_CONFIG_BYTES) {
        return Err(Failure::InvalidRequest);
    }
    let harness = prepare_instance_setup(config, &native.instance, request.make_default)?;
    Ok(HarnessNativeSetup {
        native: *native,
        adapter_configuration: adapter,
        harness,
    })
}

#[cfg(test)]
mod tests;
