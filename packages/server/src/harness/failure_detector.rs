//! Host-side failure detection over normalized managed-harness observations.
//!
//! Harnessed agents run most of their work with native tools whose results reach Bcode as
//! `HarnessObservation`s rather than host-dispatched tool invocations. This detector watches
//! committed observation pages, native policy denials, and transport/approval delivery failures
//! and emits bounded, secret-safe [`HostFailure`] facts to `host-failure-observer/v1`:
//!
//! * connection and permission-stream failures between Bcode and the harness
//!   (`HostFailureKind::HarnessConnectionFailed`);
//! * repeated permission refusals of the same tool or normalized command within one session
//!   (`HostFailureKind::RepeatedPermissionRefusal`).
//!
//! Ordinary tool failures (such as a failing test run, a missing file, or a POSIX `EACCES`
//! error from inside a command) are ignored. Repeats are deduplicated per session by
//! [`HostFailureObservers`] and across sessions by the observer's exact fingerprint.
//!
//! Also tracks sessions whose permission stream was observed closed so the host can surface a
//! session-visible issue and release the resumable transport once the turn settles.

use crate::host_failure_observers::{HostFailureObservers, fact};
use bcode_harness_models::{
    HarnessApprovalInput, HarnessInteraction, HarnessInteractionKind, HarnessNativeCall,
    HarnessNativeVerdict, HarnessNativeVerdictKind, HarnessObservation, HarnessObservationKind,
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
/// Maximum sessions retained in detector memory before the oldest is evicted.
const MAX_TRACKED_SESSIONS: usize = 1_024;
/// Maximum recent tool invocations remembered per session for correlating `ToolResult`.
const MAX_RECENT_TOOLS_PER_SESSION: usize = 256;
/// Maximum distinct refusal subjects tracked per session.
const MAX_REFUSAL_KEYS_PER_SESSION: usize = 128;
/// Maximum host denial decision IDs remembered per session for retry deduplication.
const MAX_SEEN_DECISIONS_PER_SESSION: usize = 256;
/// Maximum prefix bytes of a tool error output scanned for failure signatures.
const MAX_SCANNED_OUTPUT_BYTES: usize = 1_024;
/// Maximum length of a normalized command token.
const MAX_COMMAND_TOKEN_BYTES: usize = 32;

/// Normalized, secret-safe identity of a tool call (tool name plus optional normalized command).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ToolSubject {
    tool_name: String,
    command_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BrokenPermissionStream {
    plugin_id: String,
    generation: u64,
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

    /// Mark a session's permission stream as broken for `generation` (for example when delivering
    /// a host approval decision fails on the transport). Returns whether the state changed.
    pub fn mark_permission_stream_broken(
        &self,
        session_id: SessionId,
        plugin_id: &str,
        generation: u64,
    ) -> bool {
        let mut state = self.lock();
        let changed =
            mark_permission_stream_broken(state.session_mut(session_id), plugin_id, generation);
        drop(state);
        changed
    }

    /// Whether `session_id` at `generation` has a broken permission stream awaiting transport
    /// release and resume.
    #[must_use]
    pub fn needs_permission_stream_repair(&self, session_id: SessionId, generation: u64) -> bool {
        self.lock()
            .sessions
            .get(&session_id)
            .and_then(|session| session.broken_permission_stream.as_ref())
            .is_some_and(|broken| broken.generation == generation)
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
    for observation in observations {
        match &observation.kind {
            HarnessObservationKind::Tool {
                native_tool_id,
                name,
                input_json,
                ..
            } => {
                let parsed = input_json
                    .as_deref()
                    .and_then(|json| serde_json::from_str::<Value>(json).ok());
                let subject = tool_subject(name, parsed.as_ref());
                session.remember_tool(native_tool_id.clone(), subject);
            }
            HarnessObservationKind::ToolResult {
                native_tool_id,
                output,
                is_error: true,
                ..
            } => {
                if is_permission_stream_closed(output) {
                    stream_changed |= mark_permission_stream_broken(session, plugin_id, generation);
                    facts.push(fact(
                        HostFailureKind::HarnessConnectionFailed,
                        Some(session_str.to_owned()),
                        None,
                        Some(plugin_id),
                        "permission_stream_closed",
                    ));
                } else if is_permission_refusal(output) {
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
            }
            HarnessObservationKind::Diagnostic { code, .. } => {
                if code == "permission_stream_closed" {
                    stream_changed |= mark_permission_stream_broken(session, plugin_id, generation);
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
            _ => {}
        }
    }
    stream_changed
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

fn mark_permission_stream_broken(
    session: &mut SessionState,
    plugin_id: &str,
    generation: u64,
) -> bool {
    let next = BrokenPermissionStream {
        plugin_id: plugin_id.to_owned(),
        generation,
    };
    if session.broken_permission_stream.as_ref() == Some(&next) {
        return false;
    }
    session.broken_permission_stream = Some(next);
    true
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

/// Extract a secret-safe command key (program basename plus optional safe subcommand word)
/// without ever retaining paths, flags, URLs, variable values, or arguments.
fn normalize_command_key(command: &str) -> Option<String> {
    let request =
        bcode_shell_command_analysis_models::ShellAnalysisRequest::posix(command.to_owned());
    let tokens: Vec<String> = match bcode_shell_command_analysis::analyze(&request) {
        Ok(analysis) => analysis.commands.first().map_or_default(|cmd| {
            std::iter::once(&cmd.executable)
                .chain(&cmd.arguments)
                .filter_map(|word| match word {
                    bcode_shell_command_analysis_models::ShellWord::Static { value, .. } => {
                        Some(value.clone())
                    }
                    bcode_shell_command_analysis_models::ShellWord::Dynamic { .. } => None,
                })
                .collect()
        }),
        Err(_) => command
            .split_whitespace()
            .take(4)
            .map(ToOwned::to_owned)
            .collect(),
    };
    let mut iter = tokens.into_iter().filter(|token| !token.is_empty());
    let mut first = iter.next()?;
    while matches!(
        first.as_str(),
        "env" | "command" | "nohup" | "nice" | "time"
    ) || is_env_assignment(&first)
    {
        first = iter.next()?;
    }
    let program = sanitize_program_token(&first)?;
    let subcommand = iter
        .next()
        .and_then(|token| sanitize_subcommand_token(&token));
    Some(match subcommand {
        Some(sub) => format!("{program}_{sub}"),
        None => program,
    })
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

fn sanitize_program_token(token: &str) -> Option<String> {
    let basename = token.rsplit(['/', '\\']).next().unwrap_or(token);
    let cleaned: String = basename
        .trim()
        .chars()
        .map(|ch| ch.to_ascii_lowercase())
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        .take(MAX_COMMAND_TOKEN_BYTES)
        .collect();
    (!cleaned.is_empty() && cleaned.as_bytes()[0].is_ascii_alphanumeric()).then_some(cleaned)
}

/// Only keep an unambiguous, non-secret subcommand word (such as `push`, `test`, `commit`).
/// Rejects flags (`-f`), paths (`foo/bar`), filenames (`a.rs`), URLs, and key=value pairs.
fn sanitize_subcommand_token(token: &str) -> Option<String> {
    if token.is_empty() || token.len() > MAX_COMMAND_TOKEN_BYTES {
        return None;
    }
    let bytes = token.as_bytes();
    if !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    if !bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return None;
    }
    Some(token.to_ascii_lowercase())
}

fn lower_prefix(output: &str) -> String {
    let end = output.floor_char_boundary(output.len().min(MAX_SCANNED_OUTPUT_BYTES));
    output[..end].to_ascii_lowercase()
}

/// Whether a native tool error output reports a closed or broken permission stream between the
/// harness and Bcode.
#[must_use]
pub fn is_permission_stream_closed(output: &str) -> bool {
    let lower = lower_prefix(output);
    lower.contains("tool permission request failed")
        || lower.contains("tool permission stream closed")
        || (lower.contains("permission prompt") && lower.contains("stream closed"))
        || (lower.contains("permission request")
            && (lower.contains("stream closed")
                || lower.contains("broken pipe")
                || lower.contains("connection closed")))
}

/// Whether a native tool error output reports a tool/harness/policy permission refusal (as
/// distinct from an ordinary command error, failing test, missing file, or POSIX `EACCES`).
#[must_use]
pub fn is_permission_refusal(output: &str) -> bool {
    let lower = lower_prefix(output);
    (lower.contains("permission to use ")
        && (lower.contains("has been denied")
            || lower.contains("has been auto-denied")
            || lower.contains("was denied")))
        || lower.contains("the conversation's agent permission rules do not allow")
        || lower.contains("is not allowed by the agent rule")
        || lower.contains("refused, and nothing was started:")
        || lower.contains("hook pretooluse denied")
        || (lower.contains("pretooluse hook")
            && (lower.contains("denied") || lower.contains("blocked")))
        || lower.contains("denied by permission rule")
        || lower.contains("refused by permission rule")
        || lower.contains("rejected by permission rule")
        || lower.contains("blocked by permission rule")
        || lower.contains("not allowed by permission rule")
        || lower.contains("this tool has been disallowed")
        || lower.contains("the user doesn't want to proceed with this tool use")
        || lower.contains("command execution was declined")
        || lower.contains("approval was denied")
        || lower.contains("approval denied")
        || lower.contains("approval rejected")
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_harness_models::HarnessCompleteness;

    #[test]
    fn command_normalization_is_secret_safe_and_groups_same_command() {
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
    }

    #[test]
    fn classifiers_distinguish_stream_closed_refusals_and_ordinary_failures() {
        assert!(is_permission_stream_closed(
            "Tool permission request failed: AbortError: Stream closed"
        ));
        assert!(is_permission_stream_closed(
            "Tool permission stream closed before response received"
        ));
        assert!(!is_permission_stream_closed(
            "test failed: stream closed unexpectedly while reading socket"
        ));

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

        // Ordinary failures must never match either classifier.
        for ordinary in [
            "test result: FAILED. 12 passed; 1 failed; 0 ignored",
            "Error: ENOENT: no such file or directory, open '/workspace/missing.rs'",
            "File does not exist: /workspace/missing.rs",
            "cat: /etc/shadow: Permission denied",
            "error[E0425]: cannot find value `foo` in this scope",
        ] {
            assert!(!is_permission_stream_closed(ordinary), "{ordinary}");
            assert!(!is_permission_refusal(ordinary), "{ordinary}");
        }
    }

    #[test]
    fn broken_permission_stream_state_tracks_generation_and_clears_on_release() {
        let detector = HarnessFailureDetector::default();
        let session = SessionId::new();
        assert!(detector.permission_stream_issue(session).is_none());
        assert!(!detector.needs_permission_stream_repair(session, 1));

        assert!(detector.mark_permission_stream_broken(session, "bcode.claude-code", 1));
        assert!(!detector.mark_permission_stream_broken(session, "bcode.claude-code", 1));
        assert!(detector.needs_permission_stream_repair(session, 1));
        assert!(!detector.needs_permission_stream_repair(session, 2));
        assert!(
            detector
                .permission_stream_issue(session)
                .unwrap()
                .contains("permission stream")
        );

        assert!(detector.clear_broken_permission_stream(session, 1));
        assert!(!detector.needs_permission_stream_repair(session, 1));
        assert!(detector.permission_stream_issue(session).is_none());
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
