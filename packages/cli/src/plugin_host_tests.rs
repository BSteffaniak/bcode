//! Local CLI plugin hosts grant explicit activation exactly as the CLI entry points do.
use super::*;
use bcode_hello_plugin::contract::client::{EchoEndpoint, EchoRequest};

const HELLO_MANIFEST: &str = include_str!("../../../examples/hello-plugin/bcode-plugin.toml");

fn hello() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(
        HELLO_MANIFEST,
        bcode_hello_plugin::plugin_definition,
    )
}

fn hello_config() -> bcode_config::BcodeConfig {
    let mut config = bcode_config::BcodeConfig::default();
    config.plugins.enabled.insert("example.hello".to_owned());
    config
}

/// The packaged hello backend's installed plugin root (BMUX's packaged layout),
/// shared by every test rather than copied.
fn hello_backend_root() -> PathBuf {
    let root = PathBuf::from(
        std::env::var_os("BCODE_HELLO_BACKEND_PLUGIN_ROOT").expect(
            "BCODE_HELLO_BACKEND_PLUGIN_ROOT selects the installed hello backend; package it with `python3 scripts/package-plugin-fixtures.py` (cargo nextest runs it)",
        ),
    );
    assert!(root.is_absolute() && root.is_dir());
    root
}

fn discovered_hello(root: &Path) -> Vec<bcode_plugin::RegisteredPlugin> {
    discover_plugins_for_cli(&[root.to_path_buf()]).unwrap()
}

/// The hello plugin's answer to `message`, called through the plugin providing its interface.
fn echo(
    host: &bcode_plugin::PluginHost,
    message: &str,
) -> Result<String, bcode_plugin::PluginServiceCallError> {
    let request = bcode_plugin::endpoint_service_request::<EchoEndpoint>(&EchoRequest {
        message: message.to_owned(),
    })?;
    let response = host.invoke_service_by_interface(
        &request.interface_id,
        request.operation,
        request.payload,
    )?;
    bcode_plugin::decode_endpoint_service_response::<EchoEndpoint>(&response)
}

fn assert_echo(mut host: bcode_plugin::PluginHost) {
    assert_eq!(
        echo(&host, "activated").expect("selected plugin serves through its activation"),
        "activated"
    );
    host.deactivate_all().unwrap();
}

#[test]
fn provider_and_auth_command_host_activates_bundled_plugins() {
    assert_echo(cli_plugin_host(&hello_config(), Vec::new(), &[hello()]).unwrap());
}

#[test]
fn provider_and_auth_command_host_activates_discovered_plugins() {
    let root = hello_backend_root();
    assert_echo(cli_plugin_host(&hello_config(), discovered_hello(&root), &[]).unwrap());
}

#[test]
fn plugin_service_commands_activate_bundled_plugins() {
    assert_echo(plugin_service_host(&hello_config(), Vec::new(), &[hello()]).unwrap());
}

#[test]
fn plugin_service_commands_activate_discovered_plugins() {
    let root = hello_backend_root();
    assert_echo(plugin_service_host(&hello_config(), discovered_hello(&root), &[]).unwrap());
}

#[test]
fn plugin_check_activates_each_selected_discovered_plugin() {
    let root = hello_backend_root();
    let mut checked = Vec::new();
    let count = check_selected_plugins(
        &plugin_selection_for_config(&hello_config()),
        discovered_hello(&root),
        |plugin_id| {
            checked.push(plugin_id.to_owned());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(count, 1);
    assert_eq!(checked, ["example.hello"]);
}

#[test]
fn local_plugin_publish_delivers_to_activated_discovered_plugins() {
    let root = hello_backend_root();
    let delivered = publish_local_plugin_event(
        &hello_config(),
        discovered_hello(&root),
        "example.event",
        b"hello event",
    )
    .unwrap();
    assert_eq!(delivered, 1);
}

/// A bundled hello plugin that must not be used.
fn unwanted_hello() -> bcode_plugin::StaticBundledPlugin {
    bcode_plugin::StaticBundledPlugin::from_definition(HELLO_MANIFEST, || {
        panic!("the bundled plugin was used instead of the one in the explicit root")
    })
}

#[test]
fn plugin_invoke_uses_the_explicit_roots_plugin_over_the_bundled_one() {
    let root = hello_backend_root();
    assert_echo(plugin_invoke_host(&hello_config(), &[root], vec![unwanted_hello()]).unwrap());
}

#[test]
fn plugin_invoke_keeps_bundled_plugins_the_explicit_root_lacks() {
    let empty = tempfile::tempdir().unwrap();
    let roots = [empty.path().to_path_buf()];
    assert_echo(plugin_invoke_host(&hello_config(), &roots, vec![hello()]).unwrap());
}

#[test]
fn plugin_invoke_does_not_fall_back_to_the_bundled_copy_of_a_broken_library() {
    fn copy_with_broken_libraries(from: &Path, to: &Path) -> usize {
        std::fs::create_dir_all(to).unwrap();
        let mut broken = 0;
        for entry in std::fs::read_dir(from).unwrap() {
            let from = entry.unwrap().path();
            let to = to.join(from.file_name().unwrap());
            if from.is_dir() {
                broken += copy_with_broken_libraries(&from, &to);
            } else if from
                .extension()
                .is_some_and(|extension| extension == std::env::consts::DLL_EXTENSION)
            {
                std::fs::write(to, b"not a library").unwrap();
                broken += 1;
            } else {
                std::fs::copy(from, to).unwrap();
            }
        }
        broken
    }
    let copy = tempfile::tempdir().unwrap();
    assert_eq!(
        copy_with_broken_libraries(&hello_backend_root(), copy.path()),
        1
    );
    let roots = [copy.path().to_path_buf()];
    let served = plugin_invoke_host(&hello_config(), &roots, vec![hello()])
        .is_ok_and(|host| echo(&host, "bundled").is_ok());
    assert!(
        !served,
        "a broken library must not be hidden by the bundled plugin"
    );
}
