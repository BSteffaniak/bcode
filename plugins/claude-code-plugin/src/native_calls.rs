//! Native tool calls that wait for the host's deny rules.
//!
//! Claude Code's own permission settings can let a call run without asking anybody. A
//! `PreToolUse` hook reports every call first. The call waits here until the host says whether
//! its rules deny it, and Claude Code's settings decide only what they do not.

use bcode_claude_code::{CallbackRequest, CallbackResponse, HookMatcher};
use bcode_harness_models::{
    HarnessNativeCall, HarnessNativeVerdict, HarnessNativeVerdictKind, MAX_HARNESS_ID_BYTES,
    MAX_HARNESS_NATIVE_CALL_BYTES, MAX_HARNESS_NATIVE_CALLS,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

/// Identity of the hook that reports native tool calls.
const HOOK_ID: &str = "bcode-deny-rules";
/// How long Claude Code waits for an answer, in seconds. It then refuses the call.
const HOOK_TIMEOUT_SECONDS: u32 = 600;
/// The input fields that the manifest's `[[native_tools]]` read. The host gets no others, so the
/// text of a written file does not travel with its path.
const POLICY_FIELDS: [&str; 6] = [
    "command",
    "file_path",
    "notebook_path",
    "path",
    "pattern",
    "url",
];

/// The hooks to register with a session.
pub fn hooks() -> BTreeMap<String, Vec<HookMatcher>> {
    BTreeMap::from([(
        "PreToolUse".to_owned(),
        vec![HookMatcher {
            matcher: None,
            callback_ids: vec![HOOK_ID.to_owned()],
            timeout: Some(HOOK_TIMEOUT_SECONDS),
        }],
    )])
}

/// What to do with a callback.
pub enum Admission {
    /// It does not report a tool call.
    Other,
    /// Answer it now.
    Answer(CallbackResponse),
    /// It waits for the host.
    Waits,
}

/// The reported calls of one native session.
#[derive(Default)]
pub struct NativeCalls {
    /// Where Claude Code keeps its plan files.
    plans: PathBuf,
    waiting: BTreeMap<String, HarnessNativeCall>,
    /// Native `tool_use_id` associated with each waiting hook callback `request_id`.
    tool_use_ids: BTreeMap<String, String>,
    /// Waiting calls that the last page carried.
    offered: BTreeSet<String>,
    /// Answers of the host that were not sent yet.
    answers: Vec<(String, CallbackResponse)>,
    /// Native `tool_use_id`s denied by the host via `PreToolUse`, so the normalizer does not emit
    /// a duplicate `ToolPermissionRefused` signal when Claude Code echoes the denial.
    denied_tool_use_ids: Vec<String>,
}

impl NativeCalls {
    /// The calls of a session whose Claude Code configuration is in `config_directory`.
    pub fn new(config_directory: &Path) -> Self {
        Self {
            plans: config_directory.join("plans"),
            ..Self::default()
        }
    }

    /// Take the callback `request_id` in when it reports a tool call.
    pub fn admit(&mut self, request_id: &str, request: &CallbackRequest) -> Admission {
        let CallbackRequest::HookCallback {
            callback_id,
            input,
            tool_use_id,
        } = request
        else {
            return Admission::Other;
        };
        if callback_id != HOOK_ID {
            return Admission::Other;
        }
        // A page takes no name that is not one.
        let Some(tool_name) = input["tool_name"].as_str().filter(|name| {
            !name.is_empty()
                && name.len() <= MAX_HARNESS_ID_BYTES
                && name.trim() == *name
                && !name.chars().any(char::is_control)
        }) else {
            return Admission::Answer(ask());
        };
        if self.decided_elsewhere(tool_name, input) {
            return Admission::Answer(no_opinion());
        }
        // As they are: the host asks for a call whose path is there and cannot be read.
        let fields: BTreeMap<&str, &Value> = POLICY_FIELDS
            .into_iter()
            .filter_map(|field| Some((field, input["tool_input"].get(field)?)))
            .collect();
        let call = HarnessNativeCall {
            call_id: request_id.to_owned(),
            tool_name: tool_name.to_owned(),
            input_json: json!(fields).to_string(),
        };
        if size(&call) > MAX_HARNESS_NATIVE_CALL_BYTES {
            return Admission::Answer(ask());
        }
        if let Some(tool_use_id) = tool_use_id
            .as_deref()
            .or_else(|| input["tool_use_id"].as_str())
            .filter(|id| !id.is_empty() && id.len() <= MAX_HARNESS_ID_BYTES)
        {
            self.tool_use_ids
                .insert(request_id.to_owned(), tool_use_id.to_owned());
        }
        self.waiting.insert(request_id.to_owned(), call);
        Admission::Waits
    }

    /// Whether the call needs no answer of the host: Bcode's own tools are judged where they run,
    /// and in plan mode Claude Code writes its plan, which is no file of the user's.
    fn decided_elsewhere(&self, tool_name: &str, input: &Value) -> bool {
        let bridged = tool_name
            .strip_prefix("mcp__")
            .and_then(|name| name.strip_prefix(crate::tool_bridge::SERVER))
            .is_some_and(|name| name.starts_with("__"));
        let plan = || {
            let path = input["tool_input"]["file_path"].as_str().map(Path::new);
            input["permission_mode"] == "plan"
                && matches!(tool_name, "Write" | "Edit" | "MultiEdit")
                && path.is_some_and(|path| {
                    path.parent() == Some(self.plans.as_path())
                        && path.extension().is_some_and(|extension| extension == "md")
                })
        };
        bridged || plan()
    }

    /// Whether a call waits that the last page did not carry.
    pub fn unoffered(&self) -> bool {
        self.waiting.keys().any(|id| !self.offered.contains(id))
    }

    /// The calls for the next page: those that no page carried yet, then the other waiting ones,
    /// whose verdict may have been lost.
    pub fn offer(&mut self) -> Vec<HarnessNativeCall> {
        let mut room = MAX_HARNESS_NATIVE_CALL_BYTES;
        let (again, new): (Vec<_>, Vec<_>) = self
            .waiting
            .values()
            .partition(|call| self.offered.contains(&call.call_id));
        let calls: Vec<HarnessNativeCall> = new
            .into_iter()
            .chain(again)
            .take_while(|call| {
                room.checked_sub(size(call)).is_some_and(|left| {
                    room = left;
                    true
                })
            })
            .take(MAX_HARNESS_NATIVE_CALLS)
            .cloned()
            .collect();
        self.offered
            .extend(calls.iter().map(|call| call.call_id.clone()));
        calls
    }

    /// Take the verdicts that the host's next request brings. One for a call that does not wait any
    /// more changes nothing. A call without one is new again: the host did not take its page.
    pub fn decide(&mut self, verdicts: &[HarnessNativeVerdict]) {
        for verdict in verdicts {
            let tool_use_id = self.tool_use_ids.remove(&verdict.call_id);
            if self.withdraw(&verdict.call_id) {
                if verdict.decision == HarnessNativeVerdictKind::Deny
                    && let Some(tool_use_id) = tool_use_id
                {
                    self.denied_tool_use_ids.push(tool_use_id);
                }
                let answer = match verdict.decision {
                    HarnessNativeVerdictKind::Pass => no_opinion(),
                    HarnessNativeVerdictKind::Ask => ask(),
                    HarnessNativeVerdictKind::Deny => CallbackResponse::deny_tool(
                        verdict
                            .reason
                            .as_deref()
                            .unwrap_or("the conversation's agent permission rules do not allow it"),
                    ),
                };
                self.answers.push((verdict.call_id.clone(), answer));
            }
        }
        self.offered.clear();
    }

    /// Native `tool_use_id`s that the host denied via `PreToolUse` verdicts since the last drain.
    pub fn take_denied_tool_use_ids(&mut self) -> Vec<String> {
        std::mem::take(&mut self.denied_tool_use_ids)
    }

    /// The answers to send to Claude Code now.
    pub fn take_answers(&mut self) -> Vec<(String, CallbackResponse)> {
        std::mem::take(&mut self.answers)
    }

    /// Forget a call that Claude Code withdrew. Returns whether it waited.
    pub fn withdraw(&mut self, call_id: &str) -> bool {
        self.offered.remove(call_id);
        self.tool_use_ids.remove(call_id);
        self.waiting.remove(call_id).is_some()
    }

    /// Forget every call: the native process ended.
    pub fn clear(&mut self) {
        self.waiting.clear();
        self.tool_use_ids.clear();
        self.offered.clear();
        self.answers.clear();
        self.denied_tool_use_ids.clear();
    }
}

/// The bytes that `call` takes in a page, where its input is escaped once more.
fn size(call: &HarnessNativeCall) -> usize {
    serde_json::to_vec(call).map_or(usize::MAX, |encoded| encoded.len())
}

/// Leave the call to Claude Code's own settings.
fn no_opinion() -> CallbackResponse {
    CallbackResponse::Hook { output: json!({}) }
}

/// Have Claude Code ask for the call, whatever its own settings allow. The host decides that
/// request as any other.
fn ask() -> CallbackResponse {
    CallbackResponse::Hook {
        output: json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "ask",
            "permissionDecisionReason": "Bcode's permission rules cannot decide this call",
        }}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(tool: &str, tool_input: &Value, mode: &str) -> CallbackRequest {
        CallbackRequest::HookCallback {
            callback_id: HOOK_ID.into(),
            input: json!({
                "hook_event_name": "PreToolUse", "permission_mode": mode,
                "tool_name": tool, "tool_input": tool_input,
            }),
            tool_use_id: Some("toolu".into()),
        }
    }

    fn calls() -> NativeCalls {
        NativeCalls::new(Path::new("/config"))
    }

    /// The decision of an answered report: `None` leaves it to Claude Code.
    fn decision(answer: &CallbackResponse) -> Option<&str> {
        let CallbackResponse::Hook { output } = answer else {
            panic!("a hook answer: {answer:?}");
        };
        output["hookSpecificOutput"]["permissionDecision"].as_str()
    }

    fn answered(admission: Admission) -> CallbackResponse {
        match admission {
            Admission::Answer(answer) => answer,
            Admission::Waits => panic!("the call waits"),
            Admission::Other => panic!("not a report"),
        }
    }

    fn verdict(id: &str, decision: HarnessNativeVerdictKind) -> HarnessNativeVerdict {
        HarnessNativeVerdict {
            call_id: id.into(),
            decision,
            reason: (decision == HarnessNativeVerdictKind::Deny).then(|| "no removals".into()),
        }
    }

    #[test]
    fn the_host_gets_every_field_that_the_manifest_reads() {
        #[derive(serde::Deserialize)]
        struct Manifest {
            native_tools: Vec<NativeTool>,
        }
        #[derive(serde::Deserialize)]
        struct NativeTool {
            tool_name: String,
            fields: Vec<String>,
            #[serde(default)]
            patterns: Vec<String>,
        }
        let manifest: Manifest =
            toml::from_str(include_str!("../bcode-plugin.toml")).expect("the plugin manifest");
        assert!(
            manifest
                .native_tools
                .iter()
                .any(|tool| !tool.patterns.is_empty())
        );
        for tool in &manifest.native_tools {
            for field in tool.fields.iter().chain(&tool.patterns) {
                // Whatever is there reaches the host, also what no rule can read.
                for value in [json!("/kept/**"), json!(["/kept"]), json!(null)] {
                    let mut calls = calls();
                    let input = json!({ field: value, "content": "not for the host" });
                    calls.admit("a", &report(&tool.tool_name, &input, "default"));
                    let offered = calls.offer();
                    let given: Value =
                        serde_json::from_str(&offered[0].input_json).expect("the reported input");
                    assert_eq!(given, json!({ field: value }), "{}", tool.tool_name);
                }
            }
        }
    }

    #[test]
    fn a_call_waits_for_the_host_and_takes_one_verdict() {
        let mut calls = calls();
        let input = json!({"command": "rm x", "description": "removes x"});
        for id in ["a", "b", "c"] {
            assert!(matches!(
                calls.admit(id, &report("Bash", &input, "default")),
                Admission::Waits
            ));
        }
        assert!(calls.unoffered());
        let offered = calls.offer();
        assert_eq!(offered.len(), 3);
        assert_eq!(offered[0].tool_name, "Bash");
        assert_eq!(offered[0].input_json, r#"{"command":"rm x"}"#);
        // It is offered again until its verdict comes, but holds no page back for that.
        assert!(!calls.unoffered());
        assert_eq!(calls.offer(), offered);

        let verdicts = [
            verdict("a", HarnessNativeVerdictKind::Pass),
            verdict("b", HarnessNativeVerdictKind::Ask),
            verdict("c", HarnessNativeVerdictKind::Deny),
        ];
        calls.decide(&verdicts);
        let answers = calls.take_answers();
        assert_eq!(
            answers
                .iter()
                .map(|(id, answer)| (id.as_str(), decision(answer)))
                .collect::<Vec<_>>(),
            [("a", None), ("b", Some("ask")), ("c", Some("deny"))]
        );
        assert!(format!("{:?}", answers[2].1).contains("no removals"));
        calls.decide(&verdicts);
        assert!(calls.take_answers().is_empty());
        assert_eq!(calls.offer(), Vec::new());
    }

    #[test]
    fn a_call_waits_for_the_host_in_every_permission_mode() {
        let input = json!({"file_path": "/kept/a.txt"});
        for mode in [
            "default",
            "acceptEdits",
            "auto",
            "bypassPermissions",
            "dontAsk",
            "plan",
        ] {
            for tool in ["Write", "Edit", "MultiEdit", "NotebookEdit"] {
                let mut calls = calls();
                assert!(
                    matches!(
                        calls.admit("a", &report(tool, &input, mode)),
                        Admission::Waits
                    ),
                    "{tool} in {mode}"
                );
                calls.decide(&[verdict("a", HarnessNativeVerdictKind::Deny)]);
                let answers = calls.take_answers();
                assert_eq!(decision(&answers[0].1), Some("deny"), "{tool} in {mode}");
            }
        }
    }

    #[test]
    fn a_call_whose_page_was_lost_is_offered_at_once() {
        let mut calls = calls();
        for id in ["a", "b"] {
            calls.admit(id, &report("Bash", &json!({"command": "ls"}), "default"));
        }
        assert_eq!(calls.offer().len(), 2);
        assert!(!calls.unoffered());
        calls.decide(&[verdict("a", HarnessNativeVerdictKind::Pass)]);
        assert!(calls.unoffered());
        let again = calls.offer();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].call_id, "b");
    }

    #[test]
    fn a_withdrawn_call_is_neither_offered_nor_answered() {
        let mut calls = calls();
        calls.admit("a", &report("Bash", &json!({"command": "ls"}), "default"));
        assert!(calls.withdraw("a"));
        assert!(!calls.withdraw("a"));
        assert!(!calls.unoffered());
        calls.decide(&[verdict("a", HarnessNativeVerdictKind::Deny)]);
        assert!(calls.take_answers().is_empty());
    }

    #[test]
    fn a_call_that_cannot_be_reported_is_asked_for() {
        let mut calls = calls();
        let long = "x".repeat(MAX_HARNESS_NATIVE_CALL_BYTES);
        let command = report("Bash", &json!({"command": long}), "default");
        assert_eq!(decision(&answered(calls.admit("a", &command))), Some("ask"));
        // Only what a rule reads counts, not the text of a file.
        let write = report(
            "Write",
            &json!({"file_path": "/x", "content": long}),
            "default",
        );
        assert!(matches!(calls.admit("b", &write), Admission::Waits));
        let unnamed = CallbackRequest::HookCallback {
            callback_id: HOOK_ID.into(),
            input: json!({}),
            tool_use_id: None,
        };
        assert_eq!(decision(&answered(calls.admit("c", &unnamed))), Some("ask"));
    }

    #[test]
    fn calls_beyond_one_page_come_with_the_next() {
        let mut calls = calls();
        let command = "x".repeat(MAX_HARNESS_NATIVE_CALL_BYTES / 2);
        for id in ["a", "b"] {
            calls.admit(id, &report("Bash", &json!({"command": command}), "default"));
        }
        let first = calls.offer();
        assert_eq!(first.len(), 1);
        assert!(calls.unoffered());
        let second = calls.offer();
        assert_eq!(second.len(), 1);
        assert_ne!(first[0].call_id, second[0].call_id);
    }

    #[test]
    fn bridged_tools_and_the_plan_file_are_decided_elsewhere() {
        let mut calls = calls();
        let passes =
            |calls: &mut NativeCalls, request: &CallbackRequest| match calls.admit("a", request) {
                Admission::Answer(answer) => decision(&answer).is_none(),
                Admission::Waits => false,
                Admission::Other => panic!("not a report"),
            };
        for (tool, passed) in [
            ("mcp__bcode-tools__shell_job", true),
            ("mcp__bcode-tools-other__x", false),
            ("mcp__other__x", false),
        ] {
            let request = report(tool, &json!({}), "default");
            assert_eq!(passes(&mut calls, &request), passed, "{tool}");
        }
        for (tool, path, mode, passed) in [
            ("Write", "/config/plans/a.md", "plan", true),
            ("Edit", "/config/plans/a.md", "plan", true),
            ("Write", "/config/plans/a.md", "default", false),
            ("Read", "/config/plans/a.md", "plan", false),
            ("Write", "/config/plans/a.sh", "plan", false),
            ("Write", "/config/plans/../a.md", "plan", false),
            ("Write", "/config/plans/b/a.md", "plan", false),
            ("Write", "/config/settings.md", "plan", false),
        ] {
            let request = report(tool, &json!({"file_path": path}), mode);
            assert_eq!(passes(&mut calls, &request), passed, "{tool} {path} {mode}");
        }
    }

    #[test]
    fn denied_verdict_tracks_tool_use_id_for_echo_dedup() {
        let mut calls = calls();
        let req_deny = CallbackRequest::HookCallback {
            callback_id: HOOK_ID.into(),
            input: json!({
                "hook_event_name": "PreToolUse",
                "permission_mode": "default",
                "tool_name": "Bash",
                "tool_input": {"command": "rm -rf /tmp/x"},
            }),
            tool_use_id: Some("toolu_denied".into()),
        };
        let req_pass = CallbackRequest::HookCallback {
            callback_id: HOOK_ID.into(),
            input: json!({
                "hook_event_name": "PreToolUse",
                "permission_mode": "default",
                "tool_name": "Bash",
                "tool_input": {"command": "ls"},
            }),
            tool_use_id: Some("toolu_passed".into()),
        };
        assert!(matches!(
            calls.admit("cb-deny", &req_deny),
            Admission::Waits
        ));
        assert!(matches!(
            calls.admit("cb-pass", &req_pass),
            Admission::Waits
        ));
        calls.decide(&[
            HarnessNativeVerdict {
                call_id: "cb-deny".into(),
                decision: HarnessNativeVerdictKind::Deny,
                reason: Some("denied".into()),
            },
            HarnessNativeVerdict {
                call_id: "cb-pass".into(),
                decision: HarnessNativeVerdictKind::Pass,
                reason: None,
            },
        ]);
        assert_eq!(
            calls.take_denied_tool_use_ids(),
            vec!["toolu_denied".to_owned()]
        );
        assert_eq!(calls.take_denied_tool_use_ids(), Vec::<String>::new());
    }
}
