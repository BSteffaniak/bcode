//! `bcode session status`: what the sessions of this computer do now.

use crate::{CliError, ensure_server_running, write_json_stream_record};
use bcode_client::BcodeClient;
use bcode_inbox_plugin_models::AttentionItem;
use bcode_session_models::{
    MAX_SESSION_GLANCE_BATCH, PendingToolExchangeSummary, PermissionSummary,
    SESSION_STATUS_VERSION, SessionActivityState, SessionAsk, SessionAskKind, SessionCatalogQuery,
    SessionCatalogStatus, SessionDiscoveryScope, SessionGlanceOutcome, SessionId, SessionStatus,
    SessionStatusReport, SessionSummary, current_unix_timestamp_ms,
};
use std::{collections::BTreeMap, io::Write, time::Duration};

/// How many sessions one page of the catalog has.
const PAGE: usize = 100;
/// How often a daemon that only just started is asked again whether it knows all sessions.
const TRIES: u32 = 20;
const PAUSE: Duration = Duration::from_millis(250);

#[derive(Debug, clap::Args)]
pub struct StatusOptions {
    /// Only these sessions. Without them, the newest ones and every one that waits for an answer.
    session_ids: Vec<SessionId>,
    /// How many of the newest sessions to show, without those that others began.
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u8).range(1..=64),
        conflicts_with = "session_ids")]
    limit: u8,
    /// Print a versioned report as one line of JSON.
    #[arg(long)]
    json: bool,
}

pub async fn show(options: StatusOptions) -> Result<(), CliError> {
    ensure_server_running().await?;
    let client = crate::daemon_start::read_client();
    let report = Box::pin(read(&client, options.session_ids, options.limit)).await?;
    let mut output = std::io::stdout().lock();
    if options.json {
        write_json_stream_record(&mut output, &report)
    } else {
        write_report(&mut output, &report)
    }
}

async fn read(
    client: &BcodeClient,
    named: Vec<SessionId>,
    limit: u8,
) -> Result<SessionStatusReport, CliError> {
    let mut issues = Vec::new();
    let mut asks = asked(
        &client.list_permissions().await?,
        &client.list_pending_tool_exchanges().await?,
    );
    let mut summaries = BTreeMap::new();
    let ids = if named.is_empty() {
        let newest = newest(client, limit, &mut issues).await?;
        let mut ids: Vec<_> = newest.iter().map(|session| session.id).collect();
        summaries.extend((newest.into_iter()).map(|session| (session.id, session)));
        ids.extend(asks.keys().filter(|id| !summaries.contains_key(*id)));
        ids
    } else {
        let mut ids = named;
        let mut seen = std::collections::BTreeSet::new();
        ids.retain(|id| seen.insert(*id));
        ids
    };
    let mut sessions = Vec::new();
    for batch in ids.chunks(MAX_SESSION_GLANCE_BATCH) {
        for entry in client.session_glance(batch.to_vec()).await?.entries {
            match entry.glance {
                Ok(glance) => {
                    let id = entry.session_id;
                    let summary = match summaries.remove(&id) {
                        Some(summary) => Some(summary),
                        None => client.session_summary(id).await.ok(),
                    };
                    sessions.push(SessionStatus {
                        glance,
                        created_at_ms: summary.as_ref().map(|summary| summary.created_at_ms),
                        working_directory: summary.map(|summary| summary.working_directory),
                        asks: asks.remove(&id).unwrap_or_default(),
                    });
                }
                Err(failure) => issues.push(format!("{}: {}", entry.session_id, failure.message)),
            }
        }
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.glance.updated_at_ms));
    Ok(SessionStatusReport {
        version: SESSION_STATUS_VERSION,
        observed_at_ms: current_unix_timestamp_ms(),
        sessions,
        issues,
    })
}

/// The newest sessions that no other session began.
async fn newest(
    client: &BcodeClient,
    limit: u8,
    issues: &mut Vec<String>,
) -> Result<Vec<SessionSummary>, CliError> {
    let mut tries = 0;
    let mut newest = Vec::new();
    let mut cursor = None;
    loop {
        let page = client
            .list_sessions_page_with_scope(
                SessionDiscoveryScope::AllWorkingDirectories,
                SessionCatalogQuery {
                    text: None,
                    origin: None,
                },
                cursor.take(),
                PAGE,
            )
            .await?;
        match page.catalog_status {
            SessionCatalogStatus::NotStarted | SessionCatalogStatus::Loading if tries < TRIES => {
                tries += 1;
                newest.clear();
                tokio::time::sleep(PAUSE).await;
                continue;
            }
            SessionCatalogStatus::NotStarted | SessionCatalogStatus::Loading => {
                issues.push("sessions are still being looked for".to_owned());
            }
            SessionCatalogStatus::Degraded(why) | SessionCatalogStatus::Failed(why) => {
                issues.push(format!("sessions may be missing: {why}"));
            }
            SessionCatalogStatus::Loaded => {}
        }
        newest.extend(
            (page.sessions.into_iter())
                .filter(|session| session.parent_id.is_none() && session.is_picker_visible()),
        );
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    issues.dedup();
    newest.sort_by_key(|session| std::cmp::Reverse(session.updated_at_ms));
    newest.truncate(usize::from(limit));
    Ok(newest)
}

/// What sessions wait for, in the words of the inbox.
fn asked(
    permissions: &[PermissionSummary],
    questions: &[PendingToolExchangeSummary],
) -> BTreeMap<SessionId, Vec<SessionAsk>> {
    let mut asks: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for permission in permissions {
        asks.entry(permission.session_id)
            .or_default()
            .push(SessionAsk {
                id: permission.permission_id.clone(),
                kind: SessionAskKind::Permission,
                text: AttentionItem::from_permission(permission, None, None).summary,
            });
    }
    // Nothing waits for the answer to one that its tool left behind.
    for question in questions.iter().filter(|question| !question.background) {
        asks.entry(question.session_id)
            .or_default()
            .push(SessionAsk {
                id: question.request.exchange_id.clone(),
                kind: SessionAskKind::Question,
                text: AttentionItem::from_question(question, None, None).summary,
            });
    }
    asks
}

fn write_report<W: Write>(output: &mut W, report: &SessionStatusReport) -> Result<(), CliError> {
    if report.sessions.is_empty() {
        writeln!(output, "no sessions")?;
    }
    for session in &report.sessions {
        let glance = &session.glance;
        let state = doing(session, report.observed_at_ms);
        let delay = glance
            .work
            .tool_wait
            .as_ref()
            .filter(|_| state == "silent")
            .map(|wait| {
                let minutes = report.observed_at_ms.saturating_sub(wait.since_ms) / 60_000;
                format!("No start confirmed for {} ({minutes}m)", wait.tool)
            });
        let said = (session.asks.first().map(|ask| &*ask.text))
            .or(delay.as_deref())
            .or(glance.work.last_text.as_deref())
            .unwrap_or_default();
        writeln!(
            output,
            "{}\t{}\t{}\t{}",
            glance.session_id,
            state,
            one_line(glance.title.as_deref().unwrap_or_default()),
            bcode_inbox_plugin_models::clip_summary(&one_line(said)),
        )?;
    }
    for issue in &report.issues {
        writeln!(output, "issue: {}", one_line(issue))?;
    }
    output.flush()?;
    Ok(())
}

fn one_line(text: &str) -> String {
    let text = text.replace(|letter: char| letter.is_control(), " ");
    bcode_inbox_plugin_models::one_line(&text)
}

/// What a session does at `now_ms`, in a word or two.
fn doing(session: &SessionStatus, now_ms: u64) -> &'static str {
    use SessionActivityState as State;
    let states = &session.glance.activity.states;
    let has = |wanted: State| states.contains(&wanted);
    if !session.asks.is_empty() || has(State::PermissionWait) || has(State::InputWait) {
        return "waits for an answer";
    }
    let outcome = session.glance.work.outcome.as_ref();
    if let Some(outcome) = outcome
        && outcome.is_at_usage_limit(has(State::Running), now_ms)
    {
        let goes_on = matches!(
            outcome,
            SessionGlanceOutcome::UsageLimit { goes_on: true, .. }
        );
        return if goes_on {
            "waits for a usage limit"
        } else {
            "at a usage limit"
        };
    }
    if has(State::Running) && session.glance.work.tool_wait.is_some() {
        return "silent";
    }
    if has(State::Running) || has(State::Queued) {
        return "working";
    }
    match outcome {
        Some(SessionGlanceOutcome::Completed) => "finished",
        Some(SessionGlanceOutcome::Interrupted) => "interrupted",
        Some(SessionGlanceOutcome::Failed { .. } | SessionGlanceOutcome::Unfinished) => "failed",
        _ if has(State::Unknown) => "unknown",
        _ => "idle",
    }
}

#[cfg(test)]
#[path = "session_status_tests.rs"]
mod tests;
