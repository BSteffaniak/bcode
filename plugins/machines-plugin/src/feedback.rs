//! Collect feedback reports from remote machines into the feedback store, deduplicated and
//! idempotently, and ensure deleting a machine fetches its reports first or warns when they
//! would be lost.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use bcode_client::BcodeClient;
use bcode_feedback_models::{
    ExportReportsPage, ExportedReport, MAX_EXPORT_REPORTS, ReportFeedbackRequest, ReportId,
    ReportState, StoredReport,
};
use bcode_machine_models::{Machine, MachineState};
use clap::Args;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::choose::{AT_ONCE, One, Which, at_once, choose};
use crate::providers::Provider;
use crate::setup::{login, remote_within};

/// Marker separating shell login greetings from exported feedback JSON (`ExportReportsPage`).
const MARK: &str = "--- bcode-feedback-export ---";
/// Marker emitted when falling back to legacy `bcode feedback reports` on an older Bcode binary.
const MARK_LEGACY: &str = "--- bcode-feedback-export-legacy ---";
/// End marker framing a complete exported feedback JSON payload so truncated or marker-only
/// outputs are always rejected.
const MARK_END: &str = "--- bcode-feedback-export-end ---";
/// Legacy `bcode feedback reports` limit.
const LEGACY_LIMIT: usize = 64;
/// Safety ceiling on export pages fetched per machine (200 × 500 = 100,000 reports).
const MAX_EXPORT_PAGES: usize = 200;
/// Timeout for fetching one page of reports from one machine.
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
    /// Maximum reports to fetch per page from each machine, from 1 to 500.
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
    /// Reports bound to a different feedback service and preserved locally without forwarding.
    #[serde(default)]
    pub preserved_other_target: usize,
    /// Reports with an unknown destination preserved locally in quarantine without forwarding.
    #[serde(default)]
    pub preserved_unknown_target: usize,
    /// Warning if export could not prove completeness (e.g. legacy fallback without transcripts).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Error if the machine could not be reached or imported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One decoded page fetched from a machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedPage {
    /// Decoded export page.
    pub page: ExportReportsPage,
    /// True when produced by legacy `bcode feedback reports` (no transcripts, max 64 reports).
    pub legacy: bool,
}

/// Shell command that exports one page of reports (including outbox rows and transcripts) from a
/// machine's feedback database, honoring `BCODE_STATE_DIR` and `XDG_STATE_HOME`.
///
/// Only falls back to legacy `bcode feedback reports` when `bcode` exits with code 2 reporting an
/// unrecognized `export-reports` subcommand (older Bcode version). Real export failures propagate
/// as errors so deletion never silently drops reports.
fn export_command(
    limit: usize,
    after_report_id: Option<ReportId>,
    after_outbox_id: Option<u64>,
) -> String {
    let fallback_limit = limit.min(LEGACY_LIMIT);
    let mut cursor_args = String::new();
    if let Some(id) = after_report_id {
        let _ = write!(cursor_args, " --after-report-id {}", id.0);
    }
    if let Some(id) = after_outbox_id {
        let _ = write!(cursor_args, " --after-outbox-id {id}");
    }
    let allow_legacy = after_report_id.is_none() && after_outbox_id.is_none();
    let legacy_block = if allow_legacy {
        format!(
            r#"if [ "$status" -eq 2 ] && grep -qiE 'unrecognized subcommand|unexpected argument' "$err_file"; then
    out=$(bcode feedback reports --limit {fallback_limit} --json 2>"$err_file")
    if [ $? -eq 0 ] && [ -n "$out" ]; then
        printf -- '{MARK_LEGACY}\n%s\n{MARK_END}\n' "$out"
        exit 0
    fi
fi"#
        )
    } else {
        String::new()
    };
    format!(
        r#"state_root="${{BCODE_STATE_DIR:-${{XDG_STATE_HOME:-$HOME/.local/state}}/bcode}}"
db="$state_root/feedback/feedback.db"
if [ ! -f "$db" ]; then
    printf -- '{MARK}\n{{"reports":[],"has_more":false}}\n{MARK_END}\n'
    exit 0
fi
if ! command -v bcode >/dev/null 2>&1; then
    echo "bcode is not installed on this machine" >&2
    exit 1
fi
err_file=$(mktemp)
trap 'rm -f "$err_file"' EXIT
out=$(bcode feedback export-reports --limit {limit}{cursor_args} --json 2>"$err_file")
status=$?
if [ "$status" -eq 0 ] && [ -n "$out" ]; then
    printf -- '{MARK}\n%s\n{MARK_END}\n' "$out"
    exit 0
fi
{legacy_block}
cat "$err_file" >&2
echo "failed to read feedback reports from $db" >&2
exit 1"#
    )
}

/// Extract a non-empty payload framed strictly between standalone `start_marker` and [`MARK_END`]
/// lines so embedded marker substrings inside JSON report content cannot split the frame.
fn extract_framed_body(output: &str, start_marker: &str) -> Result<Option<String>, String> {
    let lines: Vec<&str> = output
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .collect();
    let Some(start_idx) = lines.iter().rposition(|line| *line == start_marker) else {
        return Ok(None);
    };
    let Some(end_offset) = lines[start_idx + 1..]
        .iter()
        .position(|line| *line == MARK_END)
    else {
        return Err("incomplete feedback export output from machine".to_owned());
    };
    let body = lines[start_idx + 1..start_idx + 1 + end_offset].join("\n");
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err("empty feedback export payload from machine".to_owned());
    }
    Ok(Some(trimmed.to_owned()))
}

/// Parse the complete framed JSON payload emitted between [`MARK`] (or [`MARK_LEGACY`]) and
/// [`MARK_END`].
///
/// Rejects marker-only, empty, unframed, or truncated payloads so interrupted exports are never
/// mistaken for an empty feedback database.
pub fn parse_exported_page(output: &str) -> Result<FetchedPage, String> {
    if let Some(trimmed) = extract_framed_body(output, MARK_LEGACY)? {
        let stored = serde_json::from_str::<Vec<StoredReport>>(&trimmed)
            .map_err(|_| "could not decode legacy feedback reports from machine".to_owned())?;
        let has_more = stored.len() >= LEGACY_LIMIT;
        let reports = stored
            .into_iter()
            .map(|entry| ExportedReport {
                id: Some(entry.id),
                at_ms: entry.at_ms,
                delivery_id: None,
                report: entry.report,
                reporter: entry.reporter,
                transcript: None,
                target_origin: None,
                destination_unknown: false,
            })
            .collect();
        return Ok(FetchedPage {
            page: ExportReportsPage {
                reports,
                next_report_id: None,
                next_outbox_id: None,
                has_more,
            },
            legacy: true,
        });
    }
    let trimmed = extract_framed_body(output, MARK)?
        .ok_or_else(|| "unexpected output while reading machine feedback".to_owned())?;
    if let Ok(page) = serde_json::from_str::<ExportReportsPage>(&trimmed) {
        return Ok(FetchedPage {
            page,
            legacy: false,
        });
    }
    if let Ok(reports) = serde_json::from_str::<Vec<ExportedReport>>(&trimmed) {
        return Ok(FetchedPage {
            page: ExportReportsPage {
                reports,
                next_report_id: None,
                next_outbox_id: None,
                has_more: false,
            },
            legacy: false,
        });
    }
    Err("could not decode feedback reports from machine".to_owned())
}

/// Convert one exported report into an idempotent [`ReportFeedbackRequest`] marked `imported: true`
/// so collector-side enrichment never attaches local transcripts or overwrites missing origin
/// metadata.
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
    let delivery_id = exported.delivery_id.unwrap_or_else(|| {
        let content_hash =
            fallback_content_hash(&exported.report, &reporter, exported.transcript.as_ref());
        match exported.id {
            Some(id) => format!(
                "machine:{provider_id}:{}:r-{}-{content_hash}",
                machine.id, id.0
            ),
            None => format!(
                "machine:{provider_id}:{}:at-{}-{content_hash}",
                machine.id, exported.at_ms
            ),
        }
    });
    // Fail closed even against older remote binaries that predate `destination_unknown`: an
    // outbox-only export (`id: None`) without a bound `target_origin` has an unknown destination.
    let destination_unknown =
        exported.destination_unknown || (exported.id.is_none() && exported.target_origin.is_none());
    ReportFeedbackRequest {
        report: exported.report,
        reporter,
        delivery_id: Some(delivery_id),
        transcript: exported.transcript,
        reported_at_ms: Some(exported.at_ms),
        imported: true,
        target_origin: exported.target_origin,
        destination_unknown,
    }
}

/// Short deterministic SHA-256 hex suffix so recreated source databases that reuse row IDs (e.g.
/// `r-1`) for different reports do not collide on fallback `delivery_id`.
fn fallback_content_hash(
    report: &bcode_feedback_models::AgentReport,
    reporter: &bcode_feedback_models::Reporter,
    transcript: Option<&bcode_feedback_models::OccurrenceTranscript>,
) -> String {
    let payload = serde_json::json!({
        "report": report,
        "reporter": {
            "kind": reporter.kind,
            "session_id": reporter.session_id,
            "model": reporter.model,
            "profile": reporter.profile,
            "app_version": reporter.app_version,
            "repository": reporter.repository,
        },
        "transcript": transcript.map(|t| (&t.text, t.truncated, t.events)),
    });
    let digest = Sha256::digest(payload.to_string().as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Persisted resume cursor for an incomplete paged export so retries progress beyond
/// [`MAX_EXPORT_PAGES`] or recover after a later-page failure without restarting from page 1.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
struct FeedbackCursor {
    after_report_id: Option<ReportId>,
    after_outbox_id: Option<u64>,
}

fn cursor_path(provider_id: &str, machine_id: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(provider_id.as_bytes());
    hasher.update([0]);
    hasher.update(machine_id.as_bytes());
    let digest = hasher.finalize();
    let mut key = String::with_capacity(32);
    for byte in &digest[..16] {
        let _ = write!(key, "{byte:02x}");
    }
    crate::record::directory()
        .join("feedback-cursors")
        .join(format!("{key}.json"))
}

fn load_cursor(provider_id: &str, machine_id: &str) -> Option<FeedbackCursor> {
    let bytes = std::fs::read(cursor_path(provider_id, machine_id)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save_cursor(provider_id: &str, machine_id: &str, cursor: &FeedbackCursor) {
    let path = cursor_path(provider_id, machine_id);
    if let Some(parent) = path.parent() {
        let _ = bcode_confined_fs::create_private_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(cursor) {
        let _ = crate::claude::write_private(&path, &text);
    }
}

/// Remove any saved feedback export resume cursor for a machine (for example after complete
/// collection or machine deletion).
pub fn clear_cursor(provider_id: &str, machine_id: &str) {
    let _ = std::fs::remove_file(cursor_path(provider_id, machine_id));
}

async fn fetch_page_from_machine(
    provider: &Provider<'_>,
    machine: &Machine,
    page_limit: usize,
    after_report_id: Option<ReportId>,
    after_outbox_id: Option<u64>,
) -> Result<FetchedPage, String> {
    let command = login(&export_command(
        page_limit,
        after_report_id,
        after_outbox_id,
    ));
    let (output, problem) = remote_within(provider, machine, &command, FETCH_TIMEOUT).await?;
    if let Some(problem) = problem {
        return Err(problem);
    }
    parse_exported_page(&output)
}

/// Fetch all exported reports from one reachable machine by paging until exhaustion (test helper;
/// production collection streams and releases pages incrementally in `collect_one_with`).
///
/// Returns `(reports, warning)` where `warning` is set if the machine only supported legacy
/// `bcode feedback reports` (no transcripts, capped at 64).
///
/// # Errors
/// Returns an error if the machine cannot be reached, its export command fails, pagination does
/// not advance, or more reports remain beyond [`MAX_EXPORT_PAGES`].
#[cfg(test)]
pub async fn fetch_from_machine(
    provider: &Provider<'_>,
    machine: &Machine,
    page_limit: usize,
) -> Result<(Vec<ExportedReport>, Option<String>), String> {
    let page_limit = page_limit.clamp(1, MAX_EXPORT_REPORTS);
    let mut all = Vec::new();
    let mut after_report_id = None;
    let mut after_outbox_id = None;

    for _ in 0..MAX_EXPORT_PAGES {
        let fetched = fetch_page_from_machine(
            provider,
            machine,
            page_limit,
            after_report_id,
            after_outbox_id,
        )
        .await?;
        if fetched.legacy {
            let truncated = fetched.page.has_more;
            all.extend(fetched.page.reports);
            let warning = legacy_warning(truncated, !all.is_empty());
            return Ok((all, warning));
        }
        all.extend(fetched.page.reports);
        if !fetched.page.has_more {
            return Ok((all, None));
        }
        let next = (fetched.page.next_report_id, fetched.page.next_outbox_id);
        if next == (after_report_id, after_outbox_id) || next == (None, None) {
            return Err("feedback export pagination stalled before finishing".to_owned());
        }
        (after_report_id, after_outbox_id) = next;
    }
    Err(format!(
        "feedback export truncated after {} reports ({MAX_EXPORT_PAGES} pages); more reports remain on machine",
        all.len()
    ))
}

fn legacy_warning(truncated: bool, had_reports: bool) -> Option<String> {
    if truncated {
        Some(
            "older Bcode on this machine exported at most 64 reports without transcripts; additional reports may remain uncollected"
                .to_owned(),
        )
    } else if had_reports {
        Some("older Bcode on this machine exported reports without transcripts".to_owned())
    } else {
        None
    }
}

fn record_receipt(
    summary: &mut MachineFeedbackSummary,
    receipt: &bcode_feedback_models::ReportReceipt,
) {
    match receipt.state {
        ReportState::Filed => summary.filed += 1,
        ReportState::Attached => summary.attached += 1,
        ReportState::Received
            if receipt
                .message
                .starts_with("preserved locally (unknown destination, ") =>
        {
            summary.preserved_unknown_target += 1;
            summary.other += 1;
        }
        ReportState::Received if receipt.message.starts_with("preserved locally for ") => {
            summary.preserved_other_target += 1;
            summary.other += 1;
        }
        _ => summary.other += 1,
    }
}

/// Submit one imported report to the local feedback plugin via `client` (or the installed offline
/// test sink under `#[cfg(test)]`).
async fn submit_report(
    client: &BcodeClient,
    request: &ReportFeedbackRequest,
) -> Result<bcode_feedback_models::ReportReceipt, String> {
    #[cfg(test)]
    if let Some(result) = test_support::try_submit(request) {
        return result;
    }
    bcode_feedback_client::report(client, request)
        .await
        .map_err(|error| error.to_string())
}

/// Fetch and import all feedback reports from one machine into the feedback store via `client`.
///
/// Running this repeatedly is completely idempotent: every report carries a deterministic
/// `delivery_id` so nothing is added twice. Pages are streamed and released incrementally, and an
/// incomplete run saves a local resume cursor so retries continue past [`MAX_EXPORT_PAGES`] or
/// later-page failures without discarding earlier imports.
pub async fn collect_one(
    client: &BcodeClient,
    provider: &Provider<'_>,
    machine: &Machine,
    limit: usize,
) -> MachineFeedbackSummary {
    collect_one_with(provider, machine, limit, |request| async move {
        submit_report(client, &request).await
    })
    .await
}

async fn collect_one_with<F, Fut>(
    provider: &Provider<'_>,
    machine: &Machine,
    limit: usize,
    mut submit: F,
) -> MachineFeedbackSummary
where
    F: FnMut(ReportFeedbackRequest) -> Fut,
    Fut: std::future::Future<Output = Result<bcode_feedback_models::ReportReceipt, String>>,
{
    let page_limit = limit.clamp(1, MAX_EXPORT_REPORTS);
    let mut summary = MachineFeedbackSummary {
        provider: provider.info.provider_id.clone(),
        machine: machine.name.clone(),
        fetched: 0,
        filed: 0,
        attached: 0,
        other: 0,
        preserved_other_target: 0,
        preserved_unknown_target: 0,
        warning: None,
        error: None,
    };
    let mut cursor = load_cursor(&provider.info.provider_id, &machine.id).unwrap_or_default();

    for _ in 0..MAX_EXPORT_PAGES {
        let fetched = match fetch_page_from_machine(
            provider,
            machine,
            page_limit,
            cursor.after_report_id,
            cursor.after_outbox_id,
        )
        .await
        {
            Ok(page) => page,
            Err(error) => {
                if summary.fetched > 0 {
                    summary.warning = Some(format!(
                        "collection stopped early after {} report(s); remaining reports on this machine were not collected",
                        summary.fetched
                    ));
                }
                summary.error = Some(error);
                return summary;
            }
        };

        let legacy = fetched.legacy;
        let has_more = fetched.page.has_more;
        let next = FeedbackCursor {
            after_report_id: fetched.page.next_report_id,
            after_outbox_id: fetched.page.next_outbox_id,
        };

        // Stream and release this validated page immediately before fetching the next page.
        for entry in fetched.page.reports {
            summary.fetched += 1;
            let request = to_import_request(&provider.info.provider_id, machine, entry);
            match submit(request).await {
                Ok(receipt) => record_receipt(&mut summary, &receipt),
                Err(error) => {
                    let imported = summary.filed + summary.attached + summary.other;
                    summary.warning = Some(format!(
                        "collection stopped early after importing {imported} of {} fetched report(s); retry to resume",
                        summary.fetched
                    ));
                    summary.error = Some(error);
                    return summary;
                }
            }
        }

        if legacy {
            clear_cursor(&provider.info.provider_id, &machine.id);
            summary.warning = legacy_warning(has_more, summary.fetched > 0);
            return summary;
        }
        if !has_more {
            clear_cursor(&provider.info.provider_id, &machine.id);
            return summary;
        }
        if next == cursor || (next.after_report_id.is_none() && next.after_outbox_id.is_none()) {
            if summary.fetched > 0 {
                summary.warning = Some(format!(
                    "collection stopped early after {} report(s); remaining reports on this machine were not collected",
                    summary.fetched
                ));
            }
            summary.error = Some("feedback export pagination stalled before finishing".to_owned());
            return summary;
        }
        cursor = next;
        save_cursor(&provider.info.provider_id, &machine.id, &cursor);
    }

    summary.warning = Some(format!(
        "feedback export reached the {MAX_EXPORT_PAGES}-page safety limit after {} report(s); more reports remain on machine — rerun `bcode machine feedback` to continue",
        summary.fetched
    ));
    summary
}

fn preserved_summary_note(other_target: usize, unknown_target: usize) -> Option<String> {
    let mut parts = Vec::new();
    if unknown_target > 0 {
        parts.push(format!(
            "{unknown_target} report(s) had an unknown destination and were preserved locally in quarantine without forwarding"
        ));
    }
    if other_target > 0 {
        parts.push(format!(
            "{other_target} report(s) were bound to a different feedback service and preserved locally without forwarding"
        ));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("; "))
    }
}

/// Collect feedback reports from one machine before deletion, if it is running.
///
/// Returns:
/// * `Ok(Some(count))` when all `count` reports were fetched and saved completely.
/// * `Ok(None)` when the machine had no reports to collect.
/// * `Err(warning)` when reports could not be completely collected (machine stopped, export
///   failed, truncated, legacy fallback, or destination mismatch preserved locally) and need
///   attention before deletion.
pub async fn collect_before_delete(
    client: &BcodeClient,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Result<Option<usize>, String> {
    collect_before_delete_with(provider, machine, |request| async move {
        submit_report(client, &request).await
    })
    .await
}

/// Collect feedback from a machine before automatic deletion (replacement, unused replacement
/// cleanup, or disposable builder teardown).
///
/// Logs successful collection to stderr; returns `Some(warning)` (and logs it to stderr) when
/// feedback could not be collected or was preserved locally without forwarding so callers can also
/// record a persistent user-visible warning before deleting the machine.
pub async fn collect_for_auto_delete(
    client: &BcodeClient,
    provider: &Provider<'_>,
    machine: &Machine,
) -> Option<String> {
    if provider.info.existing {
        return None;
    }
    match collect_before_delete(client, provider, machine).await {
        Ok(Some(count)) => {
            eprintln!(
                "{}: collected {count} feedback report{}",
                machine.name,
                if count == 1 { "" } else { "s" }
            );
            None
        }
        Ok(None) => None,
        Err(warning) => {
            eprintln!("{}: warning: {warning}", machine.name);
            Some(warning)
        }
    }
}

async fn collect_before_delete_with<F, Fut>(
    provider: &Provider<'_>,
    machine: &Machine,
    submit: F,
) -> Result<Option<usize>, String>
where
    F: FnMut(ReportFeedbackRequest) -> Fut,
    Fut: std::future::Future<Output = Result<bcode_feedback_models::ReportReceipt, String>>,
{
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
    let summary = collect_one_with(provider, machine, MAX_EXPORT_REPORTS, submit).await;
    if let Some(error) = summary.error {
        return Err(format!(
            "feedback reports on this machine could not be fetched and would be lost ({error})"
        ));
    }
    if let Some(warning) = summary.warning {
        return Err(format!(
            "feedback collection may be incomplete and remaining data would be lost ({warning})"
        ));
    }
    if let Some(preserved_note) = preserved_summary_note(
        summary.preserved_other_target,
        summary.preserved_unknown_target,
    ) {
        return Err(format!(
            "all feedback reports were fetched and preserved locally (not lost), but not forwarded ({preserved_note})"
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
                    preserved_other_target: 0,
                    preserved_unknown_target: 0,
                    warning: None,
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
            if summary.fetched > 0 {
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
            } else if summary.error.is_none() {
                println!("{}: no reports", summary.machine);
            }
            if let Some(warning) = &summary.warning {
                println!("{}: warning: {warning}", summary.machine);
            }
            if let Some(preserved_note) = preserved_summary_note(
                summary.preserved_other_target,
                summary.preserved_unknown_target,
            ) {
                println!("{}: note: {preserved_note}", summary.machine);
            }
            if let Some(error) = &summary.error {
                println!("{}: failed ({error})", summary.machine);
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
pub mod test_support {
    use std::sync::{Arc, Mutex, MutexGuard};

    use bcode_feedback_models::{ReportFeedbackRequest, ReportId, ReportReceipt, ReportState};

    type Sink = Arc<Mutex<Vec<ReportFeedbackRequest>>>;

    static ACTIVE: Mutex<Option<Sink>> = Mutex::new(None);
    static SERIAL: Mutex<()> = Mutex::new(());

    /// Scoped test hook intercepting `feedback::submit_report` so offline replacement and
    /// pre-delete tests can verify submitted reports without a running daemon.
    pub struct TestFeedbackSink {
        captured: Sink,
        _lock: MutexGuard<'static, ()>,
    }

    impl TestFeedbackSink {
        #[must_use]
        pub fn install() -> Self {
            let lock = SERIAL
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let captured = Arc::new(Mutex::new(Vec::new()));
            *ACTIVE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&captured));
            Self {
                captured,
                _lock: lock,
            }
        }

        #[must_use]
        pub fn take(&self) -> Vec<ReportFeedbackRequest> {
            std::mem::take(
                &mut *self
                    .captured
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
        }
    }

    impl Drop for TestFeedbackSink {
        fn drop(&mut self) {
            *ACTIVE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }

    pub(super) fn try_submit(
        request: &ReportFeedbackRequest,
    ) -> Option<Result<ReportReceipt, String>> {
        let sink = ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        let mut items = sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        items.push(request.clone());
        let id = u64::try_from(items.len()).unwrap_or(u64::MAX);
        drop(items);
        Some(Ok(ReportReceipt {
            report: ReportId(id),
            state: ReportState::Filed,
            item: None,
            message: "captured by test sink".to_owned(),
        }))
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

    fn sample_exported(id: Option<u64>, title: &str, transcript: Option<&str>) -> ExportedReport {
        ExportedReport {
            id: id.map(ReportId),
            at_ms: 5_000,
            delivery_id: None,
            report: AgentReport {
                app: "bcode".into(),
                title: title.into(),
                what_happened: format!("details for {title}"),
                expected: None,
                impact: None,
                evidence: None,
                area: None,
                fingerprint: None,
            },
            reporter: Reporter::new(ReporterKind::Agent),
            transcript: transcript
                .map(|text| OccurrenceTranscript::new(text.into(), false, Some(1))),
            target_origin: None,
            destination_unknown: false,
        }
    }

    #[test]
    fn parse_exported_handles_paged_and_legacy_formats() {
        let empty =
            parse_exported_page(&format!("hello\n{MARK}\n{{\"reports\":[]}}\n{MARK_END}\n"))
                .unwrap();
        assert_eq!(empty.page.reports, Vec::new());
        assert!(!empty.page.has_more);
        assert!(!empty.legacy);

        let page = ExportReportsPage {
            reports: vec![sample_exported(Some(7), "bug", Some("hi"))],
            next_report_id: Some(ReportId(7)),
            next_outbox_id: None,
            has_more: true,
        };
        let payload = format!(
            "banner\n{MARK}\n{}\n{MARK_END}\n",
            serde_json::to_string(&page).unwrap()
        );
        let parsed = parse_exported_page(&payload).unwrap();
        assert_eq!(parsed.page, page);
        assert!(!parsed.legacy);

        let legacy_empty =
            parse_exported_page(&format!("banner\n{MARK_LEGACY}\n[]\n{MARK_END}\n")).unwrap();
        assert_eq!(legacy_empty.page.reports, Vec::new());
        assert!(legacy_empty.legacy);

        // Embedded marker strings inside JSON values must not split standalone-line framing.
        let embedded = ExportReportsPage {
            reports: vec![sample_exported(
                Some(2),
                &format!("mentions {MARK} and {MARK_END}"),
                None,
            )],
            next_report_id: Some(ReportId(2)),
            next_outbox_id: None,
            has_more: false,
        };
        let embedded_json = serde_json::to_string(&embedded).unwrap();
        let parsed_embedded =
            parse_exported_page(&format!("banner\n{MARK}\n{embedded_json}\n{MARK_END}\n")).unwrap();
        assert_eq!(parsed_embedded.page.reports.len(), 1);
        assert!(
            parsed_embedded.page.reports[0]
                .report
                .title
                .contains(MARK_END)
        );
    }

    #[test]
    fn to_import_request_marks_imported_preserves_unknowns_and_avoids_id_reuse_collision() {
        let machine = sample_machine("m-1", "web");
        let first = sample_exported(Some(1), "bug A", None);
        let second_same_id = sample_exported(Some(1), "bug B after db recreate", None);

        let req1 = to_import_request("boat", &machine, first.clone());
        let req1_again = to_import_request("boat", &machine, first);
        let req2 = to_import_request("boat", &machine, second_same_id);

        assert!(req1.imported);
        assert_eq!(req1.reporter.machine.as_deref(), Some("web"));
        assert_eq!(req1.reporter.app_version, None);
        assert_eq!(req1.delivery_id, req1_again.delivery_id);
        assert_ne!(
            req1.delivery_id, req2.delivery_id,
            "different content reusing row id r-1 must get distinct fallback delivery_id"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fetch_pages_beyond_500_includes_outbox_transcript() {
        let fleet = crate::fleet::Fleet::new(["paged"]);
        let paged_db_dir = fleet.home("paged").join(".local/state/bcode/feedback");
        std::fs::create_dir_all(&paged_db_dir).unwrap();
        std::fs::write(paged_db_dir.join("feedback.db"), b"placeholder").unwrap();
        let page1 = ExportReportsPage {
            reports: (1..=500u64)
                .map(|i| sample_exported(Some(i), &format!("stored-{i}"), None))
                .collect(),
            next_report_id: Some(ReportId(500)),
            next_outbox_id: None,
            has_more: true,
        };
        let page2 = ExportReportsPage {
            reports: vec![
                sample_exported(Some(501), "stored-501", None),
                sample_exported(None, "queued-outbox", Some("queued transcript")),
            ],
            next_report_id: Some(ReportId(501)),
            next_outbox_id: None,
            has_more: false,
        };
        fleet.write(
            "paged",
            "page1.json",
            &serde_json::to_string(&page1).unwrap(),
        );
        fleet.write(
            "paged",
            "page2.json",
            &serde_json::to_string(&page2).unwrap(),
        );
        fleet.program(
            "paged",
            "bcode",
            r#"#!/bin/sh
case "$*" in
*"--after-report-id 500"*) cat "$HOME/page2.json" ;;
"feedback export-reports "*) cat "$HOME/page1.json" ;;
*) exit 1 ;;
esac
"#,
        );

        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let chosen = choose(&providers, &Which::new(&[], true)).await;
        let target = &chosen.machines[0];
        let (fetched, warning) =
            fetch_from_machine(target.provider, &target.machine, MAX_EXPORT_REPORTS)
                .await
                .unwrap();
        assert_eq!(fetched.len(), 502);
        assert!(warning.is_none());
        assert_eq!(fetched[500].report.title, "stored-501");
        assert_eq!(
            fetched[501].transcript.as_ref().map(|t| t.text.as_str()),
            Some("queued transcript")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_export_warns_without_legacy_fallback_and_custom_state_dir_is_honored() {
        let mut fleet = crate::fleet::Fleet::new(["broken", "off", "customstate"]);
        if let Some(off) = fleet.fake.machines.iter_mut().find(|m| m.name == "off") {
            off.state = MachineState::Stopped;
        }

        let broken_db_dir = fleet.home("broken").join(".local/state/bcode/feedback");
        std::fs::create_dir_all(&broken_db_dir).unwrap();
        std::fs::write(broken_db_dir.join("feedback.db"), b"placeholder").unwrap();
        fleet.program(
            "broken",
            "bcode",
            r#"#!/bin/sh
case "$*" in
"feedback export-reports "*) echo "database corrupt" >&2; exit 1 ;;
"feedback reports "*) echo '[]' ;;
*) exit 1 ;;
esac
"#,
        );

        let custom_dir = fleet.home("customstate").join("custom-state");
        std::fs::create_dir_all(custom_dir.join("feedback")).unwrap();
        std::fs::write(custom_dir.join("feedback/feedback.db"), b"placeholder").unwrap();
        fleet.write(
            "customstate",
            ".profile",
            "PATH=\"$HOME/bin:$PATH\"; BCODE_STATE_DIR=\"$HOME/custom-state\"; export PATH BCODE_STATE_DIR\n",
        );
        let custom_page = ExportReportsPage {
            reports: vec![sample_exported(Some(1), "from-custom-state", None)],
            next_report_id: Some(ReportId(1)),
            next_outbox_id: None,
            has_more: false,
        };
        fleet.write(
            "customstate",
            "custom.json",
            &serde_json::to_string(&custom_page).unwrap(),
        );
        fleet.program(
            "customstate",
            "bcode",
            r#"#!/bin/sh
case "$*" in
"feedback export-reports "*) cat "$HOME/custom.json" ;;
*) exit 1 ;;
esac
"#,
        );

        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let chosen = choose(&providers, &Which::new(&[], true)).await;
        let find = |name: &str| {
            chosen
                .machines
                .iter()
                .find(|one| one.machine.name == name)
                .unwrap()
        };

        let dummy_client = BcodeClient::default_endpoint_without_runtime_context();
        let broken_err = collect_before_delete(
            &dummy_client,
            find("broken").provider,
            &find("broken").machine,
        )
        .await
        .unwrap_err();
        assert!(
            broken_err.contains("could not be fetched") && broken_err.contains("lost"),
            "{broken_err}"
        );

        let off_err =
            collect_before_delete(&dummy_client, find("off").provider, &find("off").machine)
                .await
                .unwrap_err();
        assert!(
            off_err.contains("feedback reports") && off_err.contains("lost"),
            "{off_err}"
        );

        let (custom_fetched, _) = fetch_from_machine(
            find("customstate").provider,
            &find("customstate").machine,
            MAX_EXPORT_REPORTS,
        )
        .await
        .unwrap();
        assert_eq!(custom_fetched.len(), 1);
        assert_eq!(custom_fetched[0].report.title, "from-custom-state");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pull_collection_and_pre_delete_carry_target_origin_and_warn_on_mismatch() {
        let fleet = crate::fleet::Fleet::new(["service-a-vm"]);
        let db_dir = fleet
            .home("service-a-vm")
            .join(".local/state/bcode/feedback");
        std::fs::create_dir_all(&db_dir).unwrap();
        std::fs::write(db_dir.join("feedback.db"), b"placeholder").unwrap();

        let mut bound_for_a = sample_exported(None, "queued for service A", Some("secret-A-tx"));
        bound_for_a.delivery_id = Some("outbox-a-1".into());
        bound_for_a.target_origin = Some("https://service-a.example".into());
        let page = ExportReportsPage {
            reports: vec![bound_for_a],
            next_report_id: None,
            next_outbox_id: None,
            has_more: false,
        };
        fleet.write(
            "service-a-vm",
            "export.json",
            &serde_json::to_string(&page).unwrap(),
        );
        fleet.program(
            "service-a-vm",
            "bcode",
            r#"#!/bin/sh
case "$*" in
"feedback export-reports "*) cat "$HOME/export.json" ;;
*) exit 1 ;;
esac
"#,
        );

        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let chosen = choose(&providers, &Which::new(&[], true)).await;
        let target = &chosen.machines[0];

        // Ordinary collection: request carries target_origin = A and imported = true; when the
        // collector preserves it locally rather than forwarding to B, summary warns cleanly.
        let mut seen_targets = Vec::new();
        let summary = collect_one_with(
            target.provider,
            &target.machine,
            MAX_EXPORT_REPORTS,
            |request| {
                assert!(request.imported);
                seen_targets.push(request.target_origin.clone());
                async move {
                    let intended = request.target_origin.as_deref().unwrap();
                    Ok(bcode_feedback_models::ReportReceipt {
                        report: ReportId(1),
                        state: ReportState::Received,
                        item: None,
                        message: format!(
                            "preserved locally for {intended} (outbox-1); not forwarded to configured remote https://service-b.example"
                        ),
                    })
                }
            },
        )
        .await;
        assert_eq!(seen_targets, vec![Some("https://service-a.example".into())]);
        assert_eq!(summary.fetched, 1);
        assert_eq!(summary.filed, 0);
        assert_eq!(summary.other, 1);
        assert_eq!(summary.preserved_other_target, 1);
        assert_eq!(summary.preserved_unknown_target, 0);
        assert!(summary.error.is_none());
        assert!(summary.warning.is_none());

        // Pre-delete collection: preserves without forwarding and reports truthfully that reports
        // were preserved locally (not lost).
        let delete_notice =
            collect_before_delete_with(target.provider, &target.machine, |request| {
                assert_eq!(
                    request.target_origin.as_deref(),
                    Some("https://service-a.example")
                );
                assert!(!request.destination_unknown);
                async move {
                    Ok(bcode_feedback_models::ReportReceipt {
                        report: ReportId(1),
                        state: ReportState::Received,
                        item: None,
                        message: "preserved locally for https://service-a.example (outbox-1); not forwarded to configured remote https://service-b.example".into(),
                    })
                }
            })
            .await
            .unwrap_err();
        assert!(
            delete_notice.contains("preserved locally (not lost)")
                && delete_notice.contains("preserved locally without forwarding")
                && !delete_notice.contains("remaining data would be lost"),
            "{delete_notice}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pull_collection_and_pre_delete_fail_closed_on_unknown_destination_outbox() {
        let fleet = crate::fleet::Fleet::new(["legacy-outbox-vm"]);
        let db_dir = fleet
            .home("legacy-outbox-vm")
            .join(".local/state/bcode/feedback");
        std::fs::create_dir_all(&db_dir).unwrap();
        std::fs::write(db_dir.join("feedback.db"), b"placeholder").unwrap();

        // Outbox-only row (`id: None`) with no target_origin (even if exported by an older binary
        // that omitted `destination_unknown`).
        let mut unknown_outbox = sample_exported(None, "legacy unbound", Some("secret-legacy-tx"));
        unknown_outbox.delivery_id = Some("legacy-1".into());
        unknown_outbox.target_origin = None;
        unknown_outbox.destination_unknown = false;
        let page = ExportReportsPage {
            reports: vec![unknown_outbox],
            next_report_id: None,
            next_outbox_id: None,
            has_more: false,
        };
        fleet.write(
            "legacy-outbox-vm",
            "export.json",
            &serde_json::to_string(&page).unwrap(),
        );
        fleet.program(
            "legacy-outbox-vm",
            "bcode",
            r#"#!/bin/sh
case "$*" in
"feedback export-reports "*) cat "$HOME/export.json" ;;
*) exit 1 ;;
esac
"#,
        );

        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let chosen = choose(&providers, &Which::new(&[], true)).await;
        let target = &chosen.machines[0];

        let mut forwarded_to_remote = 0usize;
        let summary = collect_one_with(
            target.provider,
            &target.machine,
            MAX_EXPORT_REPORTS,
            |request| {
                assert!(request.imported);
                assert!(request.destination_unknown);
                assert_eq!(request.target_origin, None);
                if !request.destination_unknown {
                    forwarded_to_remote += 1;
                }
                async move {
                    Ok(bcode_feedback_models::ReportReceipt {
                        report: ReportId(1),
                        state: ReportState::Received,
                        item: None,
                        message: "preserved locally (unknown destination, outbox-1); quarantined for explicit recovery and not forwarded to configured remote https://service-b.example".into(),
                    })
                }
            },
        )
        .await;
        assert_eq!(forwarded_to_remote, 0);
        assert_eq!(summary.preserved_unknown_target, 1);
        assert_eq!(summary.filed, 0);
        assert!(summary.error.is_none());

        let delete_notice =
            collect_before_delete_with(target.provider, &target.machine, |request| {
                assert!(request.destination_unknown);
                async move {
                    Ok(bcode_feedback_models::ReportReceipt {
                        report: ReportId(1),
                        state: ReportState::Received,
                        item: None,
                        message: "preserved locally (unknown destination, outbox-1); quarantined for explicit recovery and not forwarded to configured remote https://service-b.example".into(),
                    })
                }
            })
            .await
            .unwrap_err();
        assert!(
            delete_notice.contains("preserved locally (not lost)")
                && delete_notice.contains("unknown destination")
                && !delete_notice.contains("remaining data would be lost"),
            "{delete_notice}"
        );
    }

    #[test]
    fn parse_exported_rejects_marker_only_empty_and_truncated_payloads() {
        for bad in [
            format!("banner\n{MARK}\n"),
            format!("banner\n{MARK_LEGACY}\n"),
            format!("banner\n{MARK}\n   \n{MARK_END}\n"),
            format!("banner\n{MARK_LEGACY}\n\t\n{MARK_END}\n"),
            format!("banner\n{MARK}\n{{\"reports\":[{{\"at_ms\":1"),
            format!("banner\n{MARK}\n{{\"reports\":[{{\"at_ms\":1\n{MARK_END}\n"),
            format!("banner\n{MARK}\n{{\"reports\":[]}}\n"),
        ] {
            assert!(
                parse_exported_page(&bad).is_err(),
                "must reject incomplete/empty payload: {bad:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pre_delete_rejects_marker_only_interrupted_and_transport_failed_exports() {
        let sink = test_support::TestFeedbackSink::install();
        let fleet = crate::fleet::Fleet::new(["markeronly", "interrupted", "validerred", "goodvm"]);
        for name in ["markeronly", "interrupted", "validerred", "goodvm"] {
            let db_dir = fleet.home(name).join(".local/state/bcode/feedback");
            std::fs::create_dir_all(&db_dir).unwrap();
            std::fs::write(db_dir.join("feedback.db"), b"placeholder").unwrap();
        }
        // 1. Marker-only: `bcode` prints a bare start marker and exits 0 (empty after marker).
        fleet.program(
            "markeronly",
            "bcode",
            &format!("#!/bin/sh\nprintf -- '{MARK}\\n'\nexit 0\n"),
        );
        // 2. Interrupted mid-JSON output.
        fleet.program(
            "interrupted",
            "bcode",
            "#!/bin/sh\nprintf '{\"reports\":[{\"at_ms\":1000'\nexit 0\n",
        );
        // 3. Valid-looking framed empty JSON emitted on the channel (via stderr) followed by a
        //    non-zero exit so `remote_within` returns `Ok((valid_framed_output, Some(problem)))`.
        fleet.program(
            "validerred",
            "bcode",
            &format!(
                "#!/bin/sh\nprintf -- '{MARK}\\n{{\"reports\":[],\"has_more\":false}}\\n{MARK_END}\\n' >&2\nexit 1\n"
            ),
        );
        // 4. Complete valid export with a transcript.
        let good_page = ExportReportsPage {
            reports: vec![sample_exported(
                Some(42),
                "pre-delete saved bug",
                Some("pre-delete transcript"),
            )],
            next_report_id: Some(ReportId(42)),
            next_outbox_id: None,
            has_more: false,
        };
        fleet.write(
            "goodvm",
            "good.json",
            &serde_json::to_string(&good_page).unwrap(),
        );
        fleet.program(
            "goodvm",
            "bcode",
            "#!/bin/sh\ncase \"$*\" in\n\"feedback export-reports \"*) cat \"$HOME/good.json\" ;;\n*) exit 1 ;;\nesac\n",
        );

        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let chosen = choose(&providers, &Which::new(&[], true)).await;
        let find = |name: &str| {
            chosen
                .machines
                .iter()
                .find(|one| one.machine.name == name)
                .unwrap()
        };
        let dummy_client = BcodeClient::default_endpoint_without_runtime_context();

        for failing in ["markeronly", "interrupted", "validerred"] {
            let err = collect_before_delete(
                &dummy_client,
                find(failing).provider,
                &find(failing).machine,
            )
            .await
            .expect_err(&format!("{failing} must not be accepted as empty success"));
            assert!(
                err.contains("could not be fetched") && err.contains("lost"),
                "{failing}: {err}"
            );
        }

        let collected = collect_before_delete(
            &dummy_client,
            find("goodvm").provider,
            &find("goodvm").machine,
        )
        .await
        .expect("complete export succeeds");
        assert_eq!(collected, Some(1));
        let saved = sink.take();
        drop(sink);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].report.title, "pre-delete saved bug");
        assert_eq!(
            saved[0].transcript.as_ref().map(|t| t.text.as_str()),
            Some("pre-delete transcript")
        );
    }

    const MANY_PAGES_BCODE: &str = r#"#!/bin/sh
if [ "$1" = "feedback" ] && [ "$2" = "export-reports" ]; then
    limit=500
    after=0
    shift 2
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --limit) limit="$2"; shift 2 ;;
            --after-report-id) after="$2"; shift 2 ;;
            --after-outbox-id) shift 2 ;;
            --json) shift ;;
            *) shift ;;
        esac
    done
    total=205
    start=$((after + 1))
    end=$((after + limit))
    if [ "$end" -gt "$total" ]; then
        end="$total"
    fi
    has_more="false"
    next_id="null"
    if [ "$end" -lt "$total" ]; then
        has_more="true"
        next_id="$end"
    fi
    printf '{"reports":['
    i="$start"
    first=1
    while [ "$i" -le "$end" ]; do
        if [ "$first" -eq 0 ]; then printf ','; fi
        first=0
        printf '{"id":%d,"at_ms":%d,"delivery_id":"many-%d","report":{"app":"bcode","title":"bug %d","what_happened":"details %d"},"reporter":{"kind":"agent"},"transcript":{"text":"tx %d","bytes":6,"truncated":false,"events":1}}' "$i" $((1000 + i)) "$i" "$i" "$i" "$i"
        i=$((i + 1))
    done
    printf '],"next_report_id":%s,"next_outbox_id":null,"has_more":%s}\n' "$next_id" "$has_more"
    exit 0
fi
exit 1
"#;

    const FLAKY_PAGES_BCODE: &str = r#"#!/bin/sh
if [ "$1" = "feedback" ] && [ "$2" = "export-reports" ]; then
    after=0
    shift 2
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --after-report-id) after="$2"; shift 2 ;;
            --limit|--after-outbox-id) shift 2 ;;
            *) shift ;;
        esac
    done
    if [ "$after" -eq 2 ] && [ -f "$HOME/fail-page-2" ]; then
        rm -f "$HOME/fail-page-2"
        echo "transient page 2 failure" >&2
        exit 1
    fi
    case "$after" in
        0)
            printf '{"reports":[{"id":1,"at_ms":1001,"delivery_id":"f-1","report":{"app":"bcode","title":"bug 1","what_happened":"d1"},"reporter":{"kind":"agent"}},{"id":2,"at_ms":1002,"delivery_id":"f-2","report":{"app":"bcode","title":"bug 2","what_happened":"d2"},"reporter":{"kind":"agent"}}],"next_report_id":2,"next_outbox_id":null,"has_more":true}\n'
            ;;
        2)
            printf '{"reports":[{"id":3,"at_ms":1003,"delivery_id":"f-3","report":{"app":"bcode","title":"bug 3","what_happened":"d3"},"reporter":{"kind":"agent"}},{"id":4,"at_ms":1004,"delivery_id":"f-4","report":{"app":"bcode","title":"bug 4","what_happened":"d4"},"reporter":{"kind":"agent"}}],"next_report_id":4,"next_outbox_id":null,"has_more":true}\n'
            ;;
        4)
            printf '{"reports":[{"id":5,"at_ms":1005,"delivery_id":"f-5","report":{"app":"bcode","title":"bug 5","what_happened":"d5"},"reporter":{"kind":"agent"}}],"next_report_id":5,"next_outbox_id":null,"has_more":false}\n'
            ;;
        *)
            printf '{"reports":[],"next_report_id":null,"next_outbox_id":null,"has_more":false}\n'
            ;;
    esac
    exit 0
fi
exit 1
"#;

    fn seed_fake_db(fleet: &crate::fleet::Fleet, name: &str, script: &str) {
        let db_dir = fleet.home(name).join(".local/state/bcode/feedback");
        std::fs::create_dir_all(&db_dir).unwrap();
        std::fs::write(db_dir.join("feedback.db"), b"placeholder").unwrap();
        fleet.program(name, "bcode", script);
    }

    fn dedup_submit(
        seen: &std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
        fail_once: Option<&std::sync::Arc<std::sync::Mutex<Option<String>>>>,
        request: &ReportFeedbackRequest,
    ) -> Result<bcode_feedback_models::ReportReceipt, String> {
        let key = request.delivery_id.clone().expect("delivery_id");
        if let Some(fail_once) = fail_once {
            let mut target_fail = fail_once.lock().unwrap();
            if target_fail.as_deref() == Some(key.as_str()) {
                *target_fail = None;
                drop(target_fail);
                return Err("transient local store write error".to_owned());
            }
        }
        let mut guard = seen.lock().unwrap();
        let inserted = guard.insert(key);
        let id = u64::try_from(guard.len()).unwrap_or(u64::MAX);
        drop(guard);
        Ok(bcode_feedback_models::ReportReceipt {
            report: ReportId(id),
            state: if inserted {
                ReportState::Filed
            } else {
                ReportState::Attached
            },
            item: None,
            message: "ok".to_owned(),
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn collect_streams_beyond_200_small_pages_and_retries_idempotently() {
        let _ = std::fs::remove_dir_all(crate::record::directory());
        let fleet = crate::fleet::Fleet::new(["manypages"]);
        seed_fake_db(&fleet, "manypages", MANY_PAGES_BCODE);
        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let chosen = choose(&providers, &Which::new(&[], true)).await;
        let target = &chosen.machines[0];
        let seen = std::sync::Arc::new(std::sync::Mutex::new(
            std::collections::BTreeSet::<String>::new(),
        ));

        // Pass 1: limit=1 hits the 200-page safety bound, imports all 200 pages incrementally,
        // preserves accurate counts, and emits an explicit incomplete warning.
        let pass1 = collect_one_with(target.provider, &target.machine, 1, |req| {
            let seen = seen.clone();
            async move { dedup_submit(&seen, None, &req) }
        })
        .await;
        assert_eq!(pass1.error, None);
        assert_eq!((pass1.fetched, pass1.filed, pass1.attached), (200, 200, 0));
        assert!(
            pass1
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("200-page") && w.contains("more reports remain")),
            "expected explicit safety-bound warning: {:?}",
            pass1.warning
        );
        assert_eq!(seen.lock().unwrap().len(), 200);

        // Pass 2: retrying with limit=1 resumes past page 200, imports the remaining 5 reports,
        // clears the checkpoint, and finishes cleanly without loss or duplicate effects.
        let pass2 = collect_one_with(target.provider, &target.machine, 1, |req| {
            let seen = seen.clone();
            async move { dedup_submit(&seen, None, &req) }
        })
        .await;
        assert_eq!((pass2.error, pass2.warning), (None, None));
        assert_eq!((pass2.fetched, pass2.filed, pass2.attached), (5, 5, 0));
        assert_eq!(seen.lock().unwrap().len(), 205);
        assert!(seen.lock().unwrap().contains("many-1"));
        assert!(seen.lock().unwrap().contains("many-205"));

        // Pass 3: full idempotent retry after completion re-reads all 205 reports cleanly with
        // zero duplicate filings.
        let pass3 = collect_one_with(
            target.provider,
            &target.machine,
            MAX_EXPORT_REPORTS,
            |req| {
                let seen = seen.clone();
                async move { dedup_submit(&seen, None, &req) }
            },
        )
        .await;
        assert_eq!((pass3.error, pass3.warning), (None, None));
        assert_eq!((pass3.fetched, pass3.filed, pass3.attached), (205, 0, 205));
        assert_eq!(seen.lock().unwrap().len(), 205);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn collect_preserves_partial_progress_on_later_page_failure_and_resumes_idempotently() {
        let _ = std::fs::remove_dir_all(crate::record::directory());
        let fleet = crate::fleet::Fleet::new(["flakypages"]);
        fleet.write("flakypages", "fail-page-2", "1");
        seed_fake_db(&fleet, "flakypages", FLAKY_PAGES_BCODE);
        let fakes = fleet.fakes();
        let providers = fakes.providers();
        let chosen = choose(&providers, &Which::new(&[], true)).await;
        let target = &chosen.machines[0];
        let seen = std::sync::Arc::new(std::sync::Mutex::new(
            std::collections::BTreeSet::<String>::new(),
        ));
        let fail_once = std::sync::Arc::new(std::sync::Mutex::new(Some("f-4".to_owned())));

        // Pass 1: page 1 imports [f-1, f-2], then page 2 fails on the remote. Partial progress
        // must be preserved with both an error and an explicit incomplete-collection warning.
        let pass1 = collect_one_with(target.provider, &target.machine, 2, |req| {
            let (seen, fail_once) = (seen.clone(), fail_once.clone());
            async move { dedup_submit(&seen, Some(&fail_once), &req) }
        })
        .await;
        assert_eq!((pass1.fetched, pass1.filed), (2, 2));
        assert!(pass1.error.is_some());
        assert!(
            pass1
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("stopped early") && w.contains("not collected")),
            "expected incomplete warning: {:?}",
            pass1.warning
        );
        assert_eq!(seen.lock().unwrap().len(), 2);

        // Pass 2: resumes at page 2, imports f-3, then hits a mid-page submit failure on f-4.
        // Cursor stays at after_report_id=2 so retry replays f-3 idempotently and imports f-4.
        let pass2 = collect_one_with(target.provider, &target.machine, 2, |req| {
            let (seen, fail_once) = (seen.clone(), fail_once.clone());
            async move { dedup_submit(&seen, Some(&fail_once), &req) }
        })
        .await;
        assert_eq!((pass2.fetched, pass2.filed), (2, 1));
        assert!(
            pass2
                .error
                .as_deref()
                .is_some_and(|e| e.contains("local store"))
        );
        assert!(
            pass2
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("importing 1 of 2")),
            "expected accurate mid-page partial accounting: {:?}",
            pass2.warning
        );
        assert_eq!(seen.lock().unwrap().len(), 3);

        // Pass 3: retries from after_report_id=2; f-3 is idempotently deduplicated (attached),
        // f-4 and f-5 are filed, checkpoint clears, and all 5 reports exist with zero duplicates.
        let pass3 = collect_one_with(target.provider, &target.machine, 2, |req| {
            let (seen, fail_once) = (seen.clone(), fail_once.clone());
            async move { dedup_submit(&seen, Some(&fail_once), &req) }
        })
        .await;
        assert_eq!((pass3.error, pass3.warning), (None, None));
        assert_eq!((pass3.fetched, pass3.attached, pass3.filed), (3, 1, 2));
        assert_eq!(seen.lock().unwrap().len(), 5);
    }
}
