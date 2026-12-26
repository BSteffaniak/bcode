//! The questions a model can ask, and the bounded text it gets back.

use crate::Settings;
use crate::connection::{age, clip};
use crate::servers::{Language, Server, Servers};
use crate::uri;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Most results listed when the caller sets no limit, and the most it can ask for.
const DEFAULT_RESULTS: usize = 100;
const MAX_RESULTS: usize = 500;
/// Most characters of a source line or of a server's message in an answer.
const MAX_LINE_CHARS: usize = 160;
/// Most files whose unlisted results are counted one by one.
const MAX_OMITTED_FILES: usize = 50;
/// Lines shown of a definition.
const DEFINITION_LINES: usize = 6;
/// Most other lines named when the symbol is not on the line that was given.
const MAX_HINTS: usize = 8;

/// A tool of this plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Definition,
    References,
    Diagnostics,
}

impl Tool {
    pub const ALL: [Self; 3] = [Self::Definition, Self::References, Self::Diagnostics];

    /// The name the model calls it by.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Definition => "code_navigation.definition",
            Self::References => "code_navigation.references",
            Self::Diagnostics => "code_navigation.diagnostics",
        }
    }

    /// The tool of that name.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.name() == name)
    }
}

/// Arguments of all tools. `line` and `symbol` are needed except for diagnostics.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub path: PathBuf,
    #[serde(default)]
    pub line: Option<usize>,
    #[serde(default)]
    pub symbol: Option<String>,
    #[serde(default)]
    pub max_results: Option<usize>,
}

/// What the model gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub text: String,
    pub is_error: bool,
    /// Whether this answers the question, rather than saying that the server is not ready.
    pub complete: bool,
}

impl Answer {
    fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
            complete: false,
        }
    }

    const fn complete(text: String) -> Self {
        Self {
            text,
            is_error: false,
            complete: true,
        }
    }
}

/// Where a question goes: the file, and the project whose server answers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct Target {
    /// The canonical file.
    pub file: PathBuf,
    /// The project directory the server runs in.
    pub project: PathBuf,
}

/// Answers questions with shared language servers.
#[derive(Default)]
pub struct Navigator {
    servers: Servers,
}

impl Navigator {
    /// Resolve the file of a question within the session's `workspace`.
    ///
    /// # Errors
    ///
    /// Refuses a file that is missing, outside of the workspace, or of a language without a
    /// supported server.
    pub fn target(workspace: &Path, question: &Question) -> Result<Target, String> {
        let shown = question.path.display();
        let workspace = workspace
            .canonicalize()
            .map_err(|error| format!("the workspace is not available: {error}"))?;
        let file = workspace
            .join(&question.path)
            .canonicalize()
            .map_err(|error| format!("{shown}: {error}"))?;
        if !file.starts_with(&workspace) {
            return Err(format!("{shown} is outside of the workspace"));
        }
        let language = Language::of(&file).ok_or_else(|| {
            format!("no language server for {shown}; only Rust, TypeScript and JavaScript files")
        })?;
        let project = language.project(&file, &workspace);
        Ok(Target { file, project })
    }

    /// Whether a server for this project already runs, so that a question starts nothing.
    #[must_use]
    pub fn is_running(&self, target: &Target) -> bool {
        Language::of(&target.file)
            .is_some_and(|language| self.servers.find(language, &target.project).is_some())
    }

    /// The name of the server that answers questions about this file.
    #[must_use]
    pub fn server_name(target: &Target) -> &'static str {
        Language::of(&target.file).map_or("language server", Language::server)
    }

    /// Answer a question. Needs a Tokio runtime, which must outlive the servers.
    ///
    /// Without `may_start`, an error is answered when no server runs for the project.
    pub async fn ask(
        &self,
        tool: Tool,
        target: &Target,
        question: &Question,
        settings: &Settings,
        may_start: bool,
    ) -> Answer {
        let deadline = Instant::now() + Duration::from_secs(settings.wait_seconds);
        let Some(language) = Language::of(&target.file) else {
            return Answer::error("no language server for this file");
        };
        // The position is checked first: a wrong one must not cost a server start.
        let mut positions = match tool {
            Tool::Diagnostics => vec![None],
            Tool::Definition | Tool::References => match locate(&target.file, question) {
                Ok(positions) => positions.into_iter().map(Some).collect(),
                Err(error) => return Answer::error(error),
            },
        };
        if tool == Tool::References {
            positions.truncate(1);
        }
        let server = if may_start {
            self.servers
                .find_or_start(language, &target.project, settings)
        } else {
            self.servers
                .find(language, &target.project)
                .ok_or_else(|| "the server ended since this call was permitted; ask again".into())
        };
        let server = match server {
            Ok(server) => server,
            Err(error) => return Answer::error(format!("{error}. Use text search instead.")),
        };
        let status = server.connection.wait_ready(deadline).await;
        if let Some(reason) = status.ended {
            return ended(&server, &reason);
        }
        if !status.ready {
            return unfinished(&server, "is still loading the project");
        }
        let changed = {
            let (server, file) = (Arc::clone(&server), target.file.clone());
            tokio::task::spawn_blocking(move || server.synchronize(&file))
                .await
                .unwrap_or(0)
        };
        let limit = question
            .max_results
            .unwrap_or(DEFAULT_RESULTS)
            .clamp(1, MAX_RESULTS);
        // `let waiter = x.waiter()` has the name twice, so a definition is looked up for each.
        let mut answers = Vec::new();
        for position in positions {
            let (method, parameters) = parameters(tool, &target.file, position);
            match ask_again(&server, method, &parameters, deadline).await {
                Ok(Some(answer)) => answers.push(answer),
                Ok(None) => return unfinished(&server, "is still working on this question"),
                Err(error) => return ended(&server, &error),
            }
        }
        let answer = if let [answer] = answers.as_mut_slice() {
            answer.take()
        } else {
            let lists = answers.iter().filter_map(Value::as_array);
            Value::Array(lists.flatten().cloned().collect())
        };
        let mut text = match tool {
            Tool::Definition => definitions(&answer, &server.project),
            Tool::References => references(&answer, &server.project, limit),
            Tool::Diagnostics => diagnostics(&answer, limit),
        };
        if changed > 0 {
            let _ = write!(text, "\n({changed} files changed since the last question)");
        }
        if let Some(warning) = status.warning {
            let _ = write!(text, "\nMay be incomplete: {}", clip(&warning));
        }
        Answer::complete(text)
    }

    /// End every server.
    pub fn stop(&self) {
        self.servers.stop_all();
    }

    /// Memory of the server for this project in bytes, where the system tells.
    #[must_use]
    pub fn memory(&self, target: &Target) -> Option<u64> {
        let language = Language::of(&target.file)?;
        self.servers
            .find(language, &target.project)?
            .connection
            .resident_bytes()
    }
}

/// Ask, and ask again when the server gave up because it noticed a changed file meanwhile.
async fn ask_again(
    server: &Server,
    method: &str,
    parameters: &Value,
    deadline: Instant,
) -> Result<Option<Value>, String> {
    for _ in 0..2 {
        match server.ask(method, parameters, deadline).await {
            Err(error) if error.contains("content modified") => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            answer => return answer,
        }
    }
    server.ask(method, parameters, deadline).await
}

fn unfinished(server: &Server, state: &str) -> Answer {
    let name = server.language.server();
    let activity = server
        .connection
        .status()
        .activity
        .map_or_else(String::new, |activity| format!(" ({activity})"));
    let running = age(server.connection.started);
    Answer {
        text: format!(
            "No answer yet: {name} {state}{activity}, {running} after its start. This says nothing \
             about the code. Go on with text search, or ask the same again later."
        ),
        is_error: false,
        complete: false,
    }
}

fn ended(server: &Server, reason: &str) -> Answer {
    let name = server.language.server();
    Answer::error(format!(
        "{name} gave no answer: {}. Use text search instead.",
        clip(reason)
    ))
}

const fn parameters_method(tool: Tool) -> &'static str {
    match tool {
        Tool::Definition => "textDocument/definition",
        Tool::References => "textDocument/references",
        Tool::Diagnostics => "textDocument/diagnostic",
    }
}

fn parameters(tool: Tool, file: &Path, position: Option<Position>) -> (&'static str, Value) {
    let mut parameters = json!({"textDocument": {"uri": uri::from_path(file)}});
    if let Some(position) = position {
        parameters["position"] = json!({"line": position.line, "character": position.character});
    }
    if tool == Tool::References {
        parameters["context"] = json!({"includeDeclaration": false});
    }
    (parameters_method(tool), parameters)
}

/// A position as the protocol counts it: lines from zero, characters in UTF-16 units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Position {
    line: usize,
    character: usize,
}

/// Find the symbol on the line. Models know lines and names, but count columns badly.
fn locate(file: &Path, question: &Question) -> Result<Vec<Position>, String> {
    let symbol = question
        .symbol
        .as_deref()
        .filter(|symbol| !symbol.is_empty())
        .ok_or("symbol is missing: the name to look up, as it stands on the line")?;
    let line = question
        .line
        .filter(|line| *line > 0)
        .ok_or("line is missing: the number of the line with the symbol, from 1")?;
    let text = std::fs::read_to_string(file)
        .map_err(|error| format!("{}: {error}", question.path.display()))?;
    let row = text.lines().nth(line - 1).unwrap_or_default();
    let positions: Vec<Position> = words(row, symbol)
        .map(|character| Position {
            line: line - 1,
            character,
        })
        .collect();
    if !positions.is_empty() {
        return Ok(positions);
    }
    let others: Vec<String> = text
        .lines()
        .enumerate()
        .filter(|(_, row)| words(row, symbol).next().is_some())
        .map(|(index, _)| (index + 1).to_string())
        .take(MAX_HINTS)
        .collect();
    let hint = if others.is_empty() {
        "nor anywhere in this file".to_owned()
    } else {
        format!("but on {}", others.join(", "))
    };
    Err(format!("{symbol} is not on line {line}, {hint}"))
}

/// Where `symbol` stands as a whole word in `row`, in UTF-16 units.
fn words<'a>(row: &'a str, symbol: &'a str) -> impl Iterator<Item = usize> + 'a {
    let part = |character: char| character.is_alphanumeric() || character == '_';
    row.match_indices(symbol)
        .filter(move |(start, _)| {
            !row[..*start].ends_with(part) && !row[start + symbol.len()..].starts_with(part)
        })
        .map(|(start, _)| row[..start].encode_utf16().count())
}

/// The files and lines of an answer, sorted and without repetitions.
fn locations(answer: &Value) -> BTreeMap<PathBuf, Vec<usize>> {
    let single = std::slice::from_ref(answer);
    let items = answer.as_array().map_or(single, Vec::as_slice);
    let mut files: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    for item in items {
        let line = item["range"]["start"]["line"].as_u64();
        let path = item["uri"].as_str().and_then(uri::to_path);
        if let (Some(path), Some(line)) = (path, line) {
            files
                .entry(path)
                .or_default()
                .push(usize::try_from(line).unwrap_or(usize::MAX - 1) + 1);
        }
    }
    for lines in files.values_mut() {
        lines.sort_unstable();
        lines.dedup();
    }
    files
}

/// Lines of a project file. Files elsewhere, such as dependencies, are only named: reading them
/// needs its own permission.
fn source(path: &Path, project: &Path) -> Option<Vec<String>> {
    let path = path.canonicalize().ok()?;
    if !path.starts_with(project) {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    Some(text.lines().map(str::to_owned).collect())
}

fn shown<'a>(path: &'a Path, project: &Path) -> std::path::Display<'a> {
    path.strip_prefix(project).unwrap_or(path).display()
}

fn row(text: &str) -> String {
    let mut row: String = text.chars().take(MAX_LINE_CHARS).collect();
    if row.len() < text.len() {
        row.push('…');
    }
    row
}

fn definitions(answer: &Value, project: &Path) -> String {
    let files = locations(answer);
    let mut text = String::new();
    for (path, lines) in &files {
        let source = source(path, project);
        for line in lines {
            let _ = writeln!(text, "{}:{line}", shown(path, project));
            let shown = source
                .iter()
                .flatten()
                .skip(line - 1)
                .take(DEFINITION_LINES);
            for (offset, content) in shown.enumerate() {
                let _ = writeln!(text, "{:>6}  {}", line + offset, row(content));
            }
        }
    }
    if text.is_empty() {
        return "No definition found for this symbol. It may come from generated code or a macro \
                that the server does not run."
            .to_owned();
    }
    text.truncate(text.trim_end().len());
    text
}

fn references(answer: &Value, project: &Path, limit: usize) -> String {
    let files = locations(answer);
    let total: usize = files.values().map(Vec::len).sum();
    if total == 0 {
        return "No uses found. Uses in generated code, in code for other platforms or features, \
                and in macros that the server does not run are not seen."
            .to_owned();
    }
    let mut text = format!("{total} lines in {} files", files.len());
    let mut left = limit;
    let mut omitted = Vec::new();
    for (path, lines) in &files {
        let listed = lines.len().min(left);
        left -= listed;
        if listed < lines.len() {
            omitted.push(format!(
                "{}: {}",
                shown(path, project),
                lines.len() - listed
            ));
        }
        if listed == 0 {
            continue;
        }
        let _ = write!(text, "\n{}", shown(path, project));
        let source = source(path, project).unwrap_or_default();
        for line in &lines[..listed] {
            let content = source.get(line - 1).map_or("", |content| content.trim());
            let _ = write!(text, "\n  {line}: {}", row(content));
        }
    }
    if !omitted.is_empty() {
        let files = omitted.len();
        omitted.truncate(MAX_OMITTED_FILES);
        let _ = write!(
            text,
            "\nNot listed, by file ({files}):\n  {}",
            omitted.join("\n  ")
        );
    }
    text
}

fn diagnostics(answer: &Value, limit: usize) -> String {
    let empty = Vec::new();
    let items = answer["items"].as_array().unwrap_or(&empty);
    let mut rows: Vec<(u64, u64, String)> = items
        .iter()
        .map(|item| {
            let severity = item["severity"].as_u64().unwrap_or(1);
            let line = item["range"]["start"]["line"].as_u64().unwrap_or(0) + 1;
            let message = item["message"].as_str().unwrap_or_default();
            (severity, line, clip(message))
        })
        // Hints, such as unused code to grey out, are for editors.
        .filter(|(severity, ..)| *severity <= 2)
        .collect();
    rows.sort();
    let note = "The server finds only some errors, so the compiler decides.";
    if rows.is_empty() {
        return format!("No problems found. {note}");
    }
    let total = rows.len();
    let mut text = format!("{total} problems. {note}");
    for (severity, line, message) in rows.iter().take(limit) {
        let kind = if *severity == 1 { "error" } else { "warning" };
        let _ = write!(text, "\n  {line}: {kind}: {message}");
    }
    if total > limit {
        let _ = write!(text, "\n  and {} more", total - limit);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location(path: &Path, line: u64) -> Value {
        json!({"uri": uri::from_path(path), "range": {"start": {"line": line, "character": 0}}})
    }

    #[test]
    fn a_symbol_is_found_as_a_whole_word_in_utf16_units() {
        let words = |row, symbol| super::words(row, symbol).collect::<Vec<_>>();
        assert_eq!(words("let get_all = x.get();", "get"), [16]);
        assert_eq!(words("\"😀\" + get", "get"), [7]);
        assert_eq!(words("let get = x.get();", "get"), [4, 12]);
        assert_eq!(words("getter", "get"), [] as [usize; 0]);
    }

    #[test]
    fn a_wrong_line_is_answered_with_the_right_ones() {
        let directory = tempfile::tempdir().expect("directory");
        let file = directory.path().join("a.rs");
        std::fs::write(&file, "fn a() {}\n\nfn b() { a() }\n").expect("file");
        let question = |line, symbol: &str| Question {
            path: "a.rs".into(),
            line: Some(line),
            symbol: Some(symbol.into()),
            max_results: None,
        };
        assert_eq!(
            locate(&file, &question(2, "a")),
            Err("a is not on line 2, but on 1, 3".into())
        );
        assert_eq!(
            locate(&file, &question(99, "c")),
            Err("c is not on line 99, nor anywhere in this file".into())
        );
        assert!(locate(&file, &question(3, "a")).is_ok());
    }

    #[test]
    fn references_beyond_the_limit_are_counted_by_file() {
        let directory = tempfile::tempdir().expect("directory");
        let project = directory.path().canonicalize().expect("project");
        let (a, b) = (project.join("a.rs"), project.join("b.rs"));
        std::fs::write(&a, "one\n  two\n").expect("a");
        std::fs::write(&b, "three\n").expect("b");
        let answer = json!([
            location(&b, 0),
            location(&a, 1),
            location(&a, 0),
            location(&a, 1)
        ]);
        assert_eq!(
            references(&answer, &project, 1),
            "3 lines in 2 files\na.rs\n  1: one\nNot listed, by file (2):\n  a.rs: 1\n  b.rs: 1"
        );
        assert!(
            references(&answer, &project, 10)
                .ends_with("a.rs\n  1: one\n  2: two\nb.rs\n  1: three")
        );
        assert!(references(&Value::Null, &project, 10).starts_with("No uses found"));
    }

    #[test]
    fn files_outside_of_the_project_are_named_but_not_read() {
        let directory = tempfile::tempdir().expect("directory");
        let root = directory.path().canonicalize().expect("root");
        std::fs::create_dir(root.join("project")).expect("project");
        let outside = root.join("secret.rs");
        std::fs::write(&outside, "hidden").expect("file");
        let text = definitions(&location(&outside, 0), &root.join("project"));
        assert_eq!(text, format!("{}:1", outside.display()));
    }

    #[test]
    fn targets_stay_in_the_workspace() {
        let directory = tempfile::tempdir().expect("directory");
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).expect("workspace");
        std::fs::write(directory.path().join("out.rs"), "").expect("file");
        std::fs::write(workspace.join("notes.txt"), "").expect("file");
        let target = |path: &str| {
            Navigator::target(
                &workspace,
                &Question {
                    path: path.into(),
                    ..Question::default()
                },
            )
        };
        assert!(target("../out.rs").is_err_and(|error| error.contains("outside")));
        assert!(target("notes.txt").is_err_and(|error| error.contains("no language server")));
        assert!(target("missing.rs").is_err());
    }

    #[test]
    fn diagnostics_leave_hints_out_and_put_errors_first() {
        let item = |severity: u64, line: u64, message: &str| json!({"severity": severity, "message": message, "range": {"start": {"line": line}}});
        let answer = json!({"items": [
            item(4, 0, "unused"), item(2, 1, "careful"), item(1, 8, "wrong\ntype"),
        ]});
        let text = diagnostics(&answer, 1);
        assert!(
            text.ends_with("\n  9: error: wrong type\n  and 1 more"),
            "{text}"
        );
    }
}
