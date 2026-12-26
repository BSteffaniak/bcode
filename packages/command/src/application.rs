//! Caller-bound typed command discovery, execution and cancellation.
//!
//! Plugin payload encoding is an implementation detail. Responses retain command-owned
//! effects; consumers manifest them natively without changing execution semantics.

use crate::{CommandList, InvokeCommandRequest, InvokeCommandResponse};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::path::PathBuf;

/// Secret-safe application routing or execution failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandApplicationFailure {
    /// Extensible machine-readable code; unknown codes are not success.
    pub code: String,
    /// Normalized public diagnostic.
    pub message: String,
}

/// Typed invocation with caller-scoped identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandInvocationRequest {
    /// Enabled plugin owning the command service.
    pub plugin_id: String,
    /// Unique identity within this caller connection; reuse is rejected by the owner.
    /// 1 to 256 bytes without control characters.
    ///
    /// `BcodeClient` opens a connection per invocation, so reusing a settled identity there
    /// runs the command again.
    pub invocation_id: String,
    /// Optional enabled-agent hint; not permission authority. With a session, it must name
    /// the session's selected agent.
    pub agent_id: Option<String>,
    /// The directory to run in, for an invocation without a session. It must be the client's
    /// own working directory; otherwise the daemon refuses the command rather than run it
    /// elsewhere. With a session the command runs in the session's directory.
    pub launch_root: Option<PathBuf>,
    /// Total execution deadline in milliseconds, between 1 and 900,000.
    /// Clients default to 30,000 and must explicitly opt in to longer operations.
    pub deadline_ms: u64,
    /// Existing command-owned input, including optional canonical session context.
    ///
    /// Of `context`, the daemon keeps only the session. Without one, a nonempty
    /// `working_directory` is held to the same rule as `launch_root`. `args` must match the
    /// arguments the command declares; see [`crate::arguments`]. The daemon rejects a
    /// `command_id` over 256 bytes, more than 1,024 `args`, or over 128 KiB of argument keys
    /// and values.
    pub command: InvokeCommandRequest,
}

/// Command invocation result, including explicit uncertainty when no settled owner response arrived.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandInvocationResult {
    /// Exact caller-scoped invocation identity.
    pub invocation_id: String,
    /// Observed result; `Unknown` is not a terminal execution outcome.
    pub outcome: CommandInvocationOutcome,
}

/// Observed command result, separating owner responses from transport uncertainty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "result", rename_all = "snake_case")]
pub enum CommandInvocationOutcome {
    /// Plugin returned a valid command response; `success` remains authoritative.
    Completed(InvokeCommandResponse),
    /// Host routing, request encoding or plugin execution failed, or the invocation was cancelled
    /// or its deadline expired before the command started.
    Failed(CommandApplicationFailure),
    /// No trustworthy settled owner response arrived. Effects may have committed.
    /// This does not establish cancellation, rollback, or safe replay.
    /// A response that is invalid or over 1 MiB is reported this way, as is a command that was
    /// cancelled or whose deadline expired after it started.
    Unknown(CommandApplicationFailure),
}

/// Cancellation acknowledgment; acceptance does not prove terminal cancellation or rollback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandCancellationAcknowledgment {
    /// Exact caller-scoped invocation identity.
    pub invocation_id: String,
    /// Whether the owner accepted the cancellation request for active work.
    pub accepted: bool,
}

/// Command operations supplied for a verified caller; no renderer or plugin-runtime access.
pub trait CommandApplication: Sync {
    /// List typed commands from one enabled command-service owner.
    /// # Errors
    /// Rejects unavailable services, invalid responses or plugin-owned failures.
    fn list_commands(
        &self,
        plugin_id: String,
    ) -> impl Future<Output = Result<CommandList, CommandApplicationFailure>> + Send;
    /// Execute through the existing invocation owner and report its result or explicit uncertainty.
    /// Dropping this future does not establish cancellation, rollback or safe replay.
    fn invoke_command(
        &self,
        request: CommandInvocationRequest,
    ) -> impl Future<Output = CommandInvocationResult> + Send;
    /// Request cancellation through the same caller's invocation owner.
    /// # Errors
    /// Rejects unavailable application access; false means no active matching invocation.
    fn cancel_command(
        &self,
        invocation_id: String,
    ) -> impl Future<Output = Result<CommandCancellationAcknowledgment, CommandApplicationFailure>> + Send;
}
