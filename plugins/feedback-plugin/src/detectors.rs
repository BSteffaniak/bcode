//! Detectors: failures the host observes without the model, filed as reports.
//!
//! The host notifies `host-failure-observer/v1` providers of failures it sees while
//! routing tool calls and discovering plugins. Each becomes a detector report with an exact
//! fingerprint, so repeats attach to one item without a model:
//!
//! * the model called an unknown or unoffered tool: `tool_unavailable:<tool>`;
//! * a tool rejected its arguments: `schema_rejected:<tool>`;
//! * a tool panicked or failed in the host: `tool_error:<tool>:<class>`;
//! * a plugin could not load its tools: `plugin_load_failed:<plugin>`;
//! * a managed harness connection or permission stream failed:
//!   `tool_error:harness:<plugin>:<class>` (or `tool_error:harness:<class>`);
//! * the same permission refusal repeated in one session:
//!   `tool_error:permission_refusal:<tool>:<subject>` (or `tool_error:permission_refusal:<tool>`).
//!
//! `[plugins.config."bcode.feedback"] detectors = "off"` turns them off. Observation never
//! fails the host: errors are logged and dropped.

use bcode_feedback::FeedbackStore;
use bcode_feedback_models::{
    AgentReport, ReportFeedbackRequest, ReportPolicy, ReportReceipt, Reporter, ReporterKind,
};
use bcode_plugin_sdk::host_failure::{HostFailure, HostFailureKind};

/// Application detectors report about.
const APP: &str = "bcode";
/// Version of this application, recorded on reports.
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

fn harness_connection_report(failure: &HostFailure) -> (String, String, String) {
    let class = failure.failure_class.as_deref().map_or_else(
        || "connection_failed".to_owned(),
        |value| subject_max(value, 64),
    );
    let plugin = failure
        .plugin_id
        .as_deref()
        .map(|value| subject_max(value, 64));
    plugin.map_or_else(
        || {
            (
                format!("tool_error:harness:{class}"),
                format!("Harness connection failed ({class})"),
                format!("The connection between Bcode and a managed harness failed ({class})."),
            )
        },
        |plugin| {
            (
                format!("tool_error:harness:{plugin}:{class}"),
                format!("Harness connection failed ({plugin}: {class})"),
                format!("The connection between Bcode and harness {plugin} failed ({class})."),
            )
        },
    )
}

fn repeated_permission_refusal_report(failure: &HostFailure) -> Option<(String, String, String)> {
    let tool = subject_max(failure.tool_name.as_deref()?, 64);
    let command = failure
        .failure_class
        .as_deref()
        .filter(|class| *class != "permission_refused")
        .map(|value| subject_max(value, 64));
    let (fingerprint, subject_label) = command.map_or_else(
        || {
            (
                format!("tool_error:permission_refusal:{tool}"),
                tool.clone(),
            )
        },
        |command| {
            (
                format!("tool_error:permission_refusal:{tool}:{command}"),
                format!("{tool} ({command})"),
            )
        },
    );
    Some((
        fingerprint,
        format!("Permission rules repeatedly refused {subject_label}"),
        format!(
            "The same permission refusal for {subject_label} happened repeatedly in one session. \
             Either the agent keeps retrying a disallowed action or the permission rules are \
             getting in the way."
        ),
    ))
}

/// The report a host failure becomes, or `None` for failures detectors do not report.
#[must_use]
pub fn report_for(failure: &HostFailure) -> Option<ReportFeedbackRequest> {
    let tool = failure.tool_name.as_deref().map(subject);
    let (fingerprint, title, what_happened) = match failure.kind {
        HostFailureKind::UnknownTool => {
            let tool = tool?;
            (
                format!("tool_unavailable:{tool}"),
                format!("The model called {tool}, which this session does not offer"),
                format!(
                    "A model called the tool {tool}, which is unknown or not offered to its \
                     session. Instructions or documentation may mention a tool the agent \
                     profile does not include."
                ),
            )
        }
        HostFailureKind::ArgumentsRejected => {
            let tool = tool?;
            (
                format!("schema_rejected:{tool}"),
                format!("{tool} rejected the model's arguments"),
                format!(
                    "The tool {tool} rejected the arguments a model sent. Its schema or \
                     description may be misleading."
                ),
            )
        }
        HostFailureKind::InvocationFailed => {
            let tool = tool?;
            let class = failure
                .failure_class
                .as_deref()
                .map_or_else(|| "internal".to_owned(), subject);
            (
                format!("tool_error:{tool}:{class}"),
                format!("{tool} failed in the host ({class})"),
                format!(
                    "The tool {tool} failed inside the host or its plugin ({class}) instead \
                     of returning a result."
                ),
            )
        }
        HostFailureKind::PluginUnavailable => {
            let plugin = subject(failure.plugin_id.as_deref()?);
            (
                format!("plugin_load_failed:{plugin}"),
                format!("Plugin {plugin} could not load its tools"),
                format!("The plugin {plugin} failed to contribute its tools to sessions."),
            )
        }
        HostFailureKind::HarnessConnectionFailed => harness_connection_report(failure),
        HostFailureKind::RepeatedPermissionRefusal => repeated_permission_refusal_report(failure)?,
    };
    let area = match failure.kind {
        HostFailureKind::PluginUnavailable => "plugins",
        HostFailureKind::HarnessConnectionFailed => "harness",
        HostFailureKind::RepeatedPermissionRefusal => "permissions",
        HostFailureKind::UnknownTool
        | HostFailureKind::ArgumentsRejected
        | HostFailureKind::InvocationFailed => "tools",
    };
    Some(ReportFeedbackRequest {
        report: AgentReport {
            app: APP.into(),
            title,
            what_happened,
            expected: None,
            impact: None,
            evidence: failure
                .summary
                .clone()
                .filter(|summary| !summary.trim().is_empty()),
            area: Some(area.into()),
            fingerprint: Some(fingerprint),
        },
        reporter: Reporter {
            session_id: failure.session_id.clone(),
            app_version: Some(APP_VERSION.into()),
            ..Reporter::new(ReporterKind::Detector)
        },
    })
}

/// File the report a host failure becomes. `None` when the failure is not reported.
///
/// # Errors
/// The store's error, as text.
pub fn observe(
    store: &FeedbackStore,
    failure: &HostFailure,
    policy: &ReportPolicy,
    now: u64,
) -> Result<Option<ReportReceipt>, String> {
    let Some(request) = report_for(failure) else {
        return Ok(None);
    };
    store
        .report(&request, policy, now)
        .map(Some)
        .map_err(|error| error.to_string())
}

/// A fingerprint subject from a host identifier: lowercase, other characters as `_`.
fn subject(value: &str) -> String {
    subject_max(value, 96)
}

fn subject_max(value: &str, max_len: usize) -> String {
    value
        .trim()
        .chars()
        .map(|character| {
            let character = character.to_ascii_lowercase();
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-' | '/') {
                character
            } else {
                '_'
            }
        })
        .take(max_len)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(kind: HostFailureKind, tool: Option<&str>, plugin: Option<&str>) -> HostFailure {
        HostFailure {
            session_id: Some("s-1".into()),
            tool_name: tool.map(Into::into),
            plugin_id: plugin.map(Into::into),
            ..HostFailure::new(kind)
        }
    }

    fn fingerprint(failure: &HostFailure) -> Option<String> {
        report_for(failure).and_then(|report| report.report.fingerprint)
    }

    #[test]
    fn detectors_use_exact_fingerprints() {
        assert_eq!(
            fingerprint(&failure(
                HostFailureKind::UnknownTool,
                Some("page_create"),
                None
            ))
            .as_deref(),
            Some("tool_unavailable:page_create")
        );
        assert_eq!(
            fingerprint(&failure(
                HostFailureKind::ArgumentsRejected,
                Some("Shell.Run"),
                None
            ))
            .as_deref(),
            Some("schema_rejected:shell.run")
        );
        let mut panicked = failure(HostFailureKind::InvocationFailed, Some("shell.run"), None);
        panicked.failure_class = Some("panic".into());
        assert_eq!(
            fingerprint(&panicked).as_deref(),
            Some("tool_error:shell.run:panic")
        );
        panicked.failure_class = None;
        assert_eq!(
            fingerprint(&panicked).as_deref(),
            Some("tool_error:shell.run:internal")
        );
        assert_eq!(
            fingerprint(&failure(
                HostFailureKind::PluginUnavailable,
                None,
                Some("bcode.page")
            ))
            .as_deref(),
            Some("plugin_load_failed:bcode.page")
        );
        let mut closed = failure(
            HostFailureKind::HarnessConnectionFailed,
            None,
            Some("bcode.claude-code"),
        );
        closed.failure_class = Some("permission_stream_closed".into());
        assert_eq!(
            fingerprint(&closed).as_deref(),
            Some("tool_error:harness:bcode.claude-code:permission_stream_closed")
        );
        let mut refused = failure(
            HostFailureKind::RepeatedPermissionRefusal,
            Some("Bash"),
            Some("bcode.claude-code"),
        );
        refused.failure_class = Some("git_push".into());
        assert_eq!(
            fingerprint(&refused).as_deref(),
            Some("tool_error:permission_refusal:bash:git_push")
        );
        refused.failure_class = Some("permission_refused".into());
        assert_eq!(
            fingerprint(&refused).as_deref(),
            Some("tool_error:permission_refusal:bash")
        );
        assert_eq!(
            fingerprint(&failure(HostFailureKind::UnknownTool, None, None)),
            None
        );
    }

    #[test]
    fn detector_reports_are_labelled_and_parse_as_valid_requests() {
        let report = report_for(&failure(
            HostFailureKind::UnknownTool,
            Some("page_create"),
            None,
        ))
        .unwrap();
        assert_eq!(report.reporter.kind, ReporterKind::Detector);
        assert_eq!(report.reporter.session_id.as_deref(), Some("s-1"));
        assert_eq!(report.validate(), Ok(()));
    }

    #[test]
    fn repeated_detections_become_occurrences_of_one_item() {
        let dir = tempfile::tempdir().unwrap();
        let store = FeedbackStore::open_in_state_dir(dir.path()).unwrap();
        let policy = ReportPolicy::default();
        let mut items = std::collections::BTreeSet::new();
        for session in 1..=4 {
            let mut detected = failure(HostFailureKind::UnknownTool, Some("page_create"), None);
            detected.session_id = Some(format!("s-{session}"));
            let receipt = observe(&store, &detected, &policy, 1_000).unwrap().unwrap();
            items.insert(receipt.item.unwrap());
        }
        assert_eq!(items.len(), 1);
        let item = store.get(*items.first().unwrap()).unwrap();
        assert_eq!(item.occurrence_summary.unwrap().sessions, 4);
        assert_eq!(item.reporter_kind(), ReporterKind::Detector);
    }

    #[test]
    fn closed_permission_stream_and_repeated_refusals_deduplicate_into_one_item_each() {
        let dir = tempfile::tempdir().unwrap();
        let store = FeedbackStore::open_in_state_dir(dir.path()).unwrap();
        let policy = ReportPolicy::default();

        let mut stream_items = std::collections::BTreeSet::new();
        for session in 1..=3 {
            let mut closed = failure(
                HostFailureKind::HarnessConnectionFailed,
                None,
                Some("bcode.claude-code"),
            );
            closed.session_id = Some(format!("s-{session}"));
            closed.failure_class = Some("permission_stream_closed".into());
            let receipt = observe(&store, &closed, &policy, 1_000).unwrap().unwrap();
            stream_items.insert(receipt.item.unwrap());
        }
        assert_eq!(stream_items.len(), 1);
        let stream_item = store.get(*stream_items.first().unwrap()).unwrap();
        assert_eq!(stream_item.occurrence_summary.unwrap().sessions, 3);
        assert_eq!(stream_item.reporter_kind(), ReporterKind::Detector);

        let mut refusal_items = std::collections::BTreeSet::new();
        for session in 1..=3 {
            let mut refused = failure(
                HostFailureKind::RepeatedPermissionRefusal,
                Some("bash"),
                Some("bcode.claude-code"),
            );
            refused.session_id = Some(format!("s-{session}"));
            refused.failure_class = Some("git_push".into());
            let receipt = observe(&store, &refused, &policy, 2_000).unwrap().unwrap();
            refusal_items.insert(receipt.item.unwrap());
        }
        assert_eq!(refusal_items.len(), 1);
        assert_ne!(stream_items, refusal_items);
        let refusal_item = store.get(*refusal_items.first().unwrap()).unwrap();
        assert_eq!(refusal_item.occurrence_summary.unwrap().sessions, 3);
    }

    #[test]
    fn feedback_report_declares_always_load_capability() {
        let list = crate::tools::list(&bcode_plugin_sdk::ProductInvocationContext::default());
        assert!(
            list.discovery
                .get(crate::reporting::REPORT)
                .is_some_and(bcode_tool::ToolDiscoveryPolicy::always_load)
        );
        assert!(
            !list
                .discovery
                .get("feedback.search")
                .is_some_and(bcode_tool::ToolDiscoveryPolicy::always_load)
        );
    }

    #[test]
    fn allowlisted_refusal_classes_produce_secret_free_stored_items() {
        let dir = tempfile::tempdir().unwrap();
        let store = FeedbackStore::open_in_state_dir(dir.path()).unwrap();
        let policy = ReportPolicy::default();

        for (class, expected_fp) in [
            ("echo", "tool_error:permission_refusal:bash:echo"),
            ("command", "tool_error:permission_refusal:bash:command"),
        ] {
            let mut refused = failure(
                HostFailureKind::RepeatedPermissionRefusal,
                Some("bash"),
                Some("bcode.claude-code"),
            );
            refused.session_id = Some("s-1".into());
            refused.failure_class = Some(class.into());
            refused.summary = Some(format!(
                "RepeatedPermissionRefusal tool=bash plugin=bcode.claude-code class={class}"
            ));
            let receipt = observe(&store, &refused, &policy, 3_000).unwrap().unwrap();
            let item = store.get(receipt.item.unwrap()).unwrap();
            let serialized = serde_json::to_string(&item).unwrap();
            assert!(serialized.contains(expected_fp), "{serialized}");
            assert!(!serialized.contains("ExamplePrivateValue"), "{serialized}");
            assert!(!serialized.contains("ExamplePrivateTool"), "{serialized}");
        }
    }
}
