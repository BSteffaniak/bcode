//! Agent sessions that investigate or fix feedback items.
//!
//! [`create_work_worktree`] optionally creates a worktree through Bcode's worktree application
//! operation, honoring its configuration and the repository's setup. [`create_work_session`]
//! and [`submit_work`] then create an ordinary session there, submit one turn whose message
//! describes the items ([`work_prompt`]), and note the session on each item, as the
//! agent, so `feedback show` and `feedback history` lead to it. The agent records its outcome
//! with the `feedback.*` tools, or `bcode feedback note --as-agent` and `bcode feedback
//! resolve` outside Bcode. A fix is recorded as a note, then `agent_resolved`, which puts the
//! item in the person's verification inbox; an investigation records a note and leaves the
//! status unchanged.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use bcode_client::BcodeClient;
use bcode_feedback_models::contract::client as endpoints;
use bcode_feedback_models::{
    AppRepository, AppRepositoryRequest, FEEDBACK_PLUGIN_ID, FeedbackChange, FeedbackId,
    FeedbackItem, FeedbackLink, FeedbackStatus, GetFeedbackRequest, MAX_WORK_ITEMS,
    NoteFeedbackRequest,
};
use bcode_session_models::{
    SessionId, TurnAdmission, TurnAdmissionMetadata, TurnExecutionOptions, TurnId, TurnOrigin,
    TurnRejectionReason,
};

use crate::intake::{MAX_CHANGES_BYTES, describe};
use crate::{FeedbackClientError, call};

/// Most linked items described for one item.
const MAX_RELATED: usize = 8;

/// What the agent is asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkMode {
    /// Find the cause, change the code, and mark the item resolved for verification.
    Fix,
    /// Find the cause and the likely fix, record them, and change nothing.
    Investigate,
}

impl WorkMode {
    /// The verb, for titles and notes.
    #[must_use]
    pub const fn verb(self) -> &'static str {
        match self {
            Self::Fix => "fix",
            Self::Investigate => "investigate",
        }
    }
}

/// An item with the items it links to, as one session's input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkItem {
    /// The item, with its history.
    pub item: FeedbackItem,
    /// The first eight outgoing links, each with its target when it could be read.
    pub related: Vec<(FeedbackLink, Option<FeedbackItem>)>,
}

/// A worktree created for one session's work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkWorktree {
    /// Repository it was created from.
    pub repository: PathBuf,
    /// The worktree.
    pub path: PathBuf,
    /// Its branch.
    pub branch: Option<String>,
}

/// What one session is asked to do.
#[derive(Debug, Clone, Copy)]
pub struct WorkRequest<'a> {
    /// Fix or investigate.
    pub mode: WorkMode,
    /// Directory the session works in: the repository, or the worktree made from it.
    pub directory: &'a Path,
    /// The worktree `directory` is, when one was created for this work.
    pub worktree: Option<&'a WorkWorktree>,
    /// The person's own direction, such as an approach to take.
    pub instructions: Option<&'a str>,
}

/// A started session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkStart {
    /// The session.
    pub session_id: SessionId,
    /// Its first turn.
    pub turn_id: TurnId,
    /// Sequence of the accepted message.
    pub accepted_event_sequence: u64,
    /// Items whose note pointing at the session could not be recorded, with why.
    pub unnoted: Vec<(FeedbackId, String)>,
}

/// Read an item and the items it links to.
///
/// # Errors
/// [`call`]'s errors for the item itself; a linked item that cannot be read is described by
/// its id alone.
pub async fn load_work_item(
    client: &BcodeClient,
    id: FeedbackId,
) -> Result<WorkItem, FeedbackClientError> {
    let item: FeedbackItem = crate::get(client, &GetFeedbackRequest { id }).await?;
    let mut related = Vec::new();
    for link in item.links.iter().take(MAX_RELATED) {
        let target = crate::get(client, &GetFeedbackRequest { id: link.target })
            .await
            .ok();
        related.push((link.clone(), target));
    }
    Ok(WorkItem { item, related })
}

/// The repository configured for `app`, or `None` when there is none.
///
/// A leading `~/` is not expanded.
///
/// # Errors
/// [`call`]'s errors.
pub async fn app_repository(
    client: &BcodeClient,
    app: &str,
) -> Result<Option<String>, FeedbackClientError> {
    let repository: AppRepository =
        call::<endpoints::AppRepositoryEndpoint>(client, &AppRepositoryRequest { app: app.into() })
            .await?;
    Ok(repository.path)
}

/// The session title for `items`.
#[must_use]
pub fn work_title(mode: WorkMode, items: &[WorkItem]) -> String {
    let verb = match mode {
        WorkMode::Fix => "Fix",
        WorkMode::Investigate => "Investigate",
    };
    match items {
        [only] => format!("{verb} {}: {}", only.item.id, only.item.headline()),
        _ => format!(
            "{verb} {}",
            items
                .iter()
                .map(|work| work.item.id.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The worktree name for `items`: their ids, such as `fb-7` or `fb-7-fb-9`.
#[must_use]
pub fn worktree_name(items: &[WorkItem]) -> String {
    items
        .iter()
        .map(|work| work.item.id.to_string())
        .collect::<Vec<_>>()
        .join("-")
}

/// Create a worktree of `repository` for `items` through Bcode's worktree operation.
///
/// It is named after the items and suffixed when that name is taken. Bcode's worktree
/// configuration chooses its location, branch prefix and base, and the repository's setup is
/// applied.
///
/// # Errors
/// [`FeedbackClientError::Work`] when the worktree cannot be created or its setup fails. A failed
/// setup leaves the worktree in place, and calling again creates another.
pub async fn create_work_worktree(
    client: &BcodeClient,
    items: &[WorkItem],
    repository: &Path,
) -> Result<WorkWorktree, FeedbackClientError> {
    let created = client
        .create_worktree(bcode_worktree_models::WorktreeCreateRequest {
            name: worktree_name(items),
            cwd: Some(repository.to_owned()),
            path: None,
            branch: None,
            new_branch: None,
            base_ref: None,
            revision: None,
            detach: false,
            force: false,
            attach_session_id: None,
            new_session: false,
            no_setup: false,
            unique_name: true,
        })
        .await
        .map_err(|error| {
            FeedbackClientError::Work(format!(
                "creating a worktree of {}: {error}",
                repository.display()
            ))
        })?;
    if created.setup_failed {
        return Err(FeedbackClientError::Work(format!(
            "the worktree {} was created, but its setup failed: {}",
            created.path.display(),
            created.warnings.join(" ")
        )));
    }
    Ok(WorkWorktree {
        repository: repository.to_owned(),
        path: created.path,
        branch: created.branch,
    })
}

/// Create the session that will work on `items`, in `directory`.
///
/// Create it before [`submit_work`] so a caller can watch it from its first turn.
///
/// # Errors
/// * [`FeedbackClientError::Invalid`] when `items` is empty or longer than
///   [`MAX_WORK_ITEMS`].
/// * [`FeedbackClientError::Work`] when the session cannot be created.
pub async fn create_work_session(
    client: &BcodeClient,
    items: &[WorkItem],
    mode: WorkMode,
    directory: &Path,
) -> Result<SessionId, FeedbackClientError> {
    check_count(items)?;
    let session = client
        .create_session_in_working_directory(Some(work_title(mode, items)), directory.to_owned())
        .await
        .map_err(|error| FeedbackClientError::Work(format!("creating the session: {error}")))?;
    Ok(session.id)
}

/// Submit the turn that works on `items` to `session_id`, then note the session on each item.
///
/// `execution` carries the launch's permission and tool policy for the turn.
///
/// # Errors
/// * [`FeedbackClientError::Invalid`] when `items` is empty or longer than
///   [`MAX_WORK_ITEMS`].
/// * [`FeedbackClientError::Work`] when the session cannot be reached or refuses the turn.
pub async fn submit_work(
    client: &BcodeClient,
    session_id: SessionId,
    items: &[WorkItem],
    request: WorkRequest<'_>,
    execution: TurnExecutionOptions,
) -> Result<WorkStart, FeedbackClientError> {
    check_count(items)?;
    let ids: Vec<String> = items.iter().map(|work| work.item.id.to_string()).collect();
    let admission = TurnAdmissionMetadata {
        origin: Some(TurnOrigin {
            producer: FEEDBACK_PLUGIN_ID.into(),
            correlation_id: Some(ids.join(",")),
            display_label: Some(format!(
                "Feedback {} {}",
                request.mode.verb(),
                ids.join(", ")
            )),
        }),
        execution,
        ..TurnAdmissionMetadata::default()
    };
    let prompt = work_prompt(items, request, Some(session_id));
    let receipt = match client
        .submit_turn(session_id, prompt, admission)
        .await
        .map_err(|error| FeedbackClientError::Work(format!("submitting the turn: {error}")))?
    {
        TurnAdmission::Accepted(receipt)
        | TurnAdmission::Existing(receipt)
        | TurnAdmission::Deferred(receipt) => receipt,
        TurnAdmission::Rejected(reason) => {
            let why = match reason {
                TurnRejectionReason::SessionUnavailable => "the session is unavailable",
                TurnRejectionReason::ExecutionPolicy => "the execution policy rejected the turn",
            };
            return Err(FeedbackClientError::Work(format!(
                "session {session_id} did not take the turn: {why}"
            )));
        }
        TurnAdmission::CancelledBeforeStart(_) => {
            return Err(FeedbackClientError::Work(format!(
                "the turn in session {session_id} was cancelled before it started"
            )));
        }
    };
    let mut unnoted = Vec::new();
    for work in items {
        let note = NoteFeedbackRequest {
            id: work.item.id,
            actor: bcode_feedback_models::Actor::Agent,
            text: started_note(request, session_id),
            retriage: false,
        };
        if let Err(error) = crate::agent_note(client, &note).await {
            unnoted.push((work.item.id, error.to_string()));
        }
    }
    Ok(WorkStart {
        session_id,
        turn_id: receipt.turn_id,
        accepted_event_sequence: receipt.accepted_event_sequence,
        unnoted,
    })
}

/// The note recorded on each item when a session starts on it.
#[must_use]
pub fn started_note(request: WorkRequest<'_>, session_id: SessionId) -> String {
    format!(
        "Agent session {session_id} started to {} this in {}. Open it with `bcode tui {session_id}`.",
        request.mode.verb(),
        location(request)
    )
}

/// Where a session works, for people and agents.
fn location(request: WorkRequest<'_>) -> String {
    request.worktree.map_or_else(
        || request.directory.display().to_string(),
        |worktree| {
            format!(
                "the worktree {}{} of {}",
                worktree.path.display(),
                worktree
                    .branch
                    .as_deref()
                    .map_or_default(|branch| format!(" (branch {branch})")),
                worktree.repository.display()
            )
        },
    )
}

fn check_count(items: &[WorkItem]) -> Result<(), FeedbackClientError> {
    if items.is_empty() {
        return Err(FeedbackClientError::Invalid(
            "no feedback items given".into(),
        ));
    }
    if items.len() > MAX_WORK_ITEMS {
        return Err(FeedbackClientError::Invalid(format!(
            "one session works on at most {MAX_WORK_ITEMS} items"
        )));
    }
    Ok(())
}

/// The first message of a session working on `items`: what to do, how to record the
/// outcome, and a description of each item. Sensitive values are withheld.
///
/// The evidence of an item's occurrences and the oldest changes of a long history are left out.
///
/// `session_id` is the session the message is for, absent when the prompt is printed for
/// use elsewhere.
#[must_use]
pub fn work_prompt(
    items: &[WorkItem],
    request: WorkRequest<'_>,
    session_id: Option<SessionId>,
) -> String {
    let mut out = String::new();
    let subject = if items.len() == 1 {
        "the feedback item below"
    } else {
        "each feedback item below, one at a time"
    };
    let place = match request.worktree {
        Some(_) => format!(
            "Work in {}, created for this work; keep your changes and commits there and leave \
             the main checkout alone.",
            location(request)
        ),
        None => format!("Work in the repository at {}.", request.directory.display()),
    };
    match request.mode {
        WorkMode::Fix => {
            let _ = writeln!(out, "Fix {subject}. {place}");
        }
        WorkMode::Investigate => {
            let _ = writeln!(
                out,
                "Investigate {subject}. {place} Do not change any files: find the cause and the \
                 likely fix."
            );
        }
    }
    let session = session_id.map_or_else(String::new, |id| format!(", session_id \"{id}\""));
    out.push('\n');
    out.push_str(
        "1. Read everything below: the person's words, the triage summary, answers, context, \
         attachments (open the stored paths; they can be screenshots, recordings or logs), \
         related items (feedback.get reads one in full) and history. Earlier notes can record \
         previous attempts.\n",
    );
    out.push_str(
        "2. Find the cause in the code. Reproduce it when you can. Follow the repository's own \
         instructions (AGENTS.md, CLAUDE.md and similar).\n",
    );
    match request.mode {
        WorkMode::Fix => {
            out.push_str(
                "3. Make the smallest change that gives the person what they expected, and run \
                 the checks the repository's instructions ask for. Commit only if those \
                 instructions say to.\n",
            );
            let _ = writeln!(
                out,
                "4. Record the outcome on the item: first feedback.note with what you found and \
                 changed and how to verify it, then feedback.set_status with status \
                 agent_resolved, a one-paragraph summary as the note{session} and any commits. \
                 That queues it for the person to verify; only they can verify it. If you cannot \
                 fix it, need a decision only the person can make, or resolving is refused, \
                 leave it open and record a note saying why and what you need."
            );
            out.push_str(
                "5. End with a short summary: what changed, how to verify it, and anything left \
                 open.\n",
            );
        }
        WorkMode::Investigate => {
            out.push_str(
                "3. Record your findings on the item with feedback.note: the cause, with file \
                 paths, the fix you propose, its risks, and questions only the person can \
                 answer. Leave its status unchanged.\n",
            );
            out.push_str("4. End with a short summary of the cause and the proposed fix.\n");
        }
    }
    if session_id.is_none() {
        out.push_str(
            "Without feedback.* tools, use the command line instead: `bcode feedback note \
             --as-agent <id> <text>` for notes, and `bcode feedback resolve <id> --note <summary> \
             [--commit <sha>]... [--session <id>]` to mark an item agent-resolved.\n",
        );
    }
    if let Some(instructions) = request
        .instructions
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let _ = write!(out, "\nThe person's direction:\n{instructions}\n");
    }
    for work in items {
        out.push('\n');
        describe_item(&mut out, work);
    }
    out
}

fn describe_item(out: &mut String, work: &WorkItem) {
    let item = work.item.redacted();
    let _ = writeln!(
        out,
        "# {} ({}): {}\nStatus: {}",
        item.id,
        item.app,
        item.headline(),
        status(item.status)
    );
    if let Some(triage) = &item.triage {
        let mut labels = Vec::new();
        if let Some(category) = &triage.category {
            labels.push(format!("category {category}"));
        }
        if let Some(severity) = triage.severity {
            labels.push(format!(
                "severity {}",
                format!("{severity:?}").to_lowercase()
            ));
        }
        if !triage.tags.is_empty() {
            let tags: Vec<String> = triage.tags.iter().map(|tag| format!("#{tag}")).collect();
            labels.push(format!("tags {}", tags.join(" ")));
        }
        if !labels.is_empty() {
            let _ = writeln!(out, "Triage: {}", labels.join(", "));
        }
        if let Some(summary) = &triage.summary {
            let _ = writeln!(out, "\nTriage summary:\n{summary}");
        }
    }
    let _ = writeln!(out, "\nFeedback, in the person's words:\n{}", item.text);
    if !item.answers.is_empty() {
        let _ = writeln!(out, "\nAnswers to triage questions:");
        for answer in &item.answers {
            let _ = writeln!(out, "- {} → {}", answer.question, answer.answer);
        }
    }
    let unanswered = item.unanswered_questions();
    if !unanswered.is_empty() {
        let _ = writeln!(out, "\nQuestions the person has not answered yet:");
        for question in unanswered {
            let _ = writeln!(out, "- {question}");
        }
    }
    if !item.facets.is_empty() {
        let _ = writeln!(out, "\nContext:");
        for facet in &item.facets {
            let _ = writeln!(out, "- {}={}", facet.key, facet.model_value());
        }
    }
    if !item.attachments.is_empty() {
        let _ = writeln!(out, "\nAttachments:");
        for attachment in &item.attachments {
            let _ = write!(
                out,
                "- {}. {} ({}): {}",
                attachment.ordinal, attachment.name, attachment.media_type, attachment.path
            );
            if let Some(description) = &attachment.description {
                let _ = write!(out, " ({description})");
            }
            out.push('\n');
        }
    }
    if !work.related.is_empty() {
        let _ = writeln!(out, "\nRelated items:");
        for (link, target) in &work.related {
            let kind = match link.kind {
                bcode_feedback_models::LinkKind::Duplicate => "duplicate of",
                bcode_feedback_models::LinkKind::Related => "related to",
                bcode_feedback_models::LinkKind::CausedBy => "caused by",
            };
            match target {
                Some(target) => {
                    let _ = writeln!(
                        out,
                        "- {kind} {} ({}, {}): {}",
                        target.id,
                        target.app,
                        status(target.status),
                        target.headline()
                    );
                }
                None => {
                    let _ = writeln!(out, "- {kind} {}", link.target);
                }
            }
        }
    }
    history(out, &item);
}

/// The item's history, newest changes kept within [`MAX_CHANGES_BYTES`].
fn history(out: &mut String, item: &FeedbackItem) {
    let mut lines: Vec<String> = item
        .history
        .iter()
        .filter(|event| !matches!(event.change, FeedbackChange::Triaged { .. }))
        .filter_map(|event| describe(&event.change, event.by))
        .collect();
    if lines.is_empty() {
        return;
    }
    let mut bytes = 0;
    let keep = lines
        .iter()
        .rev()
        .take_while(|line| {
            bytes += line.len() + 3;
            bytes <= MAX_CHANGES_BYTES
        })
        .count();
    let omitted = lines.len() - keep;
    lines.drain(..omitted);
    let _ = writeln!(out, "\nHistory, oldest first:");
    if omitted > 0 {
        let _ = writeln!(
            out,
            "- ({omitted} earlier changes left out; feedback.get has them)"
        );
    }
    for line in lines {
        let _ = writeln!(out, "- {line}");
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
