//! Add shared declaration fields without changing the product manifest data.
//!
//! Product discovery continues decoding its own fields; BMUX ignores those fields
//! and consumes only its generic declaration projection.

use super::{PRODUCT_EVENT_KIND, PluginMetadata};

/// `extensions` are the extension points the plugin contributes to, each with its
/// contribution's encoded data; they are listed as the manifest's `[[extensions]]`, the
/// declaration hosts read and the shared author API checks `extend` calls against.
pub(super) fn shared_metadata(
    mut metadata: PluginMetadata,
    contracts: &[super::ServedContract],
    extensions: &[(String, Vec<u8>)],
) -> (PluginMetadata, Option<String>) {
    let Some(manifest) = metadata.manifest_toml.as_deref() else {
        return (metadata, None);
    };
    match project(manifest, contracts, extensions) {
        Ok(manifest) => {
            metadata.manifest_toml = Some(manifest);
            (metadata, None)
        }
        Err(()) => (
            metadata,
            Some("invalid product plugin declaration".to_owned()),
        ),
    }
}

fn project(
    manifest: &str,
    contracts: &[super::ServedContract],
    extensions: &[(String, Vec<u8>)],
) -> Result<String, ()> {
    let mut value: toml::Value = toml::from_str(manifest).map_err(|_| ())?;
    let table = value.as_table_mut().ok_or(())?;
    let declared = if extensions.is_empty() {
        None
    } else {
        Some(toml::Value::Array(
            extensions
                .iter()
                .map(|(point, payload)| {
                    let mut entry = toml::map::Map::new();
                    entry.insert(
                        "extension_point".to_owned(),
                        toml::Value::String(point.clone()),
                    );
                    entry.insert(
                        "payload".to_owned(),
                        toml::Value::Array(
                            payload
                                .iter()
                                .map(|byte| toml::Value::Integer(i64::from(*byte)))
                                .collect(),
                        ),
                    );
                    toml::Value::Table(entry)
                })
                .collect(),
        ))
    };
    // Contributions come from the plugin's declarations, never hand-written data; projecting
    // an already projected declaration again finds exactly the same entries.
    if table.get("extensions") != declared.as_ref() {
        if table.contains_key("extensions") {
            return Err(());
        }
        if let Some(declared) = declared {
            table.insert("extensions".to_owned(), declared);
        }
    }
    let mut modeled = Vec::new();
    let mut served = Vec::new();
    if let Some(services) = table.get_mut("services") {
        for service in services.as_array_mut().ok_or(())? {
            let service = service.as_table_mut().ok_or(())?;
            let Some(interface_id) = service.get("interface_id").and_then(toml::Value::as_str)
            else {
                return Err(());
            };
            // The generated contract identity is the evidence a host needs to route
            // checked frames to this plugin, bundled or as a dynamic library.
            if let Some(contract) = contracts
                .iter()
                .find(|contract| contract.interface_id.as_str() == interface_id)
            {
                modeled.push(bmux_plugin_sdk::definition::DeclaredServiceContract {
                    capability: "bcode.product".to_owned(),
                    kind: bmux_plugin_sdk::ServiceKind::Command,
                    interface_id: interface_id.to_owned(),
                    contract: contract.contract.to_vec(),
                });
                served.push(contract);
            }
            // Existing product class controls Bcode scheduling/authorization.
            // Generic invocation remains a command unless a shared kind is declared.
            service
                .entry("capability")
                .or_insert_with(|| toml::Value::String("bcode.product".to_owned()));
            service
                .entry("kind")
                .or_insert_with(|| toml::Value::String("command".to_owned()));
            if let Some(concurrency) = service.get_mut("concurrency") {
                let concurrency = concurrency.as_table_mut().ok_or(())?;
                if !concurrency.contains_key("mode") {
                    let mode = concurrency
                        .get("type")
                        .and_then(toml::Value::as_str)
                        .ok_or(())?
                        .to_owned();
                    concurrency.insert("mode".to_owned(), toml::Value::String(mode));
                }
            }
        }
    }
    if !modeled.is_empty() {
        table.insert(
            "modeled_service_contracts".to_owned(),
            toml::Value::try_from(&modeled).map_err(|_| ())?,
        );
    }
    if let Some(schemas) = service_schemas(&served) {
        table.insert("service_schemas".to_owned(), schemas);
    }
    if let Some(subscriptions) = table.get_mut("event_subscriptions") {
        for subscription in subscriptions.as_array_mut().ok_or(())? {
            let subscription = subscription.as_table_mut().ok_or(())?;
            if subscription.contains_key("topic") {
                subscription.entry("kinds").or_insert_with(|| {
                    toml::Value::Array(vec![toml::Value::String(PRODUCT_EVENT_KIND.to_owned())])
                });
            }
        }
    }
    let projected = toml::to_string(&value).map_err(|_| ())?;
    // Parse only; authority and dependency policy remain in the shared host.
    toml::from_str::<bmux_plugin_sdk::definition::PluginDeclarations>(&projected)
        .map_err(|_| ())?;
    Ok(projected)
}

/// The `service_schemas` a generic JSON caller bridges requests through
/// (`bmux_plugin_schema::json_bridge::manifest_service`): every served contract's
/// interface, its declaring package, and the wire definitions they reach.
///
/// A contract whose packages do not parse or resolve is left out, so JSON calls to
/// it are refused for want of a schema; typed callers and plugin loading are unaffected.
fn service_schemas(served: &[&super::ServedContract]) -> Option<toml::Value> {
    use bmux_plugin_schema::ir::{Package, PackageSet};
    let mut set = PackageSet::new();
    let mut parsed: Vec<&str> = Vec::new();
    let mut declared = Vec::new();
    for contract in served {
        let Ok(packages) = serde_json::from_str::<Vec<Package>>(contract.packages) else {
            continue;
        };
        let Some(owner) = packages.first() else {
            continue;
        };
        declared.push((contract.interface_id.as_str(), owner.id.clone()));
        // Contracts of one package share their packages; read each set once.
        if !parsed.contains(&contract.packages) {
            parsed.push(contract.packages);
            for package in packages {
                set.insert(package);
            }
        }
    }
    let roots: Vec<_> = declared
        .iter()
        .filter_map(|(interface_id, owner)| {
            let package = set.get(owner)?;
            let iface = package
                .interfaces
                .iter()
                .find(|iface| iface.wire_id() == *interface_id)?;
            Some((package, iface))
        })
        .collect();
    if roots.is_empty() {
        return None;
    }
    let interfaces = roots
        .iter()
        .map(|(package, iface)| {
            toml::Value::Array(vec![
                toml::Value::String(iface.wire_id()),
                toml::Value::String(package.id.clone()),
            ])
        })
        .collect();
    let packages = bmux_plugin_schema::json_bridge::contract_closure(&set, &roots);
    let mut schemas = toml::Table::new();
    schemas.insert("interfaces".to_owned(), toml::Value::Array(interfaces));
    schemas.insert(
        "packages".to_owned(),
        toml::Value::String(serde_json::to_string(&packages).ok()?),
    );
    Some(toml::Value::Table(schemas))
}

#[cfg(test)]
mod tests {
    use super::super::ServedContract;
    use super::project;

    #[test]
    fn product_fields_and_generic_projection_coexist() {
        let projected = project(
            r#"
id = "bcode.example"
name = "Example"
version = "1.0.0"
[[services]]
interface_id = "bcode.example/v1"
class = "tool_execution"
name = "Example service"
[[event_subscriptions]]
topic = "session.changed"
timeout_ms = 300
[runtime]
type = "native"
library = "example.dylib"
"#,
            &[],
            &[],
        )
        .unwrap();
        let declarations: bmux_plugin_sdk::definition::PluginDeclarations =
            toml::from_str(&projected).unwrap();
        assert_eq!(declarations.services[0].interface_id, "bcode.example/v1");
        assert_eq!(
            declarations.services[0].capability.as_str(),
            "bcode.product"
        );
        let product: toml::Value = toml::from_str(&projected).unwrap();
        assert_eq!(
            product["services"][0]["class"].as_str(),
            Some("tool_execution")
        );
        assert_eq!(
            product["event_subscriptions"][0]["topic"].as_str(),
            Some("session.changed")
        );
        assert_eq!(
            product["runtime"]["library"].as_str(),
            Some("example.dylib")
        );
    }

    #[test]
    fn contributions_come_from_declarations_never_from_the_product_manifest() {
        let projected = project(
            "id = 'bcode.example'\nname = 'Example'\nversion = '1.0.0'\n",
            &[],
            &[("bcode.example.point/v1".to_owned(), vec![1, 2])],
        )
        .unwrap();
        let product: toml::Value = toml::from_str(&projected).unwrap();
        assert_eq!(
            product["extensions"][0]["extension_point"].as_str(),
            Some("bcode.example.point/v1")
        );
        assert_eq!(
            product["extensions"][0]["payload"],
            toml::Value::Array(vec![toml::Value::Integer(1), toml::Value::Integer(2)])
        );
        assert!(
            project(
                "id = 'bcode.example'\n[[extensions]]\nextension_point = 'x/v1'\npayload = []\n",
                &[],
                &[],
            )
            .is_err()
        );
        // Projecting the projected declaration again is the identity.
        let extensions = [("bcode.example.point/v1".to_owned(), vec![1, 2])];
        assert_eq!(project(&projected, &[], &extensions).unwrap(), projected);
    }

    #[test]
    fn malformed_product_declarations_are_not_replaced_with_empty_metadata() {
        assert!(project("services = [1]", &[], &[]).is_err());
        assert!(project("[[services]]\nname = 'missing interface'", &[], &[]).is_err());
    }

    #[test]
    fn served_generated_contracts_declare_schemas_for_json_callers() {
        use std::fmt::Write as _;
        // model-provider/v1 imports the session-import package, which the
        // session-import contract declares too: one shared closure serves both.
        let contracts = [
            ServedContract {
                interface_id: bcode_tool::contract::INTERFACE_ID,
                contract: bcode_tool::contract::SERVICE_CONTRACT,
                packages: bcode_tool::bpdl::SERVICE_PACKAGES,
            },
            ServedContract {
                interface_id: bcode_model::contract::INTERFACE_ID,
                contract: bcode_model::contract::SERVICE_CONTRACT,
                packages: bcode_model::bpdl::SERVICE_PACKAGES,
            },
            ServedContract {
                interface_id: bcode_session_import::contract::INTERFACE_ID,
                contract: bcode_session_import::contract::SERVICE_CONTRACT,
                packages: bcode_session_import::bpdl::SERVICE_PACKAGES,
            },
        ];
        let mut manifest = "id = 'bcode.example'\nname = 'Example'\nversion = '1.0.0'\n".to_owned();
        for contract in &contracts {
            writeln!(
                manifest,
                "[[services]]\ninterface_id = '{}'\nname = 'Generated'",
                contract.interface_id.as_str()
            )
            .unwrap();
        }
        manifest.push_str("[runtime]\ntype = 'native'\nlibrary = 'example.dylib'\n");
        let projected = project(&manifest, &contracts, &[]).unwrap();
        for contract in &contracts {
            let service = bmux_plugin_schema::json_bridge::manifest_service(
                &projected,
                contract.interface_id.as_str(),
            )
            .unwrap();
            assert_eq!(service.contract, contract.contract);
        }
        let tools =
            bmux_plugin_schema::json_bridge::manifest_service(&projected, "tool/v2").unwrap();
        tools
            .schema
            .encode_request("list_tools", &serde_json::Value::Null)
            .unwrap();
        assert!(
            tools
                .schema
                .encode_request("list_tools", &serde_json::json!({"unexpected": 1}))
                .is_err()
        );
    }

    #[test]
    fn served_generated_contracts_are_declared_as_routing_evidence() {
        static CONTRACT: [u8; 32] = [7; 32];
        let projected = project(
            "id = 'bcode.example'\nname = 'Example'\nversion = '1.0.0'\n\
             [[services]]\ninterface_id = 'example/v1'\nname = 'Generated'\n\
             [[services]]\ninterface_id = 'bcode.other/v1'\nname = 'Hand-written'\n\
             [runtime]\ntype = 'native'\nlibrary = 'example.dylib'\n",
            &[ServedContract {
                interface_id: bmux_plugin_sdk::InterfaceId::from_static("example/v1"),
                contract: &CONTRACT,
                packages: "[]",
            }],
            &[],
        )
        .unwrap();
        let declarations: bmux_plugin_sdk::definition::PluginDeclarations =
            toml::from_str(&projected).unwrap();
        assert_eq!(declarations.modeled_service_contracts.len(), 1);
        let modeled = &declarations.modeled_service_contracts[0];
        assert_eq!(modeled.interface_id, "example/v1");
        assert_eq!(modeled.capability, "bcode.product");
        assert_eq!(modeled.contract, CONTRACT);
    }
}
