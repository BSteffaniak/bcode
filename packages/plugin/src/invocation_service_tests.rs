//! The asynchronous services of one invocation, called by a bundled and a packaged plugin.
use super::*;
use bcode_hello_plugin::contract::{self, client};
use bcode_plugin_sdk::definition::invocation_services::{Artifact, Exchange, HostAnswer};
use bcode_plugin_sdk::{
    InvocationHost, NestedCall, SensitiveCredential, ServiceCancellation, ServiceOutcome,
    read_admission,
};
use bcode_tool::admission::read_admission::client::SelectEndpoint;
use bcode_tool::{ToolArtifactWriteResolution, ToolExchangeResolution};
use bmux_plugin_sdk::TypedServiceEndpoint;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use tokio::sync::oneshot;

const SECRET: &str = "granted-secret";
const PROMPT: Duration = Duration::from_secs(5);

/// A host that answers every exchange alike, lets every path be read, stores every artifact, and has
/// no input and no other service.
pub struct TestHost {
    answer: Mutex<ExchangeAnswer>,
    exchanges: Mutex<Vec<(String, String)>>,
    artifacts: Mutex<Vec<(String, usize)>>,
}

enum ExchangeAnswer {
    Now(serde_json::Value),
    /// Tells that it was asked, then waits for the answer.
    Later(
        std::sync::mpsc::Sender<()>,
        Option<oneshot::Receiver<serde_json::Value>>,
    ),
}

impl TestHost {
    fn new(answer: ExchangeAnswer) -> Self {
        Self {
            answer: Mutex::new(answer),
            exchanges: Mutex::default(),
            artifacts: Mutex::default(),
        }
    }

    pub fn answering(payload: serde_json::Value) -> Self {
        Self::new(ExchangeAnswer::Now(payload))
    }

    /// A host whose first exchange waits: when it is asked, and where its answer goes.
    pub fn waiting() -> (
        Self,
        std::sync::mpsc::Receiver<()>,
        oneshot::Sender<serde_json::Value>,
    ) {
        let (asked, was_asked) = std::sync::mpsc::channel();
        let (answer, answered) = oneshot::channel();
        let host = Self::new(ExchangeAnswer::Later(asked, Some(answered)));
        (host, was_asked, answer)
    }

    /// The identity and schema of every exchange asked.
    pub fn exchanges(&self) -> Vec<(String, String)> {
        self.exchanges.lock().expect("exchanges").clone()
    }

    /// The identity and size of every artifact stored.
    pub fn artifacts(&self) -> Vec<(String, usize)> {
        self.artifacts.lock().expect("artifacts").clone()
    }
}

impl InvocationHost for TestHost {
    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        let answer = if call.names::<SelectEndpoint>() {
            read_admission::requested(&call).map_or_else(
                |refusal| refusal,
                |paths| read_admission::answer(paths.len(), Some(vec![true; paths.len()])),
            )
        } else {
            ServiceOutcome::Unsupported
        };
        Box::pin(std::future::ready(answer))
    }

    fn write_artifact(&self, artifact: Artifact) -> HostAnswer<ToolArtifactWriteResolution> {
        let byte_len = artifact.content.len();
        self.artifacts
            .lock()
            .expect("artifacts")
            .push((artifact.artifact_id.clone(), byte_len));
        Box::pin(async move {
            tokio::task::yield_now().await;
            ToolArtifactWriteResolution::Written {
                artifact_id: artifact.artifact_id,
                byte_len: byte_len as u64,
                reference: serde_json::json!({"stored": true}),
            }
        })
    }

    fn exchange(&self, exchange: Exchange) -> HostAnswer<ToolExchangeResolution> {
        self.exchanges
            .lock()
            .expect("exchanges")
            .push((exchange.exchange_id, exchange.schema));
        let answer = match &mut *self.answer.lock().expect("answer") {
            ExchangeAnswer::Now(payload) => Ok(payload.clone()),
            ExchangeAnswer::Later(asked, answer) => {
                asked.send(()).expect("the test waits");
                Err(answer.take().expect("one exchange"))
            }
        };
        Box::pin(async move {
            let payload = match answer {
                Ok(payload) => payload,
                Err(answer) => match answer.await {
                    Ok(payload) => payload,
                    Err(_) => return ToolExchangeResolution::ConsumerDetached,
                },
            };
            ToolExchangeResolution::Responded { payload }
        })
    }
}

/// Call an operation, named by interface and operation, of an invocation that `host` serves.
pub fn invoke_with_host(
    plugin: &LoadedPlugin,
    (interface, operation): (&str, &str),
    payload: Vec<u8>,
    host: Arc<dyn InvocationHost>,
    cancellation: &ServiceCancellation,
) -> Result<ServiceResponse, PluginLoadError> {
    plugin.invoke_service_with_config(
        &plugin.config,
        shared_invocation_host::HostAuthority {
            host: Some(host),
            ..Default::default()
        },
        interface,
        operation,
        payload,
        None,
        |_| {},
        cancellation,
    )
}

/// Call one operation of the hello example in an invocation that `host` serves.
fn call_hosted<E: TypedServiceEndpoint>(
    plugin: &LoadedPlugin,
    request: &E::Request,
    host: Arc<dyn InvocationHost>,
    cancellation: &ServiceCancellation,
) -> E::Response {
    let response = invoke_with_host(
        plugin,
        (contract::INTERFACE_ID_STR, E::OPERATION.as_str()),
        bcode_plugin_sdk::endpoint_request_payload::<E>(request).expect("request encodes"),
        host,
        cancellation,
    )
    .expect("the invocation settles");
    decode_endpoint_service_response::<E>(&response).expect("a typed answer")
}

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
    let authority = shared_invocation_host::HostAuthority {
        credentials,
        ..Default::default()
    };
    let response = plugin
        .invoke_service_with_config(
            config,
            authority,
            contract::INTERFACE_ID_STR,
            E::OPERATION,
            bcode_plugin_sdk::endpoint_request_payload::<E>(request).expect("request encodes"),
            None,
            |event| events.push(event),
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

fn assert_cancellation_after_dispatch_ends_the_call(plugin: &LoadedPlugin, within: Duration) {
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
    assert!(begun.elapsed() < within);
    assert!(
        dropped.load(Ordering::SeqCst),
        "the host's work ends with the call"
    );
}

/// Calls of one plugin that end at one cancellation leave the plugin usable.
fn assert_calls_cancelled_together_leave_the_plugin_usable(plugin: &LoadedPlugin) {
    const CALLS: usize = 16;
    let (started, waiting) = std::sync::mpsc::channel();
    let resolver: SensitiveCredentialResolver = Arc::new(move |_, _| {
        let started = started.clone();
        Box::pin(async move {
            started.send(()).expect("the test waits");
            std::future::pending().await
        })
    });
    let cancellation = ServiceCancellation::default();
    let request = client::ReadCredentialsRequest { count: 1 };
    std::thread::scope(|scope| {
        let reads: Vec<_> = (0..CALLS)
            .map(|_| {
                scope.spawn(|| {
                    call::<client::ReadCredentialsEndpoint>(
                        plugin,
                        &request,
                        &resolver,
                        &cancellation,
                    )
                })
            })
            .collect();
        for _ in 0..CALLS {
            waiting.recv().expect("the host was asked by every call");
        }
        cancellation.cancel();
        for read in reads {
            assert_eq!(read.join().expect("the call returns"), [false]);
        }
    });
    assert_eq!(plugin.shared_failure_details(), Vec::<String>::new());
    let (resolver, _) = granting();
    let live = ServiceCancellation::default();
    let delivered = call::<client::ReadCredentialsEndpoint>(plugin, &request, &resolver, &live);
    assert_eq!(delivered, [true]);
    plugin
        .deactivate()
        .expect("no call is left that unloading waits for");
}

/// Hold back the cancellation of a call for longer than the host waits without a warning,
/// first its answer and then its turn. The call is still cancelled and acknowledged.
fn assert_a_late_cancellation_still_ends_the_call(plugin: &LoadedPlugin) {
    // Far more than needed, so that a busy machine does not fail it.
    const LATE: Duration = Duration::from_mins(1);
    let LoadedPluginBackend::SharedNative(native) = &plugin.backend else {
        panic!("the plugin is a dynamic library");
    };
    let failing_starts = native.failing_control_starts();
    // No worker runs yet. None can be started for 2.5 s, so the plugin answers late.
    failing_starts.store(25, Ordering::SeqCst);
    assert_cancellation_after_dispatch_ends_the_call(plugin, LATE);
    assert_eq!(failing_starts.load(Ordering::SeqCst), 0);

    let turn = native.hold_control();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(CANCELLATION_BUDGET + Duration::from_millis(500));
            drop(turn);
        });
        assert_cancellation_after_dispatch_ends_the_call(plugin, LATE);
    });
    assert_eq!(plugin.shared_failure_details(), Vec::<String>::new());
    plugin
        .deactivate()
        .expect("no call is left that unloading waits for");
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

/// An artifact arrives whole however many calls carry it, and never above the bound.
fn assert_artifacts_are_joined_and_bounded(plugin: &LoadedPlugin) {
    let host = Arc::new(TestHost::answering(serde_json::Value::Null));
    let store = |byte_len: usize| {
        call_hosted::<client::StoreArtifactEndpoint>(
            plugin,
            &client::StoreArtifactRequest {
                byte_len: byte_len as u64,
            },
            Arc::clone(&host) as Arc<dyn InvocationHost>,
            &ServiceCancellation::default(),
        )
    };
    let most = bcode_plugin_sdk::definition::invocation_services::MAX_ARTIFACT_BYTES;
    for byte_len in [0, 1_500_000, most] {
        assert_eq!(
            store(byte_len),
            serde_json::json!({
                "status": "written",
                "artifact_id": "hello-artifact",
                "byte_len": byte_len,
                "reference": {"stored": true},
            })
        );
    }
    assert_eq!(
        store(most + 1),
        serde_json::json!({"status": "too_large", "max_bytes": most})
    );
    let stored = |byte_len| ("hello-artifact".to_owned(), byte_len);
    assert_eq!(
        host.artifacts(),
        [stored(0), stored(1_500_000), stored(most)]
    );
}

/// An invocation nobody hosts has nobody to ask and nowhere to store anything.
fn assert_an_invocation_without_a_host_is_told_so(plugin: &LoadedPlugin) {
    let live = ServiceCancellation::default();
    let asked = call_with::<client::AskHostEndpoint>(plugin, &plugin.config, &(), None, &live);
    assert_eq!(
        asked,
        serde_json::json!({"status": "no_compatible_consumer"})
    );
    let request = client::StoreArtifactRequest { byte_len: 1 };
    let stored =
        call_with::<client::StoreArtifactEndpoint>(plugin, &plugin.config, &request, None, &live);
    assert_eq!(stored["status"], "failed");
    assert_eq!(stored["code"], "unsupported");
}

/// Cancellation ends a wait for an answer that never comes.
fn assert_cancellation_ends_an_exchange(plugin: &LoadedPlugin) {
    let (host, asked, answer) = TestHost::waiting();
    let cancellation = ServiceCancellation::default();
    let outcome = std::thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            call_hosted::<client::AskHostEndpoint>(plugin, &(), Arc::new(host), &cancellation)
        });
        asked.recv_timeout(PROMPT).expect("the host was asked");
        cancellation.cancel();
        waiting.join().expect("the call returns")
    });
    assert_eq!(outcome, serde_json::json!({"status": "cancelled"}));
    assert!(answer.is_closed(), "the host's work ends with the call");
}

/// Two live invocations of one plugin each reach their own host only.
fn assert_live_invocations_do_not_share_a_host(plugin: &LoadedPlugin) {
    let (first, asked, answer) = TestHost::waiting();
    let first = Arc::new(first);
    let live = ServiceCancellation::default();
    let outcome = std::thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            let host = Arc::clone(&first) as Arc<dyn InvocationHost>;
            call_hosted::<client::AskHostEndpoint>(plugin, &(), host, &live)
        });
        asked.recv_timeout(PROMPT).expect("the first host is asked");
        let second = Arc::new(TestHost::answering(serde_json::json!("second")));
        let host = Arc::clone(&second) as Arc<dyn InvocationHost>;
        let outcome = call_hosted::<client::AskHostEndpoint>(plugin, &(), Arc::clone(&host), &live);
        assert_eq!(outcome["payload"], "second");
        let request = client::StoreArtifactRequest { byte_len: 3 };
        call_hosted::<client::StoreArtifactEndpoint>(plugin, &request, host, &live);
        assert_eq!(second.artifacts().len(), 1);
        assert_eq!(second.exchanges().len(), 1);
        answer
            .send(serde_json::json!("first"))
            .expect("the first exchange is still open");
        waiting.join().expect("the call returns")
    });
    assert_eq!(outcome["payload"], "first");
    assert_eq!(first.artifacts(), []);
    assert_eq!(first.exchanges().len(), 1);
}

/// A host with one typed service, `echo`, which answers as `answer` says.
pub struct Echo {
    answer: Box<dyn Fn(String) -> HostAnswer<ServiceOutcome> + Send + Sync>,
    asked: AtomicUsize,
}

impl Echo {
    pub fn new(
        answer: impl Fn(String) -> HostAnswer<ServiceOutcome> + Send + Sync + 'static,
    ) -> Self {
        Self {
            answer: Box::new(answer),
            asked: AtomicUsize::new(0),
        }
    }

    /// How often it was asked.
    pub fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }

    /// Answers with `prefix` before the message.
    pub fn prefixing(prefix: &'static str) -> Self {
        Self::new(move |message| {
            Box::pin(async move {
                tokio::task::yield_now().await;
                ServiceOutcome::answer::<client::EchoEndpoint>(&format!("{prefix}{message}"))
            })
        })
    }
}

impl InvocationHost for Echo {
    fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let request = call.read::<client::EchoEndpoint>().expect("an echo");
        (self.answer)(request.message)
    }
}

fn call_service_of(
    plugin: &LoadedPlugin,
    host: &Arc<Echo>,
    message: String,
    cancellation: &ServiceCancellation,
) -> serde_json::Value {
    call_hosted::<client::CallTypedServiceEndpoint>(
        plugin,
        &client::CallTypedServiceRequest { message, times: 1 },
        Arc::clone(host) as Arc<dyn InvocationHost>,
        cancellation,
    )
}

/// A typed service answers with its response, its refusal or that there is none, within the
/// bounds of a call.
fn assert_typed_services_are_checked_and_bounded(plugin: &LoadedPlugin) {
    let live = ServiceCancellation::default();
    let ask = |host: Echo, message: String| {
        let host = Arc::new(host);
        let answer = call_service_of(plugin, &host, message, &live);
        (answer, host.asked())
    };
    let (answer, asked) = ask(Echo::prefixing("host "), "hello".to_owned());
    assert_eq!(
        (answer, asked),
        (serde_json::json!({"answer": "host hello"}), 1)
    );
    for (outcome, error) in [
        (
            ServiceOutcome::failed("no_echo", "it is quiet"),
            "it is quiet (no_echo)",
        ),
        (
            ServiceOutcome::Unsupported,
            "the host does not offer this service",
        ),
        (ServiceOutcome::Cancelled, "the call was cancelled"),
        (
            ServiceOutcome::Responded {
                response: vec![0; 1024 * 1024],
            },
            "the answer has 1048576 bytes, more than 1047552 (response_too_large)",
        ),
    ] {
        let host = Echo::new(move |_| Box::pin(std::future::ready(outcome.clone())));
        assert_eq!(
            ask(host, "hello".to_owned()),
            (serde_json::json!({"error": error}), 1)
        );
    }
    // Another operation's or a broken response is no answer.
    let broken = Echo::new(|_| {
        Box::pin(std::future::ready(ServiceOutcome::Responded {
            response: b"broken".to_vec(),
        }))
    });
    assert!(ask(broken, "hello".to_owned()).0["error"].is_string());
    // A request above the bound does not reach the host.
    let host = Arc::new(Echo::prefixing(""));
    let answer = call_hosted::<client::CallTypedServiceEndpoint>(
        plugin,
        &client::CallTypedServiceRequest {
            message: "x".repeat(1024),
            times: 1024,
        },
        Arc::clone(&host) as Arc<dyn InvocationHost>,
        &live,
    );
    assert!(answer["error"].is_string());
    assert_eq!(host.asked(), 0);
    // An invocation nobody hosts has no typed services.
    let answer = call_with::<client::CallTypedServiceEndpoint>(
        plugin,
        &plugin.config,
        &client::CallTypedServiceRequest {
            message: "hello".to_owned(),
            times: 1,
        },
        None,
        &live,
    );
    assert_eq!(
        answer,
        serde_json::json!({"error": "the host does not offer this service"})
    );
}

/// Two live invocations each reach their own service, and cancelling one ends its work alone.
fn assert_a_cancelled_service_call_ends_alone(plugin: &LoadedPlugin) {
    let (asked, was_asked) = std::sync::mpsc::channel();
    let (held, released) = oneshot::channel::<()>();
    let held = Mutex::new(Some(held));
    let waiting = Arc::new(Echo::new(move |_| {
        let held = held.lock().expect("held").take().expect("one call");
        asked.send(()).expect("the test waits");
        Box::pin(async move {
            let _held = held;
            std::future::pending().await
        })
    }));
    let cancellation = ServiceCancellation::default();
    let live = ServiceCancellation::default();
    let answer = std::thread::scope(|scope| {
        let call =
            scope.spawn(|| call_service_of(plugin, &waiting, "waits".to_owned(), &cancellation));
        was_asked.recv_timeout(PROMPT).expect("the host is asked");
        let other = Arc::new(Echo::prefixing("other "));
        assert_eq!(
            call_service_of(plugin, &other, "hello".to_owned(), &live),
            serde_json::json!({"answer": "other hello"})
        );
        cancellation.cancel();
        call.join().expect("the call returns")
    });
    assert_eq!(
        answer,
        serde_json::json!({"error": "the call was cancelled"})
    );
    assert!(
        released.blocking_recv().is_err(),
        "the host's work ends with the call"
    );
}

fn assert_invocation_services(plugin: &LoadedPlugin) {
    assert_typed_services_are_checked_and_bounded(plugin);
    assert_a_cancelled_service_call_ends_alone(plugin);
    assert_artifacts_are_joined_and_bounded(plugin);
    assert_an_invocation_without_a_host_is_told_so(plugin);
    assert_cancellation_ends_an_exchange(plugin);
    assert_live_invocations_do_not_share_a_host(plugin);
    assert_reads_are_admitted_and_bounded(plugin);
    assert_cancellation_before_dispatch_reaches_no_host(plugin);
    assert_cancellation_after_dispatch_ends_the_call(plugin, PROMPT);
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

#[test]
fn bundled_plugin_survives_calls_cancelled_together() {
    assert_calls_cancelled_together_leave_the_plugin_usable(&tests::load_static_hello_plugin().0);
}

#[test]
fn dynamic_plugin_survives_calls_cancelled_together() {
    assert_calls_cancelled_together_leave_the_plugin_usable(&tests::load_dynamic_hello_plugin().0);
}

#[test]
fn dynamic_plugin_survives_a_late_cancellation() {
    assert_a_late_cancellation_still_ends_the_call(&tests::load_dynamic_hello_plugin().0);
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

/// `load`'s plugin, activated by a host with progress limits of its own, reads those.
fn assert_progress_limits_of_the_host(
    load: fn(ResolvedPluginConfig) -> tests::ActivatedNativeTestPlugin,
) {
    let limits = bcode_plugin_sdk::TransientProgressLimits {
        max_encoded_bytes: 12_345,
        min_interval_ms: 678,
    };
    assert_ne!(limits, bcode_plugin_sdk::TransientProgressLimits::default());
    let mut config = crate::shared_instance_tests::fixture_config("example.hello");
    let activation = config.shared_activation.as_mut().expect("activation");
    activation.progress_limits = limits;
    let read = load(config)
        .0
        .invoke_endpoint::<client::ProgressLimitsEndpoint>(&())
        .expect("the plugin reads its limits");
    assert_eq!(
        read,
        serde_json::json!({"max_encoded_bytes": 12_345, "min_interval_ms": 678})
    );
}

#[test]
fn bundled_plugin_reads_the_progress_limits_of_its_host() {
    assert_progress_limits_of_the_host(tests::load_static_hello_plugin_with);
}

#[test]
fn dynamic_plugin_reads_the_progress_limits_of_its_host() {
    assert_progress_limits_of_the_host(tests::load_dynamic_hello_plugin_with);
}
