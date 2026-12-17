//! Durable, plugin-owned installation registration (`harness-registrations/v1`). No credential
//! or readiness persistence.
use bcode_confined_fs::{Creation, Dir, OpenOptions, RenameMode};
use bcode_harness_models::registrations_contract::client::{
    CommitEndpoint, CommitRequest, ResolveEndpoint, ResolveRequest, SnapshotEndpoint,
};
use bcode_harness_models::{
    Registration, RegistrationCommit, RegistrationFailure, RegistrationResolution,
    RegistrationResolveRequest, RegistrationSnapshot, registrations_contract,
};
use bcode_plugin_sdk::prelude::*;
use bcode_plugin_sdk::{decode_endpoint_request, endpoint_response};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io::{Read, Write},
};

const FILE: &str = "native-registrations.json";
const MAX_BYTES: u64 = 1024 * 1024;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u32,
    registrations: BTreeMap<String, Registration>,
}
/// Registration state is unavailable, changed or requires maintenance.
const fn invalid() -> RegistrationFailure {
    RegistrationFailure::Unavailable
}
fn load(root: Option<&Dir>) -> Result<RegistrationSnapshot, RegistrationFailure> {
    let mut bytes = Vec::new();
    let mut present = false;
    if let Some(root) = root {
        match root.open_file(OsStr::new(FILE), OpenOptions::new().read(true)) {
            Ok(file) => {
                present = true;
                file.take(MAX_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| invalid())?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(invalid()),
        }
    }
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid());
    }
    let state = if present {
        serde_json::from_slice::<State>(&bytes).map_err(|_| invalid())?
    } else {
        State {
            version: 1,
            registrations: BTreeMap::new(),
        }
    };
    if state.version != 1 || state.registrations.len() > 128 {
        return Err(invalid());
    }
    for (id, entry) in &state.registrations {
        validate(entry)?;
        if id != &entry.instance.instance_id {
            return Err(invalid());
        }
    }
    Ok(RegistrationSnapshot {
        revision: Sha256::digest(&bytes)
            .iter()
            .fold(String::new(), |mut text, byte| {
                use std::fmt::Write as _;
                let _ = write!(text, "{byte:02x}");
                text
            }),
        registrations: state.registrations,
    })
}
fn validate(entry: &Registration) -> Result<(), RegistrationFailure> {
    entry.instance.validate().map_err(|_| invalid())?;
    if !entry.adapter_settings.is_object()
        || serde_json::to_vec(&entry.adapter_settings)
            .map_err(|_| invalid())?
            .len()
            > 64 * 1024
    {
        return Err(invalid());
    }
    Ok(())
}
fn root(context: &NativeServiceContext, create: bool) -> Result<Option<Dir>, RegistrationFailure> {
    let Some(path) = &context.config.durable_state_root else {
        return if create { Err(invalid()) } else { Ok(None) };
    };
    if create {
        std::fs::create_dir_all(path).map_err(|_| invalid())?;
    }
    match Dir::open(path) {
        Ok(dir) => Ok(Some(dir)),
        Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(invalid()),
    }
}
fn resolve(
    config: &serde_json::Value,
    request: RegistrationResolveRequest,
    snapshot: RegistrationSnapshot,
) -> Result<RegistrationResolution, RegistrationFailure> {
    let mut generic = if config.is_null() {
        serde_json::json!({})
    } else {
        config.clone()
    };
    let disabled = generic.get("enabled").and_then(serde_json::Value::as_bool) == Some(false);
    let object = generic.as_object_mut().ok_or_else(invalid)?;
    object.entry("enabled").or_insert(serde_json::json!(true));
    let instances = object
        .entry("instances")
        .or_insert(serde_json::json!({}))
        .as_object_mut()
        .ok_or_else(invalid)?;
    let mut configurations = request.adapter_configurations;
    let mut origins = BTreeMap::new();
    let mut shadowed = Vec::new();
    for id in instances.keys() {
        origins.insert(id.clone(), "configured".into());
    }
    for (id, entry) in snapshot.registrations {
        if let Some(declared) = instances.get(&id) {
            if declared.get("instance")
                != Some(&serde_json::to_value(&entry.instance).map_err(|_| invalid())?)
                || configurations
                    .get(&entry.instance.plugin_id)
                    .and_then(|value| value.get("instances"))
                    .and_then(|value| value.get(&id))
                    != Some(&entry.adapter_settings)
            {
                shadowed.push(id);
            }
            continue;
        }
        if disabled {
            continue;
        }
        let Some(adapter) = configurations.get_mut(&entry.instance.plugin_id) else {
            continue;
        };
        if adapter.is_null() {
            *adapter = serde_json::json!({});
        }
        let adapter_entries = adapter
            .as_object_mut()
            .ok_or_else(invalid)?
            .entry("instances")
            .or_insert(serde_json::json!({}))
            .as_object_mut()
            .ok_or_else(invalid)?;
        // An adapter declaration is also authoritative: never splice a local generic identity
        // into different declared executable/account settings.
        if adapter_entries.contains_key(&id) {
            shadowed.push(id);
            continue;
        }
        adapter_entries.insert(id.clone(), entry.adapter_settings);
        instances.insert(
            id.clone(),
            serde_json::json!({"enabled":true,"instance":entry.instance}),
        );
        origins.insert(id, "local".into());
    }
    configurations.insert(crate::PLUGIN_ID.into(), generic);
    Ok(RegistrationResolution {
        revision: snapshot.revision,
        configurations,
        origins,
        shadowed,
    })
}
/// This plugin's configuration with its local native registrations merged in as instances,
/// exactly as `resolve` merges them for the host's effective views: a declared
/// instance wins as a whole, and nothing is added when the plugin's configuration is disabled.
/// When the registration state cannot be read, the declared configuration is returned
/// unchanged, so a damaged registration file never hides declared instances.
///
/// Whether a registered instance's adapter plugin is loaded is the host's decision: opening
/// a child on an unavailable adapter is refused at admission.
pub fn with_local_instances(context: &NativeServiceContext) -> serde_json::Value {
    let declared = &context.config.config;
    let merged = (|| {
        let snapshot = load(root(context, false)?.as_ref())?;
        if snapshot.registrations.is_empty() {
            return Ok(None);
        }
        let adapter_configurations = snapshot
            .registrations
            .values()
            .map(|entry| (entry.instance.plugin_id.clone(), serde_json::json!({})))
            .collect();
        let mut resolved = resolve(
            declared,
            RegistrationResolveRequest {
                adapter_configurations,
            },
            snapshot,
        )?;
        Ok::<_, RegistrationFailure>(resolved.configurations.remove(crate::PLUGIN_ID))
    })();
    match merged {
        Ok(Some(config)) => config,
        Ok(None) | Err(_) => declared.clone(),
    }
}

/// Serve one `harness-registrations/v1` operation.
pub(super) fn invoke(context: &NativeServiceContext) -> ServiceResponse {
    if context.request.payload.len() > super::MAX_CONFIG_BYTES {
        return ServiceResponse::error("invalid_request", "invalid native registration request");
    }
    let operation = context.request.operation.as_str();
    let config = &context.config.config;
    if operation == registrations_contract::OP_RESOLVE.as_str() {
        return match decode_endpoint_request::<ResolveEndpoint>(&context.request) {
            Ok(ResolveRequest { request }) => endpoint_response::<ResolveEndpoint>(
                &root(context, false)
                    .and_then(|root| load(root.as_ref()))
                    .and_then(|snapshot| resolve(config, request, snapshot)),
            ),
            Err(response) => response,
        };
    }
    if operation == registrations_contract::OP_COMMIT.as_str() {
        return match decode_endpoint_request::<CommitEndpoint>(&context.request) {
            Ok(CommitRequest { request }) => {
                endpoint_response::<CommitEndpoint>(&commit(context, request))
            }
            Err(response) => response,
        };
    }
    match decode_endpoint_request::<SnapshotEndpoint>(&context.request) {
        Ok(()) => endpoint_response::<SnapshotEndpoint>(
            &root(context, false).and_then(|root| load(root.as_ref())),
        ),
        Err(response) => response,
    }
}

/// Add one reviewed registration if the stored state still has the reviewed revision.
fn commit(
    context: &NativeServiceContext,
    request: RegistrationCommit,
) -> Result<RegistrationSnapshot, RegistrationFailure> {
    validate(&request.registration)?;
    if context.config.config.get("enabled") == Some(&serde_json::json!(false))
        || context
            .config
            .config
            .get("instances")
            .and_then(|v| v.get(&request.registration.instance.instance_id))
            .is_some()
    {
        return Err(invalid());
    }
    let dir = root(context, true)?.ok_or_else(invalid)?;
    let lock = dir
        .open_file(
            OsStr::new("registrations.lock"),
            OpenOptions::new()
                .read(true)
                .write(true)
                .creation(Creation::IfMissing),
        )
        .map_err(|_| invalid())?;
    lock.lock().map_err(|_| invalid())?;
    let mut snapshot = load(Some(&dir))?;
    if snapshot.revision != request.expected_revision {
        return Err(invalid());
    }
    snapshot.registrations.insert(
        request.registration.instance.instance_id.clone(),
        request.registration,
    );
    let bytes = serde_json::to_vec(&State {
        version: 1,
        registrations: snapshot.registrations,
    })
    .map_err(|_| invalid())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid());
    }
    let name = format!("registrations-{}.tmp", uuid::Uuid::new_v4());
    let mut file = dir
        .open_file(
            OsStr::new(&name),
            OpenOptions::new()
                .write(true)
                .creation(Creation::New)
                .private(true),
        )
        .map_err(|_| invalid())?;
    file.write_all(&bytes)
        .and_then(|()| file.sync_all())
        .map_err(|_| invalid())?;
    dir.rename(
        OsStr::new(&name),
        &dir,
        OsStr::new(FILE),
        RenameMode::Replace,
    )
    .map_err(|_| invalid())?;
    dir.sync().map_err(|_| invalid())?;
    load(Some(&dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn entry() -> Registration {
        serde_json::from_value(json!({"instance":{"instance_id":"claude", "plugin_id":"example.native", "executable":"/bin/native", "config_namespace":"/native", "auth":{"provider_id":"native", "profile":"native", "credential_namespace":"/native", "custody":"native_managed"}}, "adapter_settings":{"executable":"/bin/native","config_directory":"/native"}})).unwrap()
    }
    fn commit_context(request: RegistrationCommit) -> NativeServiceContext {
        super::super::tests::context(
            json!({}),
            bcode_plugin_sdk::endpoint_request::<CommitEndpoint>(&CommitRequest { request })
                .unwrap(),
        )
    }
    fn committed(
        context: &NativeServiceContext,
    ) -> Result<RegistrationSnapshot, RegistrationFailure> {
        bcode_plugin_sdk::decode_endpoint_response::<CommitEndpoint>(&invoke(context)).unwrap()
    }
    fn snapshot() -> RegistrationSnapshot {
        RegistrationSnapshot {
            revision: "r".into(),
            registrations: BTreeMap::from([("claude".into(), entry())]),
        }
    }
    #[test]
    fn declarations_win_as_whole_instances_and_disable_is_authoritative() {
        let request = || RegistrationResolveRequest {
            adapter_configurations: BTreeMap::from([("example.native".into(), json!({}))]),
        };
        let local = resolve(&json!({}), request(), snapshot()).unwrap();
        assert_eq!(local.origins["claude"], "local");
        assert_eq!(
            local.configurations["example.native"]["instances"]["claude"],
            entry().adapter_settings
        );
        let declared = json!({"enabled":true,"instances":{"claude":{"enabled":false,"instance":entry().instance}}});
        let result = resolve(&declared, request(), snapshot()).unwrap();
        assert_eq!(result.configurations["bcode.harness"], declared);
        assert!(
            result.configurations["example.native"]
                .get("instances")
                .is_none()
        );
        let disabled = resolve(&json!({"enabled":false}), request(), snapshot()).unwrap();
        assert!(
            disabled.configurations["bcode.harness"]["instances"]
                .as_object()
                .unwrap()
                .is_empty()
        );
        let mut foreign = entry();
        foreign.instance.config_namespace = "/different".into();
        let declared = json!({"enabled":true,"instances":{"claude":{"enabled":true,"instance":foreign.instance}}});
        let result = resolve(&declared, request(), snapshot()).unwrap();
        assert_eq!(result.shadowed, vec!["claude"]);
        assert_eq!(result.configurations["bcode.harness"], declared);
    }
    #[test]
    fn missing_read_is_non_mutating_and_future_corrupt_or_linked_state_is_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let dir = Dir::open(temp.path()).unwrap();
        assert!(load(Some(&dir)).unwrap().registrations.is_empty());
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
        for contents in ["", "{", "{\"version\":2,\"registrations\":{}}"] {
            std::fs::write(temp.path().join(FILE), contents).unwrap();
            assert!(load(Some(&dir)).is_err());
            assert_eq!(
                std::fs::read_to_string(temp.path().join(FILE)).unwrap(),
                contents
            );
        }
        #[cfg(unix)]
        {
            std::fs::remove_file(temp.path().join(FILE)).unwrap();
            let target = temp.path().join("outside");
            std::fs::write(&target, "{}").unwrap();
            std::os::unix::fs::symlink(&target, temp.path().join(FILE)).unwrap();
            assert!(load(Some(&dir)).is_err());
        }
    }
    #[test]
    fn commit_is_revision_checked_durable_and_confined() {
        let temp = tempfile::tempdir().unwrap();
        let initial = load(None).unwrap();
        let mut context = commit_context(RegistrationCommit {
            expected_revision: initial.revision,
            registration: entry(),
        });
        context.config.durable_state_root = Some(temp.path().to_path_buf());
        let stored = committed(&context).unwrap();
        assert_eq!(stored.registrations["claude"], entry());
        assert_eq!(committed(&context), Err(RegistrationFailure::Unavailable));
        let dir = Dir::open(temp.path()).unwrap();
        assert_eq!(load(Some(&dir)).unwrap().revision, stored.revision);
        assert!(temp.path().join(FILE).is_file());
    }
    #[test]
    fn harness_tools_see_registered_instances_but_declarations_win() {
        let temp = tempfile::tempdir().unwrap();
        let mut context = commit_context(RegistrationCommit {
            expected_revision: load(None).unwrap().revision,
            registration: entry(),
        });
        context.config.durable_state_root = Some(temp.path().to_path_buf());
        // Without registrations the declared configuration is used unchanged.
        assert_eq!(with_local_instances(&context), json!({}));
        committed(&context).unwrap();

        let merged = with_local_instances(&context);
        let catalog = crate::configuration::catalog_value(&merged).unwrap();
        assert_eq!(catalog.instances["claude"], entry().instance);

        // A declared instance with the same id wins as a whole.
        let mut declared_instance = entry().instance;
        declared_instance.executable = "/declared/claude".into();
        context.config.config = json!({"enabled": true, "instances": {"claude": {
            "enabled": true, "instance": declared_instance}}});
        let catalog = crate::configuration::catalog_value(&with_local_instances(&context)).unwrap();
        assert_eq!(catalog.instances["claude"], declared_instance);

        // A disabled harness configuration gains nothing from local state.
        context.config.config = json!({"enabled": false});
        let disabled = with_local_instances(&context);
        assert_eq!(disabled["enabled"], false);
        assert!(disabled["instances"].get("claude").is_none());

        // Unreadable registration state never hides declared instances.
        std::fs::write(temp.path().join(FILE), "{").unwrap();
        context.config.config = json!({"enabled": true});
        assert_eq!(with_local_instances(&context), json!({"enabled": true}));
    }
}
