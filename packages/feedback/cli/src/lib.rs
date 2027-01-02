#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Feedback command line shared by `bcode feedback` and the standalone `bcode-feedback`.
//!
//! Every command goes through the daemon's `feedback/v1` service, acting for the
//! person, except that `resolve` and `note --as-agent` record an agent's work, as does the
//! note `fix` and `investigate` leave about their session. `submit` records the item together with the decision to triage it, so neither is
//! lost when triage cannot run now, then delivers it to the single intake session as a
//! follow-up turn whose context blocks carry the item id, application and facets. What cannot
//! be delivered now stays queued and the daemon delivers it later, unless the failure blocks
//! it; `show` and `list` say where each item's triage stands, and `triage` asks again for a
//! blocked one.
//!
//! After recording, `edit`, `note`, `answer`, `set`, `attach` and `detach` change an item; each
//! change is kept in its history (`history`), so an edited text keeps its previous wording.
//! Fields set with `set` stay the person's whatever later triage says.
//!
//! `fix` and `investigate` start an agent session on items, in the repository given with
//! `--repo` or configured for the item's application (`fix` in a new worktree of it, unless
//! `--no-worktree` is given), with a prompt carrying what is
//! recorded about them, sensitive values withheld. The session is noted on each item; the agent records what it found
//! and, when fixing, marks the item agent-resolved, which puts it in `inbox` to verify.
//!
//! Applications that do not link Bcode shell out to `bcode-feedback submit`, passing a
//! [`RecordFeedbackRequest`] as JSON on stdin with `--request-json`.
//!
//! Agents and detectors file reports rather than feedback; a report becomes an occurrence of
//! a known item or a new item. `show` lists an item's occurrences and how each was matched,
//! `detach-occurrence` undoes a match, `merge` and `unmerge` combine and separate items,
//! `reports` lists reports as received and `stats` says how they were settled.

mod editing;
mod render;
mod work;

use std::collections::BTreeSet;
use std::io::Read as _;
use std::time::Duration;

use bcode_client::BcodeClient;
use bcode_feedback_client as feedback;
use bcode_feedback_models::{
    Actor, ClearRegressionRequest, DetachOccurrenceRequest, ExportReportsRequest, Facet,
    FeedbackId, FeedbackItem, FeedbackQuery, FeedbackStatus, GetFeedbackRequest,
    GetTranscriptRequest, LinkFeedbackRequest, LinkKind, ListOrder, MAX_EXPORT_REPORTS,
    MergeFeedbackRequest, RecordFeedbackRequest, RecordForTriageRequest, ReportId, ReportQuery,
    ReportState, ReporterKind, SetFeedbackStatusRequest, TriageDispatchState, TriageIntent,
    TriageState, UnmergeFeedbackRequest,
};
use bcode_session_models::{SessionId, TurnPermissionMode, TurnToolPolicy};
use clap::{Args, Parser, Subcommand, ValueEnum};

/// Collect, search and resolve feedback about any application.
#[derive(Debug, Parser)]
#[command(
    name = "feedback",
    after_help = "Workflow:\n  \
        submit             record feedback; the intake agent triages it\n  \
        inbox              what waits on you: questions, items ready for an agent, fixes to verify\n  \
        fix <id>           start an agent, in a new worktree, that fixes the item and marks it resolved\n  \
        investigate <id>   start an agent that records the cause and a proposed fix, changing nothing\n  \
        verify <id>        confirm an agent's fix, or `reopen <id>`\n\n\
        Agents working outside Bcode record their work with `note --as-agent <id> <text>` and\n\
        `resolve <id> --note <summary> [--commit <sha>]...`."
)]
pub struct FeedbackCli {
    /// What to do.
    #[command(subcommand)]
    pub command: FeedbackCommand,
}

/// Feedback subcommands.
#[derive(Debug, Subcommand)]
pub enum FeedbackCommand {
    /// Record feedback and hand it to the intake agent for triage.
    Submit(SubmitArgs),
    /// List feedback, newest first unless --sort says otherwise.
    List(ListArgs),
    /// Show one item.
    Show {
        /// Item id, such as fb-12.
        id: FeedbackId,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Items an agent resolved that await your verification, items with open questions,
    /// triaged items ready for an agent, and untriaged items whose triage is blocked or
    /// retrying, or that have no triage request.
    ///
    /// Looks only at the newest 100 agent-resolved, 100 open triaged and 100 open untriaged
    /// items, and says when there are more. Also shows what is wrong with the configured limits
    /// on reports.
    Inbox {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Start an agent session that fixes items and marks them resolved for you to verify.
    ///
    /// The session works in a new worktree, named after the items, of the repository given
    /// with --repo or configured for the item's application (--no-worktree works in the
    /// repository itself). It gets what is recorded about the items, with sensitive values
    /// withheld, and is noted on each item. `bcode feedback` opens it in the TUI unless
    /// --headless or --json is given or output is not a terminal.
    Fix(work::WorkArgs),
    /// Start an agent session that investigates items and records the cause and a proposed
    /// fix as notes, changing no files. It works in the repository itself, without a worktree.
    Investigate(work::WorkArgs),
    /// Mark an item resolved by an agent, for agents working through the command line. It
    /// waits in `inbox` for you to verify; only you can verify or dismiss.
    Resolve(editing::ResolveArgs),
    /// Confirm an item is fixed.
    Verify(StatusArgs),
    /// Decide not to act on an item.
    Dismiss(StatusArgs),
    /// Reopen an item.
    Reopen(StatusArgs),
    /// Link one item to another.
    Link {
        /// Source item.
        from: FeedbackId,
        /// Target item.
        to: FeedbackId,
        /// Relationship from source to target.
        #[arg(long, value_enum, default_value = "related")]
        kind: LinkKindArg,
    },
    /// Replace an item's text, keeping the previous wording in its history.
    Edit(editing::EditArgs),
    /// Copy files or directories into an item.
    Attach(editing::AttachArgs),
    /// Remove an attachment, by number or name, and delete its stored copy.
    Detach {
        /// Item id, such as fb-12.
        id: FeedbackId,
        /// Attachment number, as `show` lists it, or its name.
        ///
        /// Digits alone are always read as a number.
        attachment: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Add a note to an item's history.
    Note(editing::NoteArgs),
    /// Answer one of the questions triage asked.
    Answer(editing::AnswerArgs),
    /// Set the title, category, severity, tags or context yourself.
    Set(editing::SetArgs),
    /// Show everything that happened to an item.
    History {
        /// Item id, such as fb-12.
        id: FeedbackId,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Send items to the intake agent: for the first time when they were recorded without
    /// triage, again when triage is blocked, or anew for items already triaged.
    Triage {
        /// Item ids, such as fb-12.
        #[arg(required = true)]
        ids: Vec<FeedbackId>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print the intake session id, creating the session if needed.
    Session,
    /// Merge an item into another that reports the same problem: its occurrences and notes
    /// move, and it is hidden from lists (`unmerge` undoes it).
    Merge {
        /// The item that remains.
        survivor: FeedbackId,
        /// The item merged into it.
        loser: FeedbackId,
        /// Why they are the same problem.
        #[arg(long)]
        reason: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Undo the merge of an item, moving its occurrences and notes back.
    Unmerge {
        /// The merged item.
        id: FeedbackId,
        /// Why; not recorded.
        #[arg(long)]
        reason: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Detach a wrongly matched occurrence; its report goes back to the intake agent and the
    /// automatic filter stops matching reports like it to this item.
    DetachOccurrence {
        /// Item id, such as fb-12.
        id: FeedbackId,
        /// Occurrence number, as `show` lists it.
        occurrence: u64,
        /// Why it is a different problem.
        #[arg(long)]
        reason: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Clear a suspected regression after deciding it is not one; reopen the item instead if
    /// it is.
    ClearRegression {
        /// Item id, such as fb-12.
        id: FeedbackId,
    },
    /// Reports from agents and detectors as received, newest first, with how each was settled
    /// and why the intake agent could not decide one yet.
    Reports {
        /// Show this report in full, such as r-17, instead of a list.
        #[arg(conflicts_with_all = ["states", "session", "limit"])]
        id: Option<ReportId>,
        /// Only reports in this state (repeatable).
        #[arg(long = "state", value_enum)]
        states: Vec<ReportStateArg>,
        /// Only reports from this session.
        #[arg(long)]
        session: Option<String>,
        /// Maximum reports, from 1 to 64.
        #[arg(long, default_value_t = 25)]
        limit: usize,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// How reports were settled: by the automatic filter, by the intake agent, or held, and
    /// what deduplication cost.
    Stats {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the session transcript saved with one occurrence.
    Transcript {
        /// Item id, such as fb-12.
        id: FeedbackId,
        /// Occurrence number, as `show` lists it.
        occurrence: u64,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Send any locally queued offline reports to the configured remote feedback service.
    Sync {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Export stored and locally queued reports as JSON for cross-machine collection.
    ExportReports {
        /// Maximum reports to export in this page, from 1 to 500.
        #[arg(long, default_value_t = MAX_EXPORT_REPORTS)]
        limit: usize,
        /// Continue stored reports strictly after this local report id (e.g. `r-500` or `500`).
        #[arg(long)]
        after_report_id: Option<ReportId>,
        /// Continue outbox reports strictly after this outbox row id.
        #[arg(long)]
        after_outbox_id: Option<u64>,
        /// Print JSON (always JSON; accepted for scripting consistency).
        #[arg(long)]
        json: bool,
    },
}

impl FeedbackCommand {
    /// Whether the command is `fix` or `investigate`, to whose agent turns a launch's
    /// execution mode applies.
    #[must_use]
    pub const fn admits_turns(&self) -> bool {
        matches!(self, Self::Fix(_) | Self::Investigate(_))
    }

    /// Whether the command may submit model work: start an agent session, deliver an item to
    /// the intake session, or create that session.
    ///
    /// Only these need the caller's provider authentication. Every other command reads or
    /// changes the store through the daemon and runs no model, so it works from any shell
    /// whatever the caller's account selection. Reports and items queued for triage by other
    /// commands are delivered by the daemon's dispatcher, not by the command.
    #[must_use]
    pub const fn submits_model_work(&self) -> bool {
        match self {
            Self::Submit(args) => !args.no_triage,
            Self::Fix(_) | Self::Investigate(_) | Self::Triage { .. } | Self::Session => true,
            _ => false,
        }
    }
}

/// Arguments of `feedback submit`.
#[derive(Debug, Args)]
pub struct SubmitArgs {
    /// Application the feedback is about, such as bdata or bmux.
    #[arg(long, required_unless_present = "request_json")]
    pub app: Option<String>,
    /// Context as KEY=VALUE, such as bdata.connection=prod (repeatable).
    #[arg(long = "facet", value_name = "KEY=VALUE", value_parser = parse_facet)]
    pub facets: Vec<(String, String)>,
    /// Context the model must not read, as KEY=VALUE (repeatable).
    #[arg(long = "sensitive-facet", value_name = "KEY=VALUE", value_parser = parse_facet)]
    pub sensitive_facets: Vec<(String, String)>,
    /// Read the whole request as JSON from stdin: {"app", "text", "facets": [{"key", "value", "sensitive"}]}.
    ///
    /// Other fields are ignored.
    #[arg(long, conflicts_with_all = ["app", "facets", "sensitive_facets", "text"])]
    pub request_json: bool,
    /// Copy a file or directory into the item before triage (repeatable).
    ///
    /// A missing path records nothing; a copy that fails after recording is only reported on
    /// stderr.
    #[arg(long = "attach", value_name = "PATH")]
    pub attach: Vec<std::path::PathBuf>,
    /// Record only; do not send the item to the intake agent.
    #[arg(long, conflicts_with = "wait")]
    pub no_triage: bool,
    /// Wait for the intake agent and print its reply, for up to SECS seconds (default 600).
    #[arg(
        long,
        value_name = "SECS",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "600"
    )]
    pub wait: Option<u64>,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
    /// The feedback; read from stdin when absent.
    ///
    /// Give options before it: after its first word they become part of the text.
    #[arg(trailing_var_arg = true)]
    pub text: Vec<String>,
}

/// Arguments of `feedback list`.
#[derive(Debug, Args)]
pub struct ListArgs {
    /// Only this application.
    #[arg(long)]
    pub app: Option<String>,
    /// Only these statuses (repeatable).
    #[arg(long = "status", value_enum)]
    pub statuses: Vec<StatusArg>,
    /// Only items not yet triaged.
    #[arg(long)]
    pub pending: bool,
    /// Only this category.
    #[arg(long)]
    pub category: Option<String>,
    /// Only items with every one of these tags (repeatable).
    #[arg(long = "tag")]
    pub tags: Vec<String>,
    /// Only items with these exact facets, as KEY=VALUE (repeatable). A sensitive value never
    /// matches, not even its own.
    #[arg(long = "facet", value_name = "KEY=VALUE", value_parser = parse_facet)]
    pub facets: Vec<(String, String)>,
    /// Case-insensitive text in the feedback, title or summary.
    #[arg(long)]
    pub search: Option<String>,
    /// Continue after this id, from a previous page.
    ///
    /// Ignored with --sort other than newest.
    #[arg(long)]
    pub before: Option<FeedbackId>,
    /// Only items filed by this kind of reporter.
    #[arg(long, value_enum)]
    pub reporter: Option<ReporterArg>,
    /// Order of the list.
    #[arg(long, value_enum, default_value = "newest")]
    pub sort: SortArg,
    /// With --sort other than newest: skip this many items, from a previous page.
    #[arg(long)]
    pub offset: Option<usize>,
    /// Maximum items, from 1 to 100.
    #[arg(long, default_value_t = 25)]
    pub limit: usize,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// Arguments of status changes.
#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Item id, such as fb-12.
    pub id: FeedbackId,
    /// Why.
    #[arg(long)]
    pub note: Option<String>,
}

/// Status filter values.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum StatusArg {
    /// Not yet resolved.
    Open,
    /// Resolved by an agent, awaiting verification.
    AgentResolved,
    /// Verified by a person.
    Verified,
    /// Dismissed by a person.
    Dismissed,
    /// Merged into another item; hidden unless asked for.
    Merged,
}

impl From<StatusArg> for FeedbackStatus {
    fn from(value: StatusArg) -> Self {
        match value {
            StatusArg::Open => Self::Open,
            StatusArg::AgentResolved => Self::AgentResolved,
            StatusArg::Verified => Self::Verified,
            StatusArg::Dismissed => Self::Dismissed,
            StatusArg::Merged => Self::Merged,
        }
    }
}

/// Reporter filter values.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ReporterArg {
    /// Feedback a person gave.
    Person,
    /// Reports agents filed about their own experience.
    Agent,
    /// Reports the host filed without a model.
    Detector,
}

impl From<ReporterArg> for ReporterKind {
    fn from(value: ReporterArg) -> Self {
        match value {
            ReporterArg::Person => Self::Person,
            ReporterArg::Agent => Self::Agent,
            ReporterArg::Detector => Self::Detector,
        }
    }
}

/// List orders.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum SortArg {
    /// Newest first.
    Newest,
    /// Most reported first.
    Occurrences,
    /// Most recently reported first.
    LastSeen,
}

impl From<SortArg> for ListOrder {
    fn from(value: SortArg) -> Self {
        match value {
            SortArg::Newest => Self::Newest,
            SortArg::Occurrences => Self::Occurrences,
            SortArg::LastSeen => Self::LastSeen,
        }
    }
}

/// Report state filter values.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ReportStateArg {
    /// Saved, not yet compared with known problems.
    Received,
    /// Waiting for the intake agent.
    Pending,
    /// Recorded as an occurrence of a known item.
    Attached,
    /// Filed as a new item.
    Filed,
    /// Kept back by a cap on new items.
    Held,
}

impl From<ReportStateArg> for ReportState {
    fn from(value: ReportStateArg) -> Self {
        match value {
            ReportStateArg::Received => Self::Received,
            ReportStateArg::Pending => Self::Pending,
            ReportStateArg::Attached => Self::Attached,
            ReportStateArg::Filed => Self::Filed,
            ReportStateArg::Held => Self::Held,
        }
    }
}

/// Link kinds.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum LinkKindArg {
    /// Same problem.
    Duplicate,
    /// Shared area or likely fix.
    Related,
    /// Consequence of the target.
    CausedBy,
}

impl From<LinkKindArg> for LinkKind {
    fn from(value: LinkKindArg) -> Self {
        match value {
            LinkKindArg::Duplicate => Self::Duplicate,
            LinkKindArg::Related => Self::Related,
            LinkKindArg::CausedBy => Self::CausedBy,
        }
    }
}

fn parse_facet(value: &str) -> Result<(String, String), String> {
    let (key, value) = value.split_once('=').ok_or("facets are KEY=VALUE")?;
    Ok((key.trim().to_owned(), value.to_owned()))
}

/// Permission and tool policy for the agent turns a command admits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Execution {
    /// Permission authorization for the turns.
    pub permission_mode: TurnPermissionMode,
    /// Tool availability for the turns.
    pub tools: TurnToolPolicy,
}

/// What the host should do after a command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOutcome {
    /// A session `fix` or `investigate` started, for the host to open interactively; absent
    /// when the session runs in the background.
    pub open_session: Option<SessionId>,
}

/// Run one command through `client` with the default execution policy.
///
/// If [`FeedbackCommand::submits_model_work`] returns true, `client` needs a runtime context for
/// the work to run with the caller's account selection; [`BcodeClient::for_installed_bcode`]
/// gives one to applications other than Bcode. Other commands need none, and without one
/// ([`BcodeClient::for_installed_bcode_without_runtime_context`]) they work whatever that
/// selection is.
///
/// # Errors
/// Returns a printable message when the input is unusable (such as invalid request JSON, a
/// missing attachment path or no repository to work in), or when the daemon, the feedback
/// service, the intake session, a worktree or a started agent session cannot complete the
/// command. After `submit` has recorded an item, a failed attachment is only reported on
/// stderr. A failed delivery by `submit` or `triage` is only reported on stderr or in the
/// printed item's triage status, and it is no error when `--wait` gets no reply.
pub async fn run(cli: FeedbackCli, client: &BcodeClient) -> Result<RunOutcome, String> {
    run_with_execution(cli, client, Execution::default()).await
}

/// Run one command through `client`; the agent turns of `fix` and `investigate` use
/// `execution`.
///
/// # Errors
/// See [`run`].
pub async fn run_with_execution(
    cli: FeedbackCli,
    client: &BcodeClient,
    execution: Execution,
) -> Result<RunOutcome, String> {
    let result = match cli.command {
        FeedbackCommand::Fix(args) => {
            return work::work(client, args, feedback::WorkMode::Fix, execution).await;
        }
        FeedbackCommand::Investigate(args) => {
            return work::work(client, args, feedback::WorkMode::Investigate, execution).await;
        }
        FeedbackCommand::Submit(args) => submit(client, args).await,
        FeedbackCommand::List(args) => {
            let (json, order) = (args.json, args.sort.into());
            let page = feedback::list(client, &list_query(args))
                .await
                .map_err(text)?;
            render::page(&page, order, json)
        }
        FeedbackCommand::Show { id, json } => {
            let item = feedback::get(client, &GetFeedbackRequest { id })
                .await
                .map_err(text)?;
            render::item(&item, json)
        }
        FeedbackCommand::Inbox { json } => inbox(client, json).await,
        FeedbackCommand::Verify(args) => set_status(client, args, FeedbackStatus::Verified).await,
        FeedbackCommand::Dismiss(args) => set_status(client, args, FeedbackStatus::Dismissed).await,
        FeedbackCommand::Reopen(args) => set_status(client, args, FeedbackStatus::Open).await,
        FeedbackCommand::Link { from, to, kind } => {
            let item = feedback::link(
                client,
                &LinkFeedbackRequest {
                    from,
                    to,
                    kind: kind.into(),
                },
            )
            .await
            .map_err(text)?;
            render::item(&item, false)
        }
        FeedbackCommand::Edit(args) => editing::edit(client, args).await,
        FeedbackCommand::Attach(args) => editing::attach(client, args).await,
        FeedbackCommand::Detach {
            id,
            attachment,
            json,
        } => editing::detach(client, id, &attachment, json).await,
        FeedbackCommand::Note(args) => editing::note(client, args).await,
        FeedbackCommand::Resolve(args) => editing::resolve(client, args).await,
        FeedbackCommand::Answer(args) => editing::answer(client, args).await,
        FeedbackCommand::Set(args) => editing::set(client, args).await,
        FeedbackCommand::History { id, json } => editing::history(client, id, json).await,
        FeedbackCommand::Triage { ids, json } => retriage(client, &ids, json).await,
        FeedbackCommand::Session => {
            let session = feedback::ensure_intake_session(client)
                .await
                .map_err(text)?;
            println!("{session}");
            Ok(())
        }
        command => run_report_command(client, command).await,
    };
    result.map(|()| RunOutcome::default())
}

/// Commands about reports, occurrences, merges and statistics.
async fn run_report_command(client: &BcodeClient, command: FeedbackCommand) -> Result<(), String> {
    match command {
        FeedbackCommand::Merge {
            survivor,
            loser,
            reason,
            json,
        } => {
            let item = feedback::merge(
                client,
                &MergeFeedbackRequest {
                    survivor,
                    loser,
                    reasoning: reason,
                },
            )
            .await
            .map_err(text)?;
            render::item(&item, json)
        }
        FeedbackCommand::Unmerge { id, reason, json } => {
            let item = feedback::unmerge(client, &UnmergeFeedbackRequest { item: id, reason })
                .await
                .map_err(text)?;
            render::item(&item, json)
        }
        FeedbackCommand::DetachOccurrence {
            id,
            occurrence,
            reason,
            json,
        } => {
            let item = feedback::detach_occurrence(
                client,
                &DetachOccurrenceRequest {
                    item: id,
                    occurrence,
                    reason,
                },
            )
            .await
            .map_err(text)?;
            render::item(&item, json)
        }
        FeedbackCommand::ClearRegression { id } => {
            let item = feedback::clear_regression(client, &ClearRegressionRequest { item: id })
                .await
                .map_err(text)?;
            render::item(&item, false)
        }
        FeedbackCommand::Reports {
            id,
            states,
            session,
            limit,
            json,
        } => {
            let reports = feedback::reports(
                client,
                &ReportQuery {
                    id,
                    states: states.into_iter().map(Into::into).collect(),
                    session_id: session,
                    limit,
                },
            )
            .await
            .map_err(text)?;
            match id {
                Some(id) => {
                    let report = reports.first().ok_or_else(|| format!("no report {id}"))?;
                    render::report(report, json)
                }
                None => render::reports(&reports, json),
            }
        }
        FeedbackCommand::Stats { json } => {
            let stats = feedback::stats(client).await.map_err(text)?;
            render::stats(&stats, json)
        }
        other => run_sync_or_transcript_command(client, other).await,
    }
}

async fn run_sync_or_transcript_command(
    client: &BcodeClient,
    command: FeedbackCommand,
) -> Result<(), String> {
    match command {
        FeedbackCommand::Transcript {
            id,
            occurrence,
            json,
        } => {
            let transcript = feedback::get_transcript(
                client,
                &GetTranscriptRequest {
                    item: id,
                    occurrence,
                },
            )
            .await
            .map_err(text)?;
            render::transcript(id, occurrence, &transcript, json)
        }
        FeedbackCommand::Sync { json } => {
            let result = feedback::flush_outbox(client).await.map_err(text)?;
            render::outbox_flush(&result, json)
        }
        FeedbackCommand::ExportReports {
            limit,
            after_report_id,
            after_outbox_id,
            ..
        } => {
            let exported = feedback::export_reports(
                client,
                &ExportReportsRequest {
                    limit,
                    after_report_id,
                    after_outbox_id,
                },
            )
            .await
            .map_err(text)?;
            render::exported_reports(&exported)
        }
        _ => Err("unsupported feedback command".to_owned()),
    }
}

async fn submit(client: &BcodeClient, args: SubmitArgs) -> Result<(), String> {
    let request = if args.request_json {
        let mut input = String::new();
        std::io::stdin()
            .read_to_string(&mut input)
            .map_err(|error| format!("reading stdin: {error}"))?;
        serde_json::from_str::<RecordFeedbackRequest>(&input)
            .map_err(|error| format!("invalid request JSON: {error}"))?
    } else {
        let text = if args.text.is_empty() {
            let mut input = String::new();
            std::io::stdin()
                .read_to_string(&mut input)
                .map_err(|error| format!("reading stdin: {error}"))?;
            input
        } else {
            args.text.join(" ")
        };
        RecordFeedbackRequest {
            app: args.app.unwrap_or_default(),
            text: text.trim().to_owned(),
            facets: args
                .facets
                .into_iter()
                .map(|(key, value)| Facet::new(key, value))
                .chain(args.sensitive_facets.into_iter().map(|(key, value)| Facet {
                    key,
                    value,
                    sensitive: true,
                }))
                .collect(),
        }
    };
    let triage = if args.no_triage {
        TriageIntent::Skipped
    } else {
        TriageIntent::Requested { instructions: None }
    };
    // Check attachments before recording, so a bad path does not leave an item behind.
    let attachments = args
        .attach
        .iter()
        .map(|path| {
            let source = std::path::absolute(path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            if !source.exists() {
                return Err(format!("{}: no such file or directory", path.display()));
            }
            Ok(source)
        })
        .collect::<Result<Vec<_>, String>>()?;
    let mut item = feedback::record_for_triage(
        client,
        &RecordForTriageRequest {
            item: request,
            triage,
        },
    )
    .await
    .map_err(text)?;
    for source in attachments {
        // The item is saved; an attachment that fails is reported and the rest continue.
        match feedback::attach(
            client,
            &bcode_feedback_models::AttachFeedbackRequest {
                id: item.id,
                name: editing::attachment_name(&source),
                media_type: editing::media_type(&source).to_owned(),
                source: source.to_string_lossy().into_owned(),
                description: None,
                sensitive: false,
            },
        )
        .await
        {
            Ok(attached) => item = attached,
            Err(error) => eprintln!("{}: {}: {error}", item.id, source.display()),
        }
    }
    if args.no_triage {
        return render::submitted(&item, None, args.json);
    }
    // The item and its triage request are saved: a failed delivery is retried by the daemon.
    let (item, reply) = deliver(client, item, args.wait.map(Duration::from_secs)).await;
    render::submitted(&item, reply.as_deref(), args.json)
}

/// Deliver a queued item to the intake session now, waiting for the reply when asked.
///
/// Returns the item as delivery left it; a delivery failure is recorded on the item.
async fn deliver(
    client: &BcodeClient,
    item: FeedbackItem,
    wait: Option<Duration>,
) -> (FeedbackItem, Option<String>) {
    // Watch before delivering so the turn's outcome cannot be missed.
    let mut watcher = match wait {
        Some(_) => match feedback::ensure_intake_session(client).await {
            Ok(session_id) => client.watch_session(session_id, 0).await.ok(),
            Err(_) => None,
        },
        None => None,
    };
    let holder = feedback::holder("cli");
    let delivery = match feedback::deliver(client, item.id, &holder, None).await {
        Ok(delivery) => delivery,
        Err(error) => {
            eprintln!("{}: triage stays queued: {error}", item.id);
            return (item, None);
        }
    };
    let reply = match (wait, watcher.as_mut(), &delivery.intake) {
        (Some(timeout), Some(watcher), Some(receipt)) => {
            match feedback::wait_for_reply(client, watcher, receipt, timeout).await {
                Ok(reply) => Some(reply),
                Err(error) => {
                    eprintln!("{}: {error}", item.id);
                    None
                }
            }
        }
        _ => None,
    };
    (delivery.item, reply)
}

/// `feedback triage`: queue each item again and deliver it now.
async fn retriage(client: &BcodeClient, ids: &[FeedbackId], json: bool) -> Result<(), String> {
    let mut items = Vec::with_capacity(ids.len());
    let mut failed = Vec::new();
    for id in ids {
        match feedback::request_triage(client, *id).await {
            Ok(item) => items.push(deliver(client, item, None).await.0),
            Err(error) => failed.push(format!("{id}: {error}")),
        }
    }
    render::triaged(&items, json)?;
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("\n"))
    }
}

fn list_query(args: ListArgs) -> FeedbackQuery {
    FeedbackQuery {
        app: args.app,
        statuses: args.statuses.into_iter().map(Into::into).collect(),
        triage_state: args.pending.then_some(TriageState::Pending),
        category: args.category,
        tags: args.tags.into_iter().collect(),
        facets: args.facets,
        text: args.search,
        before: args.before,
        limit: args.limit,
        reporter: args.reporter.map(Into::into),
        order: args.sort.into(),
        offset: args.offset,
    }
}

async fn inbox(client: &BcodeClient, json: bool) -> Result<(), String> {
    let resolved = feedback::list(
        client,
        &FeedbackQuery {
            statuses: BTreeSet::from([FeedbackStatus::AgentResolved]),
            limit: bcode_feedback_models::MAX_PAGE_LIMIT,
            ..FeedbackQuery::default()
        },
    )
    .await
    .map_err(text)?;
    let open = feedback::list(
        client,
        &FeedbackQuery {
            statuses: BTreeSet::from([FeedbackStatus::Open]),
            triage_state: Some(TriageState::Triaged),
            limit: bcode_feedback_models::MAX_PAGE_LIMIT,
            ..FeedbackQuery::default()
        },
    )
    .await
    .map_err(text)?;
    let (questions, ready): (Vec<FeedbackItem>, Vec<FeedbackItem>) = open
        .items
        .into_iter()
        .partition(|item| !item.unanswered_questions().is_empty());
    let untriaged = feedback::list(
        client,
        &FeedbackQuery {
            statuses: BTreeSet::from([FeedbackStatus::Open]),
            triage_state: Some(TriageState::Pending),
            limit: bcode_feedback_models::MAX_PAGE_LIMIT,
            ..FeedbackQuery::default()
        },
    )
    .await
    .map_err(text)?;
    // The items are what the person asked for; problems with the policy are extra.
    let policy_problems = feedback::stats(client)
        .await
        .map_or_else(|_| Vec::new(), |stats| stats.policy_problems);
    let cut = [
        (
            "agent-resolved",
            "--status agent-resolved",
            resolved.next_before,
        ),
        ("open triaged", "--status open", open.next_before),
        (
            "open untriaged",
            "--status open --pending",
            untriaged.next_before,
        ),
    ]
    .into_iter()
    .filter_map(|(items, filter, before)| {
        before.map(|before| render::Cut {
            items,
            filter,
            before,
        })
    })
    .collect::<Vec<_>>();
    let stalled: Vec<FeedbackItem> = untriaged
        .items
        .into_iter()
        .filter(needs_attention)
        .collect();
    render::inbox(
        &render::Inbox {
            resolved: &resolved.items,
            questions: &questions,
            stalled: &stalled,
            ready: &ready,
            cut: &cut,
            policy_problems: &policy_problems,
        },
        json,
    )
}

/// An untriaged item whose triage is blocked, retrying after failures, or has no request.
fn needs_attention(item: &FeedbackItem) -> bool {
    item.triage_dispatch.as_ref().is_none_or(|dispatch| {
        dispatch.state == TriageDispatchState::Blocked || dispatch.is_retrying()
    })
}

async fn set_status(
    client: &BcodeClient,
    args: StatusArgs,
    status: FeedbackStatus,
) -> Result<(), String> {
    let item = feedback::set_status(
        client,
        &SetFeedbackStatusRequest {
            id: args.id,
            status,
            actor: Actor::User,
            note: args.note,
            session_id: None,
            commits: Vec::new(),
        },
    )
    .await
    .map_err(text)?;
    render::item(&item, false)
}

#[allow(clippy::needless_pass_by_value)] // Used as a `map_err` adapter.
fn text(error: feedback::FeedbackClientError) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests;
