//! Opt-in, versioned CLI failure diagnostics without raw error text.
//!
//! Applies to returned CLI errors. Argument-parser early exits are outside this
//! contract. Classification never grants retry authority or implies no side effects.
use crate::CliError;

/// Command-line selection of the returned-error presentation contract.
#[derive(Debug, clap::Args)]
pub struct CliErrorOutputOptions {
    /// Emit secret-safe versioned JSON for returned errors (not argument-parser exits).
    #[arg(long, global = true)]
    pub(crate) json_errors: bool,
}

/// Secret-safe diagnostic envelope, independently versioned from IPC.
///
/// Schema v1 permits additive fixed codes without changing the envelope. Unknown
/// codes remain unclassified and confer no retry authority. Inspection categories
/// describe typed client failures, not verified collection or execution causes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct CliDiagnosticError {
    /// Exact supported diagnostic schema version.
    pub schema_version: u32,
    /// Normalized code; consumers must reject unknown versions/codes for retry.
    pub code: &'static str,
    /// Operation phase, not a claim about the underlying blocking cause.
    pub phase: &'static str,
    /// Fixed safe description; never includes provider, configuration or error payloads.
    pub message: &'static str,
}

impl CliDiagnosticError {
    /// Normalize a returned error without formatting its underlying payload.
    #[must_use]
    pub fn from_error(error: &CliError) -> Self {
        match error {
            CliError::ManagedAuth { operation, source } => {
                let mut diagnostic = Self::from_client(source);
                diagnostic.phase = operation.as_str();
                diagnostic
            }
            CliError::Client(error)
            | CliError::ChildSessionCreate { source: error, .. }
            | CliError::SessionListingInterrupted { source: error } => Self::from_client(error),
            CliError::DaemonStart(
                bcode_daemon_lifecycle::DaemonStartError::NotificationTimeout { .. },
            ) => Self::notification_timeout(),
            CliError::SessionSpawnNotAdmitted => Self::diagnostic(
                "session_spawn_not_admitted",
                "session_spawn",
                "Session spawn returned a failure or non-executable admission; inspect the complete JSON result before retrying.",
            ),
            CliError::PluginCommandNotApplied => Self::diagnostic(
                "plugin_command_not_applied",
                "plugin_command",
                "Plugin command or effect was unsuccessful; inspect the ordered effect outcomes and retained receipts before retrying.",
            ),
            CliError::InteractionResolutionNotApplied => Self::diagnostic(
                "interaction_resolution_not_applied",
                "interaction_resolution",
                "Permission or exchange resolution was not applied; inspect the exact receipt before retrying.",
            ),
            CliError::InteractionControllerNotApplied => Self::diagnostic(
                "interaction_controller_not_applied",
                "interaction_controller",
                "Semantic controller rejected input or returned cancellation; inspect the typed result and refresh before further input.",
            ),
            CliError::Signal(error) | CliError::ThemeIo(error) => Self::io(error.kind()),
            CliError::Json(_) => Self::diagnostic(
                "json_decode_failed",
                "decode",
                "JSON could not be decoded; check response compatibility and retained output.",
            ),
            CliError::Config(_) => Self::diagnostic(
                "configuration_failed",
                "configuration",
                "Configuration could not be resolved; validate the selected configuration without exposing credentials.",
            ),
            CliError::Session(_) | CliError::SessionDb(_) | CliError::SessionStore(_) => {
                Self::diagnostic(
                    "session_storage_failed",
                    "session_storage",
                    "Session storage operation failed; inspect session health through supported maintenance diagnostics before retrying.",
                )
            }
            CliError::InvalidArguments(_)
            | CliError::InvalidSessionHistoryRange
            | CliError::NewSessionWithCommand => Self::diagnostic(
                "invalid_arguments",
                "validation",
                "Invalid command arguments; consult command help.",
            ),
            _ => Self::diagnostic(
                "unclassified_cli_error",
                "operation",
                "This CLI error category has no normalized diagnostic yet; retain the operation and artifact identity. Its cause and side effects are unknown.",
            ),
        }
    }

    const fn notification_timeout() -> Self {
        Self::diagnostic(
            "daemon_readiness_notification_timeout",
            "startup",
            "Daemon readiness notification deadline elapsed; child readiness and execution lifetime are unknown. Inspect exact-artifact startup evidence before further action.",
        )
    }

    const fn diagnostic(code: &'static str, phase: &'static str, message: &'static str) -> Self {
        Self {
            schema_version: 1,
            code,
            phase,
            message,
        }
    }

    fn from_client(error: &bcode_client::ClientError) -> Self {
        use bcode_client::ClientError;
        match error {
            ClientError::DaemonStopped { .. } => Self::diagnostic(
                "daemon_stopped",
                "request",
                "The daemon stopped before answering; the request was not handled. Run it again.",
            ),
            ClientError::ConnectTimeout { .. } => Self::diagnostic(
                "connection_timeout",
                "connect",
                "Verified daemon connection timed out.",
            ),
            ClientError::RequestTimeout { .. } => Self::diagnostic(
                "request_timeout",
                "request",
                "Daemon request deadline elapsed; the operation may have committed. Inspect its outcome before retrying mutations.",
            ),
            ClientError::DaemonStartupTimeout { .. } => Self::diagnostic(
                "daemon_startup_timeout",
                "startup",
                "Daemon startup deadline elapsed; inspect matching-artifact startup coordination and startup reports.",
            ),
            ClientError::Transport(_) => Self::diagnostic(
                "ipc_transport_failed",
                "transport",
                "IPC transport failed; inspect the matching daemon endpoint and ownership. Delivery and operation outcome may be unknown.",
            ),
            ClientError::Codec(_) => Self::diagnostic(
                "ipc_decode_failed",
                "decode",
                "IPC response decoding failed; verify exact client/daemon artifact compatibility.",
            ),
            ClientError::DaemonStart(
                bcode_daemon_lifecycle::DaemonStartError::NotificationTimeout { .. },
            ) => Self::notification_timeout(),
            ClientError::DaemonStart(_) => Self::diagnostic(
                "daemon_start_failed",
                "startup",
                "Matching daemon startup failed; inspect startup reports, storage availability and startup coordination.",
            ),
            ClientError::Server { code, .. } => Self::application(code),
            ClientError::IncompatibleDaemon { .. } => Self::diagnostic(
                "daemon_incompatible",
                "handshake",
                "Daemon compatibility verification failed; use the exact target artifact and state location.",
            ),
            ClientError::Protocol(_) => Self::diagnostic(
                "ipc_protocol_failed",
                "protocol",
                "IPC protocol validation failed; inspect client/daemon compatibility and retained operation evidence.",
            ),
            ClientError::WorktreeCreate { .. } => Self::diagnostic(
                "worktree_create_failed",
                "worktree",
                "Worktree creation failed; creation may have partially committed. Inspect registered worktrees before retrying.",
            ),
            ClientError::UnexpectedResponse => Self::diagnostic(
                "unexpected_response",
                "decode",
                "Daemon returned an unexpected response payload; inspect protocol compatibility.",
            ),
            ClientError::UnexpectedEnvelope => Self::diagnostic(
                "unexpected_envelope",
                "decode",
                "Daemon returned an unexpected IPC envelope; inspect protocol compatibility.",
            ),
        }
    }

    fn terminal_ack(code: &str) -> Option<Self> {
        let code = match code {
            "managed_session_ack_invalid" => "managed_session_ack_invalid",
            "managed_session_ack_not_found" => "managed_session_ack_not_found",
            "managed_session_ack_stale" => "managed_session_ack_stale",
            "managed_session_ack_conflict" => "managed_session_ack_conflict",
            "managed_session_ack_capacity" => "managed_session_ack_capacity",
            "managed_session_ack_not_settled" => "managed_session_ack_not_settled",
            "managed_session_ack_terminal" => "managed_session_ack_terminal",
            _ => return None,
        };
        Some(Self::diagnostic(
            code,
            "auth_acknowledge",
            "Terminal authentication acknowledgment was rejected; readiness and replay authority are unchanged.",
        ))
    }

    fn managed_session(code: &str) -> Option<Self> {
        if let Some(diagnostic) = Self::terminal_ack(code) {
            return Some(diagnostic);
        }
        let (code, message) = match code {
            "managed_session_invalid" => (
                "managed_session_invalid",
                "Managed request or response is invalid.",
            ),
            "managed_session_storage_unavailable" => (
                "managed_session_storage_unavailable",
                "Canonical managed-session storage is unavailable; preserve existing evidence.",
            ),
            "managed_session_stale_owner" => (
                "managed_session_stale_owner",
                "Managed-session caller, namespace or ownership is stale; reinspect without replay.",
            ),
            "managed_session_conflict" => (
                "managed_session_conflict",
                "Managed-session request conflicts with retained state; do not substitute another request.",
            ),
            "managed_session_continue_issue_uncertain" => (
                "managed_session_continue_issue_uncertain",
                "The retained auth flow cannot issue continuation; reconcile without replay.",
            ),
            "managed_session_continue_delivery_uncertain" => (
                "managed_session_continue_delivery_uncertain",
                "Auth continuation delivery or acceptance is uncertain; do not replay.",
            ),
            "managed_session_uncertain" => (
                "managed_session_uncertain",
                "Managed-session effects are uncertain; reconcile without replay.",
            ),
            "managed_session_unavailable" => (
                "managed_session_unavailable",
                "Managed-session service is unavailable; this does not prove absence of effects.",
            ),
            "managed_session_deadline" => (
                "managed_session_deadline",
                "Managed-session deadline elapsed; reconcile effects before retrying.",
            ),
            "managed_session_unsupported" => (
                "managed_session_unsupported",
                "The selected managed-session operation is unsupported.",
            ),
            "managed_session_scope_mismatch" => (
                "managed_session_scope_mismatch",
                "Managed-session scope does not match the authenticated caller.",
            ),
            "managed_session_sensitive_transport_required" => (
                "managed_session_sensitive_transport_required",
                "Authentication requires the dedicated sensitive client transport.",
            ),
            _ => return None,
        };
        Some(Self::diagnostic(code, "managed_session", message))
    }

    fn application(code: &str) -> Self {
        if let Some(diagnostic) = Self::managed_session(code) {
            return diagnostic;
        }
        match code {
            "session_database_locked" => Self::diagnostic(
                "session_database_locked",
                "session_create",
                "Session database is locked; inspect verified ownership and resident connection lifecycle. Do not delete the WAL or substitute storage.",
            ),
            "session_parent_not_found" => Self::diagnostic(
                "session_parent_not_found",
                "session_create",
                "Canonical parent session was not found in the selected state location; reconcile its identity without substituting storage.",
            ),
            "session_storage_migration_required" => Self::diagnostic(
                "session_storage_migration_required",
                "session_create",
                "Session storage requires explicit migration before child creation; preserve the canonical data.",
            ),
            "session_create_failed" => Self::diagnostic(
                "session_create_failed",
                "session_create",
                "Session creation failed; verify parent session health and storage availability. Retain the child identity for exact reconciliation.",
            ),
            "session_children_unavailable" => Self::diagnostic(
                "session_children_unavailable",
                "session_discovery",
                "Child discovery is unavailable; inspect query coverage and parent session health. Missing results do not prove absence of children.",
            ),
            "session_not_found" => Self::diagnostic(
                "session_not_found",
                "session_lookup",
                "Session was not found in the selected state location; verify its canonical location and identity without substituting storage.",
            ),
            _ => Self::diagnostic(
                "unclassified_application_error",
                "application",
                "The application returned a code not recognized by this diagnostic contract; its cause and side effects remain unknown. Do not infer retry safety.",
            ),
        }
    }

    const fn io(kind: std::io::ErrorKind) -> Self {
        match kind {
            std::io::ErrorKind::PermissionDenied => Self::diagnostic(
                "io_permission_denied",
                "io",
                "Filesystem access was denied; verify permissions for the selected operation.",
            ),
            std::io::ErrorKind::NotFound => Self::diagnostic(
                "io_not_found",
                "io",
                "A required filesystem resource was not found; verify the selected operation's paths.",
            ),
            std::io::ErrorKind::StorageFull => Self::diagnostic(
                "io_storage_full",
                "io",
                "Storage is full; free space in the selected storage location before retrying. Partial effects require reconciliation.",
            ),
            _ => Self::diagnostic(
                "io_failed",
                "io",
                "An I/O operation failed; inspect storage availability and operation evidence. Raw I/O payloads are withheld because they may contain secrets.",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_timeout_is_distinct_and_secret_safe_for_both_cli_paths() {
        let timeout = || bcode_daemon_lifecycle::DaemonStartError::NotificationTimeout {
            log_path: "/private/SECRET_FIXTURE_MARKER".into(),
            recent_log: "SECRET_FIXTURE_MARKER still starting retry".into(),
        };
        for error in [
            CliError::DaemonStart(timeout()),
            CliError::Client(bcode_client::ClientError::DaemonStart(timeout())),
        ] {
            let diagnostic = CliDiagnosticError::from_error(&error);
            assert_eq!(diagnostic.code, "daemon_readiness_notification_timeout");
            assert_eq!(diagnostic.phase, "startup");
            assert!(
                diagnostic
                    .message
                    .contains("execution lifetime are unknown")
            );
            assert!(!diagnostic.message.contains("still starting"));
            assert!(
                !serde_json::to_string(&diagnostic)
                    .unwrap()
                    .contains("SECRET_FIXTURE_MARKER")
            );
        }
        let probe_timeout = CliError::Client(bcode_client::ClientError::DaemonStart(
            bcode_daemon_lifecycle::DaemonStartError::StartTimeout {
                log_path: "SECRET_FIXTURE_MARKER".into(),
                recent_log: "SECRET_FIXTURE_MARKER".into(),
            },
        ));
        assert_eq!(
            CliDiagnosticError::from_error(&probe_timeout).code,
            "daemon_start_failed"
        );
    }

    #[test]
    fn typed_connection_timeout_has_exact_normalized_contract() {
        let error = CliError::Client(bcode_client::ClientError::ConnectTimeout {
            timeout: std::time::Duration::from_secs(5),
        });
        assert_eq!(
            serde_json::to_value(CliDiagnosticError::from_error(&error)).unwrap(),
            serde_json::json!({"schema_version": 1, "code": "connection_timeout",
                "phase": "connect", "message": "Verified daemon connection timed out."})
        );
    }

    #[test]
    fn terminal_ack_categories_do_not_assert_readiness_or_expose_messages() {
        for code in [
            "managed_session_ack_invalid",
            "managed_session_ack_not_found",
            "managed_session_ack_stale",
            "managed_session_ack_conflict",
            "managed_session_ack_capacity",
            "managed_session_ack_not_settled",
            "managed_session_ack_terminal",
        ] {
            let error = CliError::ManagedAuth {
                operation: bcode_ipc::harness::ManagedSessionOperation::AuthAcknowledge,
                source: bcode_client::ClientError::Server {
                    code: code.into(),
                    message: "SECRET_FIXTURE_MARKER".into(),
                },
            };
            let diagnostic = CliDiagnosticError::from_error(&error);
            assert_eq!(diagnostic.code, code);
            assert_eq!(diagnostic.phase, "auth_acknowledge");
            assert!(
                !serde_json::to_string(&diagnostic)
                    .unwrap()
                    .contains("SECRET_FIXTURE_MARKER")
            );
        }
    }

    #[test]
    fn managed_auth_phase_preserves_code_without_sensitive_context() {
        for operation in [
            bcode_ipc::harness::ManagedSessionOperation::AuthPrepare,
            bcode_ipc::harness::ManagedSessionOperation::AuthReaped,
            bcode_ipc::harness::ManagedSessionOperation::AuthContinue,
            bcode_ipc::harness::ManagedSessionOperation::AuthAcknowledge,
        ] {
            let error = CliError::ManagedAuth {
                operation,
                source: bcode_client::ClientError::Server {
                    code: "managed_session_uncertain".into(),
                    message: "SECRET_FIXTURE_MARKER".into(),
                },
            };
            let diagnostic = CliDiagnosticError::from_error(&error);
            assert_eq!(diagnostic.code, "managed_session_uncertain");
            assert_eq!(diagnostic.phase, operation.as_str());
            assert!(
                !serde_json::to_string(&diagnostic)
                    .unwrap()
                    .contains("SECRET_FIXTURE_MARKER")
            );
            assert!(!error.to_string().contains("SECRET_FIXTURE_MARKER"));
        }
    }

    #[test]
    fn managed_server_codes_are_preserved_without_raw_messages() {
        for code in [
            "managed_session_invalid",
            "managed_session_storage_unavailable",
            "managed_session_stale_owner",
            "managed_session_conflict",
            "managed_session_uncertain",
            "managed_session_unavailable",
            "managed_session_deadline",
            "managed_session_unsupported",
            "managed_session_scope_mismatch",
            "managed_session_sensitive_transport_required",
        ] {
            let error = CliError::Client(bcode_client::ClientError::Server {
                code: code.into(),
                message: "SECRET_FIXTURE_MARKER".into(),
            });
            let diagnostic = CliDiagnosticError::from_error(&error);
            assert_eq!(diagnostic.code, code);
            assert_eq!(diagnostic.phase, "managed_session");
            assert!(
                !serde_json::to_string(&diagnostic)
                    .unwrap()
                    .contains("SECRET_FIXTURE_MARKER")
            );
        }
        let error = CliError::Client(bcode_client::ClientError::Server {
            code: "managed_session_SECRET_FIXTURE_MARKER".into(),
            message: "SECRET_FIXTURE_MARKER".into(),
        });
        let diagnostic = CliDiagnosticError::from_error(&error);
        assert_eq!(diagnostic.code, "unclassified_application_error");
        assert!(
            !serde_json::to_string(&diagnostic)
                .unwrap()
                .contains("SECRET_FIXTURE_MARKER")
        );
    }

    #[test]
    fn request_timeout_is_not_a_connection_timeout() {
        let error = CliError::Client(bcode_client::ClientError::RequestTimeout {
            timeout: std::time::Duration::from_secs(5),
        });
        assert_eq!(
            CliDiagnosticError::from_error(&error).code,
            "request_timeout"
        );
    }

    #[test]
    fn known_application_codes_are_actionable_without_echoing_payloads() {
        for code in [
            "workflow_unavailable",
            "session_create_failed",
            "session_database_locked",
            "session_parent_not_found",
            "session_storage_migration_required",
            "session_children_unavailable",
            "session_not_found",
        ] {
            let error = CliError::Client(bcode_client::ClientError::Server {
                code: code.into(),
                message: "SECRET_FIXTURE_MARKER".into(),
            });
            let diagnostic = CliDiagnosticError::from_error(&error);
            assert_eq!(diagnostic.code, code);
            assert!(
                !serde_json::to_string(&diagnostic)
                    .unwrap()
                    .contains("SECRET_FIXTURE_MARKER")
            );
        }
    }

    #[test]
    fn wrapped_child_errors_preserve_typed_connection_classification() {
        let error = CliError::ChildSessionCreate {
            child_id: bcode_session_models::SessionId::new(),
            parent_id: bcode_session_models::SessionId::new(),
            source: bcode_client::ClientError::RequestTimeout {
                timeout: std::time::Duration::from_secs(15),
            },
        };
        assert_eq!(
            CliDiagnosticError::from_error(&error).code,
            "request_timeout"
        );
    }

    #[test]
    fn storage_full_is_actionable_without_raw_path_disclosure() {
        let error = CliError::Signal(std::io::Error::from(std::io::ErrorKind::StorageFull));
        assert_eq!(
            CliDiagnosticError::from_error(&error).code,
            "io_storage_full"
        );
    }

    #[test]
    fn io_failure_is_secret_safe_and_not_a_connection_timeout() {
        let error = CliError::Signal(std::io::Error::other("SECRET_FIXTURE_MARKER"));
        let diagnostic = CliDiagnosticError::from_error(&error);
        assert_eq!(diagnostic.phase, "io");
        assert_eq!(diagnostic.code, "io_failed");
        assert!(
            !serde_json::to_string(&diagnostic)
                .unwrap()
                .contains("SECRET_FIXTURE_MARKER")
        );
    }
}
