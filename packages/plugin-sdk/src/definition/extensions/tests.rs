use super::*;
use crate::definition::encode_extension;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct Port {
    closed: AtomicBool,
    calls: AtomicUsize,
}
impl ProductExtensionPort for Port {
    fn ensure_active(&self) -> PluginResult<()> {
        if self.closed.load(Ordering::SeqCst) {
            Err(PluginCommandError::unavailable("closed"))
        } else {
            Ok(())
        }
    }
    fn invoke(
        &self,
        contract: String,
        _payload: Vec<u8>,
    ) -> PluginFuture<'_, PluginResult<Vec<u8>>> {
        Box::pin(async move {
            self.ensure_active()?;
            self.calls.fetch_add(1, Ordering::SeqCst);
            if contract == PRODUCT_EXTENSIONS_CONTRACT {
                encode_extension(&ProductExtensionDescriptor {
                    plugin_id: "bcode.selected".to_owned(),
                    role: ComponentRole::Frontend,
                    contracts: vec![bmux_plugin_sdk::RegistrationContract {
                        kind: bmux_plugin_sdk::RegistrationKind::Extension,
                        interface: "example/v1".to_owned(),
                        version: 1,
                        name: "example".to_owned(),
                    }],
                    native_frontend: false,
                })
            } else {
                Ok(vec![0, 255])
            }
        })
    }
}
fn ready<T>(mut future: std::pin::Pin<Box<dyn std::future::Future<Output = T> + '_>>) -> T {
    match future
        .as_mut()
        .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
    {
        std::task::Poll::Ready(value) => value,
        std::task::Poll::Pending => panic!("test port must be immediately ready"),
    }
}
#[test]
fn scoped_host_default_denies_without_replaying_unscoped_operation() {
    let port = Arc::new(Port {
        closed: AtomicBool::new(false),
        calls: AtomicUsize::new(0),
    });
    let selected = ProductExtensions::new(port.clone(), None);
    let services = bmux_plugin_sdk::definition::PluginHostServices::new(|_| {
        panic!("default-denied host authority must not be invoked")
    });
    assert!(
        ready(Box::pin(selected.invoke_with_host(
            "example/v1",
            vec![1],
            services
        )))
        .is_err()
    );
    // Only negotiation may use the unscoped route; the requested operation is never replayed.
    assert_eq!(port.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn selected_port_negotiates_and_never_substitutes_closed_owner() {
    let port = Arc::new(Port {
        closed: AtomicBool::new(false),
        calls: AtomicUsize::new(0),
    });
    let selected = ProductExtensions::new(port.clone(), None);
    assert_eq!(
        ready(Box::pin(selected.invoke("example/v1", vec![1]))).unwrap(),
        vec![0, 255]
    );
    assert_eq!(port.calls.load(Ordering::SeqCst), 2);
    assert!(ready(Box::pin(selected.invoke("unknown/v1", vec![]))).is_err());
    assert_eq!(port.calls.load(Ordering::SeqCst), 3); // discovery only, no unknown operation
    port.closed.store(true, Ordering::SeqCst);
    assert!(ready(Box::pin(selected.descriptor())).is_err());
    assert_eq!(port.calls.load(Ordering::SeqCst), 3);
}
#[cfg(feature = "tui")]
#[test]
fn dynamic_frontend_requires_adapter_and_retains_selected_owner() {
    struct Adapter;
    impl PortableFrontendAdapter for Adapter {
        fn registry(
            &self,
            owner: ProductExtensions,
            descriptor: &ProductExtensionDescriptor,
        ) -> PluginResult<crate::tui::PluginTuiRegistry> {
            owner.ensure_active()?;
            assert_eq!(descriptor.plugin_id, "bcode.selected");
            Ok(crate::tui::PluginTuiRegistry::default())
        }
    }
    let port = Arc::new(Port {
        closed: AtomicBool::new(false),
        calls: AtomicUsize::new(0),
    });
    let selected = ProductExtensions::new(port.clone(), None);
    assert!(ready(Box::pin(selected.resolve_frontend(None))).is_err());
    let frontend = ready(Box::pin(selected.resolve_frontend(Some(&Adapter)))).unwrap();
    assert!(frontend.registry().is_ok());
    drop(selected);
    assert!(frontend.owner().ensure_active().is_ok());
    port.closed.store(true, Ordering::SeqCst);
    assert!(frontend.registry().is_err());
}

#[test]
fn only_an_update_of_bcode_replaces_a_bundled_frontend() {
    let message = |bundled| {
        LeftOutFrontend {
            plugin_id: "example.hello".to_owned(),
            reason: FrontendLeftOutReason::LoadFailed {
                message: "does not start".to_owned(),
            },
            bundled,
        }
        .to_string()
    };
    assert!(message(true).ends_with("does not start; update Bcode"));
    assert!(message(false).ends_with("does not start; rebuild or update the plugin"));
}

#[cfg(feature = "tui")]
#[test]
fn a_frontend_is_left_out_for_the_contracts_a_host_cannot_serve() {
    use crate::tui::portable::{TUI_FRONTEND_CONTRACT, TUI_FRONTEND_VERSION, settlement};
    use bmux_plugin::surface::embedded::{EMBEDDED_SURFACE_CONTRACT_ID, EMBEDDED_SURFACE_VERSION};
    let left_out = |contracts: &[(&str, u32)]| {
        ProductExtensionDescriptor {
            plugin_id: "test.frontend".to_owned(),
            role: ComponentRole::Frontend,
            contracts: contracts
                .iter()
                .map(
                    |(interface, version)| bmux_plugin_sdk::RegistrationContract {
                        kind: bmux_plugin_sdk::RegistrationKind::Extension,
                        interface: (*interface).to_owned(),
                        version: *version,
                        name: (*interface).to_owned(),
                    },
                )
                .collect(),
            native_frontend: true,
        }
        .left_out_frontend()
    };
    let current = (TUI_FRONTEND_CONTRACT, TUI_FRONTEND_VERSION);
    let surface = (EMBEDDED_SURFACE_CONTRACT_ID, EMBEDDED_SURFACE_VERSION);
    let settled = (settlement::CONTRACT, settlement::VERSION);
    assert_eq!(left_out(&[current, surface]), None);
    assert_eq!(left_out(&[current, surface, settled]), None);
    assert_eq!(left_out(&[("tui-frontend/v6", 6), current, surface]), None);

    let newer = format!("tui-frontend/v{}", TUI_FRONTEND_VERSION + 1);
    let older_message = "rebuild or update the plugin";
    for (contracts, contract, built_for, required, advice) in [
        (
            vec![("tui-frontend/v6", 6), surface],
            "tui-frontend",
            6,
            TUI_FRONTEND_VERSION,
            older_message,
        ),
        (
            vec![("bcode.tui.frontend/v5", 5), surface],
            "tui-frontend",
            5,
            TUI_FRONTEND_VERSION,
            older_message,
        ),
        (
            vec![(newer.as_str(), TUI_FRONTEND_VERSION + 1), surface],
            "tui-frontend",
            TUI_FRONTEND_VERSION + 1,
            TUI_FRONTEND_VERSION,
            "update Bcode",
        ),
        (
            vec![current, (surface.0, surface.1 - 1)],
            "bmux.surface.embedded",
            surface.1 - 1,
            surface.1,
            older_message,
        ),
        (
            vec![current, surface, (settled.0, settled.1 + 1)],
            "tui-frontend-settlement",
            settled.1 + 1,
            settled.1,
            "update Bcode",
        ),
    ] {
        let found = left_out(&contracts).unwrap();
        assert_eq!(
            found.reason,
            FrontendLeftOutReason::ContractVersion {
                contract: contract.to_owned(),
                built_for,
                required,
            }
        );
        let message = found.to_string();
        for part in [
            "'test.frontend'",
            &format!("version {built_for} of the {contract} contract"),
            &format!("needs version {required}"),
        ] {
            assert!(message.contains(part), "{message}");
        }
        assert!(message.ends_with(&format!("; {advice}")), "{message}");
    }

    // The settlement contract is another one than the frontend contract.
    for (contracts, contract) in [
        (vec![settled, surface], "tui-frontend"),
        (vec![current], "bmux.surface.embedded"),
    ] {
        assert_eq!(
            left_out(&contracts).unwrap().reason,
            FrontendLeftOutReason::MissingContract {
                contract: contract.to_owned()
            }
        );
    }
}

#[cfg(feature = "tui")]
#[test]
fn a_component_with_only_commands_is_no_left_out_frontend() {
    use crate::cli_extension::{CLASSIFY, INVOKE, VERSION};
    use crate::tui::portable::{TUI_FRONTEND_CONTRACT, TUI_FRONTEND_VERSION};
    let only_commands = |contracts: &[(&str, u32)], native_frontend| {
        ProductExtensionDescriptor {
            plugin_id: "test.commands".to_owned(),
            role: ComponentRole::Frontend,
            contracts: contracts
                .iter()
                .map(
                    |(interface, version)| bmux_plugin_sdk::RegistrationContract {
                        kind: bmux_plugin_sdk::RegistrationKind::Extension,
                        interface: (*interface).to_owned(),
                        version: *version,
                        name: (*interface).to_owned(),
                    },
                )
                .collect(),
            native_frontend,
        }
        .only_command_lines()
    };
    let commands = [(CLASSIFY, VERSION), (INVOKE, VERSION)];
    let screens = (TUI_FRONTEND_CONTRACT, TUI_FRONTEND_VERSION);
    assert!(only_commands(&commands, false));
    assert!(!only_commands(&commands, true));
    assert!(!only_commands(&[commands[0], commands[1], screens], false));
    // One that offers nothing at all is broken, which its user must hear.
    assert!(!only_commands(&[], false));
}
