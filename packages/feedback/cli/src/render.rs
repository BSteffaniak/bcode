//! Human and JSON output. Human output is for the person, who sees sensitive values.

use std::fmt::Write as _;

use bcode_feedback_models::{
    Actor, FeedbackChange, FeedbackItem, FeedbackPage, FeedbackStatus, TriageDispatch,
    TriageDispatchState, TriageField, TriageState,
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
    item.triage_dispatch
        .as_ref()
        .map_or_else(|| "not requested".to_owned(), dispatch_status)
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

pub fn page(page: &FeedbackPage, json: bool) -> Result<(), String> {
    if json {
        return print_json(page);
    }
    if page.items.is_empty() {
        println!("No feedback matches.");
    }
    for item in &page.items {
        println!("{}", line(item));
    }
    if let Some(before) = page.next_before {
        println!("\nMore: --before {before}");
    }
    Ok(())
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
}

pub fn inbox(inbox: &Inbox<'_>, json: bool) -> Result<(), String> {
    let Inbox {
        resolved,
        questions,
        stalled,
        ready,
    } = *inbox;
    if json {
        return print_json(&json!({
            "to_verify": resolved,
            "open_questions": questions,
            "triage_attention": stalled,
            "ready_for_agent": ready,
        }));
    }
    if resolved.is_empty() && questions.is_empty() && stalled.is_empty() && ready.is_empty() {
        println!("Nothing waiting on you.");
        return Ok(());
    }
    if !stalled.is_empty() {
        println!("Not triaged yet; `feedback triage <id>` sends one again:");
        for item in stalled {
            println!("  {}", line(item));
            println!("      triage: {}", triage_status(item));
        }
        if !resolved.is_empty() || !questions.is_empty() {
            println!();
        }
    }
    if !resolved.is_empty() {
        println!("Resolved by an agent; verify with `feedback verify <id>` or reopen:");
        for item in resolved {
            println!("  {}", line(item));
            if let Some(note) = item
                .status_change
                .as_ref()
                .and_then(|change| change.note.as_deref())
            {
                println!("      {note}");
            }
        }
    }
    if !questions.is_empty() {
        if !resolved.is_empty() {
            println!();
        }
        println!("Questions from triage; answer with `feedback answer <id> [-q N] <answer>`:");
        for item in questions {
            println!("  {}", line(item));
            for (number, question) in item.unanswered_questions().iter().enumerate() {
                println!("      {}. {question}", number + 1);
            }
        }
    }
    if !ready.is_empty() {
        if !resolved.is_empty() || !questions.is_empty() || !stalled.is_empty() {
            println!();
        }
        println!(
            "Ready for an agent; `feedback fix <id>` starts one (`feedback investigate <id>` only \
             looks):"
        );
        for item in ready {
            println!("  {}", line(item));
        }
    }
    Ok(())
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
            "answer triage's questions with `feedback answer {id} [-q N] <answer>`, or start an \
             agent now with `feedback fix {id}`"
        )),
        FeedbackStatus::Open => Some(format!(
            "`feedback fix {id}` starts an agent that fixes it (`feedback investigate {id}` only \
             looks; add `--repo <path>` to choose where, `-m <text>` to direct it)"
        )),
        FeedbackStatus::AgentResolved => Some(format!(
            "`feedback verify {id}` if it is fixed, or `feedback reopen {id} --note <why>`"
        )),
        FeedbackStatus::Verified | FeedbackStatus::Dismissed => None,
    }
}

/// The item's attachments, with where each is stored, and how many notes it has.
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

/// `at_ms` as UTC `YYYY-MM-DD HH:MM`.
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

fn line(item: &FeedbackItem) -> String {
    let pending = match (item.triage_state, item.triage_dispatch.as_ref()) {
        (TriageState::Triaged, _) => "",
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
            TriageDispatchState::Skipped | TriageDispatchState::Completed => " (untriaged)",
        },
        (TriageState::Pending, None) => " (untriaged)",
    };
    format!(
        "{:<7} {:<15} {:<10} {}{pending}",
        item.id.to_string(),
        status(item.status),
        item.app,
        item.headline()
    )
}

const fn status(status: FeedbackStatus) -> &'static str {
    match status {
        FeedbackStatus::Open => "open",
        FeedbackStatus::AgentResolved => "agent-resolved",
        FeedbackStatus::Verified => "verified",
        FeedbackStatus::Dismissed => "dismissed",
    }
}

fn print_json(value: &impl serde::Serialize) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
    println!("{text}");
    Ok(())
}
