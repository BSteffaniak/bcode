//! The asynchronous services of one invocation, called by a bundled and a packaged plugin.
use super::*;
use bcode_hello_plugin::contract::{self, client};
use bcode_plugin_sdk::{SensitiveCredential, ServiceCancellation};
use bmux_plugin_sdk::TypedServiceEndpoint;
use std::sync::atomic::AtomicBool;

const SECRET: &str = "granted-secret";
const PROMPT: Duration = Duration::from_secs(5);

/// Call one operation of the hello example with `credentials` offered to the call.
fn call<E: TypedServiceEndpoint>(
    plugin: &LoadedPlugin,
    request: &E::Request,
    credentials: &SensitiveCredentialResolver,
    cancellation: &ServiceCancellation,
) -> E::Response {
    let credentials = Some(Arc::clone(credentials));
    call_with::<E>(plugin, &plugin.config, request, credentials, cancellation)
}

fn call_with<E: TypedServiceEndpoint>(
    plugin: &LoadedPlugin,
    config: &ResolvedPluginConfig,
    request: &E::Request,
    credentials: Option<SensitiveCredentialResolver>,
    cancellation: &ServiceCancellation,
) -> E::Response {
    let mut events = Vec::new();
    let response = plugin
        .invoke_service_with_config(
            config,
            credentials,
            contract::INTERFACE_ID_STR,
            E::OPERATION,
            bcode_plugin_sdk::endpoint_request_payload::<E>(request).expect("request encodes"),
            None,
            |event| events.push(event),
            |_, _| Err("no bridge operation is expected".to_owned()),
            cancellation,
        )
        .expect("the invocation settles");
    // The material reaches the plugin alone, never its events or its answer.
    for bytes in events.iter().chain([&response.payload]) {
        assert!(!String::from_utf8_lossy(bytes).contains(SECRET));
    }
    decode_endpoint_service_response::<E>(&response).expect("a typed answer")
}

/// A resolver that grants every read, and how often it was asked.
fn granting() -> (SensitiveCredentialResolver, Arc<AtomicUsize>) {
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    let resolver: SensitiveCredentialResolver = Arc::new(move |_, _| {
        count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            tokio::task::yield_now().await;
            SensitiveCredential::new(SECRET.to_owned()).map_err(|_| ())
        })
    });
    (resolver, asked)
}

fn assert_reads_are_admitted_and_bounded(plugin: &LoadedPlugin) {
    let (resolver, asked) = granting();
    let request = client::ReadCredentialsRequest { count: 6 };
    for calls in 1..=2 {
        // The bound belongs to the invocation: the next one starts afresh.
        assert_eq!(
            call::<client::ReadCredentialsEndpoint>(
                plugin,
                &request,
                &resolver,
                &ServiceCancellation::default(),
            ),
            [true, true, true, true, false, false]
        );
        assert_eq!(asked.load(Ordering::SeqCst), calls * 4);
    }
}

fn assert_cancellation_before_dispatch_reaches_no_host(plugin: &LoadedPlugin) {
    let (resolver, asked) = granting();
    let cancellation = ServiceCancellation::default();
    let delivered = std::thread::scope(|scope| {
        let read = scope.spawn(|| {
            call::<client::ReadCredentialCancelledEndpoint>(plugin, &(), &resolver, &cancellation)
        });
        std::thread::sleep(Duration::from_millis(25));
        cancellation.cancel();
        read.join().expect("the call returns")
    });
    assert!(!delivered);
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

fn assert_cancellation_after_dispatch_ends_the_call(plugin: &LoadedPlugin) {
    struct Dropped(Arc<AtomicBool>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let (started, waiting) = std::sync::mpsc::channel();
    let dropped = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&dropped);
    let resolver: SensitiveCredentialResolver = Arc::new(move |_, _| {
        let work = Dropped(Arc::clone(&observed));
        let started = started.clone();
        Box::pin(async move {
            let _work = work;
            started.send(()).expect("the test waits");
            std::future::pending().await
        })
    });
    let cancellation = ServiceCancellation::default();
    let begun = Instant::now();
    let delivered = std::thread::scope(|scope| {
        let read = scope.spawn(|| {
            call::<client::ReadCredentialsEndpoint>(
                plugin,
                &client::ReadCredentialsRequest { count: 1 },
                &resolver,
                &cancellation,
            )
        });
        waiting
            .recv_timeout(PROMPT)
            .expect("the host was asked before cancellation");
        cancellation.cancel();
        read.join().expect("the call returns")
    });
    assert_eq!(delivered, [false]);
    assert!(begun.elapsed() < PROMPT);
    assert!(
        dropped.load(Ordering::SeqCst),
        "the host's work ends with the call"
    );
}

fn assert_an_ended_invocation_is_closed(plugin: &LoadedPlugin) {
    let (resolver, asked) = granting();
    let live = ServiceCancellation::default();
    call::<client::KeepHostEndpoint>(plugin, &(), &resolver, &live);
    assert!(!call::<client::UseKeptHostEndpoint>(
        plugin,
        &(),
        &resolver,
        &live
    ));
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

/// The credentials a plugin's configuration names, for a plugin that takes them that way.
fn assert_configured_credentials(plugin: &LoadedPlugin) {
    let holding = |value: &str| {
        let value = value.to_owned();
        plugin
            .config
            .clone()
            .with_secret_resolver(Arc::new(move |_, _, _| {
                Ok(BTreeMap::from([
                    ("example.hello/mine/api_key".to_owned(), value.clone()),
                    ("example.hello/blank/api_key".to_owned(), " ".to_owned()),
                    ("other.plugin/theirs/api_key".to_owned(), value.clone()),
                ]))
            }))
    };
    let check = |config: &ResolvedPluginConfig, provider: &str, offered| {
        call_with::<client::CheckConfiguredCredentialEndpoint>(
            plugin,
            config,
            &client::CheckConfiguredCredentialRequest {
                provider: provider.to_owned(),
                expected: SECRET.to_owned(),
            },
            offered,
            &ServiceCancellation::default(),
        )
    };
    assert_eq!(check(&holding(SECRET), "mine", None), "expected");
    // Each call resolves the configuration it was made with.
    assert_eq!(check(&holding("another"), "mine", None), "other");
    assert_eq!(check(&holding(SECRET), "theirs", None), "absent");
    assert_eq!(check(&holding(SECRET), "blank", None), "absent");
    assert_eq!(check(&plugin.config, "mine", None), "absent");
    assert_eq!(
        check(&holding(&"x".repeat(16_385)), "mine", None),
        "credential 'example.hello/mine/api_key' is too large or malformed"
    );
    let broken = plugin
        .config
        .clone()
        .with_secret_resolver(Arc::new(|_, _, _| Err("reference is unset".to_owned())));
    assert_eq!(check(&broken, "mine", None), "reference is unset");
    // A broken reference fails the read, not a call that reads none.
    call_with::<client::KeepHostEndpoint>(
        plugin,
        &broken,
        &(),
        None,
        &ServiceCancellation::default(),
    );
    // A host that offers selections offers nothing beside them.
    assert_eq!(
        check(&holding(SECRET), "mine", Some(granting().0)),
        "refused"
    );
}

fn assert_invocation_services(plugin: &LoadedPlugin) {
    assert_reads_are_admitted_and_bounded(plugin);
    assert_cancellation_before_dispatch_reaches_no_host(plugin);
    assert_cancellation_after_dispatch_ends_the_call(plugin);
    assert_an_ended_invocation_is_closed(plugin);
}

#[test]
fn bundled_plugin_awaits_the_services_of_its_invocation() {
    assert_invocation_services(&tests::load_static_hello_plugin().0);
}

#[test]
fn dynamic_plugin_awaits_the_services_of_its_invocation() {
    assert_invocation_services(&tests::load_dynamic_hello_plugin().0);
}

/// `plugin` as one that takes the credentials its configuration names.
fn configured(mut plugin: tests::ActivatedNativeTestPlugin) -> tests::ActivatedNativeTestPlugin {
    let holder = "example.hello/mine/api_key";
    let selecting = plugin
        .0
        .config
        .clone()
        .with_secret_resolver(Arc::new(|_, _, _| {
            Ok(BTreeMap::from([(holder.to_owned(), SECRET.to_owned())]))
        }));
    assert_eq!(
        call_with::<client::CheckConfiguredCredentialEndpoint>(
            &plugin.0,
            &selecting,
            &client::CheckConfiguredCredentialRequest {
                provider: "mine".to_owned(),
                expected: SECRET.to_owned(),
            },
            None,
            &ServiceCancellation::default(),
        ),
        "refused",
        "invocation delivery takes no configured credential"
    );
    let loaded = Arc::get_mut(&mut plugin.0).expect("the plugin is not shared");
    loaded.manifest.credential_delivery = PluginCredentialDelivery::Configuration;
    plugin
}

#[test]
fn bundled_plugin_reads_only_its_own_configured_credentials() {
    assert_configured_credentials(&configured(tests::load_static_hello_plugin()).0);
}

#[test]
fn dynamic_plugin_reads_only_its_own_configured_credentials() {
    assert_configured_credentials(&configured(tests::load_dynamic_hello_plugin()).0);
}
