//! Commands that change an item after it was recorded (`edit`, `attach`, `detach`, `note`,
//! `answer`, `set` and `resolve`), and `history`, which shows the changes.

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
use bcode_tui_components::inline_text;
use clap::{Args, ValueEnum};

use crate::{parse_facet, render, text};

/// Arguments of `feedback edit`.
#[derive(Debug, Args)]
pub struct EditArgs {
    /// Item id, such as fb-12.
    pub id: FeedbackId,
    /// Triage again after the edit (the default when the item was triaged or triage was asked
    /// for).
    ///
    /// With this, triage runs again even when the text is unchanged.
    #[arg(long, conflicts_with = "no_retriage")]
    pub retriage: bool,
    /// Keep the current triage.
    #[arg(long)]
    pub no_retriage: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
    /// The new text; read from stdin when piped, otherwise opened in $VISUAL or $EDITOR.
    ///
    /// Give options before it: after its first word they become part of the text.
    #[arg(trailing_var_arg = true)]
    pub text: Vec<String>,
}

/// Arguments of `feedback attach`.
#[derive(Debug, Args)]
pub struct AttachArgs {
    /// Item id, such as fb-12.
    pub id: FeedbackId,
    /// Files or directories to copy into the item.
    ///
    /// An item holds at most 16, each up to 256 MiB and, for a directory, 1024 files; symbolic
    /// links are refused. A failure stops the command, keeping the copies already made.
    #[arg(required = true)]
    pub paths: Vec<PathBuf>,
    /// Name of the copy (one path only); defaults to the file name.
    ///
    /// In the default, characters outside `[A-Za-z0-9._-]` become `_` and leading dots are
    /// dropped.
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
    ///
    /// Give options before it: after its first word they become part of the note.
    #[arg(trailing_var_arg = true)]
    pub text: Vec<String>,
}

/// Arguments of `feedback answer`.
#[derive(Debug, Args)]
pub struct AnswerArgs {
    /// Item id, such as fb-12.
    pub id: FeedbackId,
    /// Which unanswered question, from 1, as `show` numbers them; needed when there are several,
    /// unless they are asked in the terminal.
    #[arg(long, short)]
    pub question: Option<u32>,
    /// Keep the current triage instead of triaging again with the answer.
    #[arg(long)]
    pub no_retriage: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
    /// The answer. When absent in a terminal, the unanswered questions are shown and asked one
    /// at a time; when stdin is piped, the answer is read from it.
    ///
    /// Give options before it: after its first word they become part of the answer.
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
    ///
    /// Either makes the whole tag set yours, until cleared.
    #[arg(long = "tag", value_name = "[+|-]TAG", allow_hyphen_values = true)]
    pub tags: Vec<String>,
    /// Add or replace context as KEY=VALUE (repeatable).
    ///
    /// Models can read the value, even when it replaces a sensitive one.
    #[arg(long = "facet", value_name = "KEY=VALUE", value_parser = parse_facet)]
    pub facets: Vec<(String, String)>,
    /// Add or replace context the model must not read, as KEY=VALUE (repeatable).
    #[arg(long = "sensitive-facet", value_name = "KEY=VALUE", value_parser = parse_facet)]
    pub sensitive_facets: Vec<(String, String)>,
    /// Remove context by key (repeatable).
    ///
    /// A key the item does not have is ignored.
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
            if edited.trim() == current.text.trim() && !args.retriage {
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
    if args.text.is_empty() && std::io::stdin().is_terminal() {
        return answer_interactively(client, &args).await;
    }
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

/// `feedback answer <id>` in a terminal without an answer: show the item's unanswered questions
/// (or the one `-q` picks) and ask for each answer in turn, then submit them, triaging again
/// once, after the last.
async fn answer_interactively(client: &BcodeClient, args: &AnswerArgs) -> Result<(), String> {
    let item = feedback::get(client, &GetFeedbackRequest { id: args.id })
        .await
        .map_err(text)?;
    let questions = item.unanswered_questions();
    if questions.is_empty() {
        return Err(format!("{} has no unanswered question", item.id));
    }
    let asked: Vec<usize> = match args.question {
        None => (0..questions.len()).collect(),
        Some(number) => vec![
            usize::try_from(number)
                .ok()
                .and_then(|number| number.checked_sub(1))
                .filter(|index| *index < questions.len())
                .ok_or_else(|| {
                    format!(
                        "{} has {} unanswered question(s); -q takes 1 to {}",
                        item.id,
                        questions.len(),
                        questions.len()
                    )
                })?,
        ],
    };
    let heading = format!("{}  {}", item.id, item.headline());
    let answers = if inline_text::supported() {
        ask_inline(&heading, &questions, &asked)
    } else {
        println!("{heading}");
        ask_questions(
            &questions,
            &asked,
            &mut std::io::stdin().lock(),
            &mut std::io::stdout(),
        )
        .map(Some)
    }
    .map_err(|error| format!("reading the answer: {error}"))?;
    let Some(answers) = answers else {
        println!("{}: cancelled, nothing saved", item.id);
        return Ok(());
    };
    if answers.is_empty() {
        println!("{}: nothing answered", item.id);
        return Ok(());
    }
    // Answering removes a question from the unanswered list and renumbers the ones after it,
    // so submit from the last question back. Only the final submission triages again.
    let mut changed = None;
    let last = answers.len() - 1;
    for (position, (index, answer)) in answers.into_iter().rev().enumerate() {
        let retriage = if position == last && !args.no_retriage {
            None
        } else {
            Some(false)
        };
        changed = Some(
            feedback::answer(
                client,
                &AnswerFeedbackRequest {
                    id: item.id,
                    question: u32::try_from(index + 1).ok(),
                    answer,
                    retriage,
                },
            )
            .await
            .map_err(text)?,
        );
    }
    changed.map_or(Ok(()), |item| render::changed(&item, args.json))
}

/// Ask `questions[index]` for each of `asked` with BMUX's inline text input, one at a time.
/// Esc (or an empty answer) skips a question; Ctrl-C returns `None`, saving nothing. Each answer
/// is echoed under the questions so the scrollback keeps what was said.
fn ask_inline(
    heading: &str,
    questions: &[&str],
    asked: &[usize],
) -> std::io::Result<Option<Vec<(usize, String)>>> {
    let theme = inline_text::terminal_theme();
    let mut answers = Vec::new();
    for &index in asked {
        let Some(question) = questions.get(index) else {
            continue;
        };
        let question = format!("{}. {question}", index + 1);
        let outcome = inline_text::ask(
            &inline_text::InlineTextPrompt {
                heading,
                question: &question,
                placeholder: "Your answer",
                escape_label: "Skip",
            },
            &theme,
        )?;
        match outcome {
            inline_text::InlineTextOutcome::Submitted(answer) => {
                eprintln!("{question}\n  {}", answer.replace('\n', "\n  "));
                answers.push((index, answer));
            }
            inline_text::InlineTextOutcome::Escaped => eprintln!("{question}\n  (skipped)"),
            inline_text::InlineTextOutcome::Cancelled => return Ok(None),
        }
    }
    Ok(Some(answers))
}

/// Ask `questions[index]` for each of `asked` on `output`, reading each answer from `input` up to
/// an empty line. An empty answer skips the question. Returns the answered questions' indexes
/// with their answers, in the order asked.
fn ask_questions(
    questions: &[&str],
    asked: &[usize],
    input: &mut impl std::io::BufRead,
    output: &mut impl std::io::Write,
) -> std::io::Result<Vec<(usize, String)>> {
    writeln!(
        output,
        "Type each answer, then press Enter on an empty line. An empty answer skips the question; \
         Ctrl-C cancels without saving."
    )?;
    let mut answers = Vec::new();
    for &index in asked {
        let Some(question) = questions.get(index) else {
            continue;
        };
        writeln!(output, "\n{}. {question}", index + 1)?;
        write!(output, "> ")?;
        output.flush()?;
        let mut lines = Vec::new();
        let mut line = String::new();
        loop {
            line.clear();
            if input.read_line(&mut line)? == 0 {
                break;
            }
            let trimmed = line.trim_end_matches(['\n', '\r']);
            if trimmed.trim().is_empty() {
                break;
            }
            lines.push(trimmed.to_owned());
            write!(output, "> ")?;
            output.flush()?;
        }
        let answer = lines.join("\n").trim().to_owned();
        if answer.is_empty() {
            writeln!(output, "(skipped)")?;
        } else {
            answers.push((index, answer));
        }
    }
    Ok(answers)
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
        .map_or_default(|name| name.to_string_lossy().into_owned());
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
        .map_or_default(|extension| extension.to_string_lossy().to_lowercase());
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

/// Let the person edit `current` in $VISUAL or $EDITOR (vi by default) and return the result.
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

#[cfg(test)]
mod answer_tests {
    use super::ask_questions;

    fn ask(questions: &[&str], asked: &[usize], typed: &str) -> (Vec<(usize, String)>, String) {
        let mut output = Vec::new();
        let answers = ask_questions(questions, asked, &mut typed.as_bytes(), &mut output)
            .expect("in-memory io");
        (answers, String::from_utf8(output).expect("utf-8"))
    }

    #[test]
    fn each_question_is_shown_and_answered_up_to_an_empty_line() {
        let (answers, shown) = ask(
            &["Which way is it cut?", "What happened before?"],
            &[0, 1],
            "horizontally\n\nafter a resize\nof the split\n\n",
        );
        assert_eq!(
            answers,
            [
                (0, "horizontally".to_owned()),
                (1, "after a resize\nof the split".to_owned())
            ]
        );
        assert!(shown.contains("1. Which way is it cut?"), "{shown}");
        assert!(shown.contains("2. What happened before?"), "{shown}");
        assert!(shown.contains("empty line"), "{shown}");
    }

    #[test]
    fn an_empty_answer_skips_and_end_of_input_finishes() {
        let (answers, shown) = ask(&["First?", "Second?", "Third?"], &[0, 1, 2], "\nonly two");
        assert_eq!(answers, [(1, "only two".to_owned())]);
        assert!(shown.contains("(skipped)"), "{shown}");
        assert!(shown.contains("3. Third?"), "{shown}");
    }

    #[test]
    fn a_chosen_question_keeps_its_number() {
        let (answers, shown) = ask(&["First?", "Second?"], &[1], "yes\n\n");
        assert_eq!(answers, [(1, "yes".to_owned())]);
        assert!(
            shown.contains("2. Second?") && !shown.contains("First?"),
            "{shown}"
        );
    }
}
