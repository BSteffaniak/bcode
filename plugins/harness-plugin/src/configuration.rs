//! Plugin-owned, non-secret configured-instance discovery (`harness-configuration/v1`) and
//! local native registrations (`harness-registrations/v1`). Preparation grants no execution
//! authority.
//!
//! Configuration is `{ enabled?, default_instance?, instances?: { reference: { enabled, instance } },
//! native? }`, where `native` holds the settings for delegated Bcode children. Without `enabled` and
//! `instances`, external instances are enabled and none is declared.
//! Each strict `instance` contains the portable identity fields (`instance_id`, `plugin_id`,
//! `executable`, `config_namespace`, `auth`); `auth` contains only provider/profile/namespace/custody
//! references. Keys must equal instance IDs. Defaults must name enabled entries. Settings missing from
//! an entry of `instances` are not defaults. Bcode children are enabled by default, whatever the
//! top-level `enabled` says. Paths and native plugin availability remain host/native admission
//! concerns.
//! The host must register this service only for the enabled generic plugin and must re-admit the
//! returned instance through the managed application boundary before any execution or auth effect.

pub(crate) mod registrations;
pub(crate) use registrations::with_local_instances;

use std::collections::BTreeMap;

use bcode_harness_models::{
    HarnessConfigurationFailure as Failure, HarnessInstance, HarnessInstanceCatalog,
    HarnessInstanceSelection, HarnessInstanceSetup, HarnessNativeSetup, HarnessNativeSetupRequest,
    HarnessPrepareCandidateResponseKind, HarnessPreparedInstance,
};
use bcode_plugin_sdk::ProductInvocationContext;
use bmux_plugin_sdk::author::{self, Error};
use serde::{Deserialize, Serialize};

const MAX_CONFIG_BYTES: usize = 256 * 1024;
const MAX_INSTANCES: usize = 128;
const MAX_REQUEST_BYTES: usize = 4096;

// Strict settings DTOs reject unknown fields, including inline credentials.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default = "enabled_by_default")]
    enabled: bool,
    #[serde(default)]
    default_instance: Option<String>,
    #[serde(default)]
    instances: BTreeMap<String, InstanceSettings>,
    /// Native Bcode child settings, validated by [`crate::native::settings`].
    #[serde(default, rename = "native")]
    _native: Option<serde_json::Value>,
}

const fn enabled_by_default() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstanceSettings {
    enabled: bool,
    instance: HarnessInstance,
}

/// Whether `value` encodes to at most `limit` bytes, without allocating the encoding.
fn within(value: &impl Serialize, limit: usize) -> bool {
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
    serde_json::to_writer(Budget(limit), value).is_ok()
}

/// Resolve the enabled instance catalog from plugin configuration without native inspection.
pub(crate) fn catalog_value(config: &serde_json::Value) -> Result<HarnessInstanceCatalog, ()> {
    catalog(config).map_err(drop)
}

fn catalog(config: &serde_json::Value) -> Result<HarnessInstanceCatalog, Failure> {
    // An absent section means the feature is unconfigured, not a malformed configuration.
    if config.is_null() || config.as_object().is_some_and(serde_json::Map::is_empty) {
        return Err(Failure::Disabled);
    }
    if !within(config, MAX_CONFIG_BYTES) {
        return Err(Failure::InvalidConfiguration);
    }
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

/// Refuse a request that encodes to more than `limit` bytes.
fn admit(request: &impl Serialize, limit: usize) -> author::Result<()> {
    if within(request, limit) {
        Ok(())
    } else {
        Err(Error::service(
            "invalid_request",
            "invalid managed configuration request",
        ))
    }
}

/// Serve `catalog`.
pub(crate) fn serve_catalog(
    context: &ProductInvocationContext,
) -> Result<HarnessInstanceCatalog, Failure> {
    catalog(&context.config.config)
}

/// Serve `prepare`.
pub(crate) fn serve_prepare(
    context: &ProductInvocationContext,
    selection: HarnessInstanceSelection,
) -> author::Result<Result<HarnessPreparedInstance, Failure>> {
    admit(&selection, MAX_REQUEST_BYTES)?;
    Ok(prepare(&context.config.config, selection))
}

/// Serve `prepare_setup`, whose adapter settings may use the configuration budget.
pub(crate) fn serve_prepare_setup(
    context: &ProductInvocationContext,
    request: HarnessNativeSetupRequest,
) -> author::Result<Result<HarnessNativeSetup, Failure>> {
    admit(&request, MAX_CONFIG_BYTES)?;
    Ok(prepare_setup(&context.config.config, request))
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
        .as_object_mut()
        .ok_or(Failure::InvalidConfiguration)?
        .entry("instances")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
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
pub(crate) mod tests;
