//! Every local TUI plugin host grants explicit activation, exactly as its launcher
//! or setup flow builds it in production.
use super::*;
use bcode_hello_plugin::contract::client::{EchoEndpoint, EchoRequest};

const HELLO_MANIFEST: &str = include_str!("../../../examples/hello-plugin/bcode-plugin.toml");

fn hello() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        HELLO_MANIFEST,
        bcode_hello_plugin::plugin_definition,
    )
}

fn hello_selection() -> bcode_plugin::PluginSelection {
    bcode_plugin::PluginSelection {
        mode: bcode_plugin::PluginSelectionMode::Explicit,
        enabled: std::collections::BTreeSet::from(["example.hello".to_owned()]),
        disabled: std::collections::BTreeSet::new(),
    }
}

fn echo_request() -> EchoRequest {
    EchoRequest {
        message: "activated".to_owned(),
    }
}

fn assert_host_echo(mut host: bcode_plugin::PluginHost) {
    let answer = host
        .invoke_endpoint::<EchoEndpoint>("example.hello", &echo_request())
        .expect("selected plugin serves through its activation");
    assert_eq!(answer, "activated");
    host.deactivate_all().unwrap();
}

#[test]
fn setup_flows_activate_selected_bundled_plugins() {
    assert_host_echo(load_local_plugin_host(&hello_selection(), &[hello()]).unwrap());
}
