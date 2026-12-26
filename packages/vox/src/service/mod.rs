//! Private, versioned local control IPC. No transcript or configuration crosses this boundary;
//! a failed status carries the runtime's own diagnostic, which contains neither.
//!
//! Linux uses an owner-only `$XDG_RUNTIME_DIR/vox` directory, which one service at a time
//! claims with a lock. Starting removes a socket only if nobody listens on it, as after a
//! killed service. There is no daemon launch, root-service mode, implicit retry, or
//! transport fallback.
use crate::config::Config;
use crate::contracts::{Action, Status};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
mod linux;

#[cfg(any(target_os = "linux", test))]
const VERSION: u32 = 1;
#[cfg(target_os = "linux")]
const MAX_FRAME: usize = 16 * 1024;
/// Clients whose latest mutation is remembered. Each `vox` command is a client of its own.
#[cfg(any(target_os = "linux", test))]
const MAX_CLIENTS: usize = 4096;

/// A mutation identity bound to one running service instance.
///
/// Obtain with [`operation_id`], retain before sending, and reuse only with the
/// same action after an ambiguous transport failure. Never generate a new ID to
/// retry a possibly delivered mutation. IDs from a restarted service are rejected.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OperationId {
    instance: String,
    client: String,
    sequence: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Status,
    Action { id: OperationId, action: Action },
    Shutdown { id: OperationId },
}

#[cfg(any(target_os = "linux", test))]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u32,
    command: Command,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    version: u32,
    instance: String,
    result: std::result::Result<Status, Failure>,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Failure {
    Version,
    Identity,
    Conflict,
    Expired,
    Busy,
    Cancelled,
    NothingToRetry,
    Backend,
}

#[cfg(target_os = "linux")]
impl Failure {
    fn into_error(self) -> Error {
        match self {
            Self::Busy => Error::Busy,
            Self::Cancelled => Error::Cancelled,
            Self::NothingToRetry => Error::NothingToRetry,
            Self::Version => Error::Unsupported("Vox IPC version mismatch".into()),
            Self::Identity => {
                Error::Connection("mutation identity does not match this service".into())
            }
            Self::Conflict => Error::Invalid("mutation ID was reused with another command".into()),
            Self::Expired => {
                Error::Invalid("mutation ID is older than the retained result; not retried".into())
            }
            Self::Backend => {
                Error::Backend("Vox runtime operation failed; consult local configuration".into())
            }
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn safe_result(result: Result<Status>) -> std::result::Result<Status, Failure> {
    result.map_err(|error| match error {
        Error::Busy => Failure::Busy,
        Error::Cancelled => Failure::Cancelled,
        Error::NothingToRetry => Failure::NothingToRetry,
        _ => Failure::Backend,
    })
}

#[cfg(any(target_os = "linux", test))]
trait Handler {
    fn action(&mut self, action: Action) -> Result<Status>;
    fn status(&self) -> Status;
    /// End all work. Cannot fail: nothing may keep the service from ending.
    fn shutdown(&mut self);
}

#[cfg(target_os = "linux")]
struct RuntimeHandler(crate::runtime::Handle);

#[cfg(target_os = "linux")]
impl Handler for RuntimeHandler {
    fn action(&mut self, action: Action) -> Result<Status> {
        self.0.action(action)
    }

    fn status(&self) -> Status {
        self.0.status()
    }

    fn shutdown(&mut self) {
        self.0.shutdown();
    }
}

#[cfg(any(target_os = "linux", test))]
struct Entry {
    sequence: u64,
    /// Number of the mutation among all of this service.
    mutation: u64,
    command: Command,
    result: std::result::Result<Status, Failure>,
}

#[cfg(any(target_os = "linux", test))]
struct Dispatcher<H> {
    handler: H,
    instance: String,
    clients: std::collections::BTreeMap<String, Entry>,
    mutations: u64,
    stopping: bool,
}

#[cfg(any(target_os = "linux", test))]
impl<H: Handler> Dispatcher<H> {
    const fn new(handler: H, instance: String) -> Self {
        Self {
            handler,
            instance,
            clients: std::collections::BTreeMap::new(),
            mutations: 0,
            stopping: false,
        }
    }

    fn dispatch(&mut self, request: &Request) -> Response {
        let result = if request.version == VERSION {
            match &request.command {
                Command::Status => Ok(self.handler.status()),
                Command::Action { id, .. } | Command::Shutdown { id } => {
                    self.mutate(id, &request.command)
                }
            }
        } else {
            Err(Failure::Version)
        };
        Response {
            version: VERSION,
            instance: self.instance.clone(),
            result,
        }
    }

    fn mutate(
        &mut self,
        id: &OperationId,
        command: &Command,
    ) -> std::result::Result<Status, Failure> {
        if id.instance != self.instance || !valid_token(&id.client) || id.sequence == 0 {
            return Err(Failure::Identity);
        }
        if let Some(entry) = self.clients.get(&id.client) {
            if id.sequence < entry.sequence {
                return Err(Failure::Expired);
            }
            if id.sequence == entry.sequence {
                return if entry.command == *command {
                    entry.result.clone()
                } else {
                    Err(Failure::Conflict)
                };
            }
        }
        let result = match command {
            Command::Action { action, .. } => safe_result(self.handler.action(*action)),
            Command::Shutdown { .. } => {
                self.handler.shutdown();
                self.stopping = true;
                Ok(self.handler.status())
            }
            Command::Status => unreachable!("only mutations enter deduplication"),
        };
        if !self.clients.contains_key(&id.client)
            && self.clients.len() >= MAX_CLIENTS
            && let Some(oldest) = self
                .clients
                .iter()
                .min_by_key(|(_, entry)| entry.mutation)
                .map(|(client, _)| client.clone())
        {
            self.clients.remove(&oldest);
        }
        self.mutations += 1;
        // The serialized server records even failed operations before replying.
        self.clients.insert(
            id.client.clone(),
            Entry {
                sequence: id.sequence,
                mutation: self.mutations,
                command: command.clone(),
                result: result.clone(),
            },
        );
        result
    }
}

#[cfg(any(target_os = "linux", test))]
fn valid_token(token: &str) -> bool {
    token.len() == 32 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Serve the standalone runtime in this process until an explicit shutdown, SIGTERM or
/// SIGINT.
///
/// Each of these cancels current work, removes the socket and returns `Ok`. The process
/// keeps ignoring the default action of both signals afterwards.
/// Model and adapter initialization failures do not end serving; they appear as a
/// failed status with the reason, and the next start tries again. `configuration` is read at
/// the start and for each new attempt. `report` receives what the user should learn, as in
/// [`runtime::spawn_with`](crate::runtime::spawn_with).
/// A killed process leaves its socket behind, which the next one replaces. The socket of a
/// running service is never replaced.
///
/// # Errors
/// Returns `Busy` if another service or Vox runtime of this user is running. Also fails
/// on invalid configuration, insecure/missing runtime directories, root execution,
/// something other than a socket in its place, unsupported platforms, signal handling
/// or runtime startup failure, or listener failure.
/// It never starts another process.
pub fn serve<C, R>(configuration: C, report: R) -> Result<()>
where
    C: FnMut() -> Result<Config> + Send + 'static,
    R: Fn(&str) + Send + Sync + 'static,
{
    #[cfg(target_os = "linux")]
    {
        linux::serve(configuration, report)
    }
    #[cfg(not(target_os = "linux"))]
    {
        drop((configuration, report));
        Err(unsupported())
    }
}

/// Send one action, once. Transport failure may mean it already executed.
///
/// # Errors
/// Returns transport, version, identity, local random-source, sequence-exhaustion,
/// unsupported-platform, or redacted runtime errors. For callers
/// requiring retry recovery, retain an [`OperationId`] and use [`action_with_id`].
pub fn action(action: Action) -> Result<Status> {
    action_with_id(operation_id()?, action)
}

/// Allocate a mutation ID for the current service without changing runtime state.
///
/// # Errors
/// Returns connection, ownership, timeout, framing, version, unsupported-platform,
/// local random-source, client-lock, or sequence-exhaustion errors.
pub fn operation_id() -> Result<OperationId> {
    #[cfg(target_os = "linux")]
    {
        linux::operation_id()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(unsupported())
    }
}

/// Submit or recover the latest mutation for this client and service instance.
///
/// The latest result is cached; older sequences are rejected without execution.
/// All IDs from one process share a client, so sending a newer one, including
/// through [`action`], expires older ones.
/// The service remembers a bounded number of clients and forgets the one that acted longest
/// ago. Recover an ambiguous mutation soon: it executes again once thousands of other clients
/// have acted since.
/// Restarted services reject old instance IDs. This is not durable exactly-once
/// delivery across service crashes.
///
/// # Errors
/// Returns transport, ownership, version, unsupported-platform, or redacted runtime
/// errors, or conflicting/old or foreign-instance IDs.
pub fn action_with_id(id: OperationId, action: Action) -> Result<Status> {
    exchange(Command::Action { id, action })
}

/// Obtain a state snapshot; callers may poll for status changes.
///
/// # Errors
/// Returns connection, ownership, timeout, framing, version, or unsupported-platform
/// errors.
pub fn status() -> Result<Status> {
    exchange(Command::Status)
}

/// Cancel current work and stop accepting connections. No process is spawned.
///
/// The service ends whatever state its runtime is in. Runtime shutdown does
/// not join a non-cooperative backend; such work may outlive this call.
/// The endpoint is removed only if it still refers to this server's socket.
///
/// # Errors
/// Returns transport, ownership, version, unsupported-platform, or mutation-identity
/// errors.
/// An ambiguous reply must not be retried with a fresh ID.
pub fn shutdown(id: OperationId) -> Result<Status> {
    exchange(Command::Shutdown { id })
}

fn exchange(command: Command) -> Result<Status> {
    #[cfg(target_os = "linux")]
    {
        linux::exchange(command)?
            .result
            .map_err(Failure::into_error)
    }
    #[cfg(not(target_os = "linux"))]
    {
        drop(command);
        Err(unsupported())
    }
}

#[cfg(not(target_os = "linux"))]
fn unsupported() -> Error {
    Error::Unsupported("Vox local IPC is currently supported only on Linux".into())
}

#[cfg(test)]
mod tests;
