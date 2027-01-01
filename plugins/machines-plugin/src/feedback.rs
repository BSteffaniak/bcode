//! Collect feedback reports from remote machines into the feedback store, deduplicated and
//! idempotently, and ensure deleting a machine fetches its reports first or warns when they
//! would be lost.

use std::time::Duration;

use bcode_client::BcodeClient;
use bcode_feedback_models::{
    ExportedReport, MAX_EXPORT_REPORTS, ReportFeedbackRequest, ReportState, StoredReport,
};
use bcode_machine_models::{Machine, MachineState};
use clap::Args;
use futures_util::future::BoxFuture;
use serde::Serialize;

use crate::choose::{AT_ONCE, One, Which, at_once, choose};
use crate::providers::Provider;
use crate::setup::{login, remote_within};

/// Marker separating shell login greetings from exported feedback JSON.
const MARK: &str = "--- bcode-feedback-export ---";
/// Timeout for fetching reports from one machine.
const FETCH_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 30 });

/// Arguments for `bcode machine feedback`.
#[derive(Debug, Default, Args)]
pub struct FeedbackArgs {
    /// Machines, by name or pattern such as 'web*'. Fetches from all running machines when empty.
    #[arg(value_name = "NAME")]
    pub names: Vec<String>,
    /// Fetch from every running machine.
    #[arg(long, conflicts_with = "names")]
    pub all: bool,
    /// Maximum reports to fetch per machine, from 1 to 500.
    #[arg(long, default_value_t = MAX_EXPORT_REPORTS)]
    pub limit: usize,
    /// Print JSON summary.
    #[arg(long)]
    pub json: bool,
}

/// Outcome of collecting feedback reports from one machine.
#[derive(Debug, Clone, Serialize)]
pub struct MachineFeedbackSummary {
    /// Provider id of the machine.
    pub provider: String,
    /// Machine name.
    pub machine: String,
    /// Total reports exported from the machine.
    pub fetched: usize,
    /// Reports newly filed as items.
    pub filed: usize,
    /// Reports attached as occurrences to existing items (or already imported).
    pub attached: usize,
    /// Reports held or queued for review.
    pub other: usize,
    /// Error if the machine could not be reached or imported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Shell command that exports reports (including any outbox reports and transcripts) from a
/// machine's local feedback database, returning `[]` immediately when no database exists.
fn export_command(limit: usize) -> String {
    let fallback_limit = limit.min(64);
    format!(
        r#"db="${{XDG_STATE_HOME:-$HOME/.local/state}}/bcode/feedback/feedback.db"
if [ ! -f "$db" ]; then
    printf -- '{MARK}\n[]\n'
    exit 0
fi
if ! command -v bcode >/dev/null 2>&1; then
    echo "bcode is not installed on this machine" >&2
    exit 1
fi
out=$(bcode feedback export-reports --limit {limit} --json 2>/dev/null)
if [ $? -eq 0 ] && [ -n "$out" ]; then
    printf -- '{MARK}\n%s\n' "$out"
    exit 0
fi
out=$(bcode feedback reports --limit {fallback_limit} --json 2>/dev/null)
if [ $? -eq 0 ] && [ -n "$out" ]; then
    printf -- '{MARK}\n%s\n' "$out"
    exit 0
fi
echo "failed to read feedback reports from $db" >&2
exit 1"#
    )
}

/// Parse the JSON payload emitted after [`MARK`], accepting either `Vec<ExportedReport>` or legacy
/// `Vec<StoredReport>` from an older Bcode on the machine.
pub fn parse_exported(output: &str) -> Result<Vec<ExportedReport>, String> {
    let (_, body) = output
        .rsplit_once(MARK)
        .ok_or_else(|| "unexpected output while reading machine feedback".to_owned())?;
    let trimmed = body.trim();
    if trimmed.is_empty() || trimmed == "[]" {
        return Ok(Vec::new());
    }
    if let Ok(exported) = serde_json::from_str::<Vec<ExportedReport>>(trimmed) {
        return Ok(exported);
    }
    if let Ok(stored) = serde_json::from_str::<Vec<StoredReport>>(trimmed) {
        return Ok(stored
            .into_iter()
            .map(|entry| ExportedReport {
                id: Some(entry.id),
                at_ms: entry.at_ms,
                delivery_id: None,
                report: entry.report,
                reporter: entry.reporter,
                transcript: None,
            })
            .collect());
    }
    Err("could not decode feedback reports from machine".to_owned())
}

/// Convert one exported report into an idempotent [`ReportFeedbackRequest`] stamped with the
/// machine's provenance.
#[must_use]
pub fn to_import_request(
    provider_id: &str,
    machine: &Machine,
    exported: ExportedReport,
) -> ReportFeedbackRequest {
    let mut reporter = exported.reporter;
    if reporter.machine.is_none() {
        reporter.machine = Some(machine.name.clone());
    }
    let delivery_id = exported.delivery_id.unwrap_or_else(|| match exported.id {
        Some(id) => format!("machine:{provider_id}:{}:r-{}", machine.id, id.0),
        None => format!("machine:{provider_id}:{}:at-{}", machine.id, exported.at_ms),
    });
    ReportFeedbackRequest {
        report: exported.report,
        reporter,
        delivery_id: Some(delivery_id),
        transcript: exported.transcript,
        reported_at_ms: Some(exported.at_ms),
    }
}

/// Fetch exported reports from one reachable machine without modifying the machine.
///
/// # Errors
/// Returns an error if the machine cannot be reached or its feedback database cannot be read.
pub async fn fetch_from_machine(
    provider: &Provider<'_>,
    machine: &Machine,
    limit: usize,
) -> Result<Vec<ExportedReport>, String> {
    let command = login(&export_command(limit));
    let (output, problem) = remote_within(provider, machine, &command, FETCH_TIMEOUT).await?;
    match parse_exported(&output) {
        Ok(reports) => Ok(reports),
        Err(parse_err) => Err(problem.unwrap_or(parse_err)),
    }
}

/// Fetch and import all feedback reports from one machine into the feedback store via `client`.
///
/// Running this repeatedly is completely idempotent: every report carries a deterministic
/// `delivery_id` so nothing is added twice.
pub async fn collect_one(
    client: &BcodeClient,
    provider: &Provider<'_>,
    machine: &Machine,
    limit: usize,
) -> MachineFeedbackSummary {
    let mut summary = MachineFeedbackSummary {
        provider: provider.info.provider_id.clone(),
        machine: machine.name.clone(),
        fetched: 0,
        filed: 0,
        attached: 0,
        other: 0,
        error: None,
    };
    let exported = match fetch_from_machine(provider, machine, limit).await {
        Ok(reports) => reports,
        Err(error) => {
            summary.error = Some(error);
            return summary;
        }
    };
    summary.fetched = exported.len();
    for entry in exported {
        let request = to_import_request(&provider.info.provider_id, machine, entry);
        match bcode_feedback_client::report(client, &request).await {
            Ok(receipt) => match receipt.state {
                ReportState::Filed => summary.filed += 1,
                ReportState::Attached => summary.attached += 1,
                _ => summary.other += 1,
            },
            Err(error) => {
                summary.error = Some(error.to_string());
                return summary;
            }
        }
    }
    summary
}

/// Collect feedback reports from one machine before deletion, if it is running.
///
/// Returns:
/// * `Ok(Some(count))` when `count` reports were fetched and saved.
/// * `Ok(None)` when the machine had no reports to collect.
/// * `Err(warning)` when reports could not be collected and would be lost if deleted.
pub async fn collect_before_delete(
    client: &BcodeClient,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<Option<usize>, String> {
    if provider.info.existing {
        return Ok(None);
    }
    if !matches!(
        machine.state,
        MachineState::Running | MachineState::Starting
    ) {
        return Err(
            "any uncollected feedback reports on this machine would be lost (machine is not running)"
                .to_owned(),
        );
    }
    let summary = collect_one(client, provider, machine, MAX_EXPORT_REPORTS).await;
    if let Some(error) = summary.error {
        return Err(format!(
            "feedback reports on this machine could not be fetched and would be lost ({error})"
        ));
    }
    if summary.fetched == 0 {
        Ok(None)
    } else {
        Ok(Some(summary.fetched))
    }
}

/// Run `bcode machine feedback`.
pub async fn run(
    client: &BcodeClient,
    providers: &crate::providers::Providers<'_>,
    args: FeedbackArgs,
) -> Result<(), String> {
    let limit = args.limit.clamp(1, MAX_EXPORT_REPORTS);
    let all = args.all || args.names.is_empty();
    let which = Which::new(&args.names, all);
    let chosen = choose(providers, &which).await;
    if !chosen.missing.is_empty() {
        return Err(chosen.missing.join("\n"));
    }
    let running: Vec<One<'_, '_>> = chosen
        .machines
        .into_iter()
        .filter(|one| {
            one.named
                || matches!(
                    one.machine.state,
                    MachineState::Running | MachineState::Starting
                )
        })
        .collect();
    let mut tasks: Vec<BoxFuture<'_, MachineFeedbackSummary>> = Vec::new();
    for one in running {
        tasks.push(Box::pin(async move {
            if !matches!(
                one.machine.state,
                MachineState::Running | MachineState::Starting
            ) {
                return MachineFeedbackSummary {
                    provider: one.provider.info.provider_id.clone(),
                    machine: one.machine.name.clone(),
                    fetched: 0,
                    filed: 0,
                    attached: 0,
                    other: 0,
                    error: Some("machine is not running".to_owned()),
                };
            }
            collect_one(client, one.provider, &one.machine, limit).await
        }));
    }
    let summaries = at_once(AT_ONCE, tasks).await;
    if args.json {
        let json = serde_json::to_string_pretty(&summaries).map_err(|error| error.to_string())?;
        println!("{json}");
    } else if summaries.is_empty() {
        println!("No running machines to collect feedback from.");
    } else {
        for summary in &summaries {
            if let Some(error) = &summary.error {
                println!("{}: failed ({error})", summary.machine);
            } else if summary.fetched == 0 {
                println!("{}: no reports", summary.machine);
            } else {
                println!(
                    "{}: fetched {} report{} ({} filed, {} attached/existing{})",
                    summary.machine,
                    summary.fetched,
                    if summary.fetched == 1 { "" } else { "s" },
                    summary.filed,
                    summary.attached,
                    if summary.other > 0 {
                        format!(", {} pending/held", summary.other)
                    } else {
                        String::new()
                    }
                );
            }
        }
    }
    let mut errors: Vec<String> = chosen.problems;
    for summary in &summaries {
        if let Some(error) = &summary.error {
            errors.push(format!("{}: {error}", summary.machine));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_feedback_models::{
        AgentReport, OccurrenceTranscript, ReportId, Reporter, ReporterKind,
    };
    use bcode_machine_models::MachineState;

    fn sample_machine(id: &str, name: &str) -> Machine {
        Machine {
            id: id.into(),
            name: name.into(),
            state: MachineState::Running,
            detail: None,
            stops_at: None,
            size: None,
        }
    }

    #[test]
    fn parse_exported_handles_empty_new_and_legacy_formats() {
        assert_eq!(
            parse_exported(&format!("hello\n{MARK}\n[]\n")).unwrap(),
            vec![]
        );

        let exported = vec![ExportedReport {
            id: Some(ReportId(7)),
            at_ms: 1234,
            delivery_id: Some("del-7".into()),
            report: AgentReport {
                app: "bcode".into(),
                title: "bug".into(),
                what_happened: "broke".into(),
                expected: None,
                impact: None,
                evidence: None,
                area: None,
                fingerprint: None,
            },
            reporter: Reporter::new(ReporterKind::Agent),
            transcript: Some(OccurrenceTranscript::new("hi".into(), false, Some(1))),
        }];
        let payload = format!(
            "banner\n{MARK}\n{}\n",
            serde_json::to_string(&exported).unwrap()
        );
        let parsed = parse_exported(&payload).unwrap();
        assert_eq!(parsed, exported);
    }

    #[test]
    fn to_import_request_stamps_machine_and_deterministic_delivery_id() {
        let machine = sample_machine("m-1", "web");
        let exported = ExportedReport {
            id: Some(ReportId(3)),
            at_ms: 5_000,
            delivery_id: None,
            report: AgentReport {
                app: "bcode".into(),
                title: "bug".into(),
                what_happened: "broke".into(),
                expected: None,
                impact: None,
                evidence: None,
                area: None,
                fingerprint: None,
            },
            reporter: Reporter::new(ReporterKind::Agent),
            transcript: None,
        };
        let req1 = to_import_request("boat", &machine, exported.clone());
        let req2 = to_import_request("boat", &machine, exported);
        assert_eq!(req1.reporter.machine.as_deref(), Some("web"));
        assert_eq!(req1.delivery_id.as_deref(), Some("machine:boat:m-1:r-3"));
        assert_eq!(req1.delivery_id, req2.delivery_id);
        assert_eq!(req1.reported_at_ms, Some(5_000));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fetch_from_machine_reads_reports_and_collect_before_delete_warns_when_stopped() {
        let mut fleet = crate::fleet::Fleet::new(["web", "off"]);
        if let Some(off) = fleet.fake.machines.iter_mut().find(|m| m.name == "off") {
            off.state = MachineState::Stopped;
        }
        // Put a feedback.db marker and custom fake bcode on `web` that serves `export-reports`.
        let fb_dir = fleet.home("web").join(".local/state/bcode/feedback");
        std::fs::create_dir_all(&fb_dir).unwrap();
        std::fs::write(fb_dir.join("feedback.db"), b"placeholder").unwrap();
        let exported = vec![ExportedReport {
            id: Some(ReportId(1)),
            at_ms: 9_000,
            delivery_id: None,
            report: AgentReport {
                app: "bcode".into(),
                title: "tool broken".into(),
                what_happened: "tool failed on machine".into(),
                expected: None,
                impact: None,
                evidence: None,
                area: Some("tools".into()),
                fingerprint: Some("tool_error:shell.run:internal".into()),
            },
            reporter: Reporter {
                kind: ReporterKind::Agent,
                session_id: Some("sess-web".into()),
                model: None,
                profile: None,
                app_version: Some("0.9.0".into()),
                machine: None,
                repository: Some("BSteffaniak/bcode".into()),
            },
            transcript: Some(OccurrenceTranscript::new(
                "user: run test\nassistant: tool failed".into(),
                false,
                Some(2),
            )),
        }];
        let json = serde_json::to_string(&exported).unwrap();
        fleet.write("web", "exported_feedback.json", &json);
        fleet.program(
            "web",
            "bcode",
            r#"#!/bin/sh
case "$*" in
"feedback export-reports "*) cat "$HOME/exported_feedback.json" ;;
*) exit 1 ;;
esac
"#,
        );

        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let chosen = choose(&providers, &Which::new(&[], true)).await;
        let web = chosen
            .machines
            .iter()
            .find(|one| one.machine.name == "web")
            .unwrap();
        let off = chosen
            .machines
            .iter()
            .find(|one| one.machine.name == "off")
            .unwrap();

        let fetched = fetch_from_machine(web.provider, &web.machine, 100)
            .await
            .unwrap();
        assert_eq!(fetched.len(), 1);
        assert_eq!(fetched[0].report.title, "tool broken");
        assert_eq!(
            fetched[0].transcript.as_ref().map(|t| t.text.as_str()),
            Some("user: run test\nassistant: tool failed")
        );

        // Stopped machine cannot be read, so collect_before_delete warns reports would be lost.
        let dummy_client = BcodeClient::default_endpoint_without_runtime_context();
        let warning = collect_before_delete(&dummy_client, off.provider, &off.machine)
            .await
            .unwrap_err();
        assert!(
            warning.contains("feedback reports") && warning.contains("lost"),
            "{warning}"
        );
    }
}
