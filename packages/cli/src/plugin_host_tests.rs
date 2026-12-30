//! Local CLI plugin hosts grant explicit activation exactly as the CLI entry points do.
use super::*;
use bcode_hello_plugin::contract::client::{EchoEndpoint, EchoRequest};

const HELLO: &str = "example.hello";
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
    let checks = check_selected_plugins(
        &plugin_selection_for_config(&hello_config()),
        discovered_hello(&root),
        |_| Ok(()),
    )
    .unwrap();
    assert_eq!(
        checks,
        [BackendCheck {
            plugin_id: Some("example.hello".to_owned()),
            failure: None,
        }]
    );
    assert_eq!(checks[0].line(), "example.hello\tOK");
    assert!(plugin_checks_result(&checks, &[]).is_ok());
}

#[test]
fn plugin_check_goes_on_after_a_backend_that_does_not_load() {
    let root = hello_backend_root();
    let works = discovered_hello(&root).remove(0);
    let mut broken = works.clone();
    broken.manifest.id = "example.broken".to_owned();
    broken.library_path = Some(root.join("missing-library"));
    let mut config = hello_config();
    config.plugins.enabled.insert("example.broken".to_owned());
    let mut reported = Vec::new();
    let checks = check_selected_plugins(
        &plugin_selection_for_config(&config),
        vec![broken, works],
        |check| {
            reported.push(check.line());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(reported.len(), 2);
    assert!(
        reported[0].starts_with("example.broken\tFAILED\t"),
        "{reported:?}"
    );
    assert_eq!(reported[1], "example.hello\tOK");
    let row = checks[0].json();
    assert_eq!(row["status"], "failed");
    assert_eq!(row["message"], checks[0].failure.clone().unwrap());
    assert!(matches!(
        plugin_checks_result(&checks, &[]),
        Err(CliError::PluginCheckFailed(1))
    ));
}

/// A plugin whose activation or stop hook fails.
#[derive(Default)]
struct FailingHooks<const ACTIVATE: bool, const STOP: bool>;

const LIFECYCLE_MANIFEST: &str = r#"
id = "fixture.lifecycle"
name = "Lifecycle"
version = "0.0.1"
[runtime]
type = "native"
abi_version = 5
library = "unused.dylib"
"#;

fn hook(fails: bool, name: &str) -> bmux_plugin_sdk::author::Result<()> {
    if fails {
        Err(bmux_plugin_sdk::author::Error::failed(format!(
            "{name} hook fails"
        )))
    } else {
        Ok(())
    }
}

impl<const ACTIVATE: bool, const STOP: bool> bmux_plugin_sdk::author::Plugin
    for FailingHooks<ACTIVATE, STOP>
{
    fn declare(_: &mut bmux_plugin_sdk::author::Declarations<Self>) {}

    fn activate(
        &self,
        _: &mut bmux_plugin_sdk::author::Activation,
    ) -> impl Future<Output = bmux_plugin_sdk::author::Result<()>> + Send {
        std::future::ready(hook(ACTIVATE, "activate"))
    }

    fn deactivate(
        &self,
        _: &mut bmux_plugin_sdk::author::Deactivation,
    ) -> impl Future<Output = bmux_plugin_sdk::author::Result<()>> + Send {
        std::future::ready(hook(STOP, "deactivate"))
    }
}

/// What the check of a plugin with these hooks says.
fn check_hooks<const ACTIVATE: bool, const STOP: bool>() -> Result<(), String> {
    let manifest: bcode_plugin::PluginManifest = toml::from_str(LIFECYCLE_MANIFEST).unwrap();
    let config = bcode_plugin_config::bind_shared_plugin_activations(
        &bcode_plugin::PluginSelection::all_enabled(),
        [manifest.id.clone()],
        BTreeMap::new(),
    )
    .remove(&manifest.id)
    .unwrap();
    let definition = bcode_plugin_sdk::definition::declared_plugin_definition::<
        FailingHooks<ACTIVATE, STOP>,
    >(LIFECYCLE_MANIFEST, &[], &[])
    .unwrap();
    let loaded =
        bcode_plugin::load_plugin_definition_with_config(manifest, definition, config).unwrap();
    check_lifecycle(&loaded).map_err(|error| error.to_string())
}

#[test]
fn plugin_check_reports_a_failed_activation_and_a_failed_stop() {
    assert_eq!(check_hooks::<false, false>(), Ok(()));
    let activation = check_hooks::<true, false>().unwrap_err();
    assert!(activation.contains("author_activation"), "{activation}");
    let stop = check_hooks::<false, true>().unwrap_err();
    assert!(stop.contains("author_deactivation"), "{stop}");
    // The first failure is the one to repair.
    assert_eq!(check_hooks::<true, true>().unwrap_err(), activation);
}

/// The packaged hello frontend's installed plugin root.
fn hello_frontend_root() -> PathBuf {
    PathBuf::from(std::env::var_os("BCODE_HELLO_FRONTEND_PLUGIN_ROOT").expect(
        "BCODE_HELLO_FRONTEND_PLUGIN_ROOT selects the installed hello frontend; package it with `python3 scripts/package-plugin-fixtures.py` (cargo nextest runs it)",
    ))
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_check_lists_an_installed_frontend_that_fits() {
    let root = hello_frontend_root();
    // Backend discovery, which decides what the daemon loads, does not see it.
    assert_eq!(discovered_hello(&root), []);
    let selection = plugin_selection_for_config(&hello_config());
    let installed = bcode_plugin::diagnose_plugins_in_roots(&[root]);
    let checks = check_selected_frontends(&selection, installed.frontends).await;
    assert_eq!(checks, [FrontendCheck::Fits("example.hello".to_owned())]);
    assert_eq!(checks[0].line(), "example.hello\tFRONTEND OK");
    assert_eq!(
        checks[0].json(),
        serde_json::json!({
            "plugin_id": "example.hello", "component": "frontend", "status": "ok",
        })
    );
    assert!(plugin_checks_result(&[], &checks).is_ok());
}

#[test]
fn plugin_check_reads_the_other_roots_beside_one_that_cannot_be_listed() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("file");
    std::fs::write(&file, "").unwrap();
    let installed = bcode_plugin::diagnose_plugins_in_roots(&[file, hello_frontend_root()]);
    // Nothing tells which plugin it is about.
    assert!(
        matches!(installed.failures.as_slice(), [(None, _)]),
        "{:?}",
        installed.failures
    );
    let [frontend] = installed.frontends.as_slice() else {
        panic!("the frontend of the other root: {installed:?}")
    };
    assert_eq!(frontend.manifest.id, "example.hello");
}

#[tokio::test(flavor = "multi_thread")]
async fn plugin_check_goes_on_after_a_frontend_that_does_not_load() {
    use bcode_plugin_sdk::definition::FrontendLeftOutReason;
    let fits = bcode_plugin::discover_frontends_in_roots(&[hello_frontend_root()])
        .unwrap()
        .remove(0);
    let mut broken = fits.clone();
    broken.manifest.id = "example.broken".to_owned();
    broken.library_path = Some(hello_frontend_root().join("missing-library"));
    let mut config = hello_config();
    config.plugins.enabled.insert("example.broken".to_owned());
    let checks =
        check_selected_frontends(&plugin_selection_for_config(&config), vec![broken, fits]).await;
    let [FrontendCheck::LeftOut(left_out), FrontendCheck::Fits(fits)] = checks.as_slice() else {
        panic!("one result per frontend: {checks:?}")
    };
    assert_eq!(left_out.plugin_id, "example.broken");
    assert!(matches!(
        left_out.reason,
        FrontendLeftOutReason::LoadFailed { .. }
    ));
    assert_eq!(fits, "example.hello");
    assert_eq!(checks[0].json()["status"], "frontend_failed");
    assert!(matches!(
        plugin_checks_result(&[], &checks),
        Err(CliError::PluginCheckFailed(1))
    ));
}

#[test]
fn plugin_check_reports_the_versions_of_a_left_out_frontend() {
    use bcode_plugin_sdk::definition::{FrontendLeftOutReason, LeftOutFrontend};
    let left_out = LeftOutFrontend {
        plugin_id: "example.hello".to_owned(),
        reason: FrontendLeftOutReason::ContractVersion {
            contract: "tui-frontend".to_owned(),
            built_for: 6,
            required: 7,
        },
        bundled: false,
    };
    let message = left_out.to_string();
    let check = FrontendCheck::LeftOut(left_out);
    assert_eq!(
        check.json(),
        serde_json::json!({
            "plugin_id": "example.hello",
            "component": "frontend",
            "status": "frontend_left_out",
            "contract": "tui-frontend",
            "built_for": 6,
            "required": 7,
            "message": message,
        })
    );
    assert_eq!(
        check.line(),
        format!("example.hello\tFRONTEND LEFT OUT\t{message}")
    );
    assert!(plugin_checks_result(&[], &[check]).is_err());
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
    assert_echo(
        plugin_invoke_host(&hello_config(), &[root], vec![unwanted_hello()], HELLO).unwrap(),
    );
}

#[test]
fn plugin_invoke_loads_no_other_plugin() {
    let other = || {
        bcode_plugin::StaticBundledPlugin::from_definition(LIFECYCLE_MANIFEST, || {
            panic!("a plugin was loaded that the call does not name")
        })
    };
    let empty = tempfile::tempdir().unwrap();
    let roots = [empty.path().to_path_buf()];
    let mut config = hello_config();
    config
        .plugins
        .enabled
        .insert("fixture.lifecycle".to_owned());
    assert_echo(plugin_invoke_host(&config, &roots, vec![other(), hello()], HELLO).unwrap());
    // One that is disabled is not loaded because a call names it.
    config.plugins.disabled.insert(HELLO.to_owned());
    let host = plugin_invoke_host(&config, &roots, vec![other(), unwanted_hello()], HELLO).unwrap();
    assert!(
        host.invoke_service_with_json(HELLO, "example-hello/v1", "echo", Vec::new())
            .is_err()
    );
}

#[test]
fn plugin_invoke_keeps_bundled_plugins_the_explicit_root_lacks() {
    let empty = tempfile::tempdir().unwrap();
    let roots = [empty.path().to_path_buf()];
    assert_echo(plugin_invoke_host(&hello_config(), &roots, vec![hello()], HELLO).unwrap());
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
    let served = plugin_invoke_host(&hello_config(), &roots, vec![hello()], HELLO)
        .is_ok_and(|host| echo(&host, "bundled").is_ok());
    assert!(
        !served,
        "a broken library must not be hidden by the bundled plugin"
    );
}

/// A plugin root with both components of the packaged hello example, for `bcode hello`.
fn installed_hello() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let plugin = root.path().join("example.hello");
    fs::create_dir(&plugin).unwrap();
    let frontend = PathBuf::from(
        std::env::var_os("BCODE_HELLO_FRONTEND_PLUGIN_ROOT")
            .expect("packaged as BCODE_HELLO_BACKEND_PLUGIN_ROOT is"),
    );
    for (component, installed) in [("backend", hello_backend_root()), ("frontend", frontend)] {
        let installed = installed.join("example.hello").join(component);
        #[cfg(unix)]
        std::os::unix::fs::symlink(installed, plugin.join(component)).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(installed, plugin.join(component)).unwrap();
    }
    root
}

/// How `words` end with the hello example bundled, and with it installed.
async fn both_packagings(words: &[&str]) -> [String; 2] {
    let installed = installed_hello();
    let mut ends = Vec::new();
    for (bundled, roots) in [
        (vec![hello()], Vec::new()),
        (Vec::new(), vec![installed.path().to_path_buf()]),
    ] {
        let roots = bcode_plugin::PluginRoots {
            user: roots,
            repository: None,
        };
        let words = words.iter().map(Into::into).collect::<Vec<_>>();
        let located = plugin_cli::locate(&words);
        let commands = plugin_cli::PluginCommands::read(&hello_config(), &bundled, &roots).unwrap();
        let root = root_command();
        let plugin_cli::Claim::Plugin(source, command) =
            commands.claim(located.word().unwrap(), &root)
        else {
            panic!("the hello example has the command");
        };
        let parsed = commands
            .parse(source, command, &located, &words, root)
            .await
            .unwrap();
        let plugin_cli::Parsed::Runs(launch) = parsed else {
            panic!("the command runs");
        };
        let asked = format!(
            "{} {} {} {:?}",
            launch.name,
            launch.requires_daemon,
            launch.admits_execution,
            launch.matches.get_one::<String>("context"),
        );
        ends.push(format!("{asked} {:?}", launch.run(None).await));
    }
    ends.try_into().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_ends_alike_bundled_and_installed() {
    for words in [
        &["bcode", "hello", "form"][..],
        &["bcode", "hello", "end", "3", "--context", "late"],
        &["bcode", "--context", "early", "hello", "greet", ""],
        // It connects from a task, and no daemon is there.
        &["bcode", "hello", "daemon"],
    ] {
        let [bundled, installed] = both_packagings(words).await;
        assert_eq!(bundled, installed, "{words:?}");
        assert!(bundled.starts_with("hello false false "), "{bundled}");
    }
    let [form, _] = both_packagings(&["bcode", "hello", "form"]).await;
    assert!(form.contains("OpenTuiSurface"), "{form}");
}
