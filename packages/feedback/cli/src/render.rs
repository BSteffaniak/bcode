//! Human and JSON output. Human output is for the person, who sees sensitive values.

use std::fmt::Write as _;

use bcode_feedback_models::{
    Actor, ExportReportsPage, FeedbackChange, FeedbackId, FeedbackItem, FeedbackPage,
    FeedbackStats, FeedbackStatus, ListOrder, Occurrence, OccurrenceTranscript, OutboxFlushResult,
    Reporter, ReporterKind, StoredReport, TriageDispatch, TriageDispatchState, TriageField,
    TriageState,
};
use serde_json::json;

pub fn submitted(item: &FeedbackItem, reply: Option<&str>, json: bool) -> Result<(), String> {
    let session = item
        .triage_dispatch
        .as_ref()
        .and_then(|dispatch| dispatch.session_id.as_deref());
    if json {
        return print_json(&json!({
            "item": item,
            "intake_session_id": session,
            "reply": reply,
        }));
    }
    println!("Recorded {} ({})", item.id, item.app);
    println!("Triage: {}", triage_status(item));
    if let Some(reply) = reply {
        println!("\n{reply}");
    }
    if let Some(next) = next_step(item) {
        println!("\nNext: {next}");
    }
    Ok(())
}

pub fn triaged(items: &[FeedbackItem], json: bool) -> Result<(), String> {
    if json {
        return print_json(&items);
    }
    for item in items {
        println!("{}  triage: {}", item.id, triage_status(item));
    }
    Ok(())
}

/// Where an item's triage stands, for the person.
pub fn triage_status(item: &FeedbackItem) -> String {
    if item.triage_state == TriageState::Triaged {
        return "triaged".to_owned();
    }
    if let (Some(survivor), Some(dispatch)) = (item.merged_into, &item.triage_dispatch)
        && dispatch.state == TriageDispatchState::Queued
    {
        return format!("paused: merged into {survivor}, and queued again if that is undone");
    }
    item.triage_dispatch
        .as_ref()
        .map_or_else(|| not_requested(item).to_owned(), dispatch_status)
}

/// Why an item without a triage request has none. Items filed from agent and detector
/// reports carry the report's title and summary and are triaged only when a person asks.
fn not_requested(item: &FeedbackItem) -> &'static str {
    match item.reporter_kind() {
        ReporterKind::Person => "not requested",
        ReporterKind::Agent => {
            "not requested: filed from an agent report, which is not triaged automatically"
        }
        ReporterKind::Detector => {
            "not requested: filed from a detector report, which is not triaged automatically"
        }
    }
}

fn dispatch_status(dispatch: &TriageDispatch) -> String {
    match dispatch.state {
        TriageDispatchState::Queued if dispatch.attempts == 0 => "queued".to_owned(),
        TriageDispatchState::Queued => {
            let mut status = format!(
                "queued, retrying after {} failed attempt{}",
                dispatch.attempts,
                if dispatch.attempts == 1 { "" } else { "s" }
            );
            if let Some(next) = dispatch.next_attempt_at_ms {
                let _ = write!(status, " (next in {})", until(next));
            }
            if let Some(error) = &dispatch.last_error {
                let _ = write!(status, ": {error}");
            }
            status
        }
        TriageDispatchState::Started => dispatch.turn_id.as_ref().map_or_else(
            || "started".to_owned(),
            |turn| format!("started (intake turn {turn})"),
        ),
        TriageDispatchState::Blocked => format!(
            "blocked: {} (ask again with `feedback triage <id>`)",
            dispatch
                .blocked_reason
                .as_deref()
                .unwrap_or("delivery stopped")
        ),
        TriageDispatchState::Skipped => "skipped at submission".to_owned(),
        TriageDispatchState::Completed => "triaged".to_owned(),
    }
}

/// Time from now until `at_ms`, coarsely.
fn until(at_ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        });
    let seconds = at_ms.saturating_sub(now).div_ceil(1000);
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m", seconds.div_ceil(60))
    }
}

pub fn page(page: &FeedbackPage, order: ListOrder, json: bool) -> Result<(), String> {
    if json {
        return print_json(page);
    }
    print!("{}", page_text(page, order));
    Ok(())
}

/// A listed page and, when the list goes on, the options that continue it.
pub fn page_text(page: &FeedbackPage, order: ListOrder) -> String {
    let mut out = String::new();
    if page.items.is_empty() {
        out.push_str("No feedback matches.\n");
    }
    for item in &page.items {
        let _ = writeln!(out, "{}", line(item));
    }
    if let Some(before) = page.next_before {
        let _ = writeln!(out, "\nMore: --before {before}");
    }
    if let Some(offset) = page.next_offset {
        let sort = match order {
            ListOrder::Newest => "newest",
            ListOrder::Occurrences => "occurrences",
            ListOrder::LastSeen => "last-seen",
        };
        let _ = writeln!(out, "\nMore: --sort {sort} --offset {offset}");
    }
    out
}

/// What waits on the person, by what they can do about it.
pub struct Inbox<'a> {
    /// Resolved by an agent, to verify.
    pub resolved: &'a [FeedbackItem],
    /// Open, with triage questions unanswered.
    pub questions: &'a [FeedbackItem],
    /// Untriaged and stuck.
    pub stalled: &'a [FeedbackItem],
    /// Open, triaged, and nothing left to ask: ready for an agent.
    pub ready: &'a [FeedbackItem],
    /// The kinds of items of which only the newest were looked at.
    pub cut: &'a [Cut],
    /// What is wrong with the configured report policy.
    pub policy_problems: &'a [String],
}

/// Items the inbox did not look at.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Cut {
    /// Which kind of items.
    pub items: &'static str,
    /// The `feedback list` options that select them.
    pub filter: &'static str,
    /// The last item looked at.
    pub before: FeedbackId,
}

pub fn inbox(inbox: &Inbox<'_>, json: bool) -> Result<(), String> {
    if json {
        return print_json(&inbox_json(inbox));
    }
    print!("{}", inbox_text(inbox));
    Ok(())
}

pub fn inbox_json(inbox: &Inbox<'_>) -> serde_json::Value {
    json!({
        "to_verify": inbox.resolved,
        "open_questions": inbox.questions,
        "triage_attention": inbox.stalled,
        "ready_for_agent": inbox.ready,
        "not_shown": inbox.cut,
        "policy_problems": inbox.policy_problems,
    })
}

/// The inbox: a paragraph per part that has something, and what it leaves out.
pub fn inbox_text(inbox: &Inbox<'_>) -> String {
    let mut parts = Vec::new();
    if !inbox.policy_problems.is_empty() {
        let mut part = String::new();
        policy_problems(&mut part, inbox.policy_problems);
        parts.push(part);
    }
    if !inbox.stalled.is_empty() {
        let mut part = "Not triaged yet; `feedback triage <id>` sends one again:\n".to_owned();
        for item in inbox.stalled {
            let _ = writeln!(part, "  {}", heading(item));
            let _ = writeln!(part, "      triage: {}", triage_status(item));
        }
        parts.push(part);
    }
    if !inbox.resolved.is_empty() {
        let mut part =
            "Resolved by an agent; verify with `feedback verify <id>` or reopen:\n".to_owned();
        for item in inbox.resolved {
            let _ = writeln!(part, "  {}", line(item));
            if let Some(note) = item
                .status_change
                .as_ref()
                .and_then(|change| change.note.as_deref())
            {
                let _ = writeln!(part, "      {note}");
            }
        }
        parts.push(part);
    }
    if !inbox.questions.is_empty() {
        let mut part = "Questions from triage; `feedback answer <id>` asks each one (or pass \
                        `-q N <answer>`):\n"
            .to_owned();
        for item in inbox.questions {
            let _ = writeln!(part, "  {}", line(item));
            for (number, question) in item.unanswered_questions().iter().enumerate() {
                let _ = writeln!(part, "      {}. {question}", number + 1);
            }
        }
        parts.push(part);
    }
    if !inbox.ready.is_empty() {
        let mut part = "Ready for an agent; `feedback fix <id>` starts one (`feedback investigate \
                        <id>` only looks):\n"
            .to_owned();
        for item in inbox.ready {
            let _ = writeln!(part, "  {}", line(item));
        }
        parts.push(part);
    }
    if parts.is_empty() && inbox.cut.is_empty() {
        return "Nothing waiting on you.\n".to_owned();
    }
    if !inbox.cut.is_empty() {
        let mut part = "Not everything was looked at; the rest is in:\n".to_owned();
        for cut in inbox.cut {
            let _ = writeln!(
                part,
                "  older {} items: `feedback list {} --before {}`",
                cut.items, cut.filter, cut.before
            );
        }
        parts.push(part);
    }
    parts.join("\n")
}

fn policy_problems(out: &mut String, problems: &[String]) {
    out.push_str("The configured limits on reports have mistakes:\n");
    for problem in problems {
        let _ = writeln!(out, "  {problem}");
    }
}

pub fn item(item: &FeedbackItem, json: bool) -> Result<(), String> {
    if json {
        return print_json(item);
    }
    let mut out = format!(
        "{}  {}  {}\n{}\n",
        item.id,
        item.app,
        status(item.status),
        item.headline()
    );
    provenance(&mut out, item);
    if let Some(triage) = &item.triage {
        let mut labels = Vec::new();
        if let Some(category) = &triage.category {
            labels.push(category.clone());
        }
        if let Some(severity) = triage.severity {
            labels.push(format!("{severity:?}").to_lowercase());
        }
        labels.extend(triage.tags.iter().map(|tag| format!("#{tag}")));
        if !labels.is_empty() {
            let _ = writeln!(out, "{}", labels.join("  "));
        }
        let yours: Vec<String> = item
            .overrides
            .fields()
            .iter()
            .map(|field| field_name(*field).to_owned())
            .collect();
        if !yours.is_empty() {
            let _ = writeln!(out, "(set by you: {})", yours.join(", "));
        }
        if let Some(summary) = &triage.summary {
            let _ = writeln!(out, "\n{summary}");
        }
        for (number, question) in item.unanswered_questions().iter().enumerate() {
            let _ = writeln!(out, "? {}. {question}", number + 1);
        }
    }
    for answer in &item.answers {
        let _ = writeln!(out, "  {} → {}", answer.question, answer.answer);
    }
    let edits = item
        .history
        .iter()
        .filter(|event| matches!(event.change, FeedbackChange::Edited { .. }))
        .count();
    let edited = match edits {
        0 => String::new(),
        1 => " (edited once; `feedback history` shows earlier wording)".to_owned(),
        n => format!(" (edited {n} times; `feedback history` shows earlier wording)"),
    };
    let _ = writeln!(out, "\nFeedback{edited}:\n{}", item.text);
    if !item.facets.is_empty() {
        let _ = writeln!(out, "\nContext:");
        for facet in &item.facets {
            let marker = if facet.sensitive { " (sensitive)" } else { "" };
            let _ = writeln!(out, "  {}={}{marker}", facet.key, facet.value);
        }
    }
    for link in &item.links {
        let _ = writeln!(out, "{:?} → {}", link.kind, link.target);
    }
    occurrences(&mut out, item);
    attachments_and_notes(&mut out, item);
    if let Some(change) = &item.status_change {
        let _ = write!(out, "\nLast status change by {:?}", change.by);
        if let Some(session) = &change.session_id {
            let _ = write!(out, " in session {session}");
        }
        if let Some(note) = &change.note {
            let _ = write!(out, ": {note}");
        }
        if !change.commits.is_empty() {
            let _ = write!(out, " ({})", change.commits.join(", "));
        }
        out.push('\n');
    }
    let _ = writeln!(out, "\nTriage: {}", triage_status(item));
    if let Some(next) = next_step(item) {
        let _ = writeln!(out, "Next: {next}");
    }
    print!("{out}");
    Ok(())
}

/// The person's likely next command for an item, if any.
pub fn next_step(item: &FeedbackItem) -> Option<String> {
    let id = item.id;
    match item.status {
        FeedbackStatus::Open if !item.unanswered_questions().is_empty() => Some(format!(
            "answer triage's questions with `feedback answer {id}` (it asks each one), or start \
             an agent now with `feedback fix {id}`"
        )),
        FeedbackStatus::Open => Some(format!(
            "`feedback fix {id}` starts an agent that fixes it (`feedback investigate {id}` only \
             looks; add `--repo <path>` to choose where, `-m <text>` to direct it)"
        )),
        FeedbackStatus::AgentResolved => Some(format!(
            "`feedback verify {id}` if it is fixed, or `feedback reopen {id} --note <why>`"
        )),
        FeedbackStatus::Verified if item.suspected_regression => Some(format!(
            "`feedback reopen {id} --note <why>` if it is back, or `feedback clear-regression {id}`"
        )),
        FeedbackStatus::Merged => item
            .merged_into
            .map(|survivor| format!("see {survivor}; `feedback unmerge {id}` undoes the merge")),
        FeedbackStatus::Verified | FeedbackStatus::Dismissed | FeedbackStatus::Unrecognized => None,
    }
}

/// Merges, regressions, who filed it and how often it was reported.
fn provenance(out: &mut String, item: &FeedbackItem) {
    if let Some(survivor) = item.merged_into {
        let _ = writeln!(
            out,
            "Merged into {survivor}; `feedback unmerge {}` undoes it",
            item.id
        );
    }
    if item.suspected_regression {
        let _ = writeln!(
            out,
            "Suspected regression: reported again after you verified it. `feedback reopen {id}` \
             if it is back, or `feedback clear-regression {id}`",
            id = item.id
        );
    }
    if let Some(reporter) = &item.reporter
        && reporter.kind != ReporterKind::Person
    {
        let _ = writeln!(out, "Filed by {}", reporter_label(reporter));
    }
    if let Some(summary) = &item.occurrence_summary {
        let _ = writeln!(
            out,
            "Reported {} time{} in {} session{}; first {}, last {}",
            summary.count,
            plural(u64::from(summary.count)),
            summary.sessions,
            plural(u64::from(summary.sessions)),
            timestamp(summary.first_seen_ms),
            timestamp(summary.last_seen_ms)
        );
    }
}

/// Who filed something, with the model and profile they used.
fn reporter_label(reporter: &Reporter) -> String {
    let mut label = match reporter.kind {
        ReporterKind::Person => "a person".to_owned(),
        ReporterKind::Agent => "an agent".to_owned(),
        ReporterKind::Detector => "a detector".to_owned(),
    };
    let context: Vec<String> = [
        reporter
            .machine
            .as_ref()
            .map(|machine| format!("machine {machine}")),
        reporter
            .repository
            .as_ref()
            .map(|repo| format!("repo {repo}")),
        reporter.model.clone(),
        reporter
            .profile
            .as_ref()
            .map(|profile| format!("profile {profile}")),
        reporter
            .session_id
            .as_ref()
            .map(|session| format!("session {session}")),
        reporter
            .app_version
            .as_ref()
            .map(|version| format!("version {version}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !context.is_empty() {
        let _ = write!(label, " ({})", context.join(", "));
    }
    label
}

const fn plural(count: u64) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// The item's latest occurrences, with how each was matched.
fn occurrences(out: &mut String, item: &FeedbackItem) {
    if item.occurrences.is_empty() {
        return;
    }
    let _ = writeln!(
        out,
        "\nOccurrences (newest first; `feedback detach-occurrence {} <n>` undoes a match):",
        item.id
    );
    for occurrence in &item.occurrences {
        let _ = writeln!(out, "  {}", occurrence_line(item.id, occurrence));
    }
}

pub fn occurrence_line(item_id: FeedbackId, occurrence: &Occurrence) -> String {
    let mut line = format!(
        "{}. {} {} via {}",
        occurrence.id,
        timestamp(occurrence.last_at_ms),
        match occurrence.reporter.kind {
            ReporterKind::Person => "person",
            ReporterKind::Agent => "agent",
            ReporterKind::Detector => "detector",
        },
        occurrence.matcher.as_str()
    );
    if occurrence.is_automatic() {
        let _ = write!(
            line,
            " (automatic, score {:.2})",
            f64::from(occurrence.score_permille) / 1000.0
        );
    }
    if occurrence.repeat_count > 1 {
        let _ = write!(line, " ×{}", occurrence.repeat_count);
    }
    if let Some(machine) = &occurrence.reporter.machine {
        let _ = write!(line, " machine {machine}");
    }
    if let Some(session) = &occurrence.reporter.session_id {
        let _ = write!(line, " session {session}");
    }
    if let Some(repo) = &occurrence.reporter.repository {
        let _ = write!(line, " repo {repo}");
    }
    if let Some(version) = &occurrence.reporter.app_version {
        let _ = write!(line, " bcode {version}");
    }
    if let Some(from) = occurrence.moved_from {
        let _ = write!(line, " (moved from {from})");
    }
    let _ = write!(line, ": {}", occurrence.context);
    if !occurrence.signals.is_empty() {
        let _ = write!(line, " [{}]", occurrence.signals.join(", "));
    }
    if occurrence.has_transcript {
        let bytes = occurrence.transcript_bytes.unwrap_or(0);
        let cut = if occurrence.transcript_truncated {
            ", truncated"
        } else {
            ""
        };
        let _ = write!(
            line,
            " (transcript {}{cut}: `feedback transcript {item_id} {}`)",
            size(bytes),
            occurrence.id
        );
    }
    line
}

/// Print an occurrence's saved session transcript.
pub fn transcript(
    item: FeedbackId,
    occurrence: u64,
    transcript: &OccurrenceTranscript,
    json: bool,
) -> Result<(), String> {
    if json {
        return print_json(transcript);
    }
    let cut = if transcript.truncated {
        ", truncated"
    } else {
        ""
    };
    println!(
        "Transcript for {item} occurrence {occurrence} ({}{cut}):\n",
        size(transcript.bytes)
    );
    println!("{}", transcript.text);
    Ok(())
}

/// Print the result of flushing offline queued reports.
pub fn outbox_flush(result: &OutboxFlushResult, json: bool) -> Result<(), String> {
    if json {
        return print_json(result);
    }
    println!(
        "Sent {} queued report{}; {} pending, {} failed, {} quarantined.",
        result.sent,
        plural(u64::from(result.sent)),
        result.pending,
        result.failed,
        result.quarantined
    );
    if let Some(error) = &result.last_error {
        println!("Last error: {error}");
    }
    Ok(())
}

/// Print one page of exported reports as JSON.
pub fn exported_reports(exported: &ExportReportsPage) -> Result<(), String> {
    print_json(exported)
}

/// Reports as received, with how each was settled.
pub fn reports(reports: &[StoredReport], json: bool) -> Result<(), String> {
    if json {
        return print_json(&reports);
    }
    if reports.is_empty() {
        println!("No reports match.");
        return Ok(());
    }
    for report in reports {
        println!("{}", report_line(report));
    }
    Ok(())
}

/// How a report was settled, or where it waits.
fn report_outcome(report: &StoredReport) -> String {
    match (report.item, report.decided_by) {
        (Some(item), Some(by)) => format!("{} {item} by {}", report.state.as_str(), by.as_str()),
        (Some(item), None) => format!("{} {item}", report.state.as_str()),
        _ => report.state.as_str().to_owned(),
    }
}

pub fn report_line(report: &StoredReport) -> String {
    let mut line = format!(
        "{:<6} {}  {:<30} {}",
        report.id.to_string(),
        timestamp(report.at_ms),
        report_outcome(report),
        report.report.title
    );
    if let Some(fingerprint) = &report.fingerprint {
        let _ = write!(line, "  [{fingerprint}]");
    }
    if let Some(reason) = &report.held_reason {
        let _ = write!(line, "  ({reason})");
    }
    if let Some(error) = &report.last_error {
        let _ = write!(line, "\n       not decided: {}", short(error));
    }
    line
}

/// One report in full.
pub fn report(report: &StoredReport, json: bool) -> Result<(), String> {
    if json {
        return print_json(report);
    }
    print!("{}", report_text(report));
    Ok(())
}

pub fn report_text(report: &StoredReport) -> String {
    let mut out = format!(
        "{}  {}  {}\n{}\n",
        report.id,
        report.report.app,
        report_outcome(report),
        report.report.title
    );
    let _ = writeln!(
        out,
        "Reported {} by {}",
        timestamp(report.at_ms),
        reporter_label(&report.reporter)
    );
    if let Some(fingerprint) = &report.fingerprint {
        let _ = writeln!(out, "Fingerprint: {fingerprint}");
    }
    if let Some(reason) = &report.held_reason {
        let _ = writeln!(out, "Held: {reason}");
    }
    if let Some(error) = &report.last_error {
        let _ = writeln!(out, "Last failure of the intake agent: {error}");
    }
    if !report.signals.is_empty() {
        let _ = writeln!(out, "Signals: {}", report.signals.join(", "));
    }
    for (label, value) in [
        ("What happened", Some(&report.report.what_happened)),
        ("Expected", report.report.expected.as_ref()),
        ("Impact", report.report.impact.as_ref()),
        ("Evidence", report.report.evidence.as_ref()),
        ("Area", report.report.area.as_ref()),
    ] {
        if let Some(value) = value {
            let _ = writeln!(out, "\n{label}:\n{value}");
        }
    }
    out
}

/// Most characters of a reason in a list.
const SHORT_REASON_CHARS: usize = 160;

/// `reason` on one line, cut for a list.
fn short(reason: &str) -> String {
    let line = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= SHORT_REASON_CHARS {
        return line;
    }
    line.chars()
        .take(SHORT_REASON_CHARS - 1)
        .chain(['…'])
        .collect()
}

/// `part` of `whole` in thousandths, rounded down.
const fn per_thousand(part: u64, whole: u64) -> u64 {
    part.saturating_mul(1000) / whole
}

/// How reports were settled.
pub fn stats(stats: &FeedbackStats, json: bool) -> Result<(), String> {
    if json {
        return print_json(stats);
    }
    if !stats.policy_problems.is_empty() {
        let mut problems = String::new();
        policy_problems(&mut problems, &stats.policy_problems);
        println!("{problems}");
    }
    let decided = stats.filter_attached + stats.filter_filed + stats.llm_decided + stats.manual;
    let share = |count: u64| {
        if decided == 0 {
            String::new()
        } else {
            format!(" ({}%)", (per_thousand(count, decided) + 5) / 10)
        }
    };
    println!("Reports received: {}", stats.reports);
    println!(
        "  attached by the automatic filter: {}{}",
        stats.filter_attached,
        share(stats.filter_attached)
    );
    println!(
        "  filed as new by the automatic filter: {}{}",
        stats.filter_filed,
        share(stats.filter_filed)
    );
    println!(
        "  decided by the intake agent: {}{} ({} attached)",
        stats.llm_decided,
        share(stats.llm_decided),
        stats.llm_attached
    );
    println!(
        "  settled directly: {}{}",
        stats.manual,
        share(stats.manual)
    );
    println!("  waiting for the intake agent: {}", stats.pending);
    println!("  held by a cap on new items: {}", stats.held);
    let undo = if stats.automatic_attaches == 0 {
        String::new()
    } else {
        let undone = per_thousand(stats.automatic_detached, stats.automatic_attaches);
        format!(" ({}.{}% undone)", undone / 10, undone % 10)
    };
    println!(
        "Automatic occurrences: {}, detached since: {}{undo}",
        stats.automatic_attaches, stats.automatic_detached
    );
    println!("Merges: {}, undone: {}", stats.merges, stats.merges_undone);
    println!(
        "Deduplication by the intake agent: {} turn{}, {} tokens",
        stats.llm_turns,
        plural(stats.llm_turns),
        stats.llm_tokens
    );
    if stats.audits > 0 {
        println!(
            "Audited automatic decisions: {}, disputed: {}",
            stats.audits, stats.audit_disagreements
        );
    }
    Ok(())
}

/// The item's attachments, with where each is stored, and its latest notes.
fn attachments_and_notes(out: &mut String, item: &FeedbackItem) {
    if !item.attachments.is_empty() {
        let _ = writeln!(out, "\nAttachments:");
        for attachment in &item.attachments {
            let _ = write!(
                out,
                "  {}. {} ({}, {})",
                attachment.ordinal,
                attachment.name,
                attachment.media_type,
                size(attachment.bytes)
            );
            if let Some(description) = &attachment.description {
                let _ = write!(out, " — {description}");
            }
            let _ = writeln!(out, "\n     {}", attachment.path);
        }
    }
    let notes: Vec<_> = item
        .history
        .iter()
        .filter_map(|event| match &event.change {
            FeedbackChange::Note { text } => Some((event, text)),
            _ => None,
        })
        .collect();
    if notes.is_empty() {
        return;
    }
    let shown = notes.len().min(SHOWN_NOTES);
    let earlier = notes.len() - shown;
    if earlier == 0 {
        let _ = writeln!(out, "\nNotes:");
    } else {
        let _ = writeln!(
            out,
            "\nLatest notes ({earlier} earlier; `feedback history` shows them):"
        );
    }
    for (event, text) in &notes[earlier..] {
        let who = match event.by {
            Actor::User => "you",
            Actor::Agent => "agent",
        };
        let mut lines = text.lines();
        let _ = writeln!(
            out,
            "  {} {who}: {}",
            timestamp(event.at_ms),
            lines.next().unwrap_or_default()
        );
        for line in lines {
            let _ = writeln!(out, "    {line}");
        }
    }
}

/// Most notes `show` prints; `history` has the rest.
const SHOWN_NOTES: usize = 3;

/// After a change: the item, or JSON.
pub fn changed(item: &FeedbackItem, json: bool) -> Result<(), String> {
    self::item(item, json)
}

/// Everything that happened to an item, oldest first.
pub fn history(item: &FeedbackItem, json: bool) -> Result<(), String> {
    if json {
        return print_json(&item.history);
    }
    println!("{} {}", item.id, item.headline());
    println!("{}  recorded ({})", timestamp(item.created_at_ms), item.app);
    for event in &item.history {
        let who = match event.by {
            Actor::User => "you",
            Actor::Agent => "agent",
        };
        println!(
            "{}  {who:<5}  {}",
            timestamp(event.at_ms),
            describe(&event.change)
        );
    }
    Ok(())
}

fn describe(change: &FeedbackChange) -> String {
    match change {
        FeedbackChange::Edited { previous, .. } => {
            format!("edited the text; before:\n{}", indent(previous))
        }
        FeedbackChange::Note { text } => format!("note:\n{}", indent(text)),
        FeedbackChange::Answered { question, answer } => {
            format!("answered \"{question}\": {answer}")
        }
        FeedbackChange::FieldsSet { fields } => {
            let mut set = Vec::new();
            if let Some(title) = &fields.title {
                set.push(format!("title \"{title}\""));
            }
            if let Some(category) = &fields.category {
                set.push(format!("category {category}"));
            }
            if let Some(severity) = fields.severity {
                set.push(format!(
                    "severity {}",
                    format!("{severity:?}").to_lowercase()
                ));
            }
            if let Some(tags) = &fields.tags {
                let tags: Vec<String> = tags.iter().map(|tag| format!("#{tag}")).collect();
                set.push(format!("tags {}", tags.join(" ")));
            }
            format!("set {}", set.join(", "))
        }
        FeedbackChange::FieldsCleared { fields } => {
            let names: Vec<&str> = fields.iter().map(|field| field_name(*field)).collect();
            format!("handed {} back to triage", names.join(", "))
        }
        FeedbackChange::FacetSet { facet } => {
            let marker = if facet.sensitive { " (sensitive)" } else { "" };
            format!("set {}={}{marker}", facet.key, facet.value)
        }
        FeedbackChange::FacetRemoved { key } => format!("removed {key}"),
        FeedbackChange::Attached { ordinal, name } => format!("attached {ordinal}. {name}"),
        FeedbackChange::Detached { ordinal, name } => {
            format!("removed attachment {ordinal}. {name}")
        }
        FeedbackChange::StatusChanged { from, to, note } => {
            let mut text = format!("{} → {}", status(*from), status(*to));
            if let Some(note) = note {
                let _ = write!(text, ": {note}");
            }
            text
        }
        FeedbackChange::Linked { kind, target } => format!("linked {kind:?} → {target}"),
        FeedbackChange::Triaged { title } => format!("triaged: {title}"),
        FeedbackChange::RetriageRequested { reason } => format!("triage again: {reason}"),
        FeedbackChange::Unrecognized => "a change this build does not know".to_owned(),
        change => describe_report_change(change),
    }
}

/// Changes made by reports, the intake agent, merges and regressions.
fn describe_report_change(change: &FeedbackChange) -> String {
    match change {
        FeedbackChange::Filed { report, reporter } => {
            format!("filed from {report} by {}", reporter.as_str())
        }
        FeedbackChange::Occurred {
            occurrence,
            report,
            matcher,
            score_permille,
            signals,
            repeat,
        } => {
            let mut text = if *repeat {
                format!("happened again in the same session (occurrence {occurrence})")
            } else {
                format!("occurrence {occurrence}")
            };
            if let Some(report) = report {
                let _ = write!(text, " from {report}");
            }
            let _ = write!(text, " via {}", matcher.as_str());
            if matcher.is_automatic() {
                let _ = write!(
                    text,
                    " (automatic, score {:.2})",
                    f64::from(*score_permille) / 1000.0
                );
            }
            if !signals.is_empty() {
                let _ = write!(text, " [{}]", signals.join(", "));
            }
            text
        }
        FeedbackChange::OccurrenceDetached {
            occurrence,
            report,
            reason,
        } => {
            let mut text = format!("detached occurrence {occurrence}");
            if let Some(report) = report {
                let _ = write!(text, "; {report} went back to the intake agent");
            }
            if let Some(reason) = reason {
                let _ = write!(text, ": {reason}");
            }
            text
        }
        FeedbackChange::Decided {
            report,
            decision,
            reasoning,
        } => format!(
            "intake agent decided {decision} for {report}:\n{}",
            indent(reasoning)
        ),
        FeedbackChange::MergedInto {
            survivor,
            reasoning,
            ..
        } => format!("merged into {survivor}: {reasoning}"),
        FeedbackChange::Absorbed {
            loser,
            occurrences,
            notes,
            ..
        } => format!("absorbed {loser} ({occurrences} occurrences, {notes} notes)"),
        FeedbackChange::MergeUndone { other, .. } => format!("merge with {other} undone"),
        FeedbackChange::RegressionSuspected { report } => report.map_or_else(
            || "suspected regression".to_owned(),
            |report| format!("suspected regression: {report} after verification"),
        ),
        FeedbackChange::RegressionCleared => "suspected regression cleared".to_owned(),
        _ => String::new(),
    }
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|line| format!("                           {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

const fn field_name(field: TriageField) -> &'static str {
    match field {
        TriageField::Title => "title",
        TriageField::Category => "category",
        TriageField::Severity => "severity",
        TriageField::Tags => "tags",
    }
}

fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes;
    let mut unit = 0;
    while value >= 10 * 1024 && unit < UNITS.len() - 1 {
        value /= 1024;
        unit += 1;
    }
    format!("{value} {}", UNITS[unit])
}

/// `at_ms` as UTC `YYYY-MM-DD HH:MMZ`.
pub fn timestamp(at_ms: u64) -> String {
    let seconds = at_ms / 1000;
    let days = i64::try_from(seconds / 86_400).unwrap_or(0);
    let (hour, minute) = ((seconds % 86_400) / 3600, (seconds % 3600) / 60);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}Z")
}

/// An item in a list, with why its triage is stuck.
fn line(item: &FeedbackItem) -> String {
    let mut line = heading(item);
    if let Some(reason) = triage_failure(item) {
        let _ = write!(line, "\n        {}", short(reason));
    }
    line
}

fn heading(item: &FeedbackItem) -> String {
    let pending = match (item.triage_state, item.triage_dispatch.as_ref()) {
        (TriageState::Triaged, _) => "",
        (TriageState::Pending, Some(dispatch))
            if item.merged_into.is_some() && dispatch.state == TriageDispatchState::Queued =>
        {
            " (triage paused)"
        }
        (TriageState::Pending, Some(dispatch))
            if item
                .history
                .iter()
                .any(|event| matches!(event.change, FeedbackChange::Triaged { .. }))
                || item.triage.is_some() && dispatch.generation > 1 =>
        {
            match dispatch.state {
                TriageDispatchState::Blocked => " (re-triage blocked)",
                TriageDispatchState::Started => " (re-triaging)",
                _ => " (re-triage queued)",
            }
        }
        (TriageState::Pending, Some(dispatch)) => match dispatch.state {
            TriageDispatchState::Blocked => " (triage blocked)",
            TriageDispatchState::Queued if dispatch.attempts > 0 => " (triage retrying)",
            TriageDispatchState::Queued => " (triage queued)",
            TriageDispatchState::Started => " (triaging)",
            TriageDispatchState::Skipped => " (triage skipped)",
            TriageDispatchState::Completed => " (untriaged)",
        },
        (TriageState::Pending, None) => " (triage not requested)",
    };
    let mut flags = String::new();
    if let Some(summary) = &item.occurrence_summary
        && summary.count > 1
    {
        let _ = write!(flags, " ×{}", summary.count);
    }
    match item.reporter_kind() {
        ReporterKind::Person => {}
        ReporterKind::Agent => flags.push_str(" [agent]"),
        ReporterKind::Detector => flags.push_str(" [detector]"),
    }
    if item.suspected_regression {
        flags.push_str(" [regression?]");
    }
    if let Some(survivor) = item.merged_into {
        let _ = write!(flags, " → {survivor}");
    }
    format!(
        "{:<7} {:<15} {:<10} {}{flags}{pending}",
        item.id.to_string(),
        status(item.status),
        item.app,
        item.headline()
    )
}

/// Why an untriaged item's triage is blocked or being retried, for lists.
fn triage_failure(item: &FeedbackItem) -> Option<&str> {
    let dispatch = item
        .triage_dispatch
        .as_ref()
        .filter(|_| item.triage_state == TriageState::Pending)?;
    match dispatch.state {
        TriageDispatchState::Blocked => dispatch.blocked_reason.as_deref(),
        TriageDispatchState::Queued => dispatch.last_error.as_deref(),
        _ => None,
    }
}

const fn status(status: FeedbackStatus) -> &'static str {
    match status {
        FeedbackStatus::Open => "open",
        FeedbackStatus::AgentResolved => "agent-resolved",
        FeedbackStatus::Verified => "verified",
        FeedbackStatus::Dismissed => "dismissed",
        FeedbackStatus::Merged => "merged",
        FeedbackStatus::Unrecognized => "unrecognized",
    }
}

fn print_json(value: &impl serde::Serialize) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
    println!("{text}");
    Ok(())
}
