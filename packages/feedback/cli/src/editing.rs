//! Commands that change an item after it was recorded: `edit`, `attach`, `detach`, `note`,
//! `answer`, `set` and `history`.

use std::collections::BTreeSet;
use std::io::{IsTerminal as _, Read as _};
use std::path::{Path, PathBuf};

use bcode_client::BcodeClient;
use bcode_feedback_client as feedback;
use bcode_feedback_models::{
    Actor, AnswerFeedbackRequest, AttachFeedbackRequest, DetachFeedbackRequest,
    EditFeedbackRequest, Facet, FeedbackId, FeedbackItem, GetFeedbackRequest,
    MAX_ATTACHMENT_NAME_BYTES, NoteFeedbackRequest, Severity, TriageField, UpdateFeedbackRequest,
};
use clap::{Args, ValueEnum};

use crate::{parse_facet, render, text};

/// Arguments of `feedback edit`.
#[derive(Debug, Args)]
pub struct EditArgs {
    /// Item id, such as fb-12.
    pub id: FeedbackId,
    /// Triage again after the edit (the default when the item was triaged or triage was asked
    /// for).
    #[arg(long, conflicts_with = "no_retriage")]
    pub retriage: bool,
    /// Keep the current triage.
    #[arg(long)]
    pub no_retriage: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
    /// The new text; read from stdin when piped, otherwise opened in $VISUAL or $EDITOR.
    #[arg(trailing_var_arg = true)]
    pub text: Vec<String>,
}

/// Arguments of `feedback attach`.
#[derive(Debug, Args)]
pub struct AttachArgs {
    /// Item id, such as fb-12.
    pub id: FeedbackId,
    /// Files or directories to copy into the item.
    #[arg(required = true)]
    pub paths: Vec<PathBuf>,
    /// Name of the copy (one path only); defaults to the file name.
    #[arg(long)]
    pub name: Option<String>,
    /// Media type, such as image/png; detected from the file name by default.
    #[arg(long = "type", value_name = "MEDIA_TYPE")]
    pub media_type: Option<String>,
    /// What it shows and why it is attached.
    #[arg(long)]
    pub description: Option<String>,
    /// Keep its location from models.
    #[arg(long)]
    pub sensitive: bool,
    /// Triage again with the attachment.
    #[arg(long)]
    pub retriage: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// Arguments of `feedback note`.
#[derive(Debug, Args)]
pub struct NoteArgs {
    /// Item id, such as fb-12.
    pub id: FeedbackId,
    /// Triage again with the note.
    #[arg(long)]
    pub retriage: bool,
    /// Record the note as an agent's, for agents working through the command line.
    #[arg(long)]
    pub as_agent: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
    /// The note; read from stdin when absent.
    #[arg(trailing_var_arg = true)]
    pub text: Vec<String>,
}

/// Arguments of `feedback answer`.
#[derive(Debug, Args)]
pub struct AnswerArgs {
    /// Item id, such as fb-12.
    pub id: FeedbackId,
    /// Which unanswered question, from 1, as `show` numbers them; needed when there are several.
    #[arg(long, short)]
    pub question: Option<u32>,
    /// Keep the current triage instead of triaging again with the answer.
    #[arg(long)]
    pub no_retriage: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
    /// The answer; read from stdin when absent.
    #[arg(trailing_var_arg = true)]
    pub text: Vec<String>,
}

/// Arguments of `feedback set`.
#[derive(Debug, Args)]
pub struct SetArgs {
    /// Item id, such as fb-12.
    pub id: FeedbackId,
    /// Title; yours until cleared, whatever triage says.
    #[arg(long)]
    pub title: Option<String>,
    /// Category, such as bug or ux.
    #[arg(long)]
    pub category: Option<String>,
    /// Severity.
    #[arg(long, value_enum)]
    pub severity: Option<SeverityArg>,
    /// Add a tag (`perf` or `+perf`) or remove one (`-perf`); repeatable.
    #[arg(long = "tag", value_name = "[+|-]TAG", allow_hyphen_values = true)]
    pub tags: Vec<String>,
    /// Add or replace context as KEY=VALUE (repeatable).
    #[arg(long = "facet", value_name = "KEY=VALUE", value_parser = parse_facet)]
    pub facets: Vec<(String, String)>,
    /// Add or replace context the model must not read, as KEY=VALUE (repeatable).
    #[arg(long = "sensitive-facet", value_name = "KEY=VALUE", value_parser = parse_facet)]
    pub sensitive_facets: Vec<(String, String)>,
    /// Remove context by key (repeatable).
    #[arg(long = "unset-facet", value_name = "KEY")]
    pub unset_facets: Vec<String>,
    /// Hand a field back to triage (repeatable).
    #[arg(long, value_enum)]
    pub clear: Vec<FieldArg>,
    /// Triage again after the change.
    #[arg(long)]
    pub retriage: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// Severity values.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum SeverityArg {
    /// Cosmetic or nice-to-have.
    Low,
    /// Noticeable friction with a workaround.
    Medium,
    /// Blocks a workflow or loses work.
    High,
    /// Data loss, security, or unusable application.
    Critical,
}

impl From<SeverityArg> for Severity {
    fn from(value: SeverityArg) -> Self {
        match value {
            SeverityArg::Low => Self::Low,
            SeverityArg::Medium => Self::Medium,
            SeverityArg::High => Self::High,
            SeverityArg::Critical => Self::Critical,
        }
    }
}

/// Fields that can be handed back to triage.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum FieldArg {
    /// The title.
    Title,
    /// The category.
    Category,
    /// The severity.
    Severity,
    /// The tags.
    Tags,
}

impl From<FieldArg> for TriageField {
    fn from(value: FieldArg) -> Self {
        match value {
            FieldArg::Title => Self::Title,
            FieldArg::Category => Self::Category,
            FieldArg::Severity => Self::Severity,
            FieldArg::Tags => Self::Tags,
        }
    }
}

pub async fn edit(client: &BcodeClient, args: EditArgs) -> Result<(), String> {
    let text = if args.text.is_empty() {
        if std::io::stdin().is_terminal() {
            let current = feedback::get(client, &GetFeedbackRequest { id: args.id })
                .await
                .map_err(text)?;
            let edited = in_editor(&current.text)?;
            if edited.trim() == current.text.trim() {
                println!("{}: no change", args.id);
                return Ok(());
            }
            edited
        } else {
            read_stdin()?
        }
    } else {
        args.text.join(" ")
    };
    let retriage = if args.retriage {
        Some(true)
    } else if args.no_retriage {
        Some(false)
    } else {
        None
    };
    let item = feedback::edit(
        client,
        &EditFeedbackRequest {
            id: args.id,
            text: text.trim().to_owned(),
            retriage,
        },
    )
    .await
    .map_err(crate::text)?;
    render::changed(&item, args.json)
}

pub async fn attach(client: &BcodeClient, args: AttachArgs) -> Result<(), String> {
    if args.name.is_some() && args.paths.len() > 1 {
        return Err("--name names one attachment; give one path".into());
    }
    let mut item = None;
    for path in &args.paths {
        let source =
            std::path::absolute(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let name = args
            .name
            .clone()
            .unwrap_or_else(|| attachment_name(&source));
        let media_type = args
            .media_type
            .clone()
            .unwrap_or_else(|| media_type(&source).to_owned());
        item = Some(
            feedback::attach(
                client,
                &AttachFeedbackRequest {
                    id: args.id,
                    source: source.to_string_lossy().into_owned(),
                    name,
                    media_type,
                    description: args.description.clone(),
                    sensitive: args.sensitive,
                },
            )
            .await
            .map_err(text)?,
        );
    }
    let item = item.ok_or("nothing to attach")?;
    let item = if args.retriage {
        feedback::request_triage(client, args.id)
            .await
            .map_err(text)?
    } else {
        item
    };
    render::changed(&item, args.json)
}

pub async fn detach(
    client: &BcodeClient,
    id: FeedbackId,
    attachment: &str,
    json: bool,
) -> Result<(), String> {
    let ordinal = if let Ok(ordinal) = attachment.parse::<u32>() {
        ordinal
    } else {
        {
            let item = feedback::get(client, &GetFeedbackRequest { id })
                .await
                .map_err(text)?;
            let matching: Vec<u32> = item
                .attachments
                .iter()
                .filter(|candidate| candidate.name == attachment)
                .map(|candidate| candidate.ordinal)
                .collect();
            match matching.as_slice() {
                [ordinal] => *ordinal,
                [] => return Err(format!("{id} has no attachment named {attachment}")),
                _ => {
                    return Err(format!(
                        "{id} has several attachments named {attachment}; give its number"
                    ));
                }
            }
        }
    };
    let item = feedback::detach(
        client,
        &DetachFeedbackRequest {
            id,
            ordinal,
            actor: Actor::User,
        },
    )
    .await
    .map_err(text)?;
    render::changed(&item, json)
}

pub async fn note(client: &BcodeClient, args: NoteArgs) -> Result<(), String> {
    let note = text_or_stdin(&args.text)?;
    let request = NoteFeedbackRequest {
        id: args.id,
        actor: if args.as_agent {
            Actor::Agent
        } else {
            Actor::User
        },
        text: note,
        retriage: args.retriage,
    };
    let item = if args.as_agent {
        feedback::agent_note(client, &request).await
    } else {
        feedback::note(client, &request).await
    }
    .map_err(text)?;
    render::changed(&item, args.json)
}

/// Arguments of `feedback resolve`.
#[derive(Debug, Args)]
pub struct ResolveArgs {
    /// Item id, such as fb-12.
    pub id: FeedbackId,
    /// How it was resolved and how to verify it.
    #[arg(long, value_name = "TEXT")]
    pub note: String,
    /// A commit that fixed it (repeatable).
    #[arg(long = "commit", value_name = "SHA")]
    pub commits: Vec<String>,
    /// The session, or other agent run, that did the work.
    #[arg(long, value_name = "ID")]
    pub session: Option<String>,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// `feedback resolve`: mark an item resolved by an agent, for the person to verify.
pub async fn resolve(client: &BcodeClient, args: ResolveArgs) -> Result<(), String> {
    let item = feedback::resolve(
        client,
        &bcode_feedback_models::ResolveFeedbackRequest {
            id: args.id,
            note: args.note,
            session_id: args.session,
            commits: args.commits,
        },
    )
    .await
    .map_err(text)?;
    render::changed(&item, args.json)
}

pub async fn answer(client: &BcodeClient, args: AnswerArgs) -> Result<(), String> {
    let answer = text_or_stdin(&args.text)?;
    let item = feedback::answer(
        client,
        &AnswerFeedbackRequest {
            id: args.id,
            question: args.question,
            answer,
            retriage: args.no_retriage.then_some(false),
        },
    )
    .await
    .map_err(text)?;
    render::changed(&item, args.json)
}

pub async fn set(client: &BcodeClient, args: SetArgs) -> Result<(), String> {
    let mut request = UpdateFeedbackRequest::new(args.id);
    request.set.title = args.title;
    request.set.category = args.category;
    request.set.severity = args.severity.map(Into::into);
    for tag in args.tags {
        match tag.strip_prefix('-') {
            Some(removed) => request.remove_tags.insert(removed.to_owned()),
            None => request
                .add_tags
                .insert(tag.strip_prefix('+').unwrap_or(&tag).to_owned()),
        };
    }
    request.set_facets = args
        .facets
        .into_iter()
        .map(|(key, value)| Facet::new(key, value))
        .chain(args.sensitive_facets.into_iter().map(|(key, value)| Facet {
            key,
            value,
            sensitive: true,
        }))
        .collect();
    request.remove_facets = args.unset_facets.into_iter().collect();
    request.clear = args
        .clear
        .into_iter()
        .map(Into::into)
        .collect::<BTreeSet<_>>();
    request.retriage = args.retriage;
    if request.is_empty() {
        return Err("nothing to set; see `feedback set --help`".into());
    }
    let item = feedback::update(client, &request).await.map_err(text)?;
    render::changed(&item, args.json)
}

pub async fn history(client: &BcodeClient, id: FeedbackId, json: bool) -> Result<(), String> {
    let item: FeedbackItem = feedback::get(client, &GetFeedbackRequest { id })
        .await
        .map_err(text)?;
    render::history(&item, json)
}

/// A plain attachment name from a path's file name: `[A-Za-z0-9._-]`, not starting with a dot.
pub fn attachment_name(path: &Path) -> String {
    let file = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut name: String = file
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    while name.starts_with('.') {
        name.remove(0);
    }
    name.truncate(MAX_ATTACHMENT_NAME_BYTES);
    if name.is_empty() {
        "attachment".to_owned()
    } else {
        name
    }
}

/// The media type of a path, from its extension; directories and unknown files get generic
/// types.
pub fn media_type(path: &Path) -> &'static str {
    if path.is_dir() {
        return "inode/directory";
    }
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "csv" => "text/csv",
        "md" => "text/markdown",
        "txt" | "log" | "text" => "text/plain",
        "toml" => "application/toml",
        "yaml" | "yml" => "application/yaml",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        _ => "application/octet-stream",
    }
}

fn text_or_stdin(words: &[String]) -> Result<String, String> {
    let text = if words.is_empty() {
        read_stdin()?
    } else {
        words.join(" ")
    };
    Ok(text.trim().to_owned())
}

fn read_stdin() -> Result<String, String> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|error| format!("reading stdin: {error}"))?;
    Ok(input)
}

/// Let the person edit `text` in $VISUAL or $EDITOR (vi by default) and return the result.
fn in_editor(current: &str) -> Result<String, String> {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".to_owned());
    let directory = std::env::temp_dir();
    let path = directory.join(format!(
        "bcode-feedback-{}-{}.txt",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    ));
    write_private(&path, current)?;
    // The editor command may carry arguments, such as `code --wait`.
    let mut words = editor.split_whitespace();
    let program = words.next().ok_or("$EDITOR is empty")?;
    let status = std::process::Command::new(program)
        .args(words)
        .arg(&path)
        .status()
        .map_err(|error| format!("starting {program}: {error}"));
    let edited = status.and_then(|status| {
        if status.success() {
            std::fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))
        } else {
            Err(format!("{program} exited with {status}; nothing changed"))
        }
    });
    let _ = std::fs::remove_file(&path);
    edited
}

fn write_private(path: &Path, contents: &str) -> Result<(), String> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .open(path)
        .and_then(|mut file| file.write_all(contents.as_bytes()))
        .map_err(|error| format!("{}: {error}", path.display()))
}
