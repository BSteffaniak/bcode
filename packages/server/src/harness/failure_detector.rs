//! Host-side failure detection over normalized managed-harness observations.
//!
//! Harnessed agents run most of their work with native tools whose results reach Bcode as
//! `HarnessObservation`s rather than host-dispatched tool invocations. This detector watches
//! committed observation pages, structured adapter failure signals, native policy denials, and
//! transport/approval delivery failures and emits bounded, secret-safe [`HostFailure`] facts to
//! `host-failure-observer/v1`:
//!
//! * connection and permission-stream failures between Bcode and the harness
//!   (`HostFailureKind::HarnessConnectionFailed`);
//! * repeated permission refusals of the same tool or normalized command within one session
//!   (`HostFailureKind::RepeatedPermissionRefusal`).
//!
//! Ordinary tool failures (such as a failing test run, a missing file, a POSIX `EACCES` error,
//! or command output quoting failure phrases) are ignored. Command keys are restricted to an
//! explicit allowlist of known safe program/subcommand pairs with a generic fallback (`command`)
//! for unknown or dynamic commands so positional arguments can never enter durable feedback.
//! Transport release for a broken permission stream requires corroborated evidence (either a
//! host-side approval delivery failure or at least two distinct adapter-signaled
//! `PermissionStreamClosed` tool failures in the same generation).

use crate::host_failure_observers::{HostFailureObservers, fact};
use bcode_harness_models::{
    HarnessApprovalInput, HarnessFailureSignal, HarnessInteraction, HarnessInteractionKind,
    HarnessNativeCall, HarnessNativeVerdict, HarnessNativeVerdictKind, HarnessObservation,
    HarnessObservationKind,
};
use bcode_plugin::PluginRuntimeHost;
use bcode_plugin_sdk::host_failure::HostFailureKind;
use bcode_session_models::SessionId;
use bcode_session_models::external_harness::{HostApprovalAuthority, HostApprovalDecision};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Refusals of the same tool or normalized command within one session before filing a fact.
pub const REPEATED_PERMISSION_REFUSAL_THRESHOLD: u32 = 3;
/// Distinct adapter-signaled `PermissionStreamClosed` tool failures required in one generation
/// to corroborate transport release without a direct host-side delivery failure.
const STREAM_CLOSE_CORROBORATION_THRESHOLD: usize = 2;
/// Maximum sessions retained in detector memory before the oldest is evicted.
const MAX_TRACKED_SESSIONS: usize = 1_024;
/// Maximum recent tool invocations remembered per session for correlating `ToolResult`.
const MAX_RECENT_TOOLS_PER_SESSION: usize = 256;
/// Maximum distinct refusal subjects tracked per session.
const MAX_REFUSAL_KEYS_PER_SESSION: usize = 128;
/// Maximum host denial decision IDs or signaled tool IDs remembered per session for deduplication.
const MAX_SEEN_DECISIONS_PER_SESSION: usize = 256;
/// Maximum distinct closed-stream tool IDs tracked for corroboration per generation.
const MAX_CLOSED_TOOL_IDS_PER_GENERATION: usize = 32;
/// Maximum length of a single-line native refusal fallback error.
const MAX_NATIVE_REFUSAL_BYTES: usize = 512;
/// Generic fallback command key for unknown, dynamic, or unparseable commands.
const GENERIC_COMMAND_KEY: &str = "command";

/// Known-safe CLI tools paired with their known-safe public subcommands.
///
/// Any subcommand not listed here is dropped (keeping only the known program name) so positional
/// arguments can never enter durable feedback.
const KNOWN_SAFE_SUBCOMMANDS: &[(&str, &[&str])] = &[
    (
        "git",
        &[
            "add",
            "am",
            "apply",
            "bisect",
            "blame",
            "branch",
            "checkout",
            "cherry-pick",
            "clean",
            "clone",
            "commit",
            "config",
            "describe",
            "diff",
            "fetch",
            "grep",
            "init",
            "log",
            "merge",
            "mv",
            "pull",
            "push",
            "rebase",
            "reflog",
            "remote",
            "reset",
            "restore",
            "rev-list",
            "rev-parse",
            "revert",
            "rm",
            "show",
            "stash",
            "status",
            "submodule",
            "switch",
            "tag",
            "worktree",
        ],
    ),
    (
        "cargo",
        &[
            "add",
            "audit",
            "bench",
            "build",
            "check",
            "clean",
            "clippy",
            "doc",
            "fetch",
            "fix",
            "fmt",
            "init",
            "install",
            "metadata",
            "new",
            "nextest",
            "package",
            "publish",
            "remove",
            "run",
            "search",
            "test",
            "tree",
            "uninstall",
            "update",
            "vendor",
            "verify-project",
        ],
    ),
    (
        "gh",
        &[
            "api",
            "auth",
            "browse",
            "cache",
            "codespace",
            "extension",
            "gist",
            "issue",
            "label",
            "org",
            "pr",
            "project",
            "release",
            "repo",
            "ruleset",
            "run",
            "search",
            "secret",
            "ssh-key",
            "status",
            "variable",
            "workflow",
        ],
    ),
    (
        "npm",
        &[
            "add",
            "audit",
            "build",
            "ci",
            "clean",
            "dev",
            "exec",
            "format",
            "init",
            "install",
            "lint",
            "list",
            "outdated",
            "pack",
            "publish",
            "remove",
            "run",
            "start",
            "test",
            "typecheck",
            "uninstall",
            "update",
            "upgrade",
        ],
    ),
    (
        "pnpm",
        &[
            "add",
            "audit",
            "build",
            "ci",
            "clean",
            "dev",
            "exec",
            "format",
            "init",
            "install",
            "lint",
            "list",
            "outdated",
            "pack",
            "publish",
            "remove",
            "run",
            "start",
            "test",
            "typecheck",
            "uninstall",
            "update",
            "upgrade",
        ],
    ),
    (
        "yarn",
        &[
            "add",
            "audit",
            "build",
            "clean",
            "dev",
            "exec",
            "format",
            "init",
            "install",
            "lint",
            "list",
            "pack",
            "publish",
            "remove",
            "run",
            "start",
            "test",
            "typecheck",
            "upgrade",
        ],
    ),
    (
        "bun",
        &[
            "add", "build", "create", "dev", "init", "install", "pm", "remove", "run", "test",
            "update", "upgrade", "x",
        ],
    ),
    (
        "docker",
        &[
            "attach",
            "build",
            "compose",
            "container",
            "cp",
            "create",
            "exec",
            "image",
            "images",
            "inspect",
            "kill",
            "logs",
            "network",
            "ps",
            "pull",
            "push",
            "restart",
            "rm",
            "rmi",
            "run",
            "start",
            "stats",
            "stop",
            "system",
            "tag",
            "top",
            "volume",
        ],
    ),
    (
        "podman",
        &[
            "attach",
            "build",
            "compose",
            "container",
            "cp",
            "create",
            "exec",
            "image",
            "images",
            "inspect",
            "kill",
            "logs",
            "network",
            "ps",
            "pull",
            "push",
            "restart",
            "rm",
            "rmi",
            "run",
            "start",
            "stats",
            "stop",
            "system",
            "tag",
            "top",
            "volume",
        ],
    ),
    (
        "kubectl",
        &[
            "apply",
            "attach",
            "config",
            "cp",
            "create",
            "delete",
            "describe",
            "diff",
            "edit",
            "exec",
            "explain",
            "get",
            "label",
            "logs",
            "patch",
            "port-forward",
            "replace",
            "rollout",
            "run",
            "scale",
            "top",
            "wait",
        ],
    ),
    (
        "systemctl",
        &[
            "cat",
            "daemon-reload",
            "disable",
            "enable",
            "is-active",
            "is-enabled",
            "list-units",
            "reload",
            "restart",
            "show",
            "start",
            "status",
            "stop",
        ],
    ),
    (
        "pip",
        &[
            "check",
            "freeze",
            "install",
            "list",
            "show",
            "uninstall",
            "wheel",
        ],
    ),
    (
        "pip3",
        &[
            "check",
            "freeze",
            "install",
            "list",
            "show",
            "uninstall",
            "wheel",
        ],
    ),
    (
        "uv",
        &[
            "add", "build", "init", "lock", "pip", "remove", "run", "sync", "tool", "venv",
        ],
    ),
    (
        "poetry",
        &[
            "add", "build", "check", "init", "install", "lock", "remove", "run", "show", "update",
        ],
    ),
    (
        "go",
        &[
            "build", "clean", "doc", "env", "fmt", "generate", "get", "install", "list", "mod",
            "run", "test", "tool", "version", "vet",
        ],
    ),
    (
        "rustup",
        &[
            "check",
            "component",
            "default",
            "doc",
            "override",
            "run",
            "self",
            "show",
            "target",
            "toolchain",
            "update",
            "which",
        ],
    ),
    (
        "bcode",
        &[
            "attach", "check", "config", "daemon", "doctor", "feedback", "init", "list", "logs",
            "machines", "plugin", "plugins", "reindex", "repair", "run", "server", "session",
            "sessions", "start", "status", "stop", "version",
        ],
    ),
    (
        "bmux",
        &[
            "attach", "check", "config", "daemon", "doctor", "init", "list", "logs", "plugin",
            "plugins", "run", "server", "session", "sessions", "start", "status", "stop",
            "version",
        ],
    ),
];

/// Standalone known-safe public program names whose positional arguments are never retained.
const KNOWN_SAFE_PROGRAMS: &[&str] = &[
    "awk", "bash", "cat", "chmod", "chown", "cmake", "cp", "curl", "cut", "date", "df", "diff",
    "dig", "du", "echo", "env", "fd", "file", "find", "grep", "gzip", "head", "jq", "kill",
    "killall", "less", "ln", "ls", "make", "mkdir", "mv", "nc", "ninja", "node", "npx", "patch",
    "perl", "pkill", "printf", "ps", "pwd", "python", "python3", "readlink", "rg", "rm", "rmdir",
    "rsync", "ruby", "rustc", "rustfmt", "scp", "sed", "sh", "sleep", "sort", "ssh", "stat",
    "sudo", "tail", "tar", "tee", "touch", "tr", "tree", "uname", "uniq", "unzip", "wc", "wget",
    "which", "xargs", "zip", "zsh",
];

/// Normalized, secret-safe identity of a tool call (tool name plus optional allowlisted command).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ToolSubject {
    tool_name: String,
    command_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BrokenPermissionStream {
    plugin_id: String,
    generation: u64,
    closed_tool_ids: BTreeSet<String>,
    corroborated: bool,
}

#[derive(Debug, Default)]
struct SessionState {
    recent_tools: BTreeMap<String, ToolSubject>,
    recent_tool_order: VecDeque<String>,
    refusal_counts: BTreeMap<ToolSubject, u32>,
    pending_host_echoes: BTreeMap<ToolSubject, u32>,
    seen_decisions: BTreeSet<String>,
    seen_decision_order: VecDeque<String>,
    broken_permission_stream: Option<BrokenPermissionStream>,
}

impl SessionState {
    fn remember_tool(&mut self, native_tool_id: String, subject: ToolSubject) {
        if !self.recent_tools.contains_key(&native_tool_id) {
            if self.recent_tool_order.len() >= MAX_RECENT_TOOLS_PER_SESSION
                && let Some(oldest) = self.recent_tool_order.pop_front()
            {
                self.recent_tools.remove(&oldest);
            }
            self.recent_tool_order.push_back(native_tool_id.clone());
        }
        self.recent_tools.insert(native_tool_id, subject);
    }

    fn mark_decision_seen(&mut self, decision_id: String) -> bool {
        if self.seen_decisions.contains(&decision_id) {
            return false;
        }
        if self.seen_decision_order.len() >= MAX_SEEN_DECISIONS_PER_SESSION
            && let Some(oldest) = self.seen_decision_order.pop_front()
        {
            self.seen_decisions.remove(&oldest);
        }
        self.seen_decisions.insert(decision_id.clone());
        self.seen_decision_order.push_back(decision_id);
        true
    }

    fn record_refusal(&mut self, subject: &ToolSubject, from_host: bool) -> Option<u32> {
        if !from_host
            && let Some(echoes) = self.pending_host_echoes.get_mut(subject)
            && *echoes > 0
        {
            *echoes -= 1;
            if *echoes == 0 {
                self.pending_host_echoes.remove(subject);
            }
            return None;
        }
        if !self.refusal_counts.contains_key(subject)
            && self.refusal_counts.len() >= MAX_REFUSAL_KEYS_PER_SESSION
        {
            return None;
        }
        let count = self.refusal_counts.entry(subject.clone()).or_default();
        *count = count.saturating_add(1);
        let updated = *count;
        if from_host {
            let echoes = self.pending_host_echoes.entry(subject.clone()).or_default();
            *echoes = echoes.saturating_add(1);
        }
        Some(updated)
    }
}

#[derive(Debug, Default)]
struct DetectorState {
    sessions: BTreeMap<SessionId, SessionState>,
    session_order: VecDeque<SessionId>,
}

impl DetectorState {
    fn session_mut(&mut self, session_id: SessionId) -> &mut SessionState {
        if !self.sessions.contains_key(&session_id) {
            if self.session_order.len() >= MAX_TRACKED_SESSIONS
                && let Some(oldest) = self.session_order.pop_front()
            {
                self.sessions.remove(&oldest);
            }
            self.session_order.push_back(session_id);
        }
        self.sessions.entry(session_id).or_default()
    }
}

/// Daemon-lifetime detector for failures observed in managed harness sessions.
#[derive(Debug, Default)]
pub struct HarnessFailureDetector {
    state: Mutex<DetectorState>,
}

impl HarnessFailureDetector {
    fn lock(&self) -> MutexGuard<'_, DetectorState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Inspect one committed observation page and its host approval decisions, reporting any
    /// detected connection failure or repeated permission refusal. Returns whether the session's
    /// broken permission stream state changed (so callers can refresh activity).
    #[allow(clippy::too_many_arguments)]
    pub fn observe_page(
        &self,
        plugins: &PluginRuntimeHost,
        observers: &HostFailureObservers,
        session_id: SessionId,
        generation: u64,
        plugin_id: &str,
        observations: &[HarnessObservation],
        approval_inputs: &[HarnessApprovalInput],
        host_decisions: &[HostApprovalDecision],
    ) -> bool {
        let mut facts = Vec::new();
        let session_str = session_id.to_string();

        let stream_changed = {
            let mut state = self.lock();
            let session = state.session_mut(session_id);
            let changed = observe_observations(
                session,
                &session_str,
                generation,
                plugin_id,
                observations,
                &mut facts,
            );
            observe_host_decisions(
                session,
                &session_str,
                plugin_id,
                observations,
                approval_inputs,
                host_decisions,
                &mut facts,
            );
            drop(state);
            changed
        };

        for failure in &facts {
            observers.report(plugins, failure);
        }
        stream_changed
    }

    /// Inspect host `PreToolUse` / native-call verdicts and record policy denials.
    pub fn observe_native_verdicts(
        &self,
        plugins: &PluginRuntimeHost,
        observers: &HostFailureObservers,
        session_id: SessionId,
        plugin_id: &str,
        calls: &[HarnessNativeCall],
        verdicts: &[HarnessNativeVerdict],
    ) {
        let mut facts = Vec::new();
        let session_str = session_id.to_string();

        {
            let mut state = self.lock();
            let session = state.session_mut(session_id);
            for verdict in verdicts {
                if verdict.decision != HarnessNativeVerdictKind::Deny {
                    continue;
                }
                if !session.mark_decision_seen(format!("hook:{}", verdict.call_id)) {
                    continue;
                }
                let Some(call) = calls.iter().find(|call| call.call_id == verdict.call_id) else {
                    continue;
                };
                let parsed = serde_json::from_str::<Value>(&call.input_json).ok();
                let subject = tool_subject(&call.tool_name, parsed.as_ref());
                if session
                    .record_refusal(&subject, true)
                    .is_some_and(|count| count >= REPEATED_PERMISSION_REFUSAL_THRESHOLD)
                {
                    facts.push(repeated_refusal_fact(&session_str, plugin_id, &subject));
                }
            }
            drop(state);
        }

        for failure in &facts {
            observers.report(plugins, failure);
        }
    }

    /// Report a host-side harness connection or permission-delivery failure.
    pub fn report_connection_failure(
        plugins: &PluginRuntimeHost,
        observers: &HostFailureObservers,
        session_id: SessionId,
        plugin_id: Option<&str>,
        failure_class: &str,
    ) {
        observers.report(
            plugins,
            &fact(
                HostFailureKind::HarnessConnectionFailed,
                Some(session_id.to_string()),
                None,
                plugin_id,
                failure_class,
            ),
        );
    }

    /// Mark a session's permission stream as broken and corroborated for `generation` (for
    /// example when delivering a host approval decision fails on the transport). Returns whether
    /// the state changed.
    pub fn mark_permission_stream_broken(
        &self,
        session_id: SessionId,
        plugin_id: &str,
        generation: u64,
    ) -> bool {
        let mut state = self.lock();
        let changed = record_permission_stream_broken(
            state.session_mut(session_id),
            plugin_id,
            generation,
            None,
            true,
        );
        drop(state);
        changed
    }

    /// Whether `session_id` at `generation` has a corroborated broken permission stream awaiting
    /// transport release and resume.
    #[must_use]
    pub fn needs_permission_stream_repair(&self, session_id: SessionId, generation: u64) -> bool {
        self.lock()
            .sessions
            .get(&session_id)
            .and_then(|session| session.broken_permission_stream.as_ref())
            .is_some_and(|broken| broken.generation == generation && broken.corroborated)
    }

    /// Clear broken permission stream state once the transport of `generation` (or an older one)
    /// has been released or closed. Returns whether anything was cleared.
    pub fn clear_broken_permission_stream(&self, session_id: SessionId, generation: u64) -> bool {
        let mut state = self.lock();
        let cleared = state.sessions.get_mut(&session_id).is_some_and(|session| {
            if session
                .broken_permission_stream
                .as_ref()
                .is_some_and(|broken| broken.generation <= generation)
            {
                session.broken_permission_stream = None;
                true
            } else {
                false
            }
        });
        drop(state);
        cleared
    }

    /// Session-visible issue text when `session_id` has an active broken permission stream.
    pub fn permission_stream_issue(&self, session_id: SessionId) -> Option<String> {
        let plugin_id = {
            let state = self.lock();
            let plugin_id = state
                .sessions
                .get(&session_id)?
                .broken_permission_stream
                .as_ref()?
                .plugin_id
                .clone();
            drop(state);
            plugin_id
        };
        Some(format!(
            "{session_id}: the permission stream for {plugin_id} closed; tool calls needing \
             permission cannot be answered until the session reopens"
        ))
    }
}

fn observe_observations(
    session: &mut SessionState,
    session_str: &str,
    generation: u64,
    plugin_id: &str,
    observations: &[HarnessObservation],
    facts: &mut Vec<bcode_plugin_sdk::host_failure::HostFailure>,
) -> bool {
    let mut stream_changed = false;

    // Pass 1: remember tool inputs so subsequent structured signals and results in the same page
    // can resolve their tool/command subject regardless of observation order.
    for observation in observations {
        if let HarnessObservationKind::Tool {
            native_tool_id,
            name,
            input_json,
            ..
        } = &observation.kind
        {
            let parsed = input_json
                .as_deref()
                .and_then(|json| serde_json::from_str::<Value>(json).ok());
            let subject = tool_subject(name, parsed.as_ref());
            session.remember_tool(native_tool_id.clone(), subject);
        }
    }

    // Pass 2: consume structured adapter failure signals and diagnostics first so any paired
    // ToolResult for the same native_tool_id is deduplicated.
    for observation in observations {
        if let Some(signal) = HarnessFailureSignal::from_observation(&observation.kind) {
            match signal {
                HarnessFailureSignal::PermissionStreamClosed { native_tool_id } => {
                    stream_changed |= record_permission_stream_broken(
                        session,
                        plugin_id,
                        generation,
                        Some(native_tool_id),
                        false,
                    );
                    facts.push(fact(
                        HostFailureKind::HarnessConnectionFailed,
                        Some(session_str.to_owned()),
                        None,
                        Some(plugin_id),
                        "permission_stream_closed",
                    ));
                }
                HarnessFailureSignal::ToolPermissionRefused { native_tool_id } => {
                    record_native_tool_refusal(
                        session,
                        session_str,
                        plugin_id,
                        &native_tool_id,
                        facts,
                    );
                }
            }
            continue;
        }
        if let HarnessObservationKind::Diagnostic { code, .. } = &observation.kind {
            if code == "permission_stream_closed" {
                stream_changed |=
                    record_permission_stream_broken(session, plugin_id, generation, None, false);
                facts.push(fact(
                    HostFailureKind::HarnessConnectionFailed,
                    Some(session_str.to_owned()),
                    None,
                    Some(plugin_id),
                    "permission_stream_closed",
                ));
            } else if matches!(
                code.as_str(),
                "native_output_backlog" | "native_protocol_error" | "native_session_mismatch"
            ) {
                facts.push(fact(
                    HostFailureKind::HarnessConnectionFailed,
                    Some(session_str.to_owned()),
                    None,
                    Some(plugin_id),
                    code,
                ));
            }
        }
    }

    // Pass 3: tightly-constrained fallback only for legacy adapters that do not emit structured
    // `HarnessFailureSignal::ToolPermissionRefused` observations. Signal-capable adapters
    // distinguish executed tool failures from pre-execution refusals directly on the raw frame.
    if !uses_structured_refusal_signals(plugin_id) {
        for observation in observations {
            if let HarnessObservationKind::ToolResult {
                native_tool_id,
                output,
                is_error: true,
                ..
            } = &observation.kind
                && is_permission_refusal(output)
            {
                record_native_tool_refusal(session, session_str, plugin_id, native_tool_id, facts);
            }
        }
    }

    stream_changed
}

/// Whether `plugin_id` inspects raw native tool frames and emits structured
/// `HarnessFailureSignal::ToolPermissionRefused` observations directly, so the host must never
/// classify ordinary executed `ToolResult` output from that adapter as a permission refusal.
fn uses_structured_refusal_signals(plugin_id: &str) -> bool {
    matches!(plugin_id, "bcode.claude-code" | "bcode.codex-harness")
}

fn record_native_tool_refusal(
    session: &mut SessionState,
    session_str: &str,
    plugin_id: &str,
    native_tool_id: &str,
    facts: &mut Vec<bcode_plugin_sdk::host_failure::HostFailure>,
) {
    if !session.mark_decision_seen(format!("tool_refusal:{native_tool_id}")) {
        return;
    }
    let subject = session
        .recent_tools
        .get(native_tool_id)
        .cloned()
        .unwrap_or_else(|| ToolSubject {
            tool_name: "native_tool".into(),
            command_key: None,
        });
    if session
        .record_refusal(&subject, false)
        .is_some_and(|count| count >= REPEATED_PERMISSION_REFUSAL_THRESHOLD)
    {
        facts.push(repeated_refusal_fact(session_str, plugin_id, &subject));
    }
}

fn observe_host_decisions(
    session: &mut SessionState,
    session_str: &str,
    plugin_id: &str,
    observations: &[HarnessObservation],
    approval_inputs: &[HarnessApprovalInput],
    host_decisions: &[HostApprovalDecision],
    facts: &mut Vec<bcode_plugin_sdk::host_failure::HostFailure>,
) {
    for decision in host_decisions {
        if decision.approved || decision.decided_by != HostApprovalAuthority::AgentPolicy {
            continue;
        }
        if !session.mark_decision_seen(format!("approval:{}", decision.request_id)) {
            continue;
        }
        let interaction = observations.iter().find_map(|obs| {
            let HarnessObservationKind::Interaction { interaction } = &obs.kind else {
                return None;
            };
            (interaction.kind == HarnessInteractionKind::Approval
                && interaction.request_id == decision.request_id)
                .then_some(interaction)
        });
        let Some(interaction) = interaction else {
            continue;
        };
        let subject = interaction_subject(interaction, approval_inputs);
        if session
            .record_refusal(&subject, true)
            .is_some_and(|count| count >= REPEATED_PERMISSION_REFUSAL_THRESHOLD)
        {
            facts.push(repeated_refusal_fact(session_str, plugin_id, &subject));
        }
    }
}

fn record_permission_stream_broken(
    session: &mut SessionState,
    plugin_id: &str,
    generation: u64,
    closed_tool_id: Option<String>,
    host_corroborated: bool,
) -> bool {
    let replace = session
        .broken_permission_stream
        .as_ref()
        .is_none_or(|existing| {
            existing.generation != generation || existing.plugin_id != plugin_id
        });
    let mut changed = replace;
    if replace {
        session.broken_permission_stream = Some(BrokenPermissionStream {
            plugin_id: plugin_id.to_owned(),
            generation,
            closed_tool_ids: BTreeSet::new(),
            corroborated: false,
        });
    }
    let Some(broken) = session.broken_permission_stream.as_mut() else {
        return changed;
    };
    if let Some(tool_id) = closed_tool_id
        && broken.closed_tool_ids.len() < MAX_CLOSED_TOOL_IDS_PER_GENERATION
    {
        broken.closed_tool_ids.insert(tool_id);
    }
    let corroborated =
        host_corroborated || broken.closed_tool_ids.len() >= STREAM_CLOSE_CORROBORATION_THRESHOLD;
    if corroborated && !broken.corroborated {
        broken.corroborated = true;
        changed = true;
    }
    changed
}

fn repeated_refusal_fact(
    session_id: &str,
    plugin_id: &str,
    subject: &ToolSubject,
) -> bcode_plugin_sdk::host_failure::HostFailure {
    let failure_class = subject
        .command_key
        .as_deref()
        .unwrap_or("permission_refused");
    fact(
        HostFailureKind::RepeatedPermissionRefusal,
        Some(session_id.to_owned()),
        Some(&subject.tool_name),
        Some(plugin_id),
        failure_class,
    )
}

fn interaction_subject(
    interaction: &HarnessInteraction,
    approval_inputs: &[HarnessApprovalInput],
) -> ToolSubject {
    let input = approval_inputs
        .iter()
        .find(|item| item.request_id == interaction.request_id)
        .map(|item| item.input_json.as_str())
        .or(interaction.input_preview.as_deref())
        .and_then(|json| serde_json::from_str::<Value>(json).ok());
    let name = interaction.tool_name.as_deref().unwrap_or("native_tool");
    tool_subject(name, input.as_ref())
}

fn tool_subject(tool_name: &str, input: Option<&Value>) -> ToolSubject {
    let normalized_tool = tool_name.trim().to_ascii_lowercase();
    let tool_name = if normalized_tool.is_empty() {
        "native_tool".to_owned()
    } else {
        normalized_tool
    };
    let command_key = input
        .and_then(|value| {
            value
                .get("command")
                .or_else(|| value.get("cmd"))
                .and_then(Value::as_str)
        })
        .and_then(normalize_command_key);
    ToolSubject {
        tool_name,
        command_key,
    }
}

/// Extract a strictly allowlisted, secret-safe command key.
///
/// Only known public programs and known `(program, subcommand)` pairs are emitted; any positional
/// argument not in the subcommand allowlist is discarded, and any unknown, dynamic, or unparseable
/// command collapses to the generic fallback `"command"`.
fn normalize_command_key(command: &str) -> Option<String> {
    if command.trim().is_empty() {
        return None;
    }
    let request =
        bcode_shell_command_analysis_models::ShellAnalysisRequest::posix(command.to_owned());
    let Ok(analysis) = bcode_shell_command_analysis::analyze(&request) else {
        return Some(GENERIC_COMMAND_KEY.to_owned());
    };
    let Some(cmd) = analysis.commands.first() else {
        return Some(GENERIC_COMMAND_KEY.to_owned());
    };
    let mut words = std::iter::once(&cmd.executable).chain(&cmd.arguments);
    let first_static = loop {
        match words.next()? {
            bcode_shell_command_analysis_models::ShellWord::Static { value, .. } => {
                if matches!(
                    value.as_str(),
                    "env" | "command" | "nohup" | "nice" | "time"
                ) || is_env_assignment(value)
                {
                    continue;
                }
                break value.as_str();
            }
            bcode_shell_command_analysis_models::ShellWord::Dynamic { .. } => {
                return Some(GENERIC_COMMAND_KEY.to_owned());
            }
        }
    };
    let program = first_static
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(first_static)
        .trim()
        .to_ascii_lowercase();
    if let Some((safe_program, allowed_subcommands)) = KNOWN_SAFE_SUBCOMMANDS
        .iter()
        .find(|(known, _)| *known == program)
    {
        let subcommand = words.next().and_then(|word| match word {
            bcode_shell_command_analysis_models::ShellWord::Static { value, .. } => {
                let candidate = value.trim().to_ascii_lowercase();
                allowed_subcommands
                    .iter()
                    .find(|allowed| **allowed == candidate)
                    .copied()
            }
            bcode_shell_command_analysis_models::ShellWord::Dynamic { .. } => None,
        });
        return Some(subcommand.map_or_else(
            || (*safe_program).to_owned(),
            |sub| format!("{safe_program}_{sub}"),
        ));
    }
    if KNOWN_SAFE_PROGRAMS.contains(&program.as_str()) {
        return Some(program);
    }
    Some(GENERIC_COMMAND_KEY.to_owned())
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Whether `output` matches a single-line, anchored, unambiguous native harness/Bcode
/// permission-refusal envelope (for legacy adapters without structured refusal signals; never
/// matching multi-line command output, quoted assertion failures, generic `"Declined"`, or
/// application-level `"Approval denied ..."` messages).
#[must_use]
pub fn is_permission_refusal(output: &str) -> bool {
    let trimmed = output.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_NATIVE_REFUSAL_BYTES
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("error:")
        .map_or(lower.as_str(), str::trim_start);
    (rest.starts_with("permission to use ")
        && (rest.contains("has been denied")
            || rest.contains("has been auto-denied")
            || rest.contains("was denied")))
        || rest.starts_with("the conversation's agent permission rules do not allow")
        || rest.starts_with("refused, and nothing was started:")
        || rest.starts_with("hook pretooluse denied")
        || (rest.starts_with("pretooluse hook ")
            && (rest.contains("denied") || rest.contains("blocked")))
        || rest.starts_with("this tool has been disallowed")
        || rest.starts_with("the user doesn't want to proceed with this tool use")
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_harness_models::HarnessCompleteness;

    #[test]
    fn command_normalization_uses_allowlist_and_never_retains_positional_secrets() {
        assert_eq!(
            normalize_command_key("git push origin main").as_deref(),
            Some("git_push")
        );
        assert_eq!(
            normalize_command_key("git push --force origin feat").as_deref(),
            Some("git_push")
        );
        assert_eq!(
            normalize_command_key("/usr/bin/git push origin main").as_deref(),
            Some("git_push")
        );
        assert_eq!(
            normalize_command_key("FOO=secret_token git push origin main").as_deref(),
            Some("git_push")
        );
        assert_eq!(
            normalize_command_key("cargo test -- --nocapture").as_deref(),
            Some("cargo_test")
        );
        assert_eq!(
            normalize_command_key("rm -rf /tmp/sensitive-path").as_deref(),
            Some("rm")
        );
        assert_eq!(
            normalize_command_key("curl -H 'Authorization: Bearer secret' https://api.example.com")
                .as_deref(),
            Some("curl")
        );
        assert_eq!(
            normalize_command_key("python3 script.py --token=abc").as_deref(),
            Some("python3")
        );
        // Positional arguments to known standalone programs or unknown subcommands must never leak.
        assert_eq!(
            normalize_command_key("echo ExamplePrivateValue").as_deref(),
            Some("echo")
        );
        assert_eq!(
            normalize_command_key("git ExamplePrivateValue").as_deref(),
            Some("git")
        );
        // Unknown or dynamic programs collapse to the generic fallback.
        assert_eq!(
            normalize_command_key("./ExamplePrivateTool ExamplePrivateValue").as_deref(),
            Some("command")
        );
        assert_eq!(
            normalize_command_key("ExamplePrivateCli secretarg").as_deref(),
            Some("command")
        );
        assert_eq!(
            normalize_command_key("$DYNAMIC_CMD ExamplePrivateValue").as_deref(),
            Some("command")
        );
        assert_eq!(normalize_command_key("   "), None);
    }

    #[test]
    fn refusal_fallback_requires_exact_single_line_native_envelope() {
        assert!(is_permission_refusal(
            "Permission to use Bash with command `git push` has been denied."
        ));
        assert!(is_permission_refusal(
            "the conversation's agent permission rules do not allow it"
        ));
        assert!(is_permission_refusal(
            "refused, and nothing was started: `git push` is not allowed by the agent rule"
        ));
        assert!(is_permission_refusal(
            "Hook PreToolUse denied: `rm` is not allowed by the agent rule `rm *`"
        ));

        // Ordinary failures, quoted refusal text, multi-line test output, and bare "Declined"
        // must never match the fallback classifier.
        for ordinary in [
            "Declined",
            "Error: Approval denied by invoice service",
            "Approval rejected by upstream gateway",
            "test result: FAILED. 12 passed; 1 failed; 0 ignored",
            "assertion failed: Permission to use Bash has been denied.",
            "Exit code 1\nPermission to use Bash has been denied.",
            "Tool permission request failed: AbortError: Stream closed",
            "Error: ENOENT: no such file or directory, open '/workspace/missing.rs'",
            "File does not exist: /workspace/missing.rs",
            "cat: /etc/shadow: Permission denied",
            "error[E0425]: cannot find value `foo` in this scope",
        ] {
            assert!(!is_permission_refusal(ordinary), "{ordinary}");
        }
    }

    #[test]
    fn broken_permission_stream_requires_corroboration_for_repair() {
        let detector = HarnessFailureDetector::default();
        let session = SessionId::new();
        assert!(detector.permission_stream_issue(session).is_none());
        assert!(!detector.needs_permission_stream_repair(session, 1));

        // Single adapter signal surfaces the issue but does not yet authorize transport release.
        assert!(record_permission_stream_broken(
            detector.lock().session_mut(session),
            "bcode.claude-code",
            1,
            Some("toolu_1".into()),
            false,
        ));
        assert!(detector.permission_stream_issue(session).is_some());
        assert!(!detector.needs_permission_stream_repair(session, 1));

        // A second distinct closed-stream tool failure corroborates closure and authorizes repair.
        assert!(record_permission_stream_broken(
            detector.lock().session_mut(session),
            "bcode.claude-code",
            1,
            Some("toolu_2".into()),
            false,
        ));
        assert!(detector.needs_permission_stream_repair(session, 1));
        assert!(!detector.needs_permission_stream_repair(session, 2));

        assert!(detector.clear_broken_permission_stream(session, 1));
        assert!(!detector.needs_permission_stream_repair(session, 1));
        assert!(detector.permission_stream_issue(session).is_none());

        // Host-side delivery failure immediately corroborates closure for transport release.
        assert!(detector.mark_permission_stream_broken(session, "bcode.claude-code", 2));
        assert!(detector.needs_permission_stream_repair(session, 2));
    }

    #[test]
    fn host_denial_echo_in_tool_result_is_not_double_counted() {
        let mut state = SessionState::default();
        let subject = tool_subject("Bash", Some(&serde_json::json!({"command": "git push"})));

        // Two host denials, each followed by a ToolResult echo -> total count is 2, below 3.
        for _ in 0..2 {
            assert!(state.record_refusal(&subject, true).is_some());
            assert_eq!(state.record_refusal(&subject, false), None);
        }
        assert_eq!(state.refusal_counts.get(&subject), Some(&2));

        // Third host denial reaches threshold 3.
        assert_eq!(state.record_refusal(&subject, true), Some(3));
    }

    #[test]
    fn observe_page_tracks_tool_call_inputs_for_later_tool_result() {
        let session = SessionId::new();
        let mut state = SessionState::default();
        let obs = HarnessObservation {
            observation_id: "obs-1".into(),
            session_id: session.to_string(),
            generation: 1,
            native_correlations: Vec::new(),
            completeness: HarnessCompleteness::Complete,
            kind: HarnessObservationKind::Tool {
                native_tool_id: "toolu_1".into(),
                name: "Bash".into(),
                status: "running".into(),
                input_json: Some(r#"{"command":"git push origin main"}"#.into()),
            },
        };
        if let HarnessObservationKind::Tool {
            native_tool_id,
            name,
            input_json,
            ..
        } = &obs.kind
        {
            let parsed = input_json
                .as_deref()
                .and_then(|json| serde_json::from_str::<Value>(json).ok());
            state.remember_tool(native_tool_id.clone(), tool_subject(name, parsed.as_ref()));
        }
        assert_eq!(
            state.recent_tools.get("toolu_1"),
            Some(&ToolSubject {
                tool_name: "bash".into(),
                command_key: Some("git_push".into()),
            })
        );
    }
}
