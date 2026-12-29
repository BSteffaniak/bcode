//! What reaches other plugins: the daemon's client, or a process for each call where no daemon runs.
use bcode_client::{BcodeClient, DaemonAvailability};
use bcode_plugin_sdk::{ServiceError, ServiceRequest, ServiceResponse};
use bmux_plugin_sdk::TypedServiceEndpoint;
use serde::Deserialize;
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{io::AsyncWriteExt as _, process::Command, sync::Semaphore};

/// How long one request may take. A service may need minutes to make something.
const LIMIT: Duration = Duration::from_mins(10);
/// How long a process may take that only looks something up. Others wait for it.
const LOOK_LIMIT: Duration = Duration::from_mins(1);

/// How long a daemon that runs may take to say so.
const RUNNING_LIMIT: Duration = Duration::from_secs(5);
/// So many calls run at once in processes of their own. Each is a whole Bcode.
static AT_ONCE: Semaphore = Semaphore::const_new(4);

/// What answers calls.
enum Host {
    Daemon(Box<BcodeClient>),
    /// This Bcode, as a process that ends with its answer.
    Process(PathBuf),
}

/// What `bcode plugin invoke --json` prints. The payload is JSON as well.
#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    payload: Vec<u8>,
    error: Option<Failed>,
}

#[derive(Deserialize)]
struct Failed {
    code: String,
    message: String,
}

/// The enabled plugins, by what they serve.
pub struct Plugins {
    host: Host,
    /// Interfaces with the plugin that serves each.
    services: Vec<(String, String)>,
}

impl Plugins {
    /// # Errors
    /// Bcode's daemon does not answer.
    pub async fn read() -> Result<Self, String> {
        let client = BcodeClient::default_endpoint_without_runtime_context();
        let limit = client.request_timeout().max(LIMIT);
        let client = client.with_request_timeout(limit);
        let services = client
            .plugin_services()
            .await
            .map_err(|error| error.to_string())?;
        let services = services
            .into_iter()
            .map(|service| (service.interface_id, service.plugin_id));
        Ok(Self {
            services: services.collect(),
            host: Host::Daemon(Box::new(client)),
        })
    }

    /// For what the system runs in the background. It must not start the daemon that everybody uses:
    /// macOS would take that for a program of its own, without the user's permissions for the folders of
    /// their projects. So it uses one that runs, and otherwise a process of its own for each call.
    ///
    /// What plugins serve is not known then.
    ///
    /// # Errors
    /// The program of this Bcode is not known.
    pub async fn beside() -> Result<Self, String> {
        let host = if let Some(client) = running().await {
            let limit = client.request_timeout().max(LIMIT);
            Host::Daemon(Box::new(client.with_request_timeout(limit)))
        } else {
            Host::Process(crate::at::program()?)
        };
        Ok(Self {
            services: Vec::new(),
            host,
        })
    }

    /// Whether each call takes a process of its own.
    pub const fn are_apart(&self) -> bool {
        matches!(self.host, Host::Process(_))
    }

    /// The plugins that serve this interface.
    pub fn serving<'a>(&'a self, interface: &'a str) -> impl Iterator<Item = &'a str> {
        (self.services.iter())
            .filter(move |(served, _)| served == interface)
            .map(|(_, plugin)| &**plugin)
    }

    pub fn serves(&self, plugin_id: &str, interface: &str) -> bool {
        self.serving(interface).any(|plugin| plugin == plugin_id)
    }

    /// Call one operation of a plugin.
    ///
    /// # Errors
    /// What the plugin says.
    pub async fn call<E: TypedServiceEndpoint>(
        &self,
        plugin_id: &str,
        request: &E::Request,
    ) -> Result<E::Response, ServiceError> {
        self.call_within::<E>(plugin_id, request, LIMIT).await
    }

    /// Call one that only looks something up, so that it does not hold up others for long.
    ///
    /// # Errors
    /// What the plugin says.
    pub async fn look<E: TypedServiceEndpoint>(
        &self,
        plugin_id: &str,
        request: &E::Request,
    ) -> Result<E::Response, ServiceError> {
        self.call_within::<E>(plugin_id, request, LOOK_LIMIT).await
    }

    /// `limit` is that of a process of its own, from when it starts.
    async fn call_within<E: TypedServiceEndpoint>(
        &self,
        plugin_id: &str,
        request: &E::Request,
        limit: Duration,
    ) -> Result<E::Response, ServiceError> {
        let client = match &self.host {
            Host::Daemon(client) => client,
            Host::Process(program) => {
                let failed = |code, message| ServiceError { code, message };
                let unavailable = |error| failed("plugin_unavailable".to_owned(), error);
                let called = call_apart::<E>(program, plugin_id, request, limit).await;
                let answer = called.map_err(unavailable)?;
                return match answer.error {
                    Some(error) => Err(failed(error.code, error.message)),
                    None => serde_json::from_slice(&answer.payload)
                        .map_err(|error| unavailable(error.to_string())),
                };
            }
        };
        let invoke = async |request: ServiceRequest| {
            let response = client
                .invoke_plugin_service(
                    plugin_id.to_owned(),
                    request.interface_id,
                    request.operation,
                    request.payload,
                )
                .await;
            match response {
                Ok(response) => ServiceResponse {
                    payload: response.payload,
                    error: response.error.map(|error| ServiceError {
                        code: error.code,
                        message: error.message,
                    }),
                },
                Err(error) => ServiceResponse::error("daemon_unavailable", error.to_string()),
            }
        };
        bcode_plugin_sdk::call_endpoint::<E, _, _>(invoke, request).await
    }
}

/// The daemon, if it runs. Asking starts nothing.
async fn running() -> Option<BcodeClient> {
    let client = BcodeClient::default_endpoint_without_runtime_context()
        .with_daemon_availability(DaemonAvailability::RequireRunning);
    let runs = tokio::time::timeout(RUNNING_LIMIT, client.ping()).await;
    matches!(runs, Ok(Ok(()))).then_some(client)
}

/// Whether the daemon runs. Asking starts nothing.
pub async fn is_running() -> bool {
    running().await.is_some()
}

/// Call one operation in a process that ends with its answer. Waiting for others that run is not part
/// of its time.
async fn call_apart<E: TypedServiceEndpoint>(
    program: &std::path::Path,
    plugin_id: &str,
    request: &E::Request,
    limit: Duration,
) -> Result<Answer, String> {
    let request = serde_json::to_vec(request).map_err(|error| error.to_string())?;
    let _one = AT_ONCE.acquire().await.map_err(|error| error.to_string())?;
    let answered = answer_of::<E>(program, plugin_id, &request);
    let answered = tokio::time::timeout(limit, answered).await;
    answered.unwrap_or_else(|_| Err("the plugin did not answer".to_owned()))
}

async fn answer_of<E: TypedServiceEndpoint>(
    program: &std::path::Path,
    plugin_id: &str,
    request: &[u8],
) -> Result<Answer, String> {
    let mut child = Command::new(program)
        .args([
            "plugin",
            "invoke",
            "--json",
            "--payload-file",
            "-",
            plugin_id,
        ])
        .args([E::INTERFACE_ID.as_str(), E::OPERATION.as_str()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // An error is in the answer too.
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| error.to_string())?;
    if let Some(mut input) = child.stdin.take() {
        // One that ends early says why.
        let _ = input.write_all(request).await;
    }
    let output = child.wait_with_output().await;
    let output = output.map_err(|error| error.to_string())?;
    serde_json::from_slice(&output.stdout)
        .map_err(|_| format!("the plugin {plugin_id} could not be used"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use bcode_machine_models::{MachineRequest, MachineState, contract::client as machines};
    use std::os::unix::fs::PermissionsExt as _;

    #[tokio::test]
    async fn a_call_without_a_daemon_has_a_process_of_its_own() {
        let directory = tempfile::tempdir().expect("directory");
        let program = directory.path().join("bcode");
        let plugins = Plugins {
            host: Host::Process(program.clone()),
            services: Vec::new(),
        };
        let request = MachineRequest {
            id: "web".to_owned(),
        };
        let request = machines::GetRequest { request };
        let get = async |answer: &str| {
            let text = format!(
                "#!/bin/sh\necho \"$*\" >\"$0.words\"\ncat >\"$0.input\"\necho '{answer}'\n"
            );
            let new = directory.path().join("new");
            std::fs::write(&new, text).expect("program");
            std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).expect("mode");
            std::fs::rename(&new, &program).expect("program");
            let called = plugins.call::<machines::GetEndpoint>("a.plugin", &request);
            called.await.map_err(|error| error.message)
        };
        let machine = br#"{"id":"web","name":"web","state":"running"}"#;
        let answer =
            serde_json::json!({ "payload": machine.as_slice(), "error": null }).to_string();
        let machine = get(&answer).await.expect("machine");
        assert_eq!(machine.state, MachineState::Running);
        let read = |name: &str| std::fs::read_to_string(directory.path().join(name)).expect("read");
        assert_eq!(
            read("bcode.words"),
            "plugin invoke --json --payload-file - a.plugin machine-provider/v1 get\n"
        );
        assert_eq!(read("bcode.input"), r#"{"request":{"id":"web"}}"#);
        let failed = r#"{"payload":[],"error":{"code":"gone","message":"it is gone"}}"#;
        assert_eq!(get(failed).await, Err("it is gone".to_owned()));
        let error = get("").await.expect_err("nothing");
        assert!(error.contains("a.plugin"), "{error}");

        // The time begins when it runs, not while it waits for others.
        let text =
            format!("#!/bin/sh\nif [ -e \"$0.hangs\" ]; then exec sleep 60; fi\necho '{answer}'\n");
        std::fs::write(&program, text).expect("program");
        let look =
            |limit| plugins.call_within::<machines::GetEndpoint>("a.plugin", &request, limit);
        let others = AT_ONCE.acquire_many(4).await.expect("all");
        let free = async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            drop(others);
        };
        let (looked, ()) = tokio::join!(look(Duration::from_secs(2)), free);
        assert!(looked.is_ok(), "{looked:?}");
        std::fs::write(directory.path().join("bcode.hangs"), "").expect("hangs");
        let error = look(Duration::from_millis(200))
            .await
            .expect_err("it hangs");
        assert!(error.message.contains("did not answer"), "{error:?}");
        assert_eq!(AT_ONCE.available_permits(), 4, "others go on");
    }
}

/// Text from a plugin, a service or a machine must not control this terminal.
pub fn printable(text: &str) -> String {
    text.trim()
        .replace(|one: char| one.is_control() && one != '\n', " ")
}
